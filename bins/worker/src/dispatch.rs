//! TS source: ~/projects/rakazo/apps/worker/src/index.ts (`jobHost.start(jobHandlers)`, `withRunWorker`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/background-job-handlers.ts (`run.continue` handler)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/run-wakeup.ts (`RunJobPublisher`, `drainRuns`)
//!
//! Job dispatch loop and handler registry: claim due jobs under the
//! queue lease, route each to its handler, ack or nack.
//!
//! `run.continue` leases the run (`queued -> leased -> running`),
//! feeds the turn to the agent runtime, records runtime events into
//! the run store, and settles the run terminally (`completed` /
//! `failed`) or paused (`waiting_input` / `waiting_takeover`). Past
//! the drain deadline the turn ends `stopped` and hands back queued.
//!
//! The runtime is selected at boot (`crate::runtime`). Background
//! handlers register via [`register_background_handlers`] (see
//! `crate::routines` / `crate::cleanup`). Still deferred: broader
//! reconciliation, realtime handoff (`runs:ready`), and the remaining
//! non-run handlers — unclaimed jobs stay queued (review H11).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use rakazo_adapters::{AbortSignal, AgentRuntime, AgentRuntimeEvent};
use rakazo_contracts::ids::RunStatus;
use rakazo_adapters::tools_executor::MemoryEffectReceipts;
use rakazo_db::{ClaimedJob, Job};

use crate::cleanup::{ApprovalStore, DeadJobStore, SecretStore};
use crate::config::{QueueKind, WorkerConfig};
use crate::health::{HealthStatus, now_ms};
use crate::queue::{QueueError, WorkerQueue};
use crate::routines::RoutineStore;
use crate::run_failure::{fail_run, runtime_failure_message, settle_context_error};
use crate::run_store::{RunRecord, RunStore};
use crate::runtime::WorkerRuntime;
mod lease;
mod usage;

use crate::telemetry::{
    SPAN_NAME_AGENT_RUN, SPAN_NAME_PI_AGENT_TOOL, SpanAttr, SpanExporter, SpanRecord,
};

/// Graphile task identifier for run turns (unchanged wire name).
pub const RUN_CONTINUE_TASK: &str = "run.continue";

/// What a handler decided for its claimed job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandlerOutcome {
    /// Job finished (or was deliberately dropped): ack it.
    Ack,
    /// Hand the job back for redelivery after a delay: nack it.
    Retry { delay_secs: i64 },
    /// Hand the job back after a delay without using an attempt
    /// (TOOL-13: the job waits while its space is paused).
    Hold { delay_secs: i64 },
    /// Earlier work is still pending and this claim needs no further settlement.
    Deferred,
}

pub type HandlerFuture = Pin<Box<dyn Future<Output = Result<HandlerOutcome, String>> + Send>>;

/// A registered job handler (TS `BackgroundJobHandlers` entry).
pub type JobHandler = Arc<dyn Fn(JobContext, ClaimedJob) -> HandlerFuture + Send + Sync>;

/// Per-job handler context: worker identity plus the shutdown/drain
/// signals (TS `stoppingSignal` / `shutdownSignal` in index.ts).
#[derive(Clone)]
pub struct JobContext {
    pub worker_id: String,
    pub stopping: AbortSignal,
    pub drain: AbortSignal,
    /// The queue this job was claimed from, so long handlers can
    /// heartbeat their lease (`H4`): renew the lease and touch the
    /// fenced run, aborting the turn when either is lost.
    pub queue: Arc<WorkerQueue>,
}

/// Lease-renewal cadence for long handlers: a quarter of the 5-minute
/// queue lease, so several renewals land before expiry.
const LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(60);

/// Per-claim owner token (`H4`): the PID-based worker id collides
/// across containers, so each claim carries random entropy. Stale
/// claims then fail ack/nack/renew instead of settling a job their
/// replacement now owns.
fn claim_token(worker_id: &str) -> String {
    let mut buf = [0u8; 16];
    if getrandom::fill(&mut buf).is_ok() {
        let hex: String = buf.iter().map(|b| format!("{b:02x}")).collect();
        format!("{worker_id}:{hex}")
    } else {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!("{worker_id}:t{nanos:x}")
    }
}

#[derive(Default)]
pub struct HandlerRegistry {
    handlers: HashMap<String, JobHandler>,
}

impl HandlerRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, name: impl Into<String>, handler: JobHandler) {
        self.handlers.insert(name.into(), handler);
    }

    pub fn get(&self, name: &str) -> Option<JobHandler> {
        self.handlers.get(name).cloned()
    }

    pub fn len(&self) -> usize {
        self.handlers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    /// Registered task names, for claim-time filtering (`H11`): the
    /// loop claims only supported work, so unsupported jobs stay
    /// queued for a capable worker instead of being dropped.
    pub fn supported_names(&self) -> Vec<String> {
        self.handlers.keys().cloned().collect()
    }
}

