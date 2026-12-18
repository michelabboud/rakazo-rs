//! The three connection cleanup jobs (CON-12 J1-J10):
//! `connection.cleanup`, `connection.organization-cleanup`,
//! and `connection.hosted-sign-in-cleanup`, over the
//! shared engine in `rakazo-db`. Registering them is the
//! switch: a job this worker does not claim by name stays
//! queued for a capable worker. TS
//! `retryConnectionCleanup` and its queue handler wiring.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;

use rakazo_adapters::apps::scope::{
    CleanupJobSpec, CleanupOutcome, ConnectionCleanup,
    CONNECTION_CLEANUP_BUSY_RETRY_MS, CONNECTION_CLEANUP_SLOT_WAIT_MS,
};
use rakazo_db::connections::ConnectionDeps;
use rakazo_db::connections::cleanup_engine::{CleanupJobError, retry_connection_cleanup};
use rakazo_db::queue::{Job, PgJobQueue};

use crate::dispatch::{HandlerOutcome, JobHandler};

/// The per-owner cleanup task.
pub const TASK_CLEANUP: &str = "connection.cleanup";
/// The organization cleanup task.
pub const TASK_ORGANIZATION_CLEANUP: &str = "connection.organization-cleanup";
/// The hosted sign-in cleanup task.
pub const TASK_HOSTED_SIGN_IN_CLEANUP: &str = "connection.hosted-sign-in-cleanup";

/// The cleanup handler over the shared connection deps.
pub fn connection_cleanup_handler(deps: Arc<ConnectionDeps>) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let deps = deps.clone();
        Box::pin(async move {
            let task = job.name.clone();
            let payload = unwrap_payload(&job.payload);
            let Some(payload) = parse_payload(&task, &payload) else {
                // J2: an invalid payload is a permanent
                // failure with a log line, never a retry.
                tracing::error!(task = %task, "connection cleanup payload is invalid; finishing");
                return Ok(HandlerOutcome::Ack);
            };
            let backoff_secs = exp_backoff_secs(job.attempts);
            match retry_connection_cleanup(&deps, &payload, false).await {
                Ok(CleanupOutcome::Done) => Ok(HandlerOutcome::Ack),
                Ok(CleanupOutcome::Undecided) => Ok(HandlerOutcome::Retry {
                    delay_secs: backoff_secs.max(
                        rakazo_adapters::apps::scope::CONNECTION_CLEANUP_UNDECIDED_RETRY_MS
                            / 1000,
                    ),
                }),
                Ok(CleanupOutcome::Busy) => {
                    if payload.connection_id.is_some() {
                        // J7 (hosted): a plain retry after
                        // the slot wait.
                        Ok(HandlerOutcome::Retry {
                            delay_secs: backoff_secs.max(
                                CONNECTION_CLEANUP_SLOT_WAIT_MS / 1000,
                            ),
                        })
                    } else {
                        // J7: replace the job under its key
                        // at the busy retry; no attempt is
                        // used up.
                        let spec = CleanupJobSpec::cleanup(
                            payload,
                            Some(
                                Utc::now()
                                    + chrono::Duration::milliseconds(
                                        CONNECTION_CLEANUP_BUSY_RETRY_MS,
                                    ),
                            ),
                        );
                        let queue = PgJobQueue::new(deps.pool.clone());
                        match queue.enqueue_after_claim(&job_from_spec(&spec)).await {
                            Ok(()) => Ok(HandlerOutcome::Ack),
                            Err(error) => {
                                tracing::warn!(%error, "connection cleanup replacement not enqueued");
                                Ok(HandlerOutcome::Retry {
                                    delay_secs: backoff_secs,
                                })
                            }
                        }
                    }
                }
                Err(CleanupJobError::RetryLater(delay)) => Ok(HandlerOutcome::Retry {
                    delay_secs: backoff_secs.max(delay.as_secs() as i64),
                }),
                Err(CleanupJobError::Failed(message)) => {
                    // J10: the last attempt logs one line.
                    if job.attempts + 1 >= job.max_attempts {
                        tracing::error!(
                            "connection cleanup gave up; remove the authorization \
                             at the provider by hand {references} attempts={attempts} \
                             reason={reason}",
                            references = payload.references(),
                            attempts = job.max_attempts,
                            reason = truncate_reason(&message),
                        );
                    }
                    Ok(HandlerOutcome::Retry {
                        delay_secs: backoff_secs,
                    })
                }
            }
        })
    })
}

