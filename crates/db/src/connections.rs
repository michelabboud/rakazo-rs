//! Connection rows, scopes, and the provider-lock
//! transaction (CON-12): TS
//! `packages/adapters/src/integrations/connection-cleanup.ts`
//! (owner conditions, `providerLockTransaction`),
//! `apps/api/src/integrations/connection-ownership.ts`
//! (managed-organization reads), and the revoke/cleanup
//! engines in the submodules. The connector-facing
//! removal primitives live in `rakazo-adapters` (this
//! crate already depends on it, so the engine can join
//! them to the gate and the queue).

pub mod begin;
mod begin_rows;
pub mod cleanup_engine;
pub mod lists;
pub mod complete;
pub mod revoke;

use std::future::Future;
use std::time::Duration;

use chrono::NaiveDateTime;
use serde_json::{Value, json};
use sqlx::{ConnectOptions, PgConnection, PgPool, Postgres, Row, Transaction};

use rakazo_adapters::apps::provider::AppError;
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_adapters::apps::registry::ProviderRegistry;
use rakazo_adapters::apps::scope::{
    CleanupJobSpec, ConnectionOwner, PROVIDER_LOCK_TRANSACTION_MS,
};
use rakazo_adapters::apps::settings::IntegrationProviderSettings;

use crate::provider_gate::ProviderGate;
use crate::queue::Job;

/// The integration providers this build has (TS
/// `INTEGRATION_PROVIDER_IDS`): the registry lists them
/// with or without credentials, so an id it does not list
/// is a connector this deployment no longer has.
pub const MANAGED_PROVIDER_IDS: [&str; 3] = ["composio", "pipedream", "digitalocean"];

/// Only organization owners and admins manage shared
/// connections (TS `requireConnectionOrganization`).
pub const FORBIDDEN_ORGANIZATION_MESSAGE: &str =
    "Only organization owners and admins can manage shared connections.";
/// Saved credentials changed under a prepared flow.
pub const CREDENTIALS_CHANGED_MESSAGE: &str = "Integration credentials changed; retry.";
/// A removal whose provider call would start too late.
pub const BUSY_MESSAGE: &str = "Try again in a moment.";

/// How a connection operation failed, in the words the
/// RPC layer maps to its error codes.
#[derive(Debug)]
pub enum ConnectionError {
    Database(sqlx::Error),
    /// The caller is not an owner or admin of the row's
    /// organization (R1/R4).
    ForbiddenOrganization,
    /// Credentials changed since the flow prepared (R7).
    CredentialsChanged,
    /// The row's connector has no credentials (R7).
    NotConfigured(String),
    /// The scope or its budget is taken (R8).
    Busy,
    /// The provider call failed and the transaction
    /// rolled back (R9).
    Provider(AppError),
    /// The caller's lease was lost (X1).
    Lease(crate::leases::LeaseError),
    /// A refused state conflict (B4, B9, C4, O3).
    Conflict(String),
    /// The row is not the caller's to see (TS
    /// `IsolationError`).
    NotFound,
    /// The Space's policy refuses the app (B1, B12, C13).
    ToolNotAllowed(String),
    /// The provider's answer cannot be used (B8, B9).
    ServiceUnavailable(String),
    /// The connector has no credentials configured (C1).
    IntegrationNotConfigured,
    /// The organization label is taken (B6).
    NameTaken,
    /// The app has no usable sign-in setup (B7).
    AuthUnavailable,
}

