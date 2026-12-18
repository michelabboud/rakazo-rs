//! Connection scopes, provider locks, and cleanup job
//! shapes (CON-12): TS
//! `packages/adapters/src/integrations/connection-cleanup.ts`
//! (scope key, advisory locks, outcome delays) and
//! `packages/adapter-kit/src/background-jobs.ts` (payloads,
//! keys, attempts). The gate-and-transaction runner lives
//! in `rakazo-db` (the gate does); this module owns the
//! scope vocabulary both sides share.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::PgConnection;

/// How long a connection flow may hold its provider lock
/// inside one transaction (TS `PROVIDER_LOCK_TRANSACTION_MS`).
pub const PROVIDER_LOCK_TRANSACTION_MS: i64 = 60_000;
/// One cleanup attempt's provider budget (TS
/// `CONNECTION_CLEANUP_ATTEMPT_MS`).
pub const CONNECTION_CLEANUP_ATTEMPT_MS: i64 = 45_000;
/// How long a cleanup waits for its scope's slot (TS
/// `CONNECTION_CLEANUP_SLOT_WAIT_MS`).
pub const CONNECTION_CLEANUP_SLOT_WAIT_MS: i64 = 2_000;
/// When the backup job runs if a direct attempt never
/// reports back (TS `CONNECTION_CLEANUP_BACKUP_MS`).
pub const CONNECTION_CLEANUP_BACKUP_MS: i64 =
    CONNECTION_CLEANUP_SLOT_WAIT_MS + CONNECTION_CLEANUP_ATTEMPT_MS + 15_000;
/// When a cleanup that found its scope busy runs again
/// (TS `CONNECTION_CLEANUP_BUSY_RETRY_MS`).
pub const CONNECTION_CLEANUP_BUSY_RETRY_MS: i64 = 15_000;
/// When a cleanup that could not decide runs again (TS
/// `CONNECTION_CLEANUP_UNDECIDED_RETRY_MS`).
pub const CONNECTION_CLEANUP_UNDECIDED_RETRY_MS: i64 = 10 * 60_000;
/// When a cleanup whose connector has no credentials
/// looks again (TS `CONNECTION_CLEANUP_NO_CREDENTIALS_RETRY_MS`).
pub const CONNECTION_CLEANUP_NO_CREDENTIALS_RETRY_MS: i64 = 10 * 60_000;
/// Tries of one cleanup before it is given up (TS
/// `CONNECTION_CLEANUP_MAX_ATTEMPTS`).
pub const CONNECTION_CLEANUP_MAX_ATTEMPTS: i32 = 125;

/// The owner a connection row belongs to (TS
/// `ConnectionOwner`): an organization's rows carry no
/// space or user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionOwner {
    pub space_id: String,
    pub user_id: String,
    pub organization_id: Option<String>,
}

impl ConnectionOwner {
    pub fn personal(space_id: &str, user_id: &str) -> Self {
        Self {
            space_id: space_id.to_string(),
            user_id: user_id.to_string(),
            organization_id: None,
        }
    }

    pub fn shared(space_id: &str, user_id: &str, organization_id: &str) -> Self {
        Self {
            space_id: space_id.to_string(),
            user_id: user_id.to_string(),
            organization_id: Some(organization_id.to_string()),
        }
    }

    /// The owner columns' condition (TS
    /// `connectionOwnerWhere`): an organization's rows are
    /// exactly its id with user and space null.
    pub fn condition_sql(&self) -> &'static str {
        if self.organization_id.is_some() {
            "\"organizationId\" = $1 AND \"userId\" IS NULL AND \"spaceId\" IS NULL"
        } else {
            "\"userId\" = $1 AND \"spaceId\" = $2"
        }
    }

    /// The owner condition's binds, in order.
    pub fn condition_binds(&self) -> Vec<String> {
        match &self.organization_id {
            Some(organization_id) => vec![organization_id.clone()],
            None => vec![self.user_id.clone(), self.space_id.clone()],
        }
    }

    /// The provider comparison for this owner (TS
    /// `connectionProviderWhere`): case-insensitive for an
    /// organization, exact for a person. `index` is the
    /// 1-based placeholder of `provider`.
    pub fn provider_sql(&self, index: usize) -> String {
        if self.organization_id.is_some() {
            format!("provider ILIKE ${index}")
        } else {
            format!("provider = ${index}")
        }
    }
}

/// An owner with the connector and app a flow serializes
/// on (TS `ConnectionScope`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionScope {
    pub space_id: String,
    pub user_id: String,
    pub organization_id: Option<String>,
    pub connector_id: String,
    pub provider: String,
}

