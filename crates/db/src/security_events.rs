//! TS source: ~/projects/rakazo/packages/db/src/account/security-events.ts
//! (`recordSecurityEvent`, `securityEventMetadata`) and audit-events.ts
//! for the audit append each security event may make.
//!
//! One call writes three things, in this order: the structured
//! `security.event` log line, the append-only `security_events` row in a
//! system transaction, and — for an account's own action — an audit
//! event through [`crate::audit_events::record`]. A failed write is
//! logged and swallowed; the action being recorded already happened.

use serde_json::{Map, Value};
use sqlx::{PgConnection, PgPool};

use rakazo_contracts::account::AuditOutcome;

use crate::audit_events::{AuditActor, AuditEvent, AuditTarget};

/// Who made the request, as far as security recording needs it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Caller {
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

/// One security event to record. `kind` is a `SecurityEventType` serde
/// name (for example `credential.changed`).
pub struct SecurityEvent<'a> {
    pub kind: &'a str,
    pub user_id: Option<&'a str>,
    pub space_id: Option<&'a str>,
    pub caller: &'a Caller,
    pub metadata: &'a Map<String, Value>,
}

impl<'a> SecurityEvent<'a> {
    pub fn new(kind: &'a str, caller: &'a Caller, metadata: &'a Map<String, Value>) -> Self {
        SecurityEvent {
            kind,
            user_id: None,
            space_id: None,
            caller,
            metadata,
        }
    }

    pub fn with_user_space(mut self, user_id: Option<&'a str>, space_id: Option<&'a str>) -> Self {
        self.user_id = user_id;
        self.space_id = space_id;
        self
    }
}

/// Types logged at warn level, and never carried into the audit log.
const FAILURE_TYPES: &[&str] = &[
    "auth.sign_in.failed",
    "auth.sign_up.failed",
    "egress.refused",
    "rate_limit.hit",
];
/// Failure types plus deployment-wide signals: never audited.
const NOT_AUDITED: &[&str] = &[
    "auth.sign_in.failed",
    "auth.sign_up.failed",
    "egress.refused",
    "rate_limit.hit",
    "deployment.settings.changed",
];
/// Done to an account by the directory or the operator, not by the account.
const DONE_TO_ACCOUNT: &[&str] = &[
    "auth.account.delete_requested",
    "auth.account.deactivated",
    "auth.account.reactivated",
];

const MAX_METADATA_KEYS: usize = 16;
const MAX_METADATA_STRING_CHARS: usize = 200;
const MAX_METADATA_KEY_CHARS: usize = 64;
/// Keys that could carry what a user said or a secret. Never stored.
const CONTENT_KEY_PARTS: &[&str] = &[
    "content",
    "message",
    "prompt",
    "body",
    "text",
    "answer",
    "instruction",
    "password",
    "passwd",
    "secret",
    "token",
    "cookie",
    "authorization",
    "credential",
    "apikey",
    "api_key",
    "code",
    "email",
];

fn bounded(value: Option<&str>, max_units: usize) -> Option<String> {
    let value = value.filter(|v| !v.is_empty())?;
    Some(crate::text_limits::take_utf16(value, max_units))
}

/// The A3 metadata filter shared by both writers (TS `securityEventMetadata`):
/// at most 16 kept keys, keys over 64 characters or naming content or a
/// secret dropped, strings cut to 200 characters, booleans, nulls and
/// finite numbers kept, everything else dropped, then redacted.
/// Iteration follows the map's insertion order (serde_json
/// `preserve_order` in this workspace), as TS `Object.entries` does, so
/// the 16-key cap keeps the same keys TS keeps.
pub fn event_metadata(metadata: &Map<String, Value>) -> Map<String, Value> {
    let mut kept = Map::new();
    for (key, value) in metadata {
        if kept.len() >= MAX_METADATA_KEYS {
            break;
        }
        if crate::text_limits::utf16_len(key) > MAX_METADATA_KEY_CHARS {
            continue;
        }
        let lower = key.to_lowercase();
        if CONTENT_KEY_PARTS.iter().any(|part| lower.contains(part)) {
            continue;
        }
        match value {
            Value::String(text) => {
                kept.insert(
                    key.clone(),
                    Value::String(crate::text_limits::take_utf16(
                        text,
                        MAX_METADATA_STRING_CHARS,
                    )),
                );
            }
            Value::Bool(_) | Value::Null => {
                kept.insert(key.clone(), value.clone());
            }
            Value::Number(number) if number.as_f64().is_some_and(|f| f.is_finite()) => {
                kept.insert(key.clone(), value.clone());
            }
            _ => {}
        }
    }
    rakazo_logging::redact_bindings(&kept)
}

