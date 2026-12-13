//! TS source: ~/projects/rakazo/apps/worker/src/index.ts (`jobHost.start(jobHandlers)`, `withRunWorker`)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/background-job-handlers.ts (`run.continue` handler)
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/wakeups/run-wakeup.ts (`RunJobPublisher`, `drainRuns`)
//!
//! Job dispatch loop and handler registry. The loop claims due jobs under
//! the queue lease, routes each to its registered handler, and acks on
//! success or nacks with a retry delay on failure — the lease (5 min)
//! reclaims anything a dead worker was running, as Graphile did.
//!
//! `run.continue` is the one handler this wave ports: it leases the run
//! (`queued -> leased -> running`, exact core table), feeds the turn to
//! the scripted agent runtime (`AGENT_RUNTIME=scripted`), records every
//! runtime event into the run store, and settles the run terminally
//! (`completed` / `failed`) or paused (`waiting_input` on ask,
//! `waiting_takeover` on takeover). Past the drain deadline the runtime
//! ends its turn as `stopped`; the handler then hands the run back
//! (`running -> queued`, job nacked for redelivery) instead of cutting
//! it mid-turn, mirroring the TS executor's yield.
//!
//! The runtime is selected at boot (`crate::runtime`): scripted for
//! `AGENT_RUNTIME=scripted`, Pi for the TS default when a model key
//! resolves, scripted-with-warning otherwise. Background handlers
//! (`routine.wakeup`, `secret.cleanup`, `approval.expire`, `jobs.prune`)
//! register via [`register_background_handlers`] over in-memory stores
//! (see `crate::routines` / `crate::cleanup`). Still deferred: the
//! reconciler/leadership loop, realtime handoff (`runs:ready`), and the
//! remaining non-run handlers (email, messaging, computers, ...) —
//! jobs with no registered handler are never claimed (review H11), so
//! unsupported work stays queued for a capable worker while supported
//! work progresses around it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use rakazo_adapters::{
    AbortSignal, AgentRunRequest, AgentRuntime, AgentRuntimeEvent, AgentUsage, UsageOperationKind,
};
use rakazo_contracts::ids::RunStatus;
use rakazo_adapters::tools_executor::{
    EffectReceipts, MemoryEffectReceipts,
};
use rakazo_db::{ClaimedJob, EffectReceiptRepository, Job};

use crate::cleanup::{ApprovalStore, DeadJobStore, SecretStore};
use crate::config::{QueueKind, WorkerConfig};
use crate::health::{HealthStatus, now_ms};
use crate::queue::{QueueError, WorkerQueue};
use crate::routines::RoutineStore;
use crate::run_store::{RunRecord, RunStore};
use crate::runtime::WorkerRuntime;
use crate::telemetry::{
    SPAN_NAME_AGENT_RUN, SPAN_NAME_PI_AGENT_TOOL, SPAN_NAME_PI_AI_REQUEST, SpanAttr, SpanExporter,
    SpanRecord,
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
            let pg = crate::queue::connect_pg(url, config.pool_max)
                .await
                .map_err(|e| format!("job queue unreachable: {e}"))?;
            pg.migrate()
                .await
                .map_err(|e| format!("job queue schema install failed: {e}"))?;
            let pool = crate::queue::connect_pool(url, config.pool_max)
                .await
                .map_err(|e| format!("run store unreachable: {e}"))?;
            crate::run_store::ensure_run_schema(&pool)
                .await
                .map_err(|e| format!("run store schema install failed: {e}"))?;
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
    let mut registry = HandlerRegistry::new();
    registry.register(
        RUN_CONTINUE_TASK,
        run_continue_handler(store, runtime, exporter),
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
async fn enqueue_messaging_reply(ctx: &JobContext, run_id: &str) {
    let job = rakazo_db::Job {
        name: crate::messaging_delivery::MESSAGING_REPLY_TASK.to_owned(),
        payload: serde_json::json!({ "runId": run_id }),
        queue_name: None,
        available_at: None,
        max_attempts: None,
        replace_key: Some(crate::messaging_delivery::reply_job_key(run_id)),
    };
    if let Err(error) = ctx.queue.enqueue(&job).await {
        tracing::warn!(%error, run_id, "messaging.reply enqueue failed");
    }
}

pub fn run_continue_handler(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
) -> JobHandler {
    run_continue_handler_with_tools(store, runtime, exporter, build_run_tools())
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
            )
            .await
        })
    })
}