impl std::fmt::Display for ConnectionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConnectionError::Database(error) => write!(f, "connections database: {error}"),
            ConnectionError::ForbiddenOrganization => {
                f.write_str(FORBIDDEN_ORGANIZATION_MESSAGE)
            }
            ConnectionError::CredentialsChanged => f.write_str(CREDENTIALS_CHANGED_MESSAGE),
            ConnectionError::NotConfigured(connector_id) => {
                write!(f, "Connector {connector_id} is not configured")
            }
            ConnectionError::Busy => f.write_str(BUSY_MESSAGE),
            ConnectionError::Provider(error) => write!(f, "{error}"),
            ConnectionError::Lease(error) => write!(f, "{error}"),
            ConnectionError::Conflict(message) => f.write_str(message),
            ConnectionError::NotFound => f.write_str("Not found"),
            ConnectionError::ToolNotAllowed(message) => f.write_str(message),
            ConnectionError::ServiceUnavailable(message) => f.write_str(message),
            ConnectionError::IntegrationNotConfigured => {
                f.write_str("Integration provider is not configured")
            }
            ConnectionError::NameTaken => f.write_str(
                "A connection with this name already exists in the organization.",
            ),
            ConnectionError::AuthUnavailable => {
                f.write_str("This app needs its own sign-in setup to connect.")
            }
        }
    }
}

impl std::error::Error for ConnectionError {}

impl From<sqlx::Error> for ConnectionError {
    fn from(error: sqlx::Error) -> Self {
        ConnectionError::Database(error)
    }
}

impl From<crate::leases::LeaseError> for ConnectionError {
    fn from(error: crate::leases::LeaseError) -> Self {
        ConnectionError::Lease(error)
    }
}

impl From<rakazo_adapters::apps::cleanup::CleanupError> for ConnectionError {
    fn from(error: rakazo_adapters::apps::cleanup::CleanupError) -> Self {
        match error {
            rakazo_adapters::apps::cleanup::CleanupError::Database(inner) => {
                ConnectionError::Database(inner)
            }
            rakazo_adapters::apps::cleanup::CleanupError::Provider(provider_error) => {
                ConnectionError::Provider(provider_error)
            }
            rakazo_adapters::apps::cleanup::CleanupError::Conflict(message) => {
                ConnectionError::Conflict(message)
            }
        }
    }
}

impl From<AppError> for ConnectionError {
    fn from(error: AppError) -> Self {
        ConnectionError::Provider(error)
    }
}

pub type ConnectionResult<T> = Result<T, ConnectionError>;

/// One `connections` row.
#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub id: String,
    pub space_id: Option<String>,
    pub user_id: Option<String>,
    pub organization_id: Option<String>,
    pub connector_id: String,
    pub provider: String,
    pub display_name: String,
    pub status: String,
    pub secret_id: Option<String>,
    pub provider_ref: Option<String>,
    pub metadata: Value,
    pub created_at: NaiveDateTime,
    pub updated_at: NaiveDateTime,
}

impl ConnectionRow {
    /// Whether the row is active (TS `ACTIVE_STATUSES`).
    pub fn is_active(&self) -> bool {
        ConnectionRow::is_active_status(&self.status)
    }

    pub fn is_active_status(status: &str) -> bool {
        matches!(status, "connected" | "pending" | "error")
    }
}

const ROW_COLUMNS: &str = "id, \"spaceId\", \"userId\", \"organizationId\", \"connectorId\", \
     provider, \"displayName\", status, \"secretId\", \"providerRef\", metadata, \
     \"createdAt\", \"updatedAt\"";

fn row_from(row: &sqlx::postgres::PgRow) -> ConnectionRow {
    ConnectionRow {
        id: row.try_get("id").unwrap_or_default(),
        space_id: row.try_get("spaceId").ok().flatten(),
        user_id: row.try_get("userId").ok().flatten(),
        organization_id: row.try_get("organizationId").ok().flatten(),
        connector_id: row.try_get("connectorId").unwrap_or_default(),
        provider: row.try_get("provider").unwrap_or_default(),
        display_name: row.try_get("displayName").unwrap_or_default(),
        status: row.try_get("status").unwrap_or_default(),
        secret_id: row.try_get("secretId").ok().flatten(),
        provider_ref: row.try_get("providerRef").ok().flatten(),
        metadata: row.try_get("metadata").unwrap_or_else(|_| Value::Object(Default::default())),
        created_at: row
            .try_get("createdAt")
            .unwrap_or_else(|_| NaiveDateTime::default()),
        updated_at: row
            .try_get("updatedAt")
            .unwrap_or_else(|_| NaiveDateTime::default()),
    }
}

