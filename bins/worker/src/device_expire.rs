//! `device.invocation-expire` (ACC-16, J1): the backup job
//! that settles a phone invocation nobody settled by its
//! deadline. A settlement, never new work, so a paused space
//! does not hold it back.
//! TS sources: packages/adapter-kit/src/background-jobs.ts
//! (`deviceInvocationExpiryJob`), packages/adapters/src/runs/
//! wakeups/background-job-handlers.ts (the handler).

use std::sync::Arc;

use chrono::Utc;
use sqlx::PgPool;

use rakazo_db::device_invocations::{EXPIRY_JOB_NAME, due, expire};

use crate::dispatch::{HandlerOutcome, JobHandler, err_string};

/// The handler over the Postgres invocation rows.
pub fn device_expire_handler(pool: PgPool) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        Box::pin(async move {
            let invocation_id = job
                .payload
                .get("invocationId")
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    job.payload
                        .get("json")
                        .and_then(|value| value.get("invocationId"))
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if invocation_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            let Some(deadline) = due(&pool, &invocation_id).await.map_err(err_string)? else {
                return Ok(HandlerOutcome::Ack);
            };
            let now = Utc::now().naive_utc();
            if deadline > now {
                let delay_ms = (deadline - now).num_milliseconds();
                let delay_secs = (delay_ms + 999) / 1000;
                return Ok(HandlerOutcome::Retry {
                    delay_secs: delay_secs.max(1),
                });
            }
            expire(&pool, &invocation_id, false)
                .await
                .map_err(err_string)?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The registered task name (`device.invocation-expire`).
pub const DEVICE_EXPIRE_TASK: &str = EXPIRY_JOB_NAME;
