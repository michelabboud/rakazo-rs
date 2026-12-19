//! Handler registration for dispatch (split from
//! `dispatch.rs` for the file-size ratchet): the
//! default registry and the `run.continue` handler
//! constructors that wire the executor into jobs.

use std::sync::Arc;

use rakazo_db::Job;

use super::{HandlerRegistry, JobContext, JobHandler, RUN_CONTINUE_TASK, SpanExporter};
use super::handle_run_continue;
use crate::cleanup::{ApprovalStore, DeadJobStore, SecretStore};
use crate::queue::{QueueError, WorkerQueue};
use crate::routines::RoutineStore;
use crate::run_store::{RunRecord, RunStore};
use rakazo_db::ClaimedJob;
use rakazo_adapters::tools_executor::MemoryEffectReceipts;
use super::LEASE_RENEW_INTERVAL;
use crate::runtime::WorkerRuntime;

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
    default_registry_with_computers(store, runtime, exporter, None, None, None)
}

/// Registry with the paired-computer gateway wired
/// into `run.continue` (ACC-24).
pub fn default_registry_with_computers(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    computer_lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
) -> HandlerRegistry {
    let mut registry = HandlerRegistry::new();
    registry.register(
        RUN_CONTINUE_TASK,
        run_continue_handler_with_computers(
            store,
            runtime,
            exporter,
            computers,
            computer_lifecycle,
            paired_computers,
        ),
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

pub(super) async fn enqueue_messaging_reply(ctx: &JobContext, run_id: &str) {
    if let Err(error) = ctx.queue.enqueue(&messaging_reply_job(run_id)).await {
        tracing::warn!(%error, run_id, "messaging.reply enqueue failed");
    }
}

pub fn run_continue_handler(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
) -> JobHandler {
    run_continue_handler_with_computers(store, runtime, exporter, None, None, None)
}

/// `run.continue` with the paired-computer gateway
/// wired into the per-run executor (ACC-24).
pub fn run_continue_handler_with_computers(
    store: Arc<RunStore>,
    runtime: WorkerRuntime,
    exporter: Arc<dyn SpanExporter>,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    computer_lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
) -> JobHandler {
    run_continue_handler_with_tools(
        store,
        runtime,
        exporter,
        build_run_tools(),
        computers,
        computer_lifecycle,
        paired_computers,
    )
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
    computer_lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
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
        let computer_lifecycle = computer_lifecycle.clone();
        let paired_computers = paired_computers.clone();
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
                &computer_lifecycle,
                &paired_computers,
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

