//! The `purchase.poll` job and its sweep (BIL-17
//! J1/J2/J9): check a pending purchase with the
//! wallet and wake its bot on a change. While the
//! purchase's space is paused the job is put back
//! for ten minutes without using an attempt. The
//! sweep re-enqueues due polls whose job was lost.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;
use sqlx::PgPool;

use rakazo_adapters::types::AbortSignal;
use rakazo_db::purchases::PurchaseService;
use rakazo_db::queue::PgJobQueue;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The Graphile task name.
pub const TASK: &str = "purchase.poll";

/// Everything the poll needs.
pub struct PurchasePollDeps {
    pub service: PurchaseService,
}

impl PurchasePollDeps {
    pub fn new(pool: PgPool, queue: Arc<PgJobQueue>) -> Self {
        Self {
            service: PurchaseService::new(
                pool,
                crate::run_tools::purchases::secrets(),
                crate::run_tools::purchases::provider(),
                queue,
                rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(Arc::new),
            ),
        }
    }
}

fn unwrap_payload(stored: &Value) -> Value {
    let Some(object) = stored.as_object() else {
        return stored.clone();
    };
    if let Some(payload) = object.get("payload").filter(|value| value.is_object()) {
        return payload.clone();
    }
    if let Some(json) = object.get("json").filter(|value| value.is_object()) {
        return json.clone();
    }
    stored.clone()
}

/// The `purchase.poll` job handler.
pub fn purchase_poll_handler(deps: Arc<PurchasePollDeps>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let deps = Arc::clone(&deps);
        Box::pin(async move {
            let payload = unwrap_payload(&job.payload);
            let Some(purchase_id) = payload
                .get("purchaseId")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
            else {
                tracing::warn!(task = %job.name, "purchase.poll malformed payload; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            // A purchase whose space was deleted has
            // no row; the job ends quietly.
            let space_id: Option<String> =
                sqlx::query_scalar(r#"SELECT "spaceId" FROM purchases WHERE id = $1"#)
                    .bind(&purchase_id)
                    .fetch_optional(&deps.service.pool)
                    .await
                    .map_err(|e| e.to_string())?;
            let Some(space_id) = space_id else {
                return Ok(HandlerOutcome::Ack);
            };
            // While the space is paused the job is put
            // back without using an attempt (J2).
            if let Some(delay) =
                rakazo_db::space_hold::paused_hold_secs(&deps.service.pool, Some(&space_id))
                    .await
                    .map_err(|e| e.to_string())?
            {
                return Ok(HandlerOutcome::Hold { delay_secs: delay });
            }
            deps.service
                .poll_purchase(&purchase_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(HandlerOutcome::Ack)
        })
    })
}

/// The sweep loop (J9): every 30 seconds, enqueue
/// due polls whose job never landed.
pub fn spawn_sweep_loop(
    deps: Arc<PurchasePollDeps>,
    stopping: AbortSignal,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        while !stopping.is_aborted() {
            if let Err(error) = deps.service.reconcile_due_purchases().await {
                tracing::warn!("purchase reconcile failed: {error}");
            }
            let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
            while !stopping.is_aborted() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    })
}
