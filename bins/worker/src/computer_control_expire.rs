//! `computer.control-expire` (TOOL-32): the per-lease expiry
//! job TS schedules at grant time (`computerControlExpireJob`),
//! plus the gap-filling sweep so a lapsed lease clears even
//! when no procedure reads the row (the delayed job can be
//! missed while the worker is down).

use std::sync::Arc;

use chrono::Utc;
use serde_json::Value;
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_computers::control::{expire_computer_control, expire_stale_control_leases};
use rakazo_computers::{RoutedProvider, SandboxEnv};
use rakazo_db::queue::PgJobQueue;

use crate::dispatch::{HandlerOutcome, JobHandler, err_string};

/// The per-lease expiry job's task name (TS
/// `computerControlExpireJob`).
pub const TASK: &str = "computer.control-expire";

/// How often the sweep collects lapsed leases the delayed jobs
/// missed.
const SWEEP_INTERVAL_MS: i64 = 30_000;

struct ExpiryDeps {
    pool: PgPool,
    queue: PgJobQueue,
    ring: Option<Arc<ContentKeyRing>>,
    sandbox_cell: tokio::sync::OnceCell<Result<Arc<RoutedProvider>, String>>,
}

impl ExpiryDeps {
    fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            queue: PgJobQueue::new(pool.clone()),
            pool,
            ring: ContentKeyRing::from_process_env().map(Arc::new),
            sandbox_cell: tokio::sync::OnceCell::new(),
        })
    }

    async fn sandbox(&self) -> Result<Arc<RoutedProvider>, String> {
        self.sandbox_cell
            .get_or_init(|| async {
                let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
                let data_dir = std::env::var("DATA_DIR")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .unwrap_or_else(|| "./data".to_owned());
                let sandbox_env = SandboxEnv::new(
                    rakazo_adapters::sandbox::provider_env::resolve_sandbox_provider(&env_map),
                    rakazo_adapters::sandbox::provider_env::sandbox_provider_options_from_env(
                        &env_map,
                    )
                    .map_err(|error| error.to_string())?,
                )
                .with_remote_disk_home_from_env(
                    data_dir.into(),
                    self.pool.clone(),
                    self.ring.clone(),
                    &env_map,
                );
                let secrets = rakazo_db::secrets::SecretStore::from_process_env()
                    .ok()
                    .map(Arc::new);
                rakazo_computers::create_run_sandbox(Some(self.pool.clone()), secrets, &sandbox_env)
                    .await
                    .map(Arc::new)
                    .map_err(|error| error.to_string())
            })
            .await
            .clone()
    }
}

fn payload_id(job: &rakazo_db::ClaimedJob, key: &str) -> String {
    job.payload
        .get(key)
        .and_then(Value::as_str)
        .or_else(|| {
            job.payload
                .get("json")
                .and_then(|value| value.get(key))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_owned()
}

/// The `computer.control-expire` handler: end the one lease
/// named, or re-check it at its renewed expiry.
pub fn handler(pool: PgPool) -> JobHandler {
    let deps = ExpiryDeps::new(pool);
    Arc::new(move |_ctx, job| {
        let deps = deps.clone();
        Box::pin(async move {
            let computer_id = payload_id(&job, "computerId");
            let lease_id = payload_id(&job, "leaseId");
            if computer_id.is_empty() || lease_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            let sandbox = deps.sandbox().await.map_err(err_string)?;
            expire_computer_control(
                &deps.pool,
                &deps.queue,
                deps.ring.as_ref(),
                &sandbox,
                &computer_id,
                &lease_id,
                Utc::now(),
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The gap-filling sweep loop: every interval, end every
/// lapsed lease through the same claim + revoke as the
/// per-lease job.
pub async fn run_sweep_loop(pool: PgPool, stopping: rakazo_adapters::types::AbortSignal) {
    let deps = ExpiryDeps::new(pool);
    while !stopping.is_aborted() {
        match deps.sandbox().await {
            Ok(sandbox) => {
                match expire_stale_control_leases(
                    &deps.pool,
                    &deps.queue,
                    deps.ring.as_ref(),
                    &sandbox,
                    Utc::now(),
                )
                .await
                {
                    Ok(ended) if ended > 0 => {
                        tracing::info!(ended, "computer control expiry sweep ended leases");
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(error = %error, "computer control expiry sweep failed");
                    }
                }
            }
            Err(error) => {
                tracing::warn!(error = %error, "computer control expiry sweep sandbox unavailable");
            }
        }
        tokio::time::sleep(std::time::Duration::from_millis(SWEEP_INTERVAL_MS as u64)).await;
    }
}