struct Resolved {
    user_id: Option<String>,
    space_id: Option<String>,
    ip: Option<String>,
    user_agent: Option<String>,
    metadata: Map<String, Value>,
}

fn resolve(event: &SecurityEvent<'_>) -> Resolved {
    Resolved {
        user_id: bounded(event.user_id, 128),
        space_id: bounded(event.space_id, 128),
        ip: bounded(event.caller.ip.as_deref(), 64),
        user_agent: bounded(event.caller.user_agent.as_deref(), 512),
        metadata: event_metadata(event.metadata),
    }
}

async fn insert_row(
    tx: &mut PgConnection,
    event: &SecurityEvent<'_>,
    resolved: &Resolved,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO security_events (id, type, \"userId\", \"spaceId\", ip, \"userAgent\", metadata) \
         VALUES ('security_' || gen_random_uuid(), $1, $2, $3, $4, $5, $6)",
    )
    .bind(event.kind)
    .bind(&resolved.user_id)
    .bind(&resolved.space_id)
    .bind(&resolved.ip)
    .bind(&resolved.user_agent)
    .bind(Value::Object(resolved.metadata.clone()))
    .execute(&mut *tx)
    .await?;
    Ok(())
}

/// Write only the `security_events` row, inside the caller's transaction.
/// The transaction must already carry a context that may insert the row
/// (a system transaction from [`crate::system_tx::begin`]); this function
/// never switches context, writes no log line, and appends no audit event.
pub async fn record_in(
    tx: &mut PgConnection,
    event: &SecurityEvent<'_>,
) -> Result<(), sqlx::Error> {
    insert_row(tx, event, &resolve(event)).await
}

/// Record one security event: log line, system-transaction row, and the
/// audit append for an account's own action. Never fails the caller.
pub async fn record(pool: &PgPool, event: &SecurityEvent<'_>) {
    let resolved = resolve(event);
    let metadata_json = Value::Object(resolved.metadata.clone());
    let log_fields = (
        event.kind,
        resolved.user_id.as_deref(),
        resolved.space_id.as_deref(),
        resolved.ip.as_deref(),
        resolved.user_agent.as_deref(),
    );
    if FAILURE_TYPES.contains(&event.kind) {
        tracing::warn!(
            "security.event.type" = log_fields.0,
            "security.event.userId" = log_fields.1,
            "security.event.spaceId" = log_fields.2,
            "security.event.ip" = log_fields.3,
            "security.event.userAgent" = log_fields.4,
            "security.event.metadata" = %metadata_json,
            "security.event"
        );
    } else {
        tracing::info!(
            "security.event.type" = log_fields.0,
            "security.event.userId" = log_fields.1,
            "security.event.spaceId" = log_fields.2,
            "security.event.ip" = log_fields.3,
            "security.event.userAgent" = log_fields.4,
            "security.event.metadata" = %metadata_json,
            "security.event"
        );
    }
    match crate::system_tx::begin(
        pool,
        "append a security event",
        crate::system_tx::Isolation::ReadCommitted,
    )
    .await
    {
        Ok(mut tx) => match insert_row(&mut tx, event, &resolved).await {
            Ok(()) => {
                if let Err(error) = tx.commit().await {
                    tracing::error!(error = %error, "security.event.write_failed");
                }
            }
            Err(error) => tracing::error!(error = %error, "security.event.write_failed"),
        },
        Err(error) => tracing::error!(error = %error, "security.event.write_failed"),
    }
    append_audit(pool, event, &resolved).await;
}

