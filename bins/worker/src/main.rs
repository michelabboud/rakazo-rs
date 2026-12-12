//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! TS source: ~/projects/rakazo/apps/worker/src/health.ts
//!
//! Rakazo worker binary (`bins/worker`, port 3100-class service with no
//! HTTP surface: dispatch, drain, heartbeat). Boot mirrors index.ts:
//! resolve env (`WAKEUP_DRIVER`, `DATABASE_URL`, `RUN_DRAIN_ENABLED`,
//! `AGENT_RUNTIME`), select the queue and agent runtime, start the
//! health heartbeat, then claim-and-dispatch jobs until a shutdown
//! signal, draining in-flight runs per the `RUN_DRAIN` contract.
//!
//! Wave-5 scope and recorded deferrals (TS source named at each):
//! - Queue: Postgres lease queue (`PgJobQueue`, Wave 3) replaces the
//!   Graphile host; `WAKEUP_DRIVER=memory` keeps the in-memory twin.
//! - Runtime: selected in `runtime.rs` — scripted for
//!   `AGENT_RUNTIME=scripted`, Pi for the TS default when a model key
//!   resolves via `PiRuntimeConfig::resolve`, scripted-with-warning
//!   otherwise (loud fallback, never silent).
//! - Background handlers (`routine.wakeup`, `secret.cleanup`,
//!   `approval.expire`, `jobs.prune`) run over in-memory stores
//!   (`routines.rs` tick with fenced claims; `cleanup.rs`); the tick
//!   loop below claims due routines on an interval. No
//!   reconciler/leadership loop or realtime `runs:ready` handoff yet
//!   (index.ts `createRunReconciler`, `RunWorkerHost`): unregistered
//!   jobs are acked with a warning instead of failing the queue.
//! - Run store: Postgres (`rakazo_runs`, see run_store.rs) when
//!   `DATABASE_URL` is set, in-memory otherwise — the same selection
//!   rule and loud fallback as the queue above.
//!
//! Several helpers (`enqueue_run`, `worker_health_is_fresh`, registry
//! introspection) are exercised by unit tests and consumed by that later
//! integration wave rather than by this binary's own loop, hence the
//! crate-wide dead-code allowance below.

#![allow(dead_code)]

mod cleanup;
mod config;
mod dispatch;
mod drain;
mod health;
mod queue;
mod routines;
mod run_store;
mod runtime;
mod telemetry;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rakazo_adapters::AbortSignal;
use tracing::{error, info, warn};

use cleanup::{ApprovalStore, DeadJobStore, SecretStore};
use config::{QueueKind, WorkerConfig};
use dispatch::{DispatchConfig, register_background_handlers, run_dispatch_loop};
use drain::{RunDrain, run_drain_limit_ms};
use health::{HEALTH_INTERVAL, HealthStatus, WORKER_HEALTH_FILE, now_ms, start_worker_health};
use queue::WorkerQueue;
use routines::RoutineStore;

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler installs");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn build_queue(config: &WorkerConfig) -> Arc<WorkerQueue> {
    match config.queue_kind {
        QueueKind::Memory => Arc::new(WorkerQueue::memory()),
        QueueKind::Pg => {
            // from_get only selects Pg with a URL present.
            let url = config.database_url.as_deref().unwrap_or_default();
            match queue::connect_pg(url, config.pool_max).await {
                Ok(pg) => match pg.migrate().await {
                    Ok(()) => {
                        info!("job queue: Postgres lease queue (WAKEUP_DRIVER graphile/default)");
                        Arc::new(WorkerQueue::pg(pg))
                    }
                    Err(error) => {
                        warn!(%error, "job queue schema install failed; falling back to the in-memory job queue (jobs will not survive a restart)");
                        Arc::new(WorkerQueue::memory())
                    }
                },
                Err(error) => {
                    warn!(%error, "DATABASE_URL unreachable; falling back to the in-memory job queue (jobs will not survive a restart)");
                    Arc::new(WorkerQueue::memory())
                }
            }
        }
    }
}