/// Postgres-backed effect receipts for one run (H5-rest step 2): the
/// durable dedupe that survives reclaim — a reclaimed attempt replays
/// recorded effects instead of re-running them.
struct PgEffectReceipts {
    repo: EffectReceiptRepository,
    run_id: String,
}

impl EffectReceipts for PgEffectReceipts {
    fn get<'a>(
        &'a self,
        effect_key: &'a str,
    ) -> rakazo_adapters::types::BoxFuture<'a, Option<serde_json::Value>> {
        Box::pin(async move {
            match self.repo.get(&self.run_id, effect_key).await {
                Ok(found) => found,
                Err(error) => {
                    tracing::warn!(%error, run_id = %self.run_id, "effect receipt read failed; treating as unrecorded");
                    None
                }
            }
        })
    }

    fn record<'a>(
        &'a self,
        effect_key: &'a str,
        result: &'a serde_json::Value,
    ) -> rakazo_adapters::types::BoxFuture<'a, ()> {
        Box::pin(async move {
            if let Err(error) = self.repo.record(&self.run_id, effect_key, result).await {
                tracing::warn!(%error, run_id = %self.run_id, "effect receipt write failed");
            }
        })
    }
}

/// Receipts for one run: durable PG rows on the Postgres store kind,
/// the shared in-memory set on the memory kind.
async fn receipts_for_run(
    store: &RunStore,
    run_id: &str,
    memory_receipts: &Arc<MemoryEffectReceipts>,
) -> Arc<dyn EffectReceipts> {
    match store {
        RunStore::Pg(pg) => {
            let repo = EffectReceiptRepository::new(pg.pool().clone());
            // Idempotent install; a failure surfaces on first read/write.
            if let Err(error) = repo.ensure_schema().await {
                tracing::warn!(%error, "effect receipt schema ensure failed");
            }
            Arc::new(PgEffectReceipts {
                repo,
                run_id: run_id.to_owned(),
            })
        }
        RunStore::Memory(_) => memory_receipts.clone(),
    }
}