/// The dependencies every connection flow shares: the
/// pool, the provider gate, the saved-credentials
/// settings, and the connector registry.
pub struct ConnectionDeps {
    pub pool: PgPool,
    pub gate: ProviderGate,
    pub settings: IntegrationProviderSettings,
    pub registry: ProviderRegistry,
    /// The RLS bypass key the audit appends inside
    /// policy transactions ride (derived from the pool URL).
    pub bypass_key: String,
}

impl ConnectionDeps {
    /// The deployment wiring: saved settings over the
    /// pool, the registry's managed wrappers without
    /// credentials, and the pool's gate.
    pub fn new(pool: PgPool, secret_key: Option<String>) -> Self {
        let settings = IntegrationProviderSettings::new(pool.clone(), secret_key);
        let registry = ProviderRegistry::new(
            MANAGED_PROVIDER_IDS
                .iter()
                .map(|id| settings.wrap(id))
                .collect(),
        )
        .with_default("composio");
        let gate = ProviderGate::for_pool_max(pool.options().get_max_connections());
        let bypass_key = bypass_key_for(&pool);
        Self {
            pool,
            gate,
            settings,
            registry,
            bypass_key,
        }
    }

    /// Explicit parts (tests).
    pub fn with_parts(
        pool: PgPool,
        gate: ProviderGate,
        settings: IntegrationProviderSettings,
        registry: ProviderRegistry,
    ) -> Self {
        let bypass_key = bypass_key_for(&pool);
        Self {
            pool,
            gate,
            settings,
            registry,
            bypass_key,
        }
    }
}

/// Which user's organization a space's shared rows belong
/// to when they may manage them (TS
/// `managedOrganizationId`): the space's organization when
/// the caller is its owner or an admin.
pub async fn managed_organization_id(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
) -> ConnectionResult<Option<String>> {
    let organization_id: Option<String> =
        sqlx::query_scalar("SELECT \"organizationId\" FROM spaces WHERE id = $1")
            .bind(space_id)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    let Some(organization_id) = organization_id else {
        return Ok(None);
    };
    let role = crate::organization_members::role(conn, &organization_id, user_id)
        .await
        .map_err(|error| match error {
            crate::organization_members::OrgError::Database(inner) => {
                ConnectionError::Database(inner)
            }
            other => ConnectionError::Database(sqlx::Error::Configuration(
                format!("organization role read: {other:?}").into(),
            )),
        })?;
    use rakazo_contracts::spaces::OrganizationRole;
    Ok(match role {
        Some(OrganizationRole::Owner) | Some(OrganizationRole::Admin) => {
            Some(organization_id)
        }
        _ => None,
    })
}

/// The organization the actor may manage connections for,
/// or the shared-connections refusal (TS
/// `requireConnectionOrganization`).
pub async fn require_connection_organization(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    expected_id: &str,
) -> ConnectionResult<String> {
    match managed_organization_id(conn, space_id, user_id).await? {
        Some(organization_id) if organization_id == expected_id => Ok(organization_id),
        _ => Err(ConnectionError::ForbiddenOrganization),
    }
}

