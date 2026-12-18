//! The legacy `messaging.credential-cleanup` job (MSG-2
//! step 5): TS `retrySecretCleanup` for a replaced
//! installation credential. Payload `{installationId,
//! ref}`; an inline sealed reference, or one the row
//! still holds, is done; a remote reference has no
//! secret store to delete from yet and errors retryable.

use std::sync::Arc;

use serde::Deserialize;
use sqlx::PgPool;

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The legacy backup job name (TS `secretCleanupJob`).
pub const CREDENTIAL_CLEANUP_TASK: &str = "messaging.credential-cleanup";

#[derive(Debug, Deserialize)]
struct CredentialCleanupPayload {
    #[serde(rename = "installationId")]
    installation_id: String,
    #[serde(rename = "ref")]
    secret_ref: String,
}

/// Inline sealed credentials (the `v2:` seal format) have
/// no remote entry to delete.
fn is_inline_ref(secret_ref: &str) -> bool {
    secret_ref.starts_with("v2:")
}

pub fn messaging_credential_cleanup_handler(pool: PgPool) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        Box::pin(async move {
            let payload: CredentialCleanupPayload =
                serde_json::from_value(job.payload.clone()).map_err(|error| {
                    format!("messaging.credential-cleanup malformed payload: {error}")
                })?;
            if payload.installation_id.trim().is_empty() || payload.secret_ref.trim().is_empty() {
                return Err("messaging.credential-cleanup malformed payload: empty field".into());
            }
            if is_inline_ref(&payload.secret_ref) {
                return Ok(HandlerOutcome::Ack);
            }
            let held = rakazo_db::messaging_installations::installation_holds_ref(
                &pool,
                &payload.installation_id,
                &payload.secret_ref,
            )
            .await
            .map_err(|error| error.to_string())?;
            if held {
                return Ok(HandlerOutcome::Ack);
            }
            Err(
                "remote credential cleanup unavailable until the secret store exists"
                    .to_owned(),
            )
        })
    })
}
