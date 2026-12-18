//! The cleanup job engine and an organization's
//! connection deletion (CON-12 J3-J10, X1-X4): TS
//! `packages/adapters/src/integrations/connection-cleanup.ts`
//! (`retryConnectionCleanup`, `dropLeftoverAuthorization`)
//! and `apps/api/src/integrations/organization-connection-deletion.ts`
//! (`cleanOrganizationConnections`). The connector calls
//! ride the adapters primitives; the gate, the queue, and
//! the lease live here.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, Postgres, Transaction};

use rakazo_adapters::apps::cleanup::{
    HostedSignInRow, cleanup_context, drop_leftover, drop_unreferenced_accounts,
    read_hosted_sign_in, settle_revoked_hosted_sign_in,
};
use rakazo_adapters::apps::provider::AppConnector;
use rakazo_adapters::apps::scope::{
    CONNECTION_CLEANUP_BACKUP_MS, CONNECTION_CLEANUP_NO_CREDENTIALS_RETRY_MS,
    CONNECTION_CLEANUP_SLOT_WAIT_MS, CleanupJobSpec, CleanupOutcome, ConnectionCleanup,
    ConnectionOwner, provider_scope_key, try_lock_scope,
};
use rakazo_adapters::apps::settings::prepare_managed_for_transaction;

use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ProviderLockError, job_from_spec,
    provider_lock_transaction,
};
use crate::queue::PgJobQueue;

/// How one cleanup attempt could not finish: try again
/// after the asked delay, or an ordinary failure the
/// queue backs off (TS `RetryJobLaterError` vs throw).
#[derive(Debug)]
pub enum CleanupJobError {
    /// Run again no sooner than this (J4/J5/J8, hosted busy).
    RetryLater(Duration),
    /// An ordinary failure; the queue retries it (J9).
    Failed(String),
}

impl std::fmt::Display for CleanupJobError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CleanupJobError::RetryLater(delay) => {
                write!(f, "connection cleanup deferred {}s", delay.as_secs())
            }
            CleanupJobError::Failed(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for CleanupJobError {}

impl From<rakazo_adapters::apps::cleanup::CleanupError> for CleanupJobError {
    fn from(error: rakazo_adapters::apps::cleanup::CleanupError) -> Self {
        CleanupJobError::Failed(error.to_string())
    }
}

impl From<sqlx::Error> for CleanupJobError {
    fn from(error: sqlx::Error) -> Self {
        CleanupJobError::Failed(format!("connection cleanup database: {error}"))
    }
}

/// Run `work` holding the scope's provider lock, or
/// answer `busy` without waiting (D5): another flow may
/// be mid provider call, and waiting it out would pin a
/// pooled connection and leave no time for this call.
async fn while_scope_is_free<F>(
    deps: &ConnectionDeps,
    cleanup: &ConnectionCleanup,
    work: F,
) -> Result<CleanupOutcome, CleanupJobError>
where
    F: Send + 'static + for<'p, 'a> FnOnce(&'a mut Transaction<'p, Postgres>) -> super::LockWorkFuture<'a, CleanupOutcome, rakazo_adapters::apps::cleanup::CleanupError>,
{
    let owner = cleanup.owner();
    let key = provider_scope_key(&owner, &cleanup.connector_id, &cleanup.provider);
    let outcome = provider_lock_transaction(
        &deps.gate,
        &deps.pool,
        &key,
        Duration::from_millis(CONNECTION_CLEANUP_SLOT_WAIT_MS as u64),
        Some("connection cleanup"),
        move |tx| {
            let owner = owner.clone();
            let cleanup = cleanup.clone();
            let work = work;
            Box::pin(async move {
                let conn: &mut PgConnection = tx;
                if !try_lock_scope(conn, &owner, &cleanup.connector_id, &cleanup.provider).await? {
                    return Ok(CleanupOutcome::Busy);
                }
                work(tx).await
            })
        },
    )
    .await;
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(ProviderLockError::Busy) => Ok(CleanupOutcome::Busy),
        Err(ProviderLockError::Timeout) => Err(CleanupJobError::Failed(
            "connection cleanup provider-lock transaction timed out".to_string(),
        )),
        Err(ProviderLockError::Database(error)) => Err(CleanupJobError::from(error)),
        Err(ProviderLockError::Work(error)) => Err(CleanupJobError::from(error)),
    }
}