/// Single-mode store construction (review H3): the resolved queue
/// kind picks ONE mode for both the job queue and the run store.
/// Postgres mode requires both stores on Postgres — any connect or
/// schema failure is a fatal startup error, never a per-store silent
/// fallback into split-brain memory state (acked jobs referencing
/// runs an in-memory store cannot load). Memory mode (explicit
/// `WAKEUP_DRIVER=memory`, or the no-database dev fallback) puts both
/// stores in memory, consistently.
pub async fn build_queue_and_run_store(
    config: &WorkerConfig,
) -> Result<(Arc<WorkerQueue>, Arc<RunStore>), String> {
    match config.queue_kind {
        QueueKind::Memory => Ok((Arc::new(WorkerQueue::memory()), Arc::new(RunStore::new()))),
        QueueKind::Pg => {
            let url = config.database_url.as_deref().unwrap_or_default();
            let pool = crate::queue::connect_pool(url, config.pool_max)
                .await
                .map_err(|e| format!("run store unreachable: {e}"))?;
            // M6: refuse an outdated database before anything runs;
            // the Rust tables ship in migration 0010 (OPS-2 S2), so
            // the runtime schema installs are gone from the start.
            let currency = rakazo_db::own_migrations::ensure_current(&pool)
                .await
                .map_err(|e| format!("database currency check failed: {e}"))?;
            for unknown in &currency.unknown {
                tracing::warn!(step = %unknown, "recorded migration step this release does not know; continuing");
            }
            if let Some(text) = currency.refusal() {
                return Err(text);
            }
            let pg = crate::queue::connect_pg(url, config.pool_max)
                .await
                .map_err(|e| format!("job queue unreachable: {e}"))?;
            tracing::info!("stores: Postgres lease queue + rakazo_runs (single mode)");
            Ok((Arc::new(WorkerQueue::pg(pg)), Arc::new(RunStore::pg(pool))))
        }
    }
}

/// The Postgres routine repository for the scheduler tick (H7 slice 2),
/// on its own pool; `None` on the memory queue kind, where the in-memory
/// routine store drives the tick instead.
pub async fn pg_routine_repository(
    config: &WorkerConfig,
) -> Result<Option<rakazo_db::RoutineRepository>, String> {
    match config.queue_kind {
        QueueKind::Memory => Ok(None),
        QueueKind::Pg => {
            let url = config.database_url.as_deref().unwrap_or_default();
            let pool = crate::queue::connect_pool(url, config.pool_max)
                .await
                .map_err(|e| format!("routine repository unreachable: {e}"))?;
            let mut repo = rakazo_db::RoutineRepository::new(pool);
            if let Some(ring) = rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
                repo = repo.with_keyring(Arc::new(ring));
            }
            Ok(Some(repo))
        }
    }
}

/// Registry with the core handler: `run.continue` over the selected runtime.
pub fn default_registry(store: Arc<RunStore>, runtime: WorkerRuntime) -> HandlerRegistry {
    default_registry_with_exporter(store, runtime, Arc::new(crate::telemetry::NoopSpanExporter))
}

/// Registry with an explicit span exporter (telemetry is generic and
/// operator-configured via `OTEL_EXPORTER_OTLP_ENDPOINT`; unset means
/// spans are dropped locally and nothing is sent anywhere).
pub fn default_registry_with_exporter(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
) -> HandlerRegistry {
    default_registry_with_computers(store, runtime, exporter, None)
}

/// Registry with the paired-computer gateway wired
/// into `run.continue` (ACC-24).
pub fn default_registry_with_computers(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
) -> HandlerRegistry {
    let mut registry = HandlerRegistry::new();
    registry.register(
        RUN_CONTINUE_TASK,
        run_continue_handler_with_computers(store, runtime, exporter, computers),
    );
    registry
}

/// Register the non-run background handlers (`routine.wakeup`,
/// `secret.cleanup`, `approval.expire`, `jobs.prune`) over the given
/// in-memory stores. The wakeup/approval handlers enqueue follow-up
/// jobs, so they hold the queue directly, as TS handlers hold `jobs`.
pub fn register_background_handlers(
    registry: &mut HandlerRegistry,
    queue: Arc<WorkerQueue>,
    runs: Arc<RunStore>,
    routines: Arc<RoutineStore>,
    secrets: Arc<SecretStore>,
    approvals: Arc<ApprovalStore>,
    dead_jobs: Arc<DeadJobStore>,
) {
    registry.register(
        crate::routines::ROUTINE_WAKEUP_TASK,
        crate::routines::routine_wakeup_handler(Arc::clone(&queue), Arc::clone(&runs), routines),
    );
    registry.register(
        crate::cleanup::SECRET_CLEANUP_TASK,
        crate::cleanup::secret_cleanup_handler(secrets),
    );
    registry.register(
        crate::cleanup::APPROVAL_EXPIRE_TASK,
        crate::cleanup::approval_expire_handler(approvals, runs, queue),
    );
    registry.register(
        crate::cleanup::JOBS_PRUNE_TASK,
        crate::cleanup::jobs_prune_handler(dead_jobs),
    );
}