/// `pi.ai.request` span for one provider usage event (TS pi-usage.ts
/// allowlisted attributes; content attributes are never set here).
fn usage_request_span(
    run_id: &str,
    provider: &str,
    model: &str,
    operation_kind: &Option<UsageOperationKind>,
    usage: &AgentUsage,
) -> SpanRecord {
    let mut attributes = vec![
        (
            "rakazo.run.id".to_string(),
            SpanAttr::Str(run_id.to_string()),
        ),
        (
            "pi.ai.provider".to_string(),
            SpanAttr::Str(provider.to_string()),
        ),
        ("pi.ai.model".to_string(), SpanAttr::Str(model.to_string())),
    ];
    if let Some(kind) = operation_kind {
        attributes.push((
            "pi.ai.operation".to_string(),
            SpanAttr::Str(format!("{kind:?}").to_lowercase()),
        ));
    }
    let mut push_tokens = |key: &str, value: Option<u64>| {
        if let Some(v) = value {
            attributes.push((
                key.to_string(),
                SpanAttr::I64(i64::try_from(v).unwrap_or(i64::MAX)),
            ));
        }
    };
    push_tokens("pi.ai.usage.input_tokens", usage.input_tokens);
    push_tokens("pi.ai.usage.output_tokens", usage.output_tokens);
    push_tokens("pi.ai.usage.cache_read_tokens", usage.cache_read_tokens);
    push_tokens("pi.ai.usage.cache_write_tokens", usage.cache_write_tokens);
    push_tokens("pi.ai.usage.reasoning_tokens", usage.reasoning_tokens);
    push_tokens("pi.ai.usage.total_tokens", usage.total_tokens);
    if let Some(cost) = usage.cost_usd {
        attributes.push(("pi.ai.usage.cost".to_string(), SpanAttr::F64(cost)));
    }
    SpanRecord::new(SPAN_NAME_PI_AI_REQUEST, attributes)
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
                    tracing::debug!(%run_id, "run.continue reclaim lost the fence race; dropping job");
                    return Ok(HandlerOutcome::Ack);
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
    // Heartbeat (`H4`): renew the queue lease and touch the fenced run
    // every LEASE_RENEW_INTERVAL; losing either aborts the turn. The
    // drain signal forwards into the same runtime signal, preserving
    // the shutdown hand-back.
    let heartbeat = {
        let store_hb = Arc::clone(store);
        let queue_hb = Arc::clone(&ctx.queue);
        let job_hb = job.clone();
        let lost_hb = Arc::clone(&lease_lost);
        let fence_hb = Arc::clone(&fence_shared);
        let signal_hb = run_signal.clone();
        let drain_hb = ctx.drain.clone();
        let run_id_hb = run_id.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(100));
            let mut last_renew = tokio::time::Instant::now();
            loop {
                tick.tick().await;
                if drain_hb.is_aborted() || lost_hb.load(Ordering::SeqCst) {
                    signal_hb.abort();
                    break;
                }
                if last_renew.elapsed() >= LEASE_RENEW_INTERVAL {
                    last_renew = tokio::time::Instant::now();
                    let current = fence_hb.load(Ordering::SeqCst);
                    let touched = store_hb
                        .touch_fenced(&run_id_hb, current)
                        .await
                        .unwrap_or(false);
                    let renewed = touched && queue_hb.renew(&job_hb).await.unwrap_or(false);
                    if !renewed {
                        tracing::warn!(run_id = %run_id_hb, "lease heartbeat lost; aborting turn");
                        lost_hb.store(true, Ordering::SeqCst);
                        signal_hb.abort();
                        break;
                    }
                }
            }
        })
    };

    // H1b: open the sealed mirror prompt (legacy plaintext passes
    // through). A sealed value naming an unknown key fails the delivery
    // loudly instead of running with ciphertext as the prompt.
    let prompt_text = match content_ring {
        Some(ring) => rakazo_auth::content_rows::open_mirror_prompt(
            ring,
            &rakazo_auth::content_crypto::ContentLocation {
                table: "rakazo_runs".to_string(),
                column: "prompt".to_string(),
                row_id: run_id.clone(),
                owner: record.thread_id.clone(),
            },
            &record.prompt,
        )
        .map_err(|e| e.to_string())?,
        None => record.prompt.clone(),
    };
    let mut request = AgentRunRequest {
        run_id: run_id.clone(),
        bot_id: record.bot_id.clone(),
        thread_id: record.thread_id.clone(),
        prompt: prompt_text,
        script: record.script.clone(),
        ..Default::default()
    };
    // A pinned model connection rides the request for the Pi runtime;
    // the scripted runtime ignores it (same event surface either way).
    if let (Some(provider), Some(model_id)) = (&record.model_provider, &record.model_id) {
        request.model.provider = provider.clone();
        request.model.id = model_id.clone();
    }
    // H5-rest: offer the run's tool catalog and execute model calls
    // through the executor; completions persist as fenced progress
    // events (name + outcome + duration only — never raw results).
    request.tools = tools.catalog();
    let receipts = receipts_for_run(store.as_ref(), &run_id, memory_receipts).await;
    request.execute_tool = Some(tools.callback_for_run(
        &run_id,
        Arc::new(rakazo_adapters::tools_executor::CoreApprovalGate),
        Some(receipts),
    ));
    {
        let completion_store = Arc::clone(store);
        let completion_run = run_id.clone();
        let completion_signal = run_signal.clone();
        request.on_tool_completed = Some(Arc::new(move |completion| {
            let store = Arc::clone(&completion_store);
            let run_id = completion_run.clone();
            let signal = completion_signal.clone();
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
                let recorded = store
                    .record_event_fenced(&run_id, &event, fence)
                    .await
                    .unwrap_or(false);
                if !recorded {
                    // Lost the lease fence mid-turn: stop the runtime.
                    signal.abort();
                }
            })
        }));
    }
    // The drain signal is the runtime's yield signal: past the drain
    // deadline the turn ends at its next step boundary as `stopped`.
    let mut stream = runtime.run(request, Some(run_signal.into()));
    let mut outcome = HandlerOutcome::Ack;

    while let Some(item) = stream.next().await {
        match item {
            Ok(event) => {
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
                    } => exporter.export_span(&usage_request_span(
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
                    AgentRuntimeEvent::Ask { .. } => {
                        match store
                            .transition_fenced(&run_id, RunStatus::WaitingInput, fence)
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
                    AgentRuntimeEvent::ApprovalPause {
                        execution_id,
                        tool,
                        args,
                        effect_key,
                    } => {
                        // TS approval pause: fenced `waiting_input` with the
                        // turn checkpoint naming the pending call. The
                        // approved replay (decision ingestion) resumes from
                        // this checkpoint; effect receipts dedupe the call.
                        let checkpoint = serde_json::json!({
                            "approvalPause": {
                                "executionId": execution_id,
                                "tool": tool,
                                "args": args,
                                "effectKey": effect_key,
                            },
                        });
                        match store
                            .pause_for_approval_fenced(&run_id, fence, checkpoint)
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
                        } else {
                            // H8 remainder: in PG mode the final text
                            // persists as the bot's message + creation
                            // event in the same fenced transaction that
                            // settles the run (TS persistMessage on
                            // completion). Empty text and memory mode
                            // keep the plain transition.
                            let completed = match &**store {
                                RunStore::Pg(pg_store) => {
                                    let trimmed = text.as_deref().filter(|t| !t.trim().is_empty());
                                    match trimmed {
                                        Some(final_text) => crate::bot_message::persist_bot_completion(
                                            pg_store.pool(),
                                            content_ring.as_ref(),
                                            &run_id,
                                            &record.bot_id,
                                            &record.thread_id,
                                            fence,
                                            final_text,
                                        )
                                        .await?,
                                        None => store
                                            .transition_fenced(&run_id, RunStatus::Completed, fence)
                                            .await
                                            .map_err(err_string)?,
                                    }
                                }
                                RunStore::Memory(_) => store
                                    .transition_fenced(&run_id, RunStatus::Completed, fence)
                                    .await
                                    .map_err(err_string)?,
                            };
                            match completed {
                                true => {
                                    fence += 1;
                                    fence_shared.store(fence, Ordering::SeqCst);
                                    if store.is_pg() {
                                        enqueue_messaging_reply(ctx, &run_id).await;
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
                let message = error.to_string();
                let recorded = store
                    .record_error_fenced(&run_id, &message, fence)
                    .await
                    .unwrap_or(false);
                if recorded {
                    match store
                        .transition_fenced(&run_id, RunStatus::Failed, fence)
                        .await
                    {
                        Ok(true) => {
                            fence += 1;
                            fence_shared.store(fence, Ordering::SeqCst);
                            if store.is_pg() {
                                enqueue_messaging_reply(ctx, &run_id).await;
                            }
                        }
                        Ok(false) => lease_lost.store(true, Ordering::SeqCst),
                        Err(e) => {
                            tracing::warn!(%run_id, error = %e, "could not mark run failed");
                        }
                    }
                } else {
                    lease_lost.store(true, Ordering::SeqCst);
                }
                break;
            }
        }
    }

    heartbeat.abort();
    if lease_lost.load(Ordering::SeqCst) {
        // The replacement lease owns the run now: settle nothing here.
        // The Err nacks our (stale) claim, which affects zero rows.
        return Err(format!(
            "run {run_id} lease lost; replacement owns the run"
        ));
    }

    // The scripted runtime always ends with done/ask/takeover; anything
    // still running here had its stream cut (premature EOF). That is an
    // explicit failure (review H5), never a warning-only completion:
    // record it, settle failed under the fence, and nack for retry.
    let premature_eof = matches!(store.status(&run_id).await, Ok(Some(RunStatus::Running)));
    if premature_eof {
        tracing::warn!(%run_id, "runtime stream ended without a terminal event; failing run");
        let _ = store
            .record_error_fenced(
                &run_id,
                "runtime stream ended without a terminal event",
                fence,
            )
            .await;
        if !store
            .transition_fenced(&run_id, RunStatus::Failed, fence)
            .await
            .unwrap_or(false)
        {
            tracing::warn!(%run_id, "settle lost the fence race; replacement owns the run");
        }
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
mod tests {
    use super::*;
    use rakazo_adapters::{ScriptedAsk, ScriptedTurn};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fast_config() -> DispatchConfig {
        DispatchConfig {
            poll_interval: Duration::from_millis(10),
            retry_delay_secs: 1,
            worker_id: "test-worker".to_string(),
        }
    }

    #[test]
    fn claim_tokens_are_unique_per_claim() {
        let a = claim_token("w1");
        let b = claim_token("w1");
        assert_ne!(a, b);
        assert!(a.starts_with("w1:"));
        assert_eq!(a.len(), "w1:".len() + 32);
    }

    /// Run the dispatch loop until `done` holds (or the deadline), then
    /// stop it and return the run's status history. `done` builds the
    /// poll future each round (the run store is async now).
    async fn drive_until<F, Fut>(
        queue: Arc<WorkerQueue>,
        registry: HandlerRegistry,
        store: Arc<RunStore>,
        run_id: &str,
        mut done: F,
    ) -> Vec<RunStatus>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = bool>,
    {
        let stopping = AbortSignal::new();
        let stopper = stopping.clone();
        let health = HealthStatus::new(now_ms());
        let handle = tokio::spawn(async move {
            run_dispatch_loop(
                queue,
                registry,
                stopper,
                AbortSignal::new(),
                health,
                fast_config(),
            )
            .await;
        });
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !done().await && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let reached = done().await;
        stopping.abort();
        let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        assert!(reached, "condition reached before deadline");
        store
            .status_history(run_id)
            .await
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Poll future: the run reached `target`.
    fn at_status(
        store: &Arc<RunStore>,
        run_id: &'static str,
        target: RunStatus,
    ) -> impl Future<Output = bool> {
        let store = Arc::clone(store);
        async move { matches!(store.status(run_id).await, Ok(Some(s)) if s == target) }
    }

    #[tokio::test]
    async fn memory_queue_run_lifecycle_end_to_end() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let runtime = WorkerRuntime::scripted();
        let registry = default_registry(Arc::clone(&store), runtime.clone());

        let record = RunRecord::new("run-1", "bot-1", "thread-1", "say hello").with_script(vec![
            ScriptedTurn {
                assistant: Some("hello back".to_string()),
                complete: true,
                ..Default::default()
            },
        ]);
        enqueue_run(&queue, &store, record).await.unwrap();

        let history = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-1",
            || at_status(&store, "run-1", RunStatus::Completed),
        )
        .await;

        assert_eq!(
            history,
            vec![
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::Completed
            ]
        );
        let events = store.events("run-1").await.unwrap().unwrap();
        let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["progress", "text", "usage", "done"],
            "{events:?}"
        );
        assert_eq!(events[1].payload["text"], "hello back");
        assert_eq!(queue.memory_len(), Some(0), "job acked after completion");
        assert_eq!(runtime.kind_id(), "scripted");
    }

    #[tokio::test]
    async fn unsupported_jobs_are_retained_while_supported_work_runs() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

        // An unsupported job sits ahead of the run in queue order.
        queue
            .enqueue(&Job {
                name: "future.task".to_string(),
                payload: serde_json::json!({"x": 1}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: Some("future:1".to_string()),
            })
            .await
            .unwrap();
        let record = RunRecord::new("run-1", "bot-1", "thread-1", "say hello").with_script(vec![
            ScriptedTurn {
                assistant: Some("hello back".to_string()),
                complete: true,
                ..Default::default()
            },
        ]);
        enqueue_run(&queue, &store, record).await.unwrap();

        let history = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-1",
            || at_status(&store, "run-1", RunStatus::Completed),
        )
        .await;
        assert_eq!(history.last(), Some(&RunStatus::Completed));
        assert_eq!(
            queue.memory_len(),
            Some(1),
            "run job acked; unsupported job retained, not dropped"
        );

        // A later capable worker claims the retained row.
        let claimed = queue
            .claim_supported("capable", &["future.task".to_string()])
            .await
            .unwrap()
            .expect("retained job claimable by a capable worker");
        assert_eq!(claimed.name, "future.task");
    }

    #[tokio::test]
    async fn scripted_failure_marks_run_failed_and_acks() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

        // The scripted runtime fails any prompt containing "fail this run".
        enqueue_run(
            &queue,
            &store,
            RunRecord::new("run-2", "bot-1", "thread-1", "please fail this run"),
        )
        .await
        .unwrap();

        let history = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-2",
            || at_status(&store, "run-2", RunStatus::Failed),
        )
        .await;

        assert_eq!(
            history,
            vec![
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::Failed
            ]
        );
        let events = store.events("run-2").await.unwrap().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, "error");
        assert_eq!(
            queue.memory_len(),
            Some(0),
            "failed run job acked, not retried forever"
        );
    }

    #[tokio::test]
    async fn ask_pauses_run_waiting_input() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

        let record = RunRecord::new("run-3", "bot-1", "thread-1", "ask me").with_script(vec![
            ScriptedTurn {
                assistant: Some("which one?".to_string()),
                ask: Some(ScriptedAsk {
                    text: "pick one".to_string(),
                    detail: None,
                    actions: None,
                }),
                ..Default::default()
            },
        ]);
        enqueue_run(&queue, &store, record).await.unwrap();

        let history = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-3",
            || at_status(&store, "run-3", RunStatus::WaitingInput),
        )
        .await;

        assert_eq!(
            history,
            vec![
                RunStatus::Queued,
                RunStatus::Leased,
                RunStatus::Running,
                RunStatus::WaitingInput
            ]
        );
        let events = store.events("run-3").await.unwrap().unwrap();
        assert_eq!(events.last().unwrap().kind, "ask");
        assert_eq!(queue.memory_len(), Some(0));
    }

    #[tokio::test]
    async fn unknown_run_dropped_unknown_task_retained() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());

        queue
            .enqueue(&Job {
                name: RUN_CONTINUE_TASK.to_string(),
                payload: serde_json::json!({"runId": "gone"}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: None,
            })
            .await
            .unwrap();
        queue
            .enqueue(&Job {
                name: "bogus.task".to_string(),
                payload: serde_json::json!({}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: None,
            })
            .await
            .unwrap();

        let _ = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "gone",
            || {
                let queue = Arc::clone(&queue);
                async move { queue.memory_len() == Some(1) }
            },
        )
        .await;
        // The unknown run's job was acked by its handler (dropped); the
        // bogus.task job was never claimed and stays queued (H11).
        assert!(
            store.is_empty().await.unwrap(),
            "no phantom runs created for dropped jobs"
        );
        assert_eq!(queue.memory_len(), Some(1), "bogus.task retained");
    }

    #[tokio::test]
    async fn registry_routes_custom_handler() {
        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let mut registry = HandlerRegistry::new();
        let calls = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&calls);
        registry.register(
            "test.echo",
            Arc::new(move |_ctx: JobContext, _job: ClaimedJob| {
                let counter = Arc::clone(&counter);
                Box::pin(async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(HandlerOutcome::Ack)
                })
            }),
        );
        queue
            .enqueue(&Job {
                name: "test.echo".to_string(),
                payload: serde_json::json!({"runId": "run-x"}),
                queue_name: None,
                available_at: None,
                max_attempts: None,
                replace_key: None,
            })
            .await
            .unwrap();

        let _ = drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-x",
            || {
                let queue = Arc::clone(&queue);
                let calls = Arc::clone(&calls);
                async move { calls.load(Ordering::SeqCst) == 1 && queue.memory_len() == Some(0) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn single_mode_pg_failure_is_fatal_not_fallback() {
        // Review H3 regression: explicit Postgres mode (DATABASE_URL
        // present) with an unusable database must fail startup, never
        // fall back per-store into split-brain memory state.
        let config = WorkerConfig::from_get(&|key| match key {
            "DATABASE_URL" => Some("not-a-valid-url".to_string()),
            "WAKEUP_DRIVER" => Some("graphile".to_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.queue_kind, QueueKind::Pg);
        match build_queue_and_run_store(&config).await {
            Ok(_) => panic!("explicit PG with unusable database must fail startup"),
            Err(err) => assert!(err.contains("unreachable"), "fatal PG error: {err}"),
        }

        // Memory mode stays consistent: both stores memory, no error.
        let config = WorkerConfig::from_get(&|key| match key {
            "WAKEUP_DRIVER" => Some("memory".to_string()),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.queue_kind, QueueKind::Memory);
        assert!(build_queue_and_run_store(&config).await.is_ok());
    }
    /// H5-rest proof: a Pi turn's model tool call executes through the
    /// dispatch-built executor (registered echo tool), the result feeds
    /// the next provider request, and the completion persists as a
    /// fenced progress event on the run.
    #[tokio::test]
    async fn pi_tool_call_executes_through_dispatch_executor() {
        use rakazo_adapters::tools_executor::{ToolDefinition, ToolsExecutor, handler_fn};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn sse(body: &str) -> String {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        let tool_body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"echo\",\"arguments\":\"{\\\"path\\\":\\\"/x.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\ndata: [DONE]\n\n";
        let text_body = "data: {\"choices\":[{\"delta\":{\"content\":\"done echoing\"},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":5,\"total_tokens\":16}}\n\ndata: [DONE]\n\n";
        let responses = vec![sse(tool_body), sse(text_body)];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<Vec<String>>();
        tokio::spawn(async move {
            let mut captured = Vec::new();
            for response in &responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            break;
                        }
                    }
                }
                captured.push(String::from_utf8_lossy(&buf).into_owned());
                socket.write_all(response.as_bytes()).await.ok();
                socket.flush().await.ok();
            }
            let _ = tx.send(captured);
        });

        let invocations = Arc::new(AtomicU64::new(0));
        let tools = Arc::new(ToolsExecutor::new());
        {
            let invocations = Arc::clone(&invocations);
            tools.registry.register(
                ToolDefinition {
                    name: "echo".to_string(),
                    description: "Echo arguments".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                    via_connector: false,
                    read_only: Some(true),
                    parallel_safe: true,
                },
                handler_fn(move |args: serde_json::Value| {
                    let invocations = Arc::clone(&invocations);
                    async move {
                        invocations.fetch_add(1, Ordering::SeqCst);
                        Ok(serde_json::json!({"echoed": args}))
                    }
                }),
            );
        }

        let mut env = std::collections::HashMap::new();
        env.insert(
            "RAKAZO_LOCAL_MODELS_URL".to_string(),
            format!("http://127.0.0.1:{port}"),
        );
        env.insert(
            "RAKAZO_LOCAL_MODELS_API_KEY".to_string(),
            "test-key".to_string(),
        );
        let runtime = WorkerRuntime::Pi(rakazo_adapters::pi_runtime::PiAgentRuntime::with_env(env));

        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let mut registry = HandlerRegistry::new();
        registry.register(
            RUN_CONTINUE_TASK,
            run_continue_handler_with_tools(
                Arc::clone(&store),
                runtime,
                Arc::new(crate::telemetry::NoopSpanExporter),
                tools,
            ),
        );

        let mut record = RunRecord::new("run-pi-tools", "bot-1", "thread-1", "echo /x.txt");
        record.model_provider = Some("local".to_string());
        record.model_id = Some("test-model".to_string());
        enqueue_run(&queue, &store, record).await.unwrap();

        drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-pi-tools",
            || at_status(&store, "run-pi-tools", RunStatus::Completed),
        )
        .await;

        assert_eq!(invocations.load(Ordering::SeqCst), 1, "echo handler ran once");
        let bodies = rx.await.unwrap();
        assert_eq!(bodies.len(), 2, "two provider responses: {bodies:?}");
        assert!(bodies[0].contains("\"tools\""), "catalog offered: {}", bodies[0]);
        assert!(bodies[0].contains("\"echo\""), "echo in catalog: {}", bodies[0]);
        assert!(bodies[1].contains("echoed"), "result fed back: {}", bodies[1]);
        let events = store.events("run-pi-tools").await.unwrap().unwrap();
        let texts: Vec<String> = events
            .iter()
            .map(|e| serde_json::to_string(&e.payload).unwrap())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("tool echo completed")),
            "fenced completion persisted: {events:?}"
        );
    }

    #[tokio::test]
    async fn approval_gated_tool_pauses_run_with_checkpoint() {
        use rakazo_adapters::tools_executor::{ToolDefinition, ToolsExecutor, handler_fn};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        fn sse(body: &str) -> String {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }
        let tool_body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"place_call\",\"arguments\":\"{\\\"number\\\":\\\"555\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\ndata: [DONE]\n\n";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            break;
                        }
                    }
                }
                socket.write_all(sse(tool_body).as_bytes()).await.ok();
                socket.flush().await.ok();
            }
        });

        let invocations = Arc::new(AtomicU64::new(0));
        let tools = Arc::new(ToolsExecutor::new());
        {
            let invocations = Arc::clone(&invocations);
            tools.registry.register(
                ToolDefinition::builtin("place_call"),
                handler_fn(move |_args: serde_json::Value| {
                    let invocations = Arc::clone(&invocations);
                    async move {
                        invocations.fetch_add(1, Ordering::SeqCst);
                        Ok(serde_json::json!({ "called": true }))
                    }
                }),
            );
        }

        let mut env = std::collections::HashMap::new();
        env.insert(
            "RAKAZO_LOCAL_MODELS_URL".to_string(),
            format!("http://127.0.0.1:{port}"),
        );
        env.insert(
            "RAKAZO_LOCAL_MODELS_API_KEY".to_string(),
            "test-key".to_string(),
        );
        let runtime = WorkerRuntime::Pi(rakazo_adapters::pi_runtime::PiAgentRuntime::with_env(env));

        let queue = Arc::new(WorkerQueue::memory());
        let store = Arc::new(RunStore::new());
        let mut registry = HandlerRegistry::new();
        registry.register(
            RUN_CONTINUE_TASK,
            run_continue_handler_with_tools(
                Arc::clone(&store),
                runtime,
                Arc::new(crate::telemetry::NoopSpanExporter),
                tools,
            ),
        );

        let mut record = RunRecord::new("run-pi-pause", "bot-1", "thread-1", "call the number");
        record.model_provider = Some("local".to_string());
        record.model_id = Some("test-model".to_string());
        enqueue_run(&queue, &store, record).await.unwrap();

        drive_until(
            Arc::clone(&queue),
            registry,
            Arc::clone(&store),
            "run-pi-pause",
            || at_status(&store, "run-pi-pause", RunStatus::WaitingInput),
        )
        .await;

        assert_eq!(
            invocations.load(Ordering::SeqCst),
            0,
            "approval-gated handler never ran"
        );
        let record = store.get("run-pi-pause").await.unwrap().unwrap();
        assert_eq!(record.status, RunStatus::WaitingInput);
        let checkpoint = record.checkpoint.expect("pause checkpoint persisted");
        assert_eq!(checkpoint["approvalPause"]["tool"], "place_call");
        let effect_key = checkpoint["approvalPause"]["effectKey"]
            .as_str()
            .unwrap_or_default();
        assert!(
            effect_key.starts_with("run-pi-pause:place_call:"),
            "effect key scoped to run+tool: {effect_key}"
        );
        let events = store.events("run-pi-pause").await.unwrap().unwrap();
        let texts: Vec<String> = events
            .iter()
            .map(|e| serde_json::to_string(&e.payload).unwrap())
            .collect();
        assert!(
            texts.iter().any(|t| t.contains("tool place_call paused")),
            "paused completion persisted: {events:?}"
        );
    }

}