/// The direct attempt at a removal (D5): under the
/// scope's lock, exactly as the backup job makes it. A
/// finished removal of one authorization deletes its
/// backup job in the same transaction; an unreferenced
/// cleanup's shared job is left to find nothing.
pub async fn drop_leftover_authorization(
    deps: &ConnectionDeps,
    connector: Arc<dyn AppConnector>,
    leftover: &ConnectionCleanup,
    operation_id: &str,
) -> Result<CleanupOutcome, CleanupJobError> {
    let owner = leftover.owner();
    let cleanup = leftover.clone();
    let operation_id = operation_id.to_string();
    let connector = connector.clone();
    while_scope_is_free(deps, leftover, move |tx| {
        let connector = connector.clone();
        let cleanup = cleanup.clone();
        let operation_id = operation_id.clone();
        let owner = owner.clone();
        Box::pin(async move {
            let conn: &mut PgConnection = tx;
            let context = cleanup_context(&owner, &operation_id);
            let outcome = drop_leftover(conn, connector.as_ref(), &cleanup, &context).await?;
            if outcome == CleanupOutcome::Done && cleanup.reference.is_some() {
                let key = rakazo_adapters::apps::scope::cleanup_job_key(&cleanup);
                PgJobQueue::cancel_in(tx, &key)
                    .await
                    .map_err(super::queue_sqlx)
                    .map_err(rakazo_adapters::apps::cleanup::CleanupError::Database)?;
            }
            Ok(outcome)
        })
    })
    .await
}

/// The backup cleanup job's one attempt (J3-J8). It
/// finishes only when the removal happened or nothing is
/// left to remove; `busy` reschedules under its own key
/// (the worker replaces the claimed job) and hosted busy
/// asks for a plain retry.
pub async fn retry_connection_cleanup(
    deps: &ConnectionDeps,
    payload: &ConnectionCleanup,
    cancel_backup: bool,
) -> Result<CleanupOutcome, CleanupJobError> {
    let Some(configured) = deps.registry.managed(&payload.connector_id) else {
        // J3: an id the registry does not list is a
        // connector this deployment no longer has.
        tracing::error!(
            "connection cleanup abandoned: this deployment has no such connector; \
             remove the authorization at the provider by hand {references}",
            references = payload.references()
        );
        return Ok(CleanupOutcome::Done);
    };
    // J4: credentials missing now may be saved again.
    let resolved = deps
        .settings
        .resolve(&payload.connector_id)
        .await
        .map_err(CleanupJobError::Failed)?;
    if resolved.is_none() {
        return Err(CleanupJobError::RetryLater(Duration::from_millis(
            CONNECTION_CLEANUP_NO_CREDENTIALS_RETRY_MS as u64,
        )));
    }
    let prepared = prepare_managed_for_transaction(&configured, &deps.pool)
        .await
        .map_err(|error| CleanupJobError::Failed(error.to_string()))?;
    let connector = prepared.connector.clone();
    // J5: a legacy hosted link settles only after its lifetime.
    if let (Some(issued), Some(lifetime)) = (
        &payload.legacy_issued_at,
        connector.legacy_sign_in_lifetime_ms(),
    ) {
        let issued_ms = parse_iso_ms(issued).unwrap_or(0);
        let remaining_ms = issued_ms + lifetime as i64 - Utc::now().timestamp_millis();
        if remaining_ms > 0 {
            return Err(CleanupJobError::RetryLater(Duration::from_millis(
                remaining_ms as u64,
            )));
        }
    }
    let owner = payload.owner();
    let payload = payload.clone();
    let inner_payload = payload.clone();
    let outcome = while_scope_is_free(deps, &payload, move |tx| {
        let connector = connector.clone();
        let payload = inner_payload.clone();
        let owner = owner.clone();
        let recheck = prepared.recheck.clone();
        Box::pin(async move {
            let conn: &mut PgConnection = tx;
            if !recheck(conn).await {
                return Ok(CleanupOutcome::Busy);
            }
            let context = cleanup_context(&owner, "connection.cleanup");
            if payload.remove_unreferenced == Some(true) {
                return drop_unreferenced_accounts(
                    conn,
                    connector.as_ref(),
                    &payload.scope(),
                    &context,
                )
                .await;
            }
            if let Some(connection_id) = &payload.connection_id {
                let row = find_revoked_hosted_row(conn, &owner, &payload, connection_id).await?;
                if let Some(row) = row {
                    settle_revoked_hosted_sign_in(conn, connector.as_ref(), &row, &context)
                        .await?;
                }
                return Ok(CleanupOutcome::Done);
            }
            let result = drop_leftover(conn, connector.as_ref(), &payload, &context).await?;
            if result == CleanupOutcome::Done && cancel_backup {
                let key = rakazo_adapters::apps::scope::cleanup_job_key(&payload);
                PgJobQueue::cancel_in(tx, &key)
                    .await
                    .map_err(super::queue_sqlx)
                    .map_err(rakazo_adapters::apps::cleanup::CleanupError::Database)?;
            }
            Ok(result)
        })
    })
    .await?;
    match outcome {
        CleanupOutcome::Undecided => Err(CleanupJobError::RetryLater(Duration::from_millis(
            rakazo_adapters::apps::scope::CONNECTION_CLEANUP_UNDECIDED_RETRY_MS as u64,
        ))),
        other => Ok(other),
    }
}

