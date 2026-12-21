//! Push receipt checks (MSG-22): the `push.receipt` job drops a
//! token when Expo's receipt says its device is no longer
//! registered. TS source: `expo-push.ts` `checkReceipt`, wired
//! by `background-job-handlers.ts` ("push.receipt"). A receipt
//! belongs to a device's push token, not to a Space, so no
//! space scoping applies. TS also drops the call device carrying
//! the token; `call_push_devices` lands with MTG-15.

use std::sync::Arc;

use rakazo_adapters::expo_push::{ExpoClient, ReceiptOutcome};
use rakazo_db::push_registrations;
use serde_json::Value;
use sqlx::PgPool;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The registered task name (`push.receipt`).
pub const RECEIPT_TASK: &str = "push.receipt";
/// TS `EXPECTED_RECEIPT_ERRORS`: APNs or FCM turned down one
/// device, or it got too many pushes; the deployment is fine.
const EXPECTED_RECEIPT_ERRORS: [&str; 2] = ["ProviderError", "MessageRateExceeded"];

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

/// The receipt handler: reads the ticket's receipt fifteen
/// minutes after its send. The next send's ticket also reports
/// an unregistered device, so a skipped check loses nothing.
pub fn receipt_handler(pool: PgPool, client: ExpoClient) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let client = client.clone();
        Box::pin(async move {
            let payload = unwrap_payload(&job.payload);
            let field = |name: &str| {
                payload
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let user_id = field("userId");
            let ticket_id = field("ticketId");
            let token_digest = field("tokenDigest");
            if user_id.is_empty() || ticket_id.is_empty() || token_digest.is_empty() {
                return Ok(HandlerOutcome::Ack);
            }
            match client.fetch_receipt(&ticket_id).await {
                Err(failure) => Err(failure),
                Ok(ReceiptOutcome::BackedOff | ReceiptOutcome::Missing) => Ok(HandlerOutcome::Ack),
                Ok(ReceiptOutcome::Ticket(ticket)) => {
                    if ticket.status.as_deref() != Some("error") {
                        return Ok(HandlerOutcome::Ack);
                    }
                    if ticket.error.as_deref() == Some("DeviceNotRegistered") {
                        push_registrations::remove(&pool, &user_id, Some(&token_digest))
                            .await
                            .map_err(|error| error.to_string())?;
                        return Ok(HandlerOutcome::Ack);
                    }
                    let code = ticket.error.as_deref();
                    let message = format!(
                        "expo push receipt error: {}",
                        code.or(ticket.message.as_deref()).unwrap_or("unknown")
                    );
                    if code.is_some_and(|code| EXPECTED_RECEIPT_ERRORS.contains(&code)) {
                        tracing::warn!(class = "notification", error = %message, "expo push receipt error");
                    } else {
                        tracing::error!(class = "notification", error = %message, "expo push receipt error");
                    }
                    Ok(HandlerOutcome::Ack)
                }
            }
        })
    })
}
