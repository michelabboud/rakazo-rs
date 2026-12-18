//! The durable `secret.cleanup` job over Postgres
//! (MOD-3 S8/S13): one attempt per claim; a malformed
//! payload or unknown kind drops with a warning, a
//! failure is logged with its kind and returned so the
//! queue retries it. Registering it in PG mode replaces
//! the in-memory handler.

use std::sync::Arc;

use serde_json::Value;
use sqlx::PgPool;

use rakazo_db::secrets::holders::{Cleanup, CleanupKind};
use rakazo_db::secrets::{SecretStore, attempt};

use crate::dispatch::{HandlerOutcome, JobHandler};

pub const TASK: &str = "secret.cleanup";

/// The handler over the pool and the shared store.
pub fn secret_cleanup_handler(pool: PgPool, store: Arc<SecretStore>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let store = store.clone();
        Box::pin(async move {
            let payload = unwrap_payload(&job.payload);
            let Some(cleanup) = parse_cleanup(&payload) else {
                tracing::warn!(task = %job.name, "secret.cleanup malformed payload; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            match attempt(&pool, &store, &cleanup).await {
                Ok(()) => Ok(HandlerOutcome::Ack),
                Err(_) => {
                    tracing::error!(
                        kind = %cleanup.kind.as_str(),
                        "secret cleanup retry failed"
                    );
                    Err("secret cleanup failed".to_string())
                }
            }
        })
    })
}

fn parse_cleanup(payload: &Value) -> Option<Cleanup> {
    let kind = CleanupKind::parse(payload.get("kind")?.as_str()?)?;
    let record_id = payload
        .get("recordId")
        .or_else(|| payload.get("record_id"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())?
        .to_string();
    let reference = payload
        .get("ref")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())?
        .to_string();
    Some(Cleanup {
        kind,
        record_id,
        reference,
    })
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
    if object.contains_key("__rakazoLog") {
        let mut payload = object.clone();
        payload.remove("__rakazoLog");
        return Value::Object(payload);
    }
    stored.clone()
}