impl ConnectionScope {
    pub fn owner(&self) -> ConnectionOwner {
        ConnectionOwner {
            space_id: self.space_id.clone(),
            user_id: self.user_id.clone(),
            organization_id: self.organization_id.clone(),
        }
    }
}

/// The scope one connection flow serializes on (TS
/// `providerScopeKey`). The connector is not part of an
/// organization's key.
pub fn provider_scope_key(owner: &ConnectionOwner, connector_id: &str, provider: &str) -> String {
    match &owner.organization_id {
        Some(organization_id) => {
            format!("organization:{organization_id}|provider:{}", provider.to_lowercase())
        }
        None => format!(
            "space:{}|user:{}|connector:{connector_id}|provider:{provider}",
            owner.space_id, owner.user_id
        ),
    }
}

/// Lock a scope for this transaction (TS
/// `lockProviderConnectionScope`).
pub async fn lock_scope(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
) -> Result<(), sqlx::Error> {
    let key = provider_scope_key(owner, connector_id, provider);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext('connection-provider'), hashtext($1))")
        .bind(key)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

/// Lock a scope without waiting (TS
/// `tryLockProviderConnectionScope`).
pub async fn try_lock_scope(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
) -> Result<bool, sqlx::Error> {
    let key = provider_scope_key(owner, connector_id, provider);
    let locked: bool = sqlx::query_scalar(
        "SELECT pg_try_advisory_xact_lock(hashtext('connection-provider'), hashtext($1))",
    )
    .bind(key)
    .fetch_one(&mut *conn)
    .await?;
    Ok(locked)
}

/// Take a named two-part advisory lock (TS
/// `advisoryLock(tx, name, key)`).
pub async fn advisory_lock2(
    conn: &mut PgConnection,
    name: &str,
    key: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))",
    )
    .bind(name)
    .bind(key)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// How one removal attempt ended (TS
/// `ConnectionCleanupOutcome`). Only `done` lets a backup
/// job go.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanupOutcome {
    Done,
    Busy,
    Undecided,
}

impl CleanupOutcome {
    /// When the backup job of an attempt that could not
    /// finish runs again (TS `connectionCleanupRetryAt`).
    pub fn retry_delay_ms(self) -> Option<i64> {
        match self {
            CleanupOutcome::Busy => Some(CONNECTION_CLEANUP_BUSY_RETRY_MS),
            CleanupOutcome::Undecided => Some(CONNECTION_CLEANUP_UNDECIDED_RETRY_MS),
            CleanupOutcome::Done => None,
        }
    }
}

/// One cleanup job's payload (TS `connection.cleanup` /
/// `connection.organization-cleanup`): an organization in
/// the payload picks the second job name.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionCleanup {
    #[serde(rename = "spaceId")]
    pub space_id: String,
    #[serde(rename = "userId")]
    pub user_id: String,
    #[serde(rename = "organizationId", skip_serializing_if = "Option::is_none", default)]
    pub organization_id: Option<String>,
    #[serde(rename = "connectorId")]
    pub connector_id: String,
    pub provider: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none", default)]
    pub reference: Option<String>,
    /// Hosted sign-in jobs only (TS
    /// `connection.hosted-sign-in-cleanup`).
    #[serde(rename = "connectionId", skip_serializing_if = "Option::is_none", default)]
    pub connection_id: Option<String>,
    #[serde(
        rename = "removeUnreferenced",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub remove_unreferenced: Option<bool>,
    #[serde(
        rename = "legacyIssuedAt",
        skip_serializing_if = "Option::is_none",
        default
    )]
    pub legacy_issued_at: Option<String>,
}

impl ConnectionCleanup {
    pub fn owner(&self) -> ConnectionOwner {
        ConnectionOwner {
            space_id: self.space_id.clone(),
            user_id: self.user_id.clone(),
            organization_id: self.organization_id.clone(),
        }
    }

    pub fn scope(&self) -> ConnectionScope {
        ConnectionScope {
            space_id: self.space_id.clone(),
            user_id: self.user_id.clone(),
            organization_id: self.organization_id.clone(),
            connector_id: self.connector_id.clone(),
            provider: self.provider.clone(),
        }
    }

    /// The log references a cleanup carries (TS
    /// `cleanupReferences`): ids and refs, never keys.
    pub fn references(&self) -> Value {
        let mut refs = json!({
            "spaceId": self.space_id,
            "userId": self.user_id,
            "connectorId": self.connector_id,
            "provider": self.provider,
        });
        if let Some(reference) = &self.reference {
            refs["providerRef"] = json!(reference);
        }
        refs
    }
}

