//! `connections/revoke` (CON-12 R1-R10): TS
//! `revokeConnection` in
//! `apps/api/src/integrations/connection-flows.ts`. The
//! row is marked revoked and its authorization removed in
//! one provider-lock transaction: a clear failure rolls
//! the row back, an unclear one leaves it revoked with
//! its cleanup job written in the same transaction. The
//! caller publishes the integrations change (R10).

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use sqlx::PgConnection;

use rakazo_adapters::apps::cleanup::{
    CleanupError, authorization_in_use, cleanup_context, read_hosted_sign_in,
};
use rakazo_adapters::apps::provider::{AppConnector, AppError, revoke_failure_restores};
use rakazo_adapters::apps::scope::{
    CleanupJobSpec, ConnectionCleanup, ConnectionOwner, ConnectionScope, lock_scope,
    provider_scope_key,
};
use rakazo_adapters::apps::settings::prepare_managed_for_transaction;

use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ConnectionRow, ProviderLockError,
    find_managed, find_owned, job_from_spec, provider_lock_transaction,
    require_connection_organization,
};
use crate::queue::PgJobQueue;

/// The provider call ends this long into its transaction,
/// leaving time to commit (TS `REVOKE_CALL_ENDS_BY_MS`).
const REVOKE_CALL_ENDS_BY_MS: i64 = 45_000;
/// Less than this left and the call is not started (TS
/// `MIN_REVOKE_CALL_MS`).
const MIN_REVOKE_CALL_MS: i64 = 10_000;

/// What a revoke committed (R3/R9/R10).
#[derive(Debug)]
pub struct RevokeOutcome {
    /// The remote ending was unclear: the row stays
    /// revoked, its cleanup job is written, and the
    /// caller sees this error after publishing (R9).
    pub uncertain: Option<AppError>,
    /// A row was found (the publish happens only then).
    pub had_snapshot: bool,
    /// The organization the row belongs to, when shared.
    pub organization_id: Option<String>,
}