/// H11: schedule the durable messaging reply for a terminal run
/// (TS executor schedules `messaging.reply` at run end). PG only —
/// the reply handler is registered only against Postgres; in memory
/// mode the job would never be claimed, so it is not enqueued.
pub(crate) fn messaging_reply_job(run_id: &str) -> Job {
    Job {
        name: crate::messaging_delivery::MESSAGING_REPLY_TASK.to_owned(),
        payload: serde_json::json!({ "runId": run_id }),
        queue_name: None,
        available_at: None,
        max_attempts: None,
        replace_key: Some(crate::messaging_delivery::reply_job_key(run_id)),
    }
}

async fn enqueue_messaging_reply(ctx: &JobContext, run_id: &str) {
    if let Err(error) = ctx.queue.enqueue(&messaging_reply_job(run_id)).await {
        tracing::warn!(%error, run_id, "messaging.reply enqueue failed");
    }
}

pub fn run_continue_handler(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
) -> JobHandler {
    run_continue_handler_with_computers(store, runtime, exporter, None)
}

/// `run.continue` with the paired-computer gateway
/// wired into the per-run executor (ACC-24).
pub fn run_continue_handler_with_computers(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
) -> JobHandler {
    run_continue_handler_with_tools(store, runtime, exporter, build_run_tools(), computers)
}

/// The per-run tool registry (H5-rest). Builtin tool registrations
/// against the run's sandbox/connectors land here as they port; until
/// then the registry is empty and model tool calls (should the catalog
/// ever list any) resolve as executor errors, never silent successes.
/// Registration is per-run because handlers close over run context.
pub fn build_run_tools() -> Arc<rakazo_adapters::tools_executor::ToolsExecutor> {
    Arc::new(rakazo_adapters::tools_executor::ToolsExecutor::new())
}

pub fn run_continue_handler_with_tools(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
    tools: Arc<rakazo_adapters::tools_executor::ToolsExecutor>,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
) -> JobHandler {
    // Memory-store receipts live for the process; PG receipts are durable
    // per run (see `receipts_for_run`).
    let memory_receipts = Arc::new(MemoryEffectReceipts::new());
    // H1b: sealed mirror prompts open under the env-derived ring when
    // encryption is configured; plaintext mode passes values through.
    let content_ring = rakazo_auth::content_rows::ContentKeyRing::from_process_env()
        .map(std::sync::Arc::new);
    Arc::new(move |ctx: JobContext, job: ClaimedJob| {
        let store = Arc::clone(&store);
        let runtime = runtime.clone();
        let exporter = Arc::clone(&exporter);
        let tools = Arc::clone(&tools);
        let memory_receipts = Arc::clone(&memory_receipts);
        let content_ring = content_ring.clone();
        let computers = computers.clone();
        Box::pin(async move {
            handle_run_continue(
                &store,
                &runtime,
                &exporter,
                &ctx,
                &job,
                &tools,
                &memory_receipts,
                &content_ring,
                &computers,
                LEASE_RENEW_INTERVAL,
            )
            .await
        })
    })
}

/// Seed a run and enqueue its `run.continue` job (ids-only payload, as
/// `wrapJobPayload` stores it). The replace key `run:<id>` matches the TS
/// `RunJobPublisher` cancel convention, so a re-wake replaces in place.
pub async fn enqueue_run(
    queue: &WorkerQueue,
    store: &RunStore,
    record: RunRecord,
) -> Result<(), QueueError> {
    let run_id = record.run_id.clone();
    store.create(record).await.map_err(QueueError::from_store)?;
    queue
        .enqueue(&Job {
            name: RUN_CONTINUE_TASK.to_string(),
            payload: serde_json::json!({"runId": run_id}),
            queue_name: None,
            available_at: None,
            max_attempts: None,
            replace_key: Some(format!("run:{run_id}")),
        })
        .await
}

pub(crate) fn err_string(message: impl std::fmt::Display) -> String {
    message.to_string()
}

