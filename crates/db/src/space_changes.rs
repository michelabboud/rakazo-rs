//! TS source: ~/projects/rakazo/packages/db/src/spaces/space-changes.ts
//! (`publishSpaceChange` and the scope constants).
//!
//! One `pg_notify` per signal: topic `space-changes:<scope>`, payload
//! the change kind's name. A failed signal is logged and never fails
//! the caller; apps catch up when their stream reopens. Callers publish
//! after the change commits, on the pool, never inside a transaction.
//! Unlike TS there is no background retry here: one attempt bounded by
//! the pool checkout timeout (MEM-1 P23).

use rakazo_contracts::spaces::SpaceChangeKind;
use sqlx::PgPool;

/// Scope naming the deployment's model connections.
pub const DEPLOYMENT_MODEL_SCOPE: &str = "deployment:model";

/// Scope for one person's page signals.
pub fn pages_scope(user_id: &str) -> String {
    format!("pages:{user_id}")
}

/// Scope for one person's vault signals.
pub fn vault_scope(user_id: &str) -> String {
    format!("vault:{user_id}")
}

/// Scope for one person's account-preference signals.
pub fn preferences_scope(user_id: &str) -> String {
    format!("preferences:{user_id}")
}

fn envelope(scope: &str, kind: SpaceChangeKind) -> String {
    let payload = serde_json::value::to_value(kind)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default();
    serde_json::json!({
        "topic": format!("space-changes:{scope}"),
        "payload": payload,
    })
    .to_string()
}

/// Publish one space-change signal to `scope`. Never fails the caller.
pub async fn publish(pool: &PgPool, scope: &str, kind: SpaceChangeKind) {
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(envelope(scope, kind))
        .execute(pool);
    match tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            tracing::warn!(class = "notification", error = %error, "space change signal not published");
        }
        Err(_elapsed) => {
            tracing::warn!(
                class = "notification",
                timeout_secs = crate::error::CHECKOUT_TIMEOUT.as_secs(),
                "space change signal not published"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_for_pins() {
        let envelope: serde_json::Value =
            serde_json::from_str(&envelope("space-1", SpaceChangeKind::Pins))
                .expect("envelope is JSON");
        assert_eq!(envelope["topic"], "space-changes:space-1");
        assert_eq!(envelope["payload"], "pins");
    }

    #[test]
    fn envelope_uses_the_bare_kind_name() {
        let envelope: serde_json::Value =
            serde_json::from_str(&envelope("s", SpaceChangeKind::ComputerUpdates))
                .expect("envelope is JSON");
        assert_eq!(envelope["payload"], "computerUpdates");
    }

    #[test]
    fn scopes() {
        assert_eq!(pages_scope("u1"), "pages:u1");
        assert_eq!(vault_scope("u1"), "vault:u1");
        assert_eq!(preferences_scope("u1"), "preferences:u1");
        assert_eq!(DEPLOYMENT_MODEL_SCOPE, "deployment:model");
    }
}