/// Revoke one connection (R1-R9). The connector is
/// prepared before the transaction, only for an active
/// row (R2).
pub async fn revoke_connection(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connection_id: &str,
) -> ConnectionResult<RevokeOutcome> {
    // R1: the snapshot, with its manager-role demand.
    let snapshot = {
        let mut conn = deps.pool.acquire().await?;
        find_managed(&mut conn, actor_space_id, actor_user_id, connection_id).await?
    };
    let organization_id = snapshot.as_ref().and_then(|row| row.organization_id.clone());
    let owner = ConnectionOwner {
        space_id: actor_space_id.to_string(),
        user_id: actor_user_id.to_string(),
        organization_id: organization_id.clone(),
    };
    // R2: prepare before the transaction.
    let active = snapshot.as_ref().is_some_and(ConnectionRow::is_active);
    let prepared = match (&snapshot, active) {
        (Some(row), true) => match deps.registry.managed(&row.connector_id) {
            Some(configured) => Some(
                prepare_managed_for_transaction(&configured, &deps.pool)
                    .await
                    .map_err(ConnectionError::Provider)?,
            ),
            None => None,
        },
        _ => None,
    };
    let connector_ready = match &snapshot {
        Some(row) if active => deps
            .settings
            .resolve(&row.connector_id)
            .await
            .map(|resolved| resolved.is_some())
            .unwrap_or(false),
        _ => false,
    };
    let snapshot_connector = snapshot.as_ref().map(|row| row.connector_id.clone());
    let snapshot_provider = snapshot.as_ref().map(|row| row.provider.clone());
    let had_snapshot = snapshot.is_some();
    // The snapshot owns the scope key; without a row the
    // transaction is a quick read under its own key.
    let key = match &snapshot {
        Some(row) => provider_scope_key(&owner, &row.connector_id, &row.provider),
        None => format!("connection:{connection_id}"),
    };
    let connection_id_owned = connection_id.to_string();
    let actor_space_owned = actor_space_id.to_string();
    let actor_user_owned = actor_user_id.to_string();
    let outcome = provider_lock_transaction(
        &deps.gate,
        &deps.pool,
        &key,
        Duration::from_secs(60),
        None,
        move |tx| {
            let owner = owner.clone();
            let connection_id = connection_id_owned.clone();
            let actor_space = actor_space_owned.clone();
            let actor_user = actor_user_owned.clone();
            let snapshot_connector = snapshot_connector.clone();
            let snapshot_provider = snapshot_provider.clone();
            let organization_id = organization_id.clone();
            let prepared_connector: Option<Arc<dyn AppConnector>> =
                prepared.as_ref().map(|prepared| prepared.connector.clone());
            let recheck = prepared.as_ref().map(|prepared| prepared.recheck.clone());
            Box::pin(async move {
                let started = Instant::now();
                let conn: &mut PgConnection = tx;
                // R4: an organization's scope locks before
                // the row reads again.
                if had_snapshot
                    && organization_id.is_some()
                    && let (Some(connector_id), Some(provider)) =
                        (&snapshot_connector, &snapshot_provider)
                {
                    lock_scope(conn, &owner, connector_id, provider).await?;
                }
                let Some(row) = find_owned(conn, &owner, &connection_id).await? else {
                    return Ok(RevokeOutcome {
                        uncertain: None,
                        had_snapshot,
                        organization_id: organization_id.clone(),
                    });
                };
                if organization_id.is_some() {
                    require_connection_organization(
                        conn,
                        &actor_space,
                        &actor_user,
                        organization_id.as_deref().expect("organization row"),
                    )
                    .await?;
                }
                // R4: lock the row (organization) or every
                // active row of the scope (person).
                if organization_id.is_some() {
                    sqlx::query(
                        "SELECT id FROM connections WHERE \"organizationId\" = $1 AND id = $2 \
                         FOR UPDATE",
                    )
                    .bind(organization_id.as_deref().expect("organization row"))
                    .bind(&row.id)
                    .execute(&mut *conn)
                    .await?;
                } else {
                    lock_scope(conn, &owner, &row.connector_id, &row.provider).await?;
                    sqlx::query(
                        "SELECT id FROM connections WHERE \"spaceId\" = $1 AND \"userId\" = $2 \
                           AND \"connectorId\" = $3 AND provider = $4 \
                           AND status IN ('connected', 'pending', 'error') FOR UPDATE",
                    )
                    .bind(&actor_space)
                    .bind(&actor_user)
                    .bind(&row.connector_id)
                    .bind(&row.provider)
                    .execute(&mut *conn)
                    .await?;
                }
                let owned_binds = owner.condition_binds();
                let updated_sql = format!(
                    "UPDATE connections SET status = 'revoked', \
                            \"updatedAt\" = clock_timestamp() \
                     WHERE {} AND id = ${} \
                       AND status IN ('connected', 'pending', 'error')",
                    owner.condition_sql(),
                    owned_binds.len() + 1
                );
                let mut updated_query = sqlx::query(sqlx::AssertSqlSafe(updated_sql));
                for bind in &owned_binds {
                    updated_query = updated_query.bind(bind);
                }
                let updated = updated_query.bind(&row.id).execute(&mut *conn).await?;
                if updated.rows_affected() == 0 {
                    return Ok(RevokeOutcome {
                        uncertain: None,
                        had_snapshot,
                        organization_id: organization_id.clone(),
                    });
                }
                // R5: an organization's pending hosted
                // link settles after its end, by job.
                if organization_id.is_some()
                    && row.status == "pending"
                    && (row.provider_ref.is_none()
                        || row.provider_ref.as_deref() == Some(row.provider.as_str()))
                {
                    let Some(sign_in) = read_hosted_sign_in(&row.metadata) else {
                        return Ok(RevokeOutcome {
                            uncertain: None,
                            had_snapshot,
                            organization_id: organization_id.clone(),
                        });
                    };
                    if sign_in.prior_account_ids.is_some()
                        && let Some(expiry) = sign_in.expires_at_ms
                    {
                        let payload = ConnectionCleanup {
                            space_id: owner.space_id.clone(),
                            user_id: owner.user_id.clone(),
                            organization_id: organization_id.clone(),
                            connector_id: row.connector_id.clone(),
                            provider: row.provider.clone(),
                            reference: None,
                            connection_id: Some(row.id.clone()),
                            remove_unreferenced: None,
                            legacy_issued_at: None,
                        };
                        let spec = CleanupJobSpec::hosted_sign_in(
                            payload,
                            chrono::DateTime::<Utc>::from_timestamp_millis(expiry)
                                .unwrap_or_else(Utc::now),
                        );
                        PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                            .await
                            .map_err(super::queue_sqlx)?;
                        return Ok(RevokeOutcome {
                            uncertain: None,
                            had_snapshot,
                            organization_id: organization_id.clone(),
                        });
                    }
                    if prepared_connector
                        .as_ref()
                        .is_some_and(|connector| connector.traits().before_sign_in)
                    {
                        return Ok(RevokeOutcome {
                            uncertain: None,
                            had_snapshot,
                            organization_id: organization_id.clone(),
                        });
                    }
                }
                // R6: a slug still carrying siblings, or an
                // account another row saved, only lets go.
                let remaining = remaining_siblings(conn, &owner, &row).await?;
                let connection_ref = row.provider_ref.clone().unwrap_or_else(|| row.provider.clone());
                let account_specific =
                    row.provider_ref.as_deref().is_some_and(|reference| reference != row.provider);
                if !account_specific && remaining > 0 {
                    return Ok(RevokeOutcome {
                        uncertain: None,
                        had_snapshot,
                        organization_id: organization_id.clone(),
                    });
                }
                let scope = ConnectionScope {
                    space_id: owner.space_id.clone(),
                    user_id: owner.user_id.clone(),
                    organization_id: organization_id.clone(),
                    connector_id: row.connector_id.clone(),
                    provider: row.provider.clone(),
                };
                if account_specific
                    && authorization_in_use(conn, &scope, &connection_ref)
                        .await
                        .map_err(|error| match error {
                            CleanupError::Database(inner) => ConnectionError::Database(inner),
                            other => ConnectionError::Database(sqlx::Error::Configuration(
                                format!("authorization lookup: {other}").into(),
                            )),
                        })?
                {
                    return Ok(RevokeOutcome {
                        uncertain: None,
                        had_snapshot,
                        organization_id: organization_id.clone(),
                    });
                }
                // R7: the prepared flow must still be the
                // row's connector with the same credentials.
                let recheck_ok = match &recheck {
                    Some(recheck) => recheck(conn).await,
                    None => true,
                };
                if !active
                    || snapshot_connector.as_deref() != Some(row.connector_id.as_str())
                    || snapshot_provider.as_deref() != Some(row.provider.as_str())
                    || !recheck_ok
                {
                    return Err(ConnectionError::CredentialsChanged);
                }
                let Some(connector) = &prepared_connector else {
                    return Err(ConnectionError::NotConfigured(row.connector_id.clone()));
                };
                if !connector_ready {
                    return Err(ConnectionError::NotConfigured(row.connector_id.clone()));
                }
                // R8: the call ends 45 s into the
                // transaction; under 10 s left is busy.
                let call_ms = REVOKE_CALL_ENDS_BY_MS - started.elapsed().as_millis() as i64;
                if call_ms < MIN_REVOKE_CALL_MS {
                    return Err(ConnectionError::Busy);
                }
                let mut context = cleanup_context(&owner, "connections.revoke");
                context.deadline =
                    Some(Instant::now() + Duration::from_millis(call_ms as u64));
                match connector
                    .revoke_ref(&context, &row.provider, &connection_ref)
                    .await
                {
                    Ok(()) => Ok(RevokeOutcome {
                        uncertain: None,
                        had_snapshot,
                        organization_id: organization_id.clone(),
                    }),
                    Err(error) => {
                        // R9: a clear failure (or a
                        // provider-wide one) rolls the row
                        // back by refusing the transaction.
                        if !account_specific || revoke_failure_restores(&error) {
                            return Err(ConnectionError::Provider(error));
                        }
                        let mut payload = ConnectionCleanup {
                            space_id: owner.space_id.clone(),
                            user_id: owner.user_id.clone(),
                            organization_id: organization_id.clone(),
                            connector_id: row.connector_id.clone(),
                            provider: row.provider.clone(),
                            reference: None,
                            connection_id: None,
                            remove_unreferenced: None,
                            legacy_issued_at: None,
                        };
                        payload.reference = Some(connection_ref);
                        let spec = CleanupJobSpec::cleanup(payload, None);
                        PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                            .await
                            .map_err(super::queue_sqlx)?;
                        tracing::warn!(
                            connection_id = %row.id,
                            connector_id = %row.connector_id,
                            error = %error,
                            "connections.revoke remote outcome uncertain; leaving local revoked"
                        );
                        Ok(RevokeOutcome {
                            uncertain: Some(error),
                            had_snapshot,
                            organization_id: organization_id.clone(),
                        })
                    }
                }
            })
        },
    )
    .await;
    match outcome {
        Ok(outcome) => Ok(outcome),
        Err(ProviderLockError::Work(error)) => Err(error),
        Err(ProviderLockError::Busy | ProviderLockError::Timeout) => {
            Err(ConnectionError::Busy)
        }
        Err(ProviderLockError::Database(error)) => Err(ConnectionError::Database(error)),
    }
}

/// Active siblings still owning the app (R6): connected
/// or pending rows, plus error rows carrying a ref.
async fn remaining_siblings(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    row: &ConnectionRow,
) -> ConnectionResult<i64> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let sql = format!(
        "SELECT count(*) FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
           AND (status IN ('connected', 'pending') \
                OR (status = 'error' AND \"providerRef\" IS NOT NULL))",
        owner.condition_sql(),
        binds.len() + 1,
        owner.provider_sql(provider_index),
    );
    let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    Ok(query
        .bind(&row.connector_id)
        .bind(&row.provider)
        .fetch_one(&mut *conn)
        .await?)
}