/// The `run.continue` handler: lease, run one scripted turn recording
/// events, settle or pause the run. See the module docs for the drain
/// hand-back. Unknown runs are acked (dropped with a warning): the TS
/// executor loads the durable run row and a missing row cannot be fixed
/// by retrying, and the Postgres run store that replaces the in-memory
/// one keeps that rule.
#[allow(clippy::too_many_arguments)]
async fn handle_run_continue(
    store: &Arc<RunStore>,
    runtime: &WorkerRuntime,
    exporter: &Arc<dyn SpanExporter>,
    ctx: &JobContext,
    job: &ClaimedJob,
    tools: &Arc<rakazo_adapters::tools_executor::ToolsExecutor>,
    memory_receipts: &Arc<MemoryEffectReceipts>,
    content_ring: &Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    computers: &Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    renew_interval: Duration,
) -> Result<HandlerOutcome, String> {
    let run_id = job
        .payload
        .get("runId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if run_id.is_empty() {
        tracing::warn!(task = %job.name, "run.continue job without runId; dropping");
        return Ok(HandlerOutcome::Ack);
    }
    let Some(record) = store.get(&run_id).await.map_err(err_string)? else {
        tracing::warn!(%run_id, "run.continue for unknown run; dropping job");
        return Ok(HandlerOutcome::Ack);
    };
    if store.is_pg()
        && let Some(pool) = ctx.queue.pool()
        && rakazo_db::public_tasks::defer_public_follow_up(&pool, job, &run_id)
            .await
            .map_err(|_| "could not check public run order".to_owned())?
    {
        return Ok(HandlerOutcome::Deferred);
    }
    let run_started_unix_nano = crate::telemetry::unix_nano_now();

    // Claim the run: queued -> leased -> running (exact core table). A
    // reclaimed lease may find the run already leased or running; a
    // paused/terminal run has nothing to do for this delivery.
    // The attempt fence (`H4`): every write below carries it, so once a
    // replacement lease bumps the row fence this worker affects zero rows
    // and stops. A fresh claim captures the post-transition fence; a
    // reclaim of a still-running run bumps it explicitly (the status
    // alone would not move it).
    let mut fence: i64;
    match store.status(&run_id).await.map_err(err_string)? {
        Some(RunStatus::Queued) => {
            store
                .transition(&run_id, RunStatus::Leased)
                .await
                .map_err(err_string)?;
            store
                .transition(&run_id, RunStatus::Running)
                .await
                .map_err(err_string)?;
            fence = store
                .get(&run_id)
                .await
                .map_err(err_string)?
                .map(|r| r.fence)
                .unwrap_or(record.fence);
        }
        Some(RunStatus::Leased) => {
            store
                .transition(&run_id, RunStatus::Running)
                .await
                .map_err(err_string)?;
            fence = store
                .get(&run_id)
                .await
                .map_err(err_string)?
                .map(|r| r.fence)
                .unwrap_or(record.fence);
        }
        Some(RunStatus::Running) => {
            match store
                .bump_fence(&run_id, record.fence)
                .await
                .map_err(err_string)?
            {
                Some(new_fence) => fence = new_fence,
                None => {
                    tracing::debug!(%run_id, "run.continue reclaim lost the fence race; retrying job");
                    return Ok(HandlerOutcome::Retry { delay_secs: 0 });
                }
            }
        }
        Some(other) => {
            tracing::debug!(%run_id, status = ?other, "run.continue for non-working run; no-op");
            return Ok(HandlerOutcome::Ack);
        }
        None => return Ok(HandlerOutcome::Ack),
    }
    let fence_shared = Arc::new(AtomicI64::new(fence));
    let lease_lost = Arc::new(AtomicBool::new(false));
    let run_signal = AbortSignal::new();
    // Heartbeat (`H4`): renew the queue lease and touch the fenced run;
    // losing either aborts the turn; drain forwards into the signal.
    let heartbeat = lease::Heartbeat::start(
        store, ctx, job, &run_id, &fence_shared, &lease_lost, &run_signal, renew_interval,
    );

    let user_cloud_agents = crate::bot_outcomes::pg_pool_of(store).and_then(crate::cloud_agent_connections::seam_for_pool); let phone_calls = crate::bot_outcomes::pg_pool_of(store).and_then(|pool| crate::phone_calls::service_for_pool(pool.clone(), content_ring.clone())); let prepared = match crate::run_context::prepare(store, &record, content_ring.as_deref(), computers.as_ref().map(|c| c.as_ref()), user_cloud_agents.as_ref().map(|c| c.as_ref()))
    .await
    {
        Ok(prepared) => prepared,
        Err(error) => {
            tracing::warn!(%run_id, class = error.class(), "run context could not be loaded");
            heartbeat.abort();
            if lease_lost.load(Ordering::SeqCst) {
                return Err(lease_lost_error(&run_id));
            }
            if error.retryable() {
                return Err(error.to_string());
            }
            let settled = settle_context_error(store, &run_id, fence, &error).await?;
            if settled && !matches!(error, crate::run_context::ContextError::Cancelled(_))
                && let Some(pool) = crate::bot_outcomes::pg_pool_of(store).as_ref() { // status guard carries it (no executor here)
                crate::bot_outcomes::dispatch_failure_return(pool, content_ring.as_ref(), &run_id, &error.to_string(), None).await;
            }
            return if settled {
                Ok(HandlerOutcome::Ack)
            } else {
                Err(lease_lost_error(&run_id))
            };
        }
    };
    let mut request = prepared.request;
    // Tool catalog (TOOL-1): PG canonical runs use the registry executor.
    let pg_executor = match (&prepared.tool_scope, store.as_ref()) {
        (Some(scope), RunStore::Pg(pg_store)) if scope.canonical => {
            Some(
                crate::run_tools::execute::build_pg_executor(
                    pg_store.pool().clone(),
                    scope,
                    content_ring.clone(),
                    run_signal.clone(),
                    computers.clone(), user_cloud_agents.clone(), phone_calls.clone(),
                )
                .await?,
            )
        }
        _ => None,
    };
    if let Some(executor) = &pg_executor {
        if let Some(facts) = &prepared.facts {
            executor.set_facts(facts.clone());
        }
        request.tools = executor.catalog();
        request.unavailable_tool_reasons = executor.unavailable_reasons();
        request.execute_tool = Some(executor.callback());
    } else {
        request.tools = tools.catalog();
        let receipts =
            crate::run_tools::execute::receipts_for_run(store.as_ref(), &run_id, memory_receipts)
                .await;
        request.execute_tool = Some(tools.callback_for_run(
            &run_id,
            Arc::new(rakazo_adapters::tools_executor::CoreApprovalGate),
            Some(receipts),
        ));
    }
    let turn_wiring = crate::run_turn::TurnWiring::wire(
        &mut request,
        match store.as_ref() {
            RunStore::Pg(pg_store) => Some(pg_store.pool().clone()),
            RunStore::Memory(_) => None,
        },
        content_ring.clone(),
        prepared.tool_scope.as_ref(),
        pg_executor.clone(),
        ctx.drain.clone(),
    )
    .await?;
    // TOOL-39 step C (T39-21/T39-22): a saved turn pinned to another
    // model than the space lock fails before the model; the routine
    // back-off is the MEM-32 seam in `run_turn::start`.
    if let Some(message) = crate::run_turn::start::locked_turn_error(prepared.model_lock.as_ref(), request.turn_checkpoint.as_deref()) {
        heartbeat.abort();
        tracing::warn!(%run_id, "run failed before the model: space model lock");
        return match crate::run_failure::fail_run(store, &run_id, fence, &message).await {
            Ok(_) => {
                if let Some(pool) = crate::bot_outcomes::pg_pool_of(store).as_ref() {
                    crate::bot_outcomes::dispatch_failure_return(pool, content_ring.as_ref(), &run_id, &message, pg_executor.as_deref()).await; }
                Ok(HandlerOutcome::Ack)
            }
            Err(error) => Err(error),
        };
    }
    {
        let completion_store = Arc::clone(store);
        let completion_run = run_id.clone();
        let completion_signal = run_signal.clone();
        let completion_lost = Arc::clone(&lease_lost);
        request.on_tool_completed = Some(Arc::new(move |completion| {
            let store = Arc::clone(&completion_store);
            let run_id = completion_run.clone();
            let signal = completion_signal.clone();
            let lost = Arc::clone(&completion_lost);
            Box::pin(async move {
                let outcome = if completion.paused {
                    "paused"
                } else if completion.error.is_some() {
                    "failed"
                } else {
                    "completed"
                };
                let event = AgentRuntimeEvent::Progress {
                    text: format!(
                        "tool {} {} ({}ms)",
                        completion.name, outcome, completion.duration_ms
                    ),
                    activity: true,
                };
                let recorded = store.record_event_fenced(&run_id, &event, fence).await;
                if recorded.is_err() {
                    tracing::warn!(run_id = %run_id, class = "storage", "tool progress could not be stored");
                }
                if !matches!(recorded, Ok(true)) {
                    lost.store(true, Ordering::SeqCst);
                    signal.abort();
                }
            })
        }));
    }
    // Past the drain deadline the turn ends `stopped` at its next boundary.
    let mut stream = runtime.run(request, Some(run_signal.into()));
    let mut outcome = HandlerOutcome::Ack;

    while let Some(item) = stream.next().await {
        if lease_lost.load(Ordering::SeqCst) {
            break;
        }
        match item {
            Ok(event) => {
                if let AgentRuntimeEvent::Yielded { checkpoint, answer } = &event {
                    let handed = matches!(
                        turn_wiring.handle_yielded(store.as_ref(), checkpoint, fence).await,
                        crate::run_turn::YieldDisposition::HandedBack
                    );
                    (answer.0)(handed);
                    if handed {
                        fence += 1;
                        fence_shared.store(fence, Ordering::SeqCst);
                        outcome = HandlerOutcome::Retry { delay_secs: 0 };
                        break;
                    }
                    continue;
                }
                let recorded = store
                    .record_event_fenced(&run_id, &event, fence)
                    .await
                    .map_err(err_string)?;
                if !recorded {
                    tracing::warn!(%run_id, "run fence moved; lease lost, stopping turn");
                    lease_lost.store(true, Ordering::SeqCst);
                    break;
                }
                // Telemetry spans (allowlist-sanitized inside the
                // exporter; dropped locally when no endpoint is
                // configured by the operator).
                match &event {
                    AgentRuntimeEvent::Usage {
                        provider,
                        model,
                        operation_kind,
                        usage,
                        ..
                    } => exporter.export_span(&usage::usage_request_span(
                        &run_id,
                        provider,
                        model,
                        operation_kind,
                        usage,
                    )),
                    AgentRuntimeEvent::Tool { name, .. } => {
                        exporter.export_span(&SpanRecord::new(
                            SPAN_NAME_PI_AGENT_TOOL,
                            vec![
                                ("rakazo.run.id".to_string(), SpanAttr::Str(run_id.clone())),
                                (
                                    "pi.agent.tool.name".to_string(),
                                    SpanAttr::Str(name.clone()),
                                ),
                            ],
                        ));
                    }
                    _ => {}
                }
                match &event {
                    AgentRuntimeEvent::Ask { execution_id, text, detail, actions } => {
                        // TS `pauseForAnswer` (TOOL-11): canonical PG
                        // runs pause onto a real card; memory mode
                        // keeps the mirror-only transition.
                        let paused = crate::run_turn::pause::handle_dispatch_ask(
                            pg_executor.as_deref(),
                            prepared.tool_scope.as_ref(),
                            content_ring.as_ref(),
                            &turn_wiring,
                            store.as_ref(),
                            &run_id,
                            fence,
                            execution_id.as_deref(),
                            text,
                            detail.as_deref(),
                            actions.as_deref(),
                        )
                        .await;
                        crate::run_turn::pause::apply_pause_outcome(paused, &mut fence, &fence_shared, &lease_lost, &run_id);
                        break;
                    }
                    AgentRuntimeEvent::ApprovalPause {
                        execution_id,
                        tool,
                        args,
                        effect_key,
                    } => {
                        // TOOL-5: the gate's pending card posts for
                        // real; otherwise keep the TOOL-10 small
                        // approval JSON pause. Both save the turn
                        // capture first (best-effort).
                        let card = pg_executor
                            .as_deref()
                            .and_then(|executor| executor.take_approval_card(execution_id));
                        match (card, prepared.tool_scope.as_ref(), store.as_ref()) {
                            (Some(card), Some(scope), RunStore::Pg(_pg_store)) => {
                                if let Err(error) = turn_wiring.save_capture(execution_id).await {
                                    tracing::warn!(%run_id, error = %error, "turn checkpoint not saved for approval pause");
                                    turn_wiring.drop_saved().await;
                                }
                                let paused = crate::run_turn::pause::handle_dispatch_approval(
                                    pg_executor.as_deref(), scope, content_ring.as_ref(), card,
                                )
                                .await;
                                crate::run_turn::pause::apply_pause_outcome(paused, &mut fence, &fence_shared, &lease_lost, &run_id);
                            }
                            _ => {
                                if let Err(error) = turn_wiring.save_capture(execution_id).await {
                                    tracing::warn!(%run_id, error = %error, "turn checkpoint not saved for approval pause");
                                    turn_wiring.drop_saved().await;
                                }
                                let paused = crate::run_turn::pause::small_json_approval_pause(
                                    store.as_ref(), &run_id, fence, execution_id, tool, args, effect_key,
                                )
                                .await
                                .map_err(err_string)?;
                                crate::run_turn::pause::apply_pause_outcome(Ok(paused), &mut fence, &fence_shared, &lease_lost, &run_id);
                            }
                        }
                        break;
                    }
                    AgentRuntimeEvent::Takeover { .. } => {
                        match store
                            .transition_fenced(&run_id, RunStatus::WaitingTakeover, fence)
                            .await
                            .map_err(err_string)?
                        {
                            true => {
                                fence += 1;
                                fence_shared.store(fence, Ordering::SeqCst);
                            }
                            false => lease_lost.store(true, Ordering::SeqCst),
                        }
                        break;
                    }
                    AgentRuntimeEvent::Done { text } => {
                        if ctx.drain.is_aborted() && text.as_deref() == Some("stopped") {
                            // Shutdown hand-back: the turn ended cleanly at
                            // a step boundary; requeue for another worker.
                            match store
                                .transition_fenced(&run_id, RunStatus::Queued, fence)
                                .await
                                .map_err(err_string)?
                            {
                                true => {
                                    fence += 1;
                                    fence_shared.store(fence, Ordering::SeqCst);
                                    outcome = HandlerOutcome::Retry { delay_secs: 0 };
                                }
                                false => lease_lost.store(true, Ordering::SeqCst),
                            }
                        } else if let Some(executor) = &pg_executor
                            && let Err(message) = executor.assert_approved_drained()
                        {
                            // TOOL-5 step 6: an approved request the
                            // model never replayed fails the run.
                            if !fail_run(store, &run_id, fence, &message).await? {
                                lease_lost.store(true, Ordering::SeqCst);
                            } else if let Some(pool) = crate::bot_outcomes::pg_pool_of(store).as_ref() {
                                crate::bot_outcomes::dispatch_failure_return(pool, content_ring.as_ref(), &run_id, &message, pg_executor.as_deref()).await; }
                            break;
                        } else {
                            // PG mode: final text persists as the bot's
                            // message in the settling transaction (H8).
                            let completed = match &**store {
                                RunStore::Pg(pg_store) if prepared.saved_thread => {
                                    // TOOL-22 quiet replies settle without their text (bot_outcomes).
                                    crate::bot_outcomes::settle_bot_completion(pg_store.pool(), content_ring.as_ref(), store, pg_executor.as_deref(), &run_id, &record.bot_id, &record.thread_id, fence, text.as_deref()).await?
                                }
                                _ => store
                                    .transition_fenced(&run_id, RunStatus::Completed, fence)
                                    .await
                                    .map_err(err_string)?,
                            };
                            match completed {
                                true => {
                                    fence += 1;
                                    fence_shared.store(fence, Ordering::SeqCst);
                                    if prepared.saved_thread {
                                        enqueue_messaging_reply(ctx, &run_id).await;
                                    }
                                    // TOOL-22: delegated outcome after commit (sweep retries).
                                    if let (RunStore::Pg(pg_store), Some(final_text)) = (&**store, text.as_deref().filter(|t| !t.trim().is_empty())) {
                                        crate::bot_outcomes::dispatch_completed_return(pg_store.pool(), content_ring.as_ref(), &run_id, final_text, pg_executor.as_deref()).await;
                                    }
                                }
                                false => lease_lost.store(true, Ordering::SeqCst),
                            }
                        }
                        break;
                    }
                    _ => {}
                }
            }
            Err(error) => {
                heartbeat.abort();
                let failure_message = runtime_failure_message(&error);
                if !fail_run(store, &run_id, fence, &failure_message).await? {
                    lease_lost.store(true, Ordering::SeqCst);
                } else if let Some(pool) = crate::bot_outcomes::pg_pool_of(store).as_ref() {
                    crate::bot_outcomes::dispatch_failure_return(pool, content_ring.as_ref(), &run_id, &failure_message, pg_executor.as_deref()).await; }
                break;
            }
        }
    }

    heartbeat.abort();
    if lease_lost.load(Ordering::SeqCst) {
        // The replacement lease owns the run now: settle nothing here.
        // The Err nacks our (stale) claim, which affects zero rows.
        return Err(lease_lost_error(&run_id));
    }

    // The scripted runtime always ends with done/ask/takeover; anything
    // still running here had its stream cut (premature EOF). That is an
    // explicit failure (review H5), never a warning-only completion:
    // record it, settle failed under the fence, and nack for retry.
    let status = store
        .status(&run_id)
        .await
        .map_err(|_| "could not read run status after runtime stream".to_owned())?;
    let premature_eof = status == Some(RunStatus::Running);
    if premature_eof {
        const MESSAGE: &str = "runtime stream ended without a terminal event";
        tracing::warn!(%run_id, "runtime stream ended without a terminal event; failing run");
        if !fail_run(store, &run_id, fence, MESSAGE).await? {
            tracing::warn!(%run_id, "settle lost the fence race; replacement owns the run");
        } else if let Some(pool) = crate::bot_outcomes::pg_pool_of(store).as_ref() {
            crate::bot_outcomes::dispatch_failure_return(pool, content_ring.as_ref(), &run_id, MESSAGE, pg_executor.as_deref()).await; }
    }
    exporter.export_span(
        &SpanRecord::new(
            SPAN_NAME_AGENT_RUN,
            vec![
                (
                    "rakazo.bot.id".to_string(),
                    SpanAttr::Str(record.bot_id.clone()),
                ),
                ("rakazo.run.id".to_string(), SpanAttr::Str(run_id.clone())),
            ],
        )
        .started(run_started_unix_nano),
    );
    if premature_eof {
        return Err(format!(
            "run {run_id} runtime stream ended without a terminal event"
        ));
    }
    Ok(outcome)
}