/// A row of this owner by id (owner condition first).
pub async fn find_owned(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    id: &str,
) -> ConnectionResult<Option<ConnectionRow>> {
    let binds = owner.condition_binds();
    let sql = format!(
        "SELECT {ROW_COLUMNS} FROM connections WHERE {} AND id = ${}",
        owner.condition_sql(),
        binds.len() + 1
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let row = query.bind(id).fetch_optional(&mut *conn).await?;
    Ok(row.as_ref().map(row_from))
}

/// The row a caller may manage by id (TS
/// `findManagedConnection`): their own row of this space,
/// or an organization row of the space's shared
/// organization; an organization row then demands the
/// manager role.
pub async fn find_managed(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    id: &str,
) -> ConnectionResult<Option<ConnectionRow>> {
    let sharing = crate::space_policy::sharing_organization_id(conn, space_id, user_id)
        .await
        .map_err(|error| ConnectionError::Database(queue_sqlx(match error {
            crate::space_policy::SpacePolicyError::Storage(db_error) => db_error,
            other => crate::error::DbError::Message(other.to_string()),
        })))?;
    let row = match &sharing {
        Some(organization_id) => {
            let found: Option<sqlx::postgres::PgRow> = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {ROW_COLUMNS} FROM connections WHERE id = $1 \
                   AND ((\"spaceId\" = $2 AND \"userId\" = $3) OR \"organizationId\" = $4 \
                        AND \"userId\" IS NULL AND \"spaceId\" IS NULL)"
            )))
            .bind(id)
            .bind(space_id)
            .bind(user_id)
            .bind(organization_id)
            .fetch_optional(&mut *conn)
            .await?;
            found
        }
        None => {
            let found: Option<sqlx::postgres::PgRow> = sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {ROW_COLUMNS} FROM connections WHERE id = $1 \
                   AND \"spaceId\" = $2 AND \"userId\" = $3"
            )))
            .bind(id)
            .bind(space_id)
            .bind(user_id)
            .fetch_optional(&mut *conn)
            .await?;
            found
        }
    };
    let Some(row) = row.as_ref().map(row_from) else {
        return Ok(None);
    };
    if let Some(organization_id) = &row.organization_id {
        require_connection_organization(conn, space_id, user_id, organization_id).await?;
    }
    Ok(Some(row))
}

/// The cleanup queue's error as a bare database error.
pub fn queue_sqlx(error: crate::error::DbError) -> sqlx::Error {
    match error {
        crate::error::DbError::Sqlx(inner) => inner,
        other => sqlx::Error::Configuration(
            format!("connection queue: {other}").into(),
        ),
    }
}

/// How a provider-lock transaction failed before its
/// work's own error (ask: `ProviderLockError::Work`).
#[derive(Debug)]
pub enum ProviderLockError<E> {
    /// The gate slot never opened inside the wait.
    Busy,
    /// The transaction ran past its 60 seconds.
    Timeout,
    /// Beginning or committing failed.
    Database(sqlx::Error),
    /// The work refused; the transaction rolled back.
    Work(E),
}

/// One provider-lock transaction's work, borrowing the
/// transaction it runs in.
pub type LockWorkFuture<'a, T, E> =
    std::pin::Pin<Box<dyn Future<Output = Result<T, E>> + Send + 'a>>;

/// A provider-lock transaction (L3): the CON-10 gate with
/// the scope key, then one transaction of at most 60
/// seconds, committed when the work answers `Ok` and
/// rolled back otherwise. With `system_reason` the
/// transaction runs as the system context (the jobs);
/// without it, as the caller's pool transaction. The
/// provider calls inside the work are the named exception
/// to "no network call inside a transaction" (L4): the
/// lock is what keeps one flow from deleting an account
/// another is saving.
pub async fn provider_lock_transaction<F, T, E>(
    gate: &ProviderGate,
    pool: &PgPool,
    key: &str,
    wait: Duration,
    system_reason: Option<&str>,
    work: F,
) -> Result<T, ProviderLockError<E>>
where
    F: Send + for<'p, 'a> FnOnce(&'a mut Transaction<'p, Postgres>) -> LockWorkFuture<'a, T, E>,
{
    let pool = pool.clone();
    let outcome = gate
        .run(key, wait, || async move {
            let tx = match system_reason {
                Some(reason) => {
                    crate::system_tx::begin(
                        &pool,
                        reason,
                        crate::system_tx::Isolation::ReadCommitted,
                    )
                    .await
                }
                None => pool.begin().await,
            };
            let mut tx = match tx {
                Ok(tx) => tx,
                Err(error) => return Err(ProviderLockError::Database(error)),
            };
            let result = {
                let work_future = work(&mut tx);
                tokio::time::timeout(
                    Duration::from_millis(PROVIDER_LOCK_TRANSACTION_MS as u64),
                    work_future,
                )
                .await
            };
            match result {
                Ok(Ok(value)) => match tx.commit().await {
                    Ok(()) => Ok(value),
                    Err(error) => Err(ProviderLockError::Database(error)),
                },
                Ok(Err(error)) => Err(ProviderLockError::Work(error)),
                Err(_elapsed) => Err(ProviderLockError::Timeout),
            }
        })
        .await;
    match outcome {
        Ok(result) => result,
        Err(_busy) => Err(ProviderLockError::Busy),
    }
}