fn truncate_reason(message: &str) -> String {
    message.chars().take(500).collect()
}

/// The queue's backoff (J9): `exp(min(attempt, 10))`
/// seconds, about six hours at the cap.
fn exp_backoff_secs(attempts: i32) -> i64 {
    ((attempts.min(10) as f64).exp().ceil()) as i64
}

/// The payload inside its stored wrapping (TS
/// `unwrapJobPayload`): a nested `payload`, a `json`
/// twin, a stripped correlation sidecar, or the flat
/// object the Rust queue writes.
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

/// Validate one job's payload (J2, TS
/// `background-jobs.ts` schemas): required ids are
/// non-empty, a hosted payload carries its organization
/// and connection, `removeUnreferenced` only as `true`,
/// and a legacy issue time parses as a date-time.
fn parse_payload(task: &str, value: &Value) -> Option<ConnectionCleanup> {
    let payload: ConnectionCleanup = serde_json::from_value(value.clone()).ok()?;
    let required = [&payload.space_id, &payload.user_id, &payload.connector_id, &payload.provider];
    if required.iter().any(|field| field.trim().is_empty()) {
        return None;
    }
    match task {
        TASK_ORGANIZATION_CLEANUP => {
            if payload.organization_id.as_deref().is_none_or(str::is_empty) {
                return None;
            }
        }
        TASK_HOSTED_SIGN_IN_CLEANUP => {
            if payload.organization_id.as_deref().is_none_or(str::is_empty)
                || payload.connection_id.as_deref().is_none_or(str::is_empty)
            {
                return None;
            }
            if payload.remove_unreferenced == Some(false) {
                return None;
            }
            if let Some(issued) = &payload.legacy_issued_at
                && chrono::DateTime::parse_from_rfc3339(issued).is_err()
                && chrono::NaiveDateTime::parse_from_str(issued, "%Y-%m-%dT%H:%M:%S%.fZ").is_err()
            {
                return None;
            }
        }
        TASK_CLEANUP => {}
        _ => return None,
    }
    Some(payload)
}

fn job_from_spec(spec: &CleanupJobSpec) -> Job {
    rakazo_db::connections::job_from_spec(spec)
}

/// How long a deferred cleanup waits at least (J4/J5/J8
/// ask, J9 floors): seconds for the handler's `max`.
pub fn retry_floor_secs(delay: Duration) -> i64 {
    delay.as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn payload_unwrap_and_validation() {
        let wrapped = json!({
            "v": 1,
            "correlation": {"jobId": "x"},
            "payload": {"spaceId": "s", "userId": "u", "connectorId": "composio", "provider": "gmail"}
        });
        let payload = parse_payload(TASK_CLEANUP, &unwrap_payload(&wrapped)).expect("valid");
        assert_eq!(payload.provider, "gmail");

        let flat = json!({"spaceId": "s", "userId": "u", "connectorId": "c", "provider": "p", "ref": "r"});
        assert_eq!(
            parse_payload(TASK_CLEANUP, &unwrap_payload(&flat))
                .expect("valid")
                .reference,
            Some("r".to_string())
        );

        let hosted_bad = json!({
            "organizationId": "o", "spaceId": "s", "userId": "u",
            "connectorId": "c", "provider": "p", "connectionId": "id",
            "removeUnreferenced": false
        });
        assert!(parse_payload(TASK_HOSTED_SIGN_IN_CLEANUP, &unwrap_payload(&hosted_bad)).is_none());

        let missing = json!({"spaceId": "s"});
        assert!(parse_payload(TASK_CLEANUP, &unwrap_payload(&missing)).is_none());
        assert!(parse_payload(TASK_ORGANIZATION_CLEANUP, &unwrap_payload(&flat)).is_none());
    }

    #[test]
    fn backoff_grows_like_ts() {
        assert_eq!(exp_backoff_secs(0), 1);
        assert_eq!(exp_backoff_secs(1), 3);
        assert_eq!(exp_backoff_secs(10), exp_backoff_secs(99));
        assert!(exp_backoff_secs(10) > 20_000);
    }
}