/// The A5 audit append: an account's own action also lands in its
/// organization's audit log, unless the type is never audited.
async fn append_audit(pool: &PgPool, event: &SecurityEvent<'_>, resolved: &Resolved) {
    let Some(user_id) = resolved.user_id.as_deref() else {
        return;
    };
    if NOT_AUDITED.contains(&event.kind) {
        return;
    }
    let metadata = &resolved.metadata;
    let kind_meta = metadata.get("kind").and_then(Value::as_str);
    let by = metadata.get("by").and_then(Value::as_str);
    let run_id = metadata.get("runId").and_then(Value::as_str).map(str::to_owned);
    let (actor, target) = if DONE_TO_ACCOUNT.contains(&event.kind) {
        (
            AuditActor::system(Some(by.unwrap_or("system"))),
            Some(AuditTarget::new("user").with_id(Some(user_id))),
        )
    } else if by == Some("operator") {
        (
            AuditActor::system(Some("operator")),
            Some(match kind_meta {
                Some(kind) => AuditTarget::new(kind),
                None => AuditTarget::new("user").with_id(Some(user_id)),
            }),
        )
    } else {
        (
            AuditActor::user(user_id),
            kind_meta.map(AuditTarget::new),
        )
    };
    let is_user_actor = actor.actor_type == rakazo_contracts::account::AuditActorType::User;
    let audit = AuditEvent {
        action: event.kind.to_owned(),
        actor,
        space_id: resolved.space_id.clone(),
        user_id: (kind_meta == Some("vault_credential")).then(|| user_id.to_owned()),
        organization_id: None,
        space_name: None,
        target,
        outcome: AuditOutcome::Success,
        run_id,
        thread_id: None,
        ip: is_user_actor.then(|| resolved.ip.clone()).flatten(),
        user_agent: is_user_actor
            .then(|| resolved.user_agent.clone())
            .flatten(),
        metadata: resolved.metadata.clone(),
    };
    crate::audit_events::record(pool, &audit).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_of(entries: &[(&str, Value)]) -> Map<String, Value> {
        entries
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    #[test]
    fn bounded_drops_empty_and_cuts_by_chars() {
        assert_eq!(bounded(Some(""), 5), None);
        assert_eq!(bounded(None, 5), None);
        assert_eq!(bounded(Some("abcdef"), 3).as_deref(), Some("abc"));
        let wide = "é".repeat(10);
        assert_eq!(bounded(Some(&wide), 3).as_deref(), Some("ééé"));
    }

    #[test]
    fn event_metadata_drops_content_keys_and_nonscalars() {
        let kept = event_metadata(&map_of(&[
            ("kind", Value::String("vault_credential".into())),
            ("password", Value::String("hunter2".into())),
            ("api_key", Value::String("sk-x".into())),
            ("apikey", Value::String("sk-y".into())),
            ("email", Value::String("a@b.c".into())),
            ("note", Value::String("short".into())),
            ("count", Value::from(3)),
            ("flag", Value::Bool(true)),
            ("nothing", Value::Null),
            ("nested", Value::Object(Map::new())),
            ("list", Value::Array(vec![Value::from(1)])),
        ]));
        assert_eq!(kept.get("kind").and_then(Value::as_str), Some("vault_credential"));
        assert_eq!(kept.get("note").and_then(Value::as_str), Some("short"));
        assert_eq!(kept.get("count").and_then(Value::as_i64), Some(3));
        assert_eq!(kept.get("flag"), Some(&Value::Bool(true)));
        assert_eq!(kept.get("nothing"), Some(&Value::Null));
        for dropped in ["password", "api_key", "apikey", "email", "nested", "list"] {
            assert!(!kept.contains_key(dropped), "{dropped} must be dropped");
        }
    }

    #[test]
    fn metadata_limits_count_utf16_units() {
        // 33 supplementary-plane chars = 66 UTF-16 units: over the 64-unit
        // key limit even though the char count is only 33.
        let astral_key = "\u{1F511}".repeat(33);
        let kept = event_metadata(&map_of(&[
            (&astral_key, Value::String("x".into())),
            ("note", Value::String("\u{1F511}".repeat(150))),
        ]));
        assert!(!kept.contains_key(&astral_key));
        let note = kept.get("note").and_then(Value::as_str).unwrap();
        assert_eq!(crate::text_limits::utf16_len(note), 200);
    }

    #[test]
    fn event_metadata_caps_at_sixteen_and_cuts_strings() {
        let long_key = "k".repeat(65);
        let mut entries: Vec<(String, Value)> = (0..20)
            .map(|i| (format!("key{i:02}"), Value::String("v".repeat(250))))
            .collect();
        entries.push((long_key, Value::String("x".into())));
        let input: Map<String, Value> = entries.into_iter().collect();
        let kept = event_metadata(&input);
        assert_eq!(kept.len(), MAX_METADATA_KEYS);
        for value in kept.values() {
            if let Value::String(s) = value {
                assert_eq!(s.chars().count(), MAX_METADATA_STRING_CHARS);
            }
        }
    }
}