fn bypass_key_for(pool: &PgPool) -> String {
    let url = pool.connect_options().to_url_lossy();
    crate::row_security::rls_bypass_key(Some(url.as_str()))
}

/// Cut a string at `end` UTF-16 units without splitting a
/// surrogate pair (TS `sliceWellFormed`).
fn slice_well_formed(value: &str, end: usize) -> &str {
    let mut units = 0usize;
    let mut byte_idx = value.len();
    for (index, ch) in value.char_indices() {
        let width = ch.len_utf16();
        if units + width > end {
            byte_idx = index;
            break;
        }
        units += width;
        byte_idx = index + ch.len_utf8();
        if units == end {
            break;
        }
    }
    &value[..byte_idx]
}

/// A connection label from a catalog name (TS
/// `connectionLabelFrom`): never blank (the provider's
/// slug stands in) and short enough to leave room for
/// `suffix`, which is kept whole. 80 UTF-16 units in all.
pub fn connection_label_from(name: &str, fallback: &str, suffix: &str) -> String {
    let trimmed = name.trim();
    let base = if trimmed.is_empty() { fallback.trim() } else { trimmed };
    let room = rakazo_contracts::integrations::CONNECTION_LABEL_MAX_LENGTH
        .saturating_sub(suffix.encode_utf16().count());
    format!("{}{}", slice_well_formed(base, room).trim_end(), suffix)
}

/// The wire shape of one connection (TS `connectionDto`).
pub fn connection_dto(row: &ConnectionRow, managed_id: Option<&str>) -> Value {
    let mut dto = json!({
        "id": row.id,
        "connectorId": row.connector_id,
        "provider": row.provider,
        "displayName": row.display_name,
        "status": row.status,
        "capabilities": [],
        "createdAt": iso_utc(row.created_at),
    });
    if let Some(organization_id) = &row.organization_id {
        dto["organization"] = json!(true);
        dto["manageable"] = json!(managed_id == Some(organization_id.as_str()));
    }
    dto
}

