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
//! - Runtime: scripted only. `AGENT_RUNTIME=pi` (PiAgentRuntime) is
//!   Wave 6; a non-scripted value logs that and still uses scripted.
//! - No reconciler/leadership loop, realtime `runs:ready` handoff, or
//!   non-run background handlers yet (index.ts `createRunReconciler`,
//!   `RunWorkerHost`, `createRunRuntime` job handlers): unregistered
//!   jobs are acked with a warning instead of failing the queue.
//! - Run store is in-memory (see run_store.rs); Postgres rows land with
//!   the API/worker integration wave.
//!
//! Several helpers (`enqueue_run`, `worker_health_is_fresh`, registry
//! introspection) are exercised by unit tests and consumed by that later
//! integration wave rather than by this binary's own loop, hence the
//! crate-wide dead-code allowance below.

#![allow(dead_code)]

mod config;
mod dispatch;
mod drain;
mod health;
mod queue;
mod run_store;

use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use rakazo_adapters::{AbortSignal, ScriptedAgentRuntime};
use tracing::{error, info, warn};

use config::{QueueKind, WorkerConfig};
use dispatch::{DispatchConfig, default_registry, run_dispatch_loop};
use drain::{RunDrain, run_drain_limit_ms};
use health::{HEALTH_INTERVAL, HealthStatus, WORKER_HEALTH_FILE, now_ms, start_worker_health};
use queue::WorkerQueue;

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
                Ok(pg) => {
                    info!("job queue: Postgres lease queue (WAKEUP_DRIVER graphile/default)");
                    Arc::new(WorkerQueue::pg(pg))
                }
                Err(error) => {
                    warn!(%error, "DATABASE_URL unreachable; falling back to the in-memory job queue (jobs will not survive a restart)");
                    Arc::new(WorkerQueue::memory())
                }
            }
        }
    }
}

async fn run() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let config = WorkerConfig::from_env()?;
    if let Some(warning) = &config.queue_warning {
        warn!("{warning}");
    }
    if !config.agent_runtime_scripted {
        warn!(
            "AGENT_RUNTIME is not scripted; PiAgentRuntime is deferred to Wave 6 \
             (TS apps/worker/src/index.ts), using ScriptedAgentRuntime"
        );
    }

    let job_queue = build_queue(&config).await;
    let store = Arc::new(run_store::RunStore::new());
    let registry = default_registry(store, ScriptedAgentRuntime::new());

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

    info!(
        queue = if job_queue.is_memory() { "memory" } else { "postgres" },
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
