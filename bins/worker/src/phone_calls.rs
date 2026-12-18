//! The `phone_call.recover` job (MTG-16 H23, H24): handed to
//! a call whose holder stopped renewing, or settling it when
//! the provider says it is over. The job runs in a paused
//! space; without a configured provider it fails so the job
//! is retried rather than dropping a live call this worker
//! cannot see. TS source: `background-job-handlers.ts`
//! (`phone_call.recover`).

use std::sync::{Arc, OnceLock};

use serde_json::Value;
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::phone_call_service::PhoneCallService;
use rakazo_db::queue::PgJobQueue;

use crate::dispatch::{HandlerOutcome, JobHandler};

pub const TASK: &str = "phone_call.recover";

/// The process-wide service (one emulator per process, so the
/// tools and this job see the same phone network in local
/// mode). Built from the environment on first use.
pub fn service_for_pool(
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
) -> Option<Arc<PhoneCallService>> {
    static SERVICE: OnceLock<Option<Arc<PhoneCallService>>> = OnceLock::new();
    SERVICE
        .get_or_init(|| {
            let queue = Arc::new(PgJobQueue::new(pool.clone()));
            let env: std::collections::HashMap<String, String> = std::env::vars().collect();
            match PhoneCallService::from_env(pool, ring, queue, &|name| env.get(name).cloned(), None) {
                Ok(Some(service)) => {
                    // The API process carries the audio; this
                    // deployment has a bridge (MTG-17), so the
                    // worker may offer placing calls.
                    service.set_bridge_ready(true);
                    Some(Arc::new(service))
                }
                Ok(None) => None,
                Err(error) => {
                    tracing::warn!(error = %error, "phone calls not configured");
                    None
                }
            }
        })
        .clone()
}

/// The recover handler over the shared service. Without a
/// configured service the job fails and is retried (H24).
pub fn recover_handler(service: Option<Arc<PhoneCallService>>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let service = service.clone();
        Box::pin(async move {
            let Some(service) = service else {
                return Err("Phone calls are not configured in this process".to_owned());
            };
            let payload = unwrap_payload(&job.payload);
            let Some(call_id) = payload
                .get("callId")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
            else {
                tracing::warn!(task = %job.name, "phone_call.recover malformed payload; dropping");
                return Ok(HandlerOutcome::Ack);
            };
            match service.recover(&call_id).await {
                Ok(()) => Ok(HandlerOutcome::Ack),
                Err(error) => Err(error.to_string()),
            }
        })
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