/// The cleanup job's replace key (TS
/// `connectionCleanupJobKey`): the JSON array carries no
/// blanks; an organization picks its own job name.
pub fn cleanup_job_key(payload: &ConnectionCleanup) -> String {
    match &payload.organization_id {
        Some(organization_id) => format!(
            "connection.organization-cleanup:{}",
            json!([organization_id, payload.connector_id, payload.provider, payload.reference])
        ),
        None => format!(
            "connection.cleanup:{}",
            json!([payload.space_id, payload.user_id, payload.connector_id, payload.provider, payload.reference])
        ),
    }
}

/// The hosted sign-in job's replace key (TS
/// `hostedSignInCleanupJob`).
pub fn hosted_sign_in_job_key(connection_id: &str) -> String {
    format!("connection.hosted-sign-in-cleanup:{connection_id}")
}

/// One cleanup job to enqueue (TS `connectionCleanupJob` /
/// `hostedSignInCleanupJob`), in queue-neutral shape; the
/// database crate turns it into its `Job`.
#[derive(Clone, Debug)]
pub struct CleanupJobSpec {
    pub name: String,
    pub payload: ConnectionCleanup,
    pub replace_key: String,
    pub available_at: Option<DateTime<Utc>>,
}

impl CleanupJobSpec {
    /// The backup cleanup job for a payload (no
    /// `availableAt` runs now).
    pub fn cleanup(payload: ConnectionCleanup, available_at: Option<DateTime<Utc>>) -> Self {
        let name = if payload.organization_id.is_some() {
            "connection.organization-cleanup".to_string()
        } else {
            "connection.cleanup".to_string()
        };
        let replace_key = cleanup_job_key(&payload);
        Self {
            name,
            payload,
            replace_key,
            available_at,
        }
    }

    /// The hosted sign-in job for one cancelled row.
    pub fn hosted_sign_in(
        payload: ConnectionCleanup,
        available_at: DateTime<Utc>,
    ) -> Self {
        let connection_id = payload.connection_id.clone().unwrap_or_default();
        Self {
            name: "connection.hosted-sign-in-cleanup".to_string(),
            replace_key: hosted_sign_in_job_key(&connection_id),
            payload,
            available_at: Some(available_at),
        }
    }

    /// The stored payload value (flat, as the Rust queue
    /// writes it; TS's unwrap reads it back unchanged).
    pub fn payload_value(&self) -> Value {
        serde_json::to_value(&self.payload).expect("cleanup payload serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_keys_match_ts_shape() {
        let person = ConnectionOwner::personal("space-1", "user-1");
        assert_eq!(
            provider_scope_key(&person, "composio", "Gmail"),
            "space:space-1|user:user-1|connector:composio|provider:Gmail"
        );
        let shared = ConnectionOwner::shared("space-1", "user-1", "org-9");
        assert_eq!(
            provider_scope_key(&shared, "composio", "Gmail"),
            "organization:org-9|provider:gmail"
        );
    }

    #[test]
    fn job_keys_match_ts_strings() {
        let mut payload = ConnectionCleanup {
            space_id: "s\"1".to_string(),
            user_id: "u-ü".to_string(),
            connector_id: "composio".to_string(),
            provider: "gmail".to_string(),
            reference: None,
            ..Default::default()
        };
        assert_eq!(
            cleanup_job_key(&payload),
            "connection.cleanup:[\"s\\\"1\",\"u-ü\",\"composio\",\"gmail\",null]"
        );
        payload.reference = Some("ref-1".to_string());
        assert_eq!(
            cleanup_job_key(&payload),
            "connection.cleanup:[\"s\\\"1\",\"u-ü\",\"composio\",\"gmail\",\"ref-1\"]"
        );
        payload.organization_id = Some("org-9".to_string());
        assert_eq!(
            cleanup_job_key(&payload),
            "connection.organization-cleanup:[\"org-9\",\"composio\",\"gmail\",\"ref-1\"]"
        );
        assert_eq!(
            hosted_sign_in_job_key("conn-1"),
            "connection.hosted-sign-in-cleanup:conn-1"
        );
        let spec = CleanupJobSpec::cleanup(payload.clone(), None);
        assert_eq!(spec.name, "connection.organization-cleanup");
        assert_eq!(spec.payload_value()["organizationId"], "org-9");
        assert!(spec.payload_value().get("connectionId").is_none());
    }
}
