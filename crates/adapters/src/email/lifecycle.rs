//! The `email.lifecycle` job's wire shape and due-time rule
//! (ACC-22 J1, P2). TS sources:
//! `packages/adapter-kit/src/background-jobs.ts`
//! (`lifecycleEmailJob`, the payload schema) and
//! `apps/api/src/billing/plan-start-emails.ts` (`dueAfterStart`).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use rakazo_contracts::account::LifecycleEmailKind;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// How long after a plan starts the model-credit mail is
/// due (TS `MODEL_CONNECTION_EMAIL_DELAY_MS`).
pub const MODEL_CREDIT_DELAY_MS: i64 = 24 * 60 * 60 * 1000;
/// How long after a plan starts the agent-import mail is
/// due: a day after the one above (TS
/// `AGENT_IMPORT_EMAIL_DELAY_MS`).
pub const AGENT_IMPORT_DELAY_MS: i64 = 2 * MODEL_CREDIT_DELAY_MS;
/// Attempts for one lifecycle job (TS
/// `LIFECYCLE_EMAIL_MAX_ATTEMPTS`).
pub const LIFECYCLE_MAX_ATTEMPTS: i32 = 5;
/// The job name (`email.lifecycle`).
pub const LIFECYCLE_JOB_NAME: &str = "email.lifecycle";

/// The stored message half of the payload (J1): the mail as
/// the scheduler wrote it; the worker sends it to the
/// address of now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LifecycleMessage {
    pub subject: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

/// The `email.lifecycle` payload (J1), the exact shape the
/// TS zod schema accepts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LifecycleEmailPayload {
    pub kind: LifecycleEmailKind,
    pub organization_id: String,
    pub user_id: String,
    pub message: LifecycleMessage,
}

/// The kind's wire name, as stored in `email_sends.kind` and
/// the job replace key.
pub fn kind_str(kind: LifecycleEmailKind) -> &'static str {
    match kind {
        LifecycleEmailKind::ModelCredit => "model-credit",
        LifecycleEmailKind::AgentImport => "agent-import",
    }
}

/// The queue coordinates of one lifecycle job (J1): replace
/// key `email.lifecycle:<kind>:<user>:<organization>`, one
/// queue per person (`email.lifecycle:<user>`), five
/// attempts. Kept apart from the db queue's `Job` so this
/// crate stays queue-free; callers map it across.
#[derive(Debug, Clone)]
pub struct LifecycleJobSpec {
    pub payload: LifecycleEmailPayload,
    pub replace_key: String,
    pub queue_name: String,
    pub max_attempts: i32,
    pub available_at: DateTime<Utc>,
}

pub fn lifecycle_job_spec(
    payload: LifecycleEmailPayload,
    available_at: DateTime<Utc>,
) -> LifecycleJobSpec {
    let kind = kind_str(payload.kind);
    LifecycleJobSpec {
        replace_key: format!(
            "{LIFECYCLE_JOB_NAME}:{kind}:{}:{}",
            payload.user_id, payload.organization_id
        ),
        queue_name: format!("{LIFECYCLE_JOB_NAME}:{}", payload.user_id),
        max_attempts: LIFECYCLE_MAX_ATTEMPTS,
        available_at,
        payload,
    }
}

/// Read a stored job payload (J1): the flat shape, the
/// `{..., payload}` nest, and the correlation sidecar
/// (`__rakazoLog`, ignored by serde) all parse the same.
pub fn parse_payload(stored: &Value) -> Result<LifecycleEmailPayload, String> {
    let inner = match stored.get("payload") {
        Some(nested) if stored.get("kind").is_none() => nested,
        _ => stored,
    };
    let payload: LifecycleEmailPayload =
        serde_json::from_value(inner.clone()).map_err(|error| error.to_string())?;
    if payload.organization_id.is_empty() || payload.user_id.is_empty() {
        return Err("lifecycle payload ids must not be empty".to_string());
    }
    if payload.message.subject.is_empty() || payload.message.text.is_empty() {
        return Err("lifecycle payload message needs subject and text".to_string());
    }
    Ok(payload)
}