fn iso_utc(value: NaiveDateTime) -> String {
    let ms = rakazo_adapters::apps::cleanup::naive_to_unix_ms(value);
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)
        .map(|value| value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// Record a connection's creation as a security event
/// (TS `connectionCreatedEvent` + `recordSecurityEvent`).
pub async fn record_connection_created(
    pool: &PgPool,
    procedure: &str,
    connection_id: &str,
    user_id: &str,
    space_id: &str,
) {
    let metadata: serde_json::Map<String, Value> = serde_json::json!({
        "procedure": procedure,
        "kind": "connection",
        "connectionId": connection_id,
    })
    .as_object()
    .expect("metadata object")
    .clone();
    let caller = crate::security_events::Caller::default();
    let event = crate::security_events::SecurityEvent::new(
        "credential.created",
        &caller,
        &metadata,
    )
    .with_user_space(Some(user_id), Some(space_id));
    crate::security_events::record(pool, &event).await;
}

/// The analytics hook a connected row leaves (CON-11 open
/// point): a no-op until the analytics package lands.
pub fn on_tool_connected(_row: &ConnectionRow) {}

/// Retire an expired hosted attempt while preserving its
/// baseline for cleanup (E1): `pending`, slug ref,
/// readable metadata, end passed, recorded list present,
/// and no new account at the provider. The row becomes
/// `revoked` and its hosted job is written at the end, in
/// this transaction.
pub async fn expire_hosted_sign_in(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector: &dyn rakazo_adapters::apps::provider::AppConnector,
    context: &rakazo_adapters::apps::provider::AppContext,
    row: &ConnectionRow,
) -> ConnectionResult<bool> {
    use rakazo_adapters::apps::cleanup::read_hosted_sign_in;
    if row.status != "pending"
        || row.provider_ref.as_deref() != Some(row.provider.as_str())
    {
        return Ok(false);
    }
    let Some(sign_in) = read_hosted_sign_in(&row.metadata) else {
        return Ok(false);
    };
    let Some(expiry) = sign_in.expires_at_ms else {
        return Ok(false);
    };
    if expiry > chrono::Utc::now().timestamp_millis() {
        return Ok(false);
    }
    let Some(prior) = sign_in.prior_account_ids else {
        return Ok(false);
    };
    let accounts = match connector
        .list_account_ids_before_sign_in(context, &row.provider)
        .await
    {
        Ok(Some(accounts)) => accounts,
        Ok(None) => return Ok(false),
        Err(error) => return Err(ConnectionError::Provider(error)),
    };
    if accounts.iter().any(|id| !prior.contains(id)) {
        return Ok(false);
    }
    sqlx::query(
        "UPDATE connections SET status = 'revoked', \"updatedAt\" = clock_timestamp() \
         WHERE id = $1",
    )
    .bind(&row.id)
    .execute(&mut *conn)
    .await?;
    let payload = rakazo_adapters::apps::scope::ConnectionCleanup {
        space_id: owner.space_id.clone(),
        user_id: owner.user_id.clone(),
        organization_id: owner.organization_id.clone(),
        connector_id: row.connector_id.clone(),
        provider: row.provider.clone(),
        connection_id: Some(row.id.clone()),
        ..Default::default()
    };
    let spec = rakazo_adapters::apps::scope::CleanupJobSpec::hosted_sign_in(
        payload,
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(expiry)
            .unwrap_or_else(chrono::Utc::now),
    );
    crate::queue::PgJobQueue::enqueue_on(conn, &job_from_spec(&spec))
        .await
        .map_err(queue_sqlx)?;
    Ok(true)
}

/// The integrations change signal (B16/C15/R10, TS
/// `publishConnectionChange`): the actor's space, or
/// every space of the organization. Publishing never
/// fails the caller.
pub async fn publish_integrations_change(
    pool: &PgPool,
    actor_space_id: &str,
    organization_id: Option<&str>,
) {
    match organization_id {
        Some(organization_id) => {
            let spaces: Vec<String> =
                sqlx::query_scalar("SELECT id FROM spaces WHERE \"organizationId\" = $1")
                    .bind(organization_id)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default();
            for space_id in spaces {
                crate::space_changes::publish(pool, &space_id, SpaceChangeKind::Integrations)
                    .await;
            }
        }
        None => {
            crate::space_changes::publish(
                pool,
                actor_space_id,
                SpaceChangeKind::Integrations,
            )
            .await;
        }
    }
}

/// The queue job a cleanup spec enqueues.
pub fn job_from_spec(spec: &CleanupJobSpec) -> Job {
    Job {
        name: spec.name.clone(),
        payload: spec.payload_value(),
        queue_name: None,
        available_at: spec.available_at,
        max_attempts: Some(rakazo_adapters::apps::scope::CONNECTION_CLEANUP_MAX_ATTEMPTS),
        replace_key: Some(spec.replace_key.clone()),
    }
}

#[cfg(test)]
mod tests {
    use rakazo_adapters::apps::scope::provider_scope_key;
    use super::*;

    #[test]
    fn managed_ids_are_the_ts_three() {
        assert_eq!(MANAGED_PROVIDER_IDS, ["composio", "pipedream", "digitalocean"]);
        let owner = ConnectionOwner::personal("s", "u");
        assert!(provider_scope_key(&owner, "composio", "gmail").starts_with("space:"));
    }
}