/// Run-store selection (scope: Postgres when `DATABASE_URL` is set,
/// memory otherwise — mirroring the queue rule above, including the
/// loud fallback when the database cannot be reached).
async fn build_run_store(config: &WorkerConfig) -> Arc<run_store::RunStore> {
    let Some(url) = config.database_url.as_deref() else {
        return Arc::new(run_store::RunStore::new());
    };
    match queue::connect_pool(url, config.pool_max).await {
        Ok(pool) => match run_store::ensure_run_schema(&pool).await {
            Ok(()) => {
                info!("run store: Postgres (rakazo_runs)");
                Arc::new(run_store::RunStore::pg(pool))
            }
            Err(error) => {
                warn!(%error, "run store schema install failed; falling back to the in-memory run store (runs will not survive a restart)");
                Arc::new(run_store::RunStore::new())
            }
        },
        Err(error) => {
            warn!(%error, "DATABASE_URL unreachable for the run store; falling back to the in-memory run store (runs will not survive a restart)");
            Arc::new(run_store::RunStore::new())
        }
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let config = WorkerConfig::from_env()?;
    if let Some(warning) = &config.queue_warning {
        warn!("{warning}");
    }
    // OTel spans (rakazo.agent.run / pi.ai.request / pi.agent.tool) are
    // generic and operator-configured: nothing is sent anywhere unless
    // OTEL_EXPORTER_OTLP_ENDPOINT is set (TS gate); no fixed destination
    // exists in code.
    let otel_config = telemetry::OtelConfig::from_env();
    let span_exporter = telemetry::default_span_exporter(&otel_config);
    match &otel_config.endpoint {
        Some(endpoint) => {
            info!(otel_endpoint = %endpoint, "OTLP trace export configured");
        }
        None => {
            info!("OTLP tracing disabled (OTEL_EXPORTER_OTLP_ENDPOINT unset)");
        }
    }
    let selection = runtime::select_worker_runtime(&|k| std::env::var(k).ok());
    if let Some(warning) = &selection.warning {
        warn!("{warning}");
    }
    let runtime_kind = selection.runtime.kind_id();

    let job_queue = build_queue(&config).await;
    let store = build_run_store(&config).await;
    let routine_store = Arc::new(RoutineStore::new());
    let mut registry = dispatch::default_registry_with_exporter(
        Arc::clone(&store),
        selection.runtime,
        Arc::clone(&span_exporter),
    );
    register_background_handlers(
        &mut registry,
        Arc::clone(&job_queue),
        Arc::clone(&store),
        Arc::clone(&routine_store),
        Arc::new(SecretStore::new()),
        Arc::new(ApprovalStore::new()),
        Arc::new(DeadJobStore::new()),
    );

    let stopping = AbortSignal::new();
    let drain = RunDrain::new(
        stopping.clone(),
        run_drain_limit_ms(config.run_drain_enabled),
    );

    let health_status = HealthStatus::new(now_ms());
    let jobs_down_exit = Arc::new(AtomicBool::new(false));
    let stop_for_health = stopping.clone();
    let flag_for_health = Arc::clone(&jobs_down_exit);
    let worker_health = start_worker_health(
        health_status.clone(),
        WORKER_HEALTH_FILE,
        HEALTH_INTERVAL,
        Arc::new(move |down_ms: i64| {
            // index.ts: a runner down past the limit with a healthy
            // database gets a fresh process from Docker.
            error!(down_ms, "job runner stayed down; exiting");
            flag_for_health.store(true, Ordering::SeqCst);
            stop_for_health.abort();
        }),
    );

    let signal_stop = stopping.clone();
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        signal_stop.abort();
    });

    // Routine tick: claim due routines (fenced) and fire each once.
    // The `routine.wakeup` jobs the tick enqueues are the durable-form
    // path; this loop is the in-memory safety net between wakeups.
    {
        let tick_queue = Arc::clone(&job_queue);
        let tick_runs = Arc::clone(&store);
        let tick_routines = Arc::clone(&routine_store);
        let tick_stop = stopping.clone();
        let tick_owner = config.worker_id.clone();
        tokio::spawn(async move {
            while !tick_stop.is_aborted() {
                routines::tick_routines(
                    &tick_queue,
                    &tick_runs,
                    &tick_routines,
                    &tick_owner,
                    now_ms(),
                )
                .await;
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
                while !tick_stop.is_aborted() && tokio::time::Instant::now() < deadline {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
        });
    }

    info!(
        queue = if job_queue.is_memory() { "memory" } else { "postgres" },
        run_store = store.kind_id(),
        agent_runtime = runtime_kind,
        run_drain_enabled = config.run_drain_enabled,
        worker_id = %config.worker_id,
        "worker ready"
    );

    run_dispatch_loop(
        job_queue,
        registry,
        stopping,
        drain.signal(),
        health_status,
        DispatchConfig::default(),
    )
    .await;

    // Second stop path (TS stopNow): end the drain window at once, then
    // stop the heartbeat (unlinks the health file) and exit.
    drain.end();
    worker_health.stop().await;
    drain.shutdown();
    span_exporter.shutdown();

    Ok(if jobs_down_exit.load(Ordering::SeqCst) {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

#[tokio::main]
async fn main() -> ExitCode {
    // INFO by default (TS root logger posture), RUST_LOG overrides.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
    match run().await {
        Ok(code) => code,
        Err(error) => {
            error!("worker startup failed: {error}");
            ExitCode::FAILURE
        }
    }
}
