//! The `page.app-unused` job (PAG-9 J1): one hour after an
//! install, delete the app when it was never used. TS
//! `background-job-handlers.ts` (`page.app-unused`).

use std::sync::Arc;

use sqlx::PgPool;

use rakazo_db::pages::apps::{PAGE_APP_UNUSED_TASK, delete_unused_app};
use crate::dispatch::{HandlerOutcome, JobHandler};

/// The unused-app handler over the shared pool.
pub fn page_app_unused_handler(pool: PgPool) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        Box::pin(async move {
            let app_id = job
                .payload
                .get("appId")
                .and_then(serde_json::Value::as_str)
                .or_else(|| {
                    job.payload
                        .get("json")
                        .and_then(|value| value.get("appId"))
                        .and_then(serde_json::Value::as_str)
                })
                .unwrap_or("")
                .to_owned();
            if app_id.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            delete_unused_app(&pool, &app_id)
                .await
                .map_err(|error| error.to_string())?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The task name this handler answers to.
pub const TASK: &str = PAGE_APP_UNUSED_TASK;