/// The due time from a plan start (P2): the period start
/// plus the delay; a result not in the future (or no start
/// known) leaves the whole delay from now. Every sync that
/// sees the same start names the same time.
pub fn due_after_start_ms(period_start_ms: Option<i64>, delay_ms: i64, now_ms: i64) -> i64 {
    let from_start = period_start_ms.unwrap_or(now_ms) + delay_ms;
    if from_start > now_ms {
        from_start
    } else {
        now_ms + delay_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn payload_shapes_parse() {
        let flat = json!({
            "kind": "agent-import",
            "organizationId": "org-1",
            "userId": "user-1",
            "message": { "subject": "s", "text": "t" },
        });
        let parsed = parse_payload(&flat).unwrap();
        assert_eq!(parsed.kind, LifecycleEmailKind::AgentImport);

        // The TS correlation sidecar rides along ignored.
        let sidecar = json!({
            "kind": "model-credit", "organizationId": "org-1",
            "userId": "user-1",
            "message": { "subject": "s", "text": "t", "html": "<p>x</p>",
                         "headers": { "List-Unsubscribe": "<https://x>" } },
            "__rakazoLog": { "v": 1, "correlation": { "jobId": "j" } },
        });
        let parsed = parse_payload(&sidecar).unwrap();
        assert_eq!(parsed.kind, LifecycleEmailKind::ModelCredit);
        assert_eq!(parsed.message.html.as_deref(), Some("<p>x</p>"));

        // The nested wrap.
        let nested = json!({ "v": 1, "correlation": {}, "payload": flat });
        assert_eq!(parse_payload(&nested).unwrap().organization_id, "org-1");

        // The zod schema's minimums hold here too.
        assert!(
            parse_payload(&json!({
                "kind": "agent-import", "organizationId": "", "userId": "u",
                "message": { "subject": "s", "text": "t" },
            }))
            .is_err()
        );
        assert!(parse_payload(&json!({ "kind": "nope" })).is_err());
    }

    #[test]
    fn due_times_match_p2() {
        // Start 3 days ago: already past, so now + delay.
        let now = 10 * 86_400_000;
        assert_eq!(
            due_after_start_ms(Some(now - 3 * 86_400_000), MODEL_CREDIT_DELAY_MS, now),
            now + MODEL_CREDIT_DELAY_MS
        );
        // Start in the future: start + delay.
        assert_eq!(
            due_after_start_ms(Some(now + 86_400_000), MODEL_CREDIT_DELAY_MS, now),
            now + 86_400_000 + MODEL_CREDIT_DELAY_MS
        );
        // No start known: now + delay.
        assert_eq!(
            due_after_start_ms(None, AGENT_IMPORT_DELAY_MS, now),
            now + AGENT_IMPORT_DELAY_MS
        );
        // Start 12 h ago with a 24 h delay: start + delay.
        assert_eq!(
            due_after_start_ms(Some(now - 43_200_000), MODEL_CREDIT_DELAY_MS, now),
            now - 43_200_000 + MODEL_CREDIT_DELAY_MS
        );
    }

    #[test]
    fn job_coordinates_match_j1() {
        let spec = lifecycle_job_spec(
            LifecycleEmailPayload {
                kind: LifecycleEmailKind::ModelCredit,
                organization_id: "org-9".to_string(),
                user_id: "user-9".to_string(),
                message: LifecycleMessage {
                    subject: "s".to_string(),
                    text: "t".to_string(),
                    html: None,
                    headers: BTreeMap::new(),
                },
            },
            Utc::now(),
        );
        assert_eq!(
            spec.replace_key,
            "email.lifecycle:model-credit:user-9:org-9"
        );
        assert_eq!(spec.queue_name, "email.lifecycle:user-9");
        assert_eq!(spec.max_attempts, 5);
    }
}