/// The revoked hosted row a hosted job settles (J6): this
/// owner, connector, and app, still revoked.
async fn find_revoked_hosted_row(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    payload: &ConnectionCleanup,
    connection_id: &str,
) -> Result<Option<HostedSignInRow>, rakazo_adapters::apps::cleanup::CleanupError> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 3;
    let sql = format!(
        "SELECT id, provider, \"providerRef\", metadata, \"updatedAt\", \"connectorId\" \
         FROM connections WHERE {} AND id = ${} AND \"connectorId\" = ${} AND {} \
           AND status = 'revoked'",
        owner.condition_sql(),
        binds.len() + 1,
        binds.len() + 2,
        owner.provider_sql(provider_index),
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let row = query
        .bind(connection_id)
        .bind(&payload.connector_id)
        .bind(&payload.provider)
        .fetch_optional(&mut *conn)
        .await?;
    use sqlx::Row;
    Ok(row.as_ref().map(|row| HostedSignInRow {
        id: row.try_get("id").unwrap_or_default(),
        provider: row.try_get("provider").unwrap_or_default(),
        provider_ref: row.try_get("providerRef").ok().flatten(),
        metadata: row
            .try_get("metadata")
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default())),
        updated_at: row
            .try_get("updatedAt")
            .unwrap_or_else(|_| chrono::NaiveDateTime::default()),
        connector_id: row.try_get("connectorId").unwrap_or_default(),
    }))
}

fn parse_iso_ms(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.fZ")
                .ok()
                .map(rakazo_adapters::apps::cleanup::naive_to_unix_ms)
        })
}