fn lease_lost_error(run_id: &str) -> String {
    format!("run {run_id} lease lost; replacement owns the run")
}

#[derive(Debug, Clone)]
pub struct DispatchConfig {
    /// Idle claim poll cadence (the TS hosts wake on notifications; this
    /// loop polls, which is sufficient for both backends here).
    pub poll_interval: Duration,
    pub retry_delay_secs: i64,
    pub worker_id: String,
}

impl Default for DispatchConfig {
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(250),
            retry_delay_secs: 5,
            worker_id: format!("rakazo-worker-{}", std::process::id()),
        }
    }
}

async fn sleep_or_aborted(duration: Duration, signal: &AbortSignal) {
    let deadline = tokio::time::Instant::now() + duration;
    while !signal.is_aborted() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Claim-and-dispatch loop until `stopping` aborts. Claims no new job
/// once stopping fires; a job in flight runs to its handler outcome
/// (the drain signal bounds it, see [`crate::drain`]). Claim failures
/// mark the runner down for the heartbeat and retry after one poll,
/// matching the TS worker's stay-up-during-an-outage posture.
pub async fn run_dispatch_loop(
    queue: Arc<WorkerQueue>,
    registry: HandlerRegistry,
    stopping: AbortSignal,
    drain_signal: AbortSignal,
    health: HealthStatus,
    config: DispatchConfig,
) {
    let supported = registry.supported_names();
    loop {
        if stopping.is_aborted() {
            tracing::info!("worker dispatch loop stopping; claiming no new jobs");
            break;
        }
        health.set_reconciled(now_ms());
        let claimed = match queue
            .claim_supported(&claim_token(&config.worker_id), &supported)
            .await
        {
            Ok(claimed) => {
                health.mark_jobs_up();
                claimed
            }
            Err(error) => {
                health.mark_jobs_down();
                tracing::warn!(%error, "job claim failed; retrying after poll interval");
                sleep_or_aborted(config.poll_interval, &stopping).await;
                continue;
            }
        };
        let Some(job) = claimed else {
            sleep_or_aborted(config.poll_interval, &stopping).await;
            continue;
        };

        let Some(handler) = registry.get(&job.name) else {
            // Unreachable while the claim filter holds, but never drop
            // work on a registry mismatch: park it for a capable worker.
            tracing::warn!(task = %job.name, job_id = job.id, "no handler registered; retaining job for a capable worker");
            match queue.nack(&job, 3600).await {
                Ok(true) | Ok(false) => {}
                Err(error) => tracing::warn!(%error, "nack of retained job failed"),
            }
            continue;
        };

        let ctx = JobContext {
            worker_id: config.worker_id.clone(),
            stopping: stopping.clone(),
            drain: drain_signal.clone(),
            queue: Arc::clone(&queue),
        };
        match handler(ctx, job.clone()).await {
            Ok(HandlerOutcome::Deferred) => {}
            Ok(HandlerOutcome::Ack) => match queue.ack(&job).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(job_id = job.id, "stale claim ack affected no rows; replacement owns the job")
                }
                Err(error) => {
                    tracing::warn!(%error, job_id = job.id, "job ack failed; lease expiry will reclaim")
                }
            },
            Ok(HandlerOutcome::Retry { delay_secs }) => match queue.nack(&job, delay_secs).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(job_id = job.id, "stale claim nack affected no rows; replacement owns the job")
                }
                Err(error) => tracing::warn!(%error, job_id = job.id, "job nack failed"),
            },
            Ok(HandlerOutcome::Hold { delay_secs }) => match queue.hold(&job, delay_secs).await {
                Ok(true) => {}
                Ok(false) => {
                    tracing::warn!(job_id = job.id, "stale claim hold affected no rows; replacement owns the job")
                }
                Err(error) => tracing::warn!(%error, job_id = job.id, "job hold failed"),
            },
            Err(message) => {
                tracing::warn!(%message, task = %job.name, job_id = job.id, "job handler failed; nacking for retry");
                match queue.nack(&job, config.retry_delay_secs).await {
                    Ok(true) => {}
                    Ok(false) => {
                        tracing::warn!(job_id = job.id, "stale claim nack affected no rows; replacement owns the job")
                    }
                    Err(error) => {
                        tracing::warn!(%error, job_id = job.id, "job nack after handler failure failed")
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