fn iso_ms(ms: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ms)
        .map(|value| value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

/// Remove a deleted organization's authorizations
/// (X1-X4): every app with a reference, one after the
/// other under its scope lock and the caller's lease;
/// hosted links settle after their end, everything else
/// gets its backup job plus one immediate attempt, and
/// every row of the app ends revoked in the transaction.
/// Failures of one immediate attempt enqueue its job for
/// now and never stop the deletion.
pub async fn clean_organization_connections(
    deps: &ConnectionDeps,
    owner: &ConnectionOwner,
    lease: &crate::leases::HeldLease,
) -> ConnectionResult<()> {
    use sqlx::Row;
    let organization_id = owner
        .organization_id
        .clone()
        .expect("organization connections need an organization owner");
    let mut conn = deps.pool.acquire().await?;
    let provider_rows: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT provider FROM connections \
         WHERE \"organizationId\" = $1 AND \"providerRef\" IS NOT NULL",
    )
    .bind(&organization_id)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let mut providers: Vec<String> = Vec::new();
    for provider in provider_rows {
        let lowered = provider.to_lowercase();
        if !providers.contains(&lowered) {
            providers.push(lowered);
        }
    }
    let queue = PgJobQueue::new(deps.pool.clone());
    for provider in &providers {
        lease.assert_live().map_err(ConnectionError::Lease)?;
        let key = provider_scope_key(owner, "", provider);
        let owner = owner.clone();
        let organization_id = organization_id.clone();
        let provider_name = provider.clone();
        let lease_inner = lease.clone();
        let immediate = provider_lock_transaction(
            &deps.gate,
            &deps.pool,
            &key,
            Duration::from_secs(60),
            Some("clean organization connections"),
            move |tx| Box::pin(async move {
                let conn: &mut PgConnection = tx;
                rakazo_adapters::apps::scope::lock_scope(conn, &owner, "", &provider_name).await?;
                crate::leases::assert_held(conn, &lease_inner)
                    .await
                    .map_err(ConnectionError::Lease)?;
                let rows = sqlx::query(
                    "SELECT id, provider, \"providerRef\", status, metadata, \"updatedAt\", \
                            \"connectorId\" FROM connections \
                     WHERE \"organizationId\" = $1 AND provider ILIKE $2 \
                       AND \"providerRef\" IS NOT NULL",
                )
                .bind(&organization_id)
                .bind(&provider_name)
                .fetch_all(&mut *conn)
                .await?;
let mut immediate: Vec<ConnectionCleanup> = Vec::new();
                let mut specs: Vec<CleanupJobSpec> = Vec::new();
                for row in &rows {
                    let provider_ref: Option<String> =
                        row.try_get("providerRef").ok().flatten();
                    let Some(provider_ref) = provider_ref else {
                        continue;
                    };
                    let row_provider: String = row.try_get("provider").unwrap_or_default();
                    let row_connector: String = row.try_get("connectorId").unwrap_or_default();
                    let row_status: String = row.try_get("status").unwrap_or_default();
                    let row_id: String = row.try_get("id").unwrap_or_default();
                    let hosted = provider_ref == row_provider;
                    let base = ConnectionCleanup {
                        space_id: owner.space_id.clone(),
                        user_id: owner.user_id.clone(),
                        organization_id: Some(organization_id.clone()),
                        connector_id: row_connector,
                        provider: row_provider.clone(),
                        reference: None,
                        connection_id: None,
                        remove_unreferenced: None,
                        legacy_issued_at: None,
                    };
                    if hosted && row_status != "connected" {
                        let metadata: serde_json::Value = row
                            .try_get("metadata")
                            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));
                        let Some(sign_in) = read_hosted_sign_in(&metadata) else {
                            continue;
                        };
                        let updated_at: chrono::NaiveDateTime = row
                            .try_get("updatedAt")
                            .unwrap_or_else(|_| chrono::NaiveDateTime::default());
                        let mut payload = base;
                        payload.connection_id = Some(row_id);
                        payload.remove_unreferenced = Some(true);
                        let (available_at, legacy) = match sign_in.expires_at_ms {
                            Some(expiry) => (
                                DateTime::<Utc>::from_timestamp_millis(expiry)
                                    .unwrap_or_else(Utc::now),
                                None,
                            ),
                            None => (
                                Utc::now(),
                                Some(iso_ms(
                                    rakazo_adapters::apps::cleanup::naive_to_unix_ms(updated_at),
                                )),
                            ),
                        };
                        payload.legacy_issued_at = legacy;
                        specs.push(CleanupJobSpec::hosted_sign_in(payload, available_at));
                    } else {
                        let mut cleanup = base;
                        if !hosted {
                            cleanup.reference = Some(provider_ref);
                        }
                        specs.push(CleanupJobSpec::cleanup(
                            cleanup.clone(),
                            Some(
                                Utc::now()
                                    + chrono::Duration::milliseconds(CONNECTION_CLEANUP_BACKUP_MS),
                            ),
                        ));
                        immediate.push(cleanup);
                    }
                }
                for spec in &specs {
                    PgJobQueue::enqueue_in(tx, &job_from_spec(spec))
                        .await
                        .map_err(super::queue_sqlx)?;
                }
                let conn: &mut PgConnection = tx;
                sqlx::query(
                    "UPDATE connections SET status = 'revoked', \
                            \"updatedAt\" = clock_timestamp() \
                     WHERE \"organizationId\" = $1 AND provider ILIKE $2 \
                       AND status <> 'revoked'",
                )
                .bind(&organization_id)
                .bind(&provider_name)
                .execute(&mut *conn)
                .await?;
                Ok(immediate)
            }),
        )
        .await
        .map_err(|error| match error {
            ProviderLockError::Work(error) => error,
            ProviderLockError::Busy => ConnectionError::Busy,
            ProviderLockError::Timeout => ConnectionError::Busy,
            ProviderLockError::Database(error) => ConnectionError::Database(error),
        })?;
        for cleanup in immediate {
            lease.assert_live().map_err(ConnectionError::Lease)?;
            match retry_connection_cleanup(deps, &cleanup, true).await {
                Ok(CleanupOutcome::Busy) => {
                    let spec = CleanupJobSpec::cleanup(
                        cleanup,
                        Some(Utc::now() + chrono::Duration::seconds(15)),
                    );
                    queue
                        .enqueue(&job_from_spec(&spec))
                        .await
                        .map_err(super::queue_sqlx)?;
                }
                Ok(_) => {}
                Err(error) => {
                    let spec = CleanupJobSpec::cleanup(cleanup, None);
                    if let Err(enqueue_error) = queue.enqueue(&job_from_spec(&spec)).await {
                        tracing::warn!(error = %enqueue_error, "organization connection cleanup job not enqueued");
                    }
                    tracing::warn!(error = %error, "immediate organization connection cleanup failed; its job will retry");
                }
            }
        }
    }
    Ok(())
}
