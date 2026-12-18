//! Finishing a connection sign-in (CON-11 C1-C15, D1)
//! and organization reconnect (O2-O5): TS
//! `completeConnection` and
//! `reconnectOrganizationConnection` in
//! `apps/api/src/integrations/connection-complete.ts`.
//! Clients poll this procedure, so waiting is an answer,
//! not an error: the row comes back as it is.

use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use sqlx::PgConnection;

use rakazo_adapters::apps::cleanup::{
    cleanup_context, drop_leftover, read_hosted_sign_in,
};
use rakazo_adapters::apps::identity::{DuplicateOutcome, find_duplicate_account};
use rakazo_adapters::apps::provider::{AppConnector, synthetic_account};
use rakazo_adapters::apps::scope::{
    CleanupJobSpec, CleanupOutcome, ConnectionCleanup, ConnectionOwner, ConnectionScope,
    provider_scope_key, try_lock_scope,
};
use rakazo_contracts::spaces::{SpaceToolKind, space_tool_key};

use super::begin::{BeginOutcome, BeginRequest, PENDING_SIGN_IN_MESSAGE, begin_connection};
use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ConnectionRow, ProviderLockError,
    expire_hosted_sign_in, find_managed, find_owned, job_from_spec, on_tool_connected,
    provider_lock_transaction, record_connection_created, require_connection_organization,
};
use crate::queue::PgJobQueue;

/// How long a poll waits for the slot before reporting
/// the row as is (C3).
const COMPLETE_POLL_SLOT_WAIT_MS: u64 = 2_000;

#[derive(Clone, Default)]
struct CompleteFlags {
    connected_now: bool,
    duplicate_found: bool,
    expired_now: bool,
    refused_message: Option<String>,
}

fn settling(row: &ConnectionRow, organization_id: Option<&str>) -> bool {
    row.status != "connected"
        || (organization_id.is_none()
            && row.provider_ref.as_deref() == Some(row.provider.as_str()))
}

/// Finish a sign-in by polling (C1-C15).
pub async fn complete_connection(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connection_id: &str,
    code: Option<&str>,
) -> ConnectionResult<ConnectionRow> {
    // C1: the row, then its connector.
    let existing = {
        let mut conn = deps.pool.acquire().await?;
        find_managed(&mut conn, actor_space_id, actor_user_id, connection_id).await?
    }
    .ok_or(ConnectionError::NotFound)?;
    let organization_id = existing.organization_id.clone();
    let owner = ConnectionOwner {
        space_id: actor_space_id.to_string(),
        user_id: actor_user_id.to_string(),
        organization_id: organization_id.clone(),
    };
    let configured = deps
        .registry
        .managed(&existing.connector_id)
        .ok_or_else(|| ConnectionError::NotConfigured(existing.connector_id.clone()))?;
    let is_settling = settling(&existing, organization_id.as_deref());
    // C1: prepared only while settling; credentials must
    // exist either way (TS `prepared.provider`).
    let prepared = if is_settling {
        Some(
            rakazo_adapters::apps::settings::prepare_managed_for_transaction(
                &configured,
                &deps.pool,
            )
            .await
            .map_err(ConnectionError::Provider)?,
        )
    } else {
        None
    };
    let connector_ready = deps
        .settings
        .resolve(&existing.connector_id)
        .await
        .map(|resolved| resolved.is_some())
        .unwrap_or(false);
    if !connector_ready {
        return Err(ConnectionError::IntegrationNotConfigured);
    }
    let connector = prepared
        .as_ref()
        .map(|prepared| prepared.connector.clone())
        .unwrap_or_else(|| configured.clone());
    let (mut row, flags) = if !is_settling {
        (existing.clone(), CompleteFlags::default())
    } else {
        settle_in_transaction(
            deps,
            &existing,
            &owner,
            organization_id.as_deref(),
            connector.clone(),
            prepared.as_ref().map(|prepared| prepared.recheck.clone()),
            code,
        )
        .await?
    };
    if let Some(message) = &flags.refused_message {
        super::publish_integrations_change(
            &deps.pool,
            actor_space_id,
            organization_id.as_deref(),
        )
        .await;
        return Err(ConnectionError::ToolNotAllowed(message.clone()));
    }
    // C15: the transition records once; the change
    // publishes on connect, duplicate, or expiry.
    if flags.connected_now {
        record_connection_created(
            &deps.pool,
            "connections.complete",
            &row.id,
            actor_user_id,
            actor_space_id,
        )
        .await;
        on_tool_connected(&row);
    }
    if flags.connected_now || flags.duplicate_found || flags.expired_now {
        super::publish_integrations_change(
            &deps.pool,
            actor_space_id,
            organization_id.as_deref(),
        )
        .await;
    }
    row = {
        let mut conn = deps.pool.acquire().await?;
        find_owned(&mut conn, &owner, &row.id)
            .await?
            .unwrap_or(row)
    };
    Ok(row)
}

#[allow(clippy::too_many_arguments)]
async fn settle_in_transaction(
    deps: &ConnectionDeps,
    existing: &ConnectionRow,
    owner: &ConnectionOwner,
    organization_id: Option<&str>,
    connector: Arc<dyn AppConnector>,
    recheck: Option<rakazo_adapters::apps::provider::PreparedRecheck>,
    code: Option<&str>,
) -> ConnectionResult<(ConnectionRow, CompleteFlags)> {
    let key = provider_scope_key(owner, &existing.connector_id, &existing.provider);
    let existing_tx = existing.clone();
    let owner = owner.clone();
    let connector = connector.clone();
    let code = code.map(str::to_string);
    let bypass_key = deps.bypass_key.clone();
    let pool = deps.pool.clone();
    let outcome = provider_lock_transaction(
        &deps.gate,
        &deps.pool,
        &key,
        Duration::from_millis(COMPLETE_POLL_SLOT_WAIT_MS),
        organization_id.map(|_| "connection complete"),
        move |tx| {
            let existing = existing_tx.clone();
            let owner = owner.clone();
            let connector = connector.clone();
            let code = code.clone();
            let bypass_key = bypass_key.clone();
            let pool = pool.clone();
            Box::pin(async move {
                let conn: &mut PgConnection = tx;
                // C3: no lock, no wait beyond the gate's.
                if !try_lock_scope(conn, &owner, &existing.connector_id, &existing.provider).await? {
                    return Ok((existing.clone(), CompleteFlags::default()));
                }
                if owner.organization_id.is_some() {
                    require_connection_organization(
                        conn,
                        &owner.space_id,
                        &owner.user_id,
                        owner.organization_id.as_deref().expect("organization owner"),
                    )
                    .await?;
                }
                let Some(current) = find_owned(conn, &owner, &existing.id).await? else {
                    return Err(ConnectionError::NotFound);
                };
                // C4: credentials, then the settling check again.
                if let Some(recheck) = &recheck
                    && !recheck(conn).await
                {
                    return Err(ConnectionError::CredentialsChanged);
                }
                if !settling(&current, owner.organization_id.as_deref()) {
                    return Ok((current, CompleteFlags::default()));
                }
                let mut flags = CompleteFlags::default();
                // C5: a revoked row answers as revoked,
                // after removing what it left behind.
                if current.status == "revoked" {
                    let hosted_org = owner.organization_id.is_some()
                        && connector.traits().before_sign_in
                        && (current.provider_ref.is_none()
                            || current.provider_ref.as_deref() == Some(current.provider.as_str()));
                    if !hosted_org {
                        let context = cleanup_context(&owner, "connections.complete");
                        let pending_ref = current.provider_ref.as_deref().map(str::trim).filter(|r| !r.is_empty());
                        let mut cleanup = ConnectionCleanup {
                            space_id: owner.space_id.clone(),
                            user_id: owner.user_id.clone(),
                            organization_id: owner.organization_id.clone(),
                            connector_id: existing.connector_id.clone(),
                            provider: existing.provider.clone(),
                            ..Default::default()
                        };
                        if let Some(reference) = pending_ref
                            && reference != current.provider
                        {
                            cleanup.reference = Some(reference.to_string());
                        }
                        match drop_leftover(conn, connector.as_ref(), &cleanup, &context).await {
                            Ok(CleanupOutcome::Undecided) => {
                                let spec = CleanupJobSpec::cleanup(
                                    cleanup,
                                    Some(Utc::now() + chrono::Duration::milliseconds(
                                        rakazo_adapters::apps::scope::CONNECTION_CLEANUP_UNDECIDED_RETRY_MS,
                                    )),
                                );
                                PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                                    .await
                                    .map_err(super::queue_sqlx)?;
                            }
                            Ok(_) => {}
                            Err(error) => {
                                let spec = CleanupJobSpec::cleanup(cleanup.clone(), None);
                                let queue = PgJobQueue::new(pool.clone());
                                match queue.enqueue(&job_from_spec(&spec)).await {
                                    Ok(()) => {
                                        tracing::warn!(
                                            connection_id = %current.id,
                                            connector_id = %existing.connector_id,
                                            provider = %existing.provider,
                                            error = %error,
                                            "connections.complete remote cleanup failed for revoked row"
                                        );
                                    }
                                    Err(unrecorded) => {
                                        tracing::error!(
                                            connection_id = %current.id,
                                            connector_id = %existing.connector_id,
                                            provider = %existing.provider,
                                            "connections.complete could not record its cleanup; \
                                             remove the authorization at the provider by hand"
                                        );
                                        return Err(ConnectionError::Database(super::queue_sqlx(unrecorded)));
                                    }
                                }
                            }
                        }
                    }
                    return Ok((current, flags));
                }
                let context = cleanup_context(&owner, "connections.complete");
                // C6: an expired hosted link answers revoked.
                if owner.organization_id.is_some() && connector.traits().before_sign_in {
                    let expired = expire_hosted_sign_in(conn, &owner, connector.as_ref(), &context, &current).await?;
                    if expired {
                        flags.expired_now = true;
                        let revoked = find_owned(conn, &owner, &current.id).await?.unwrap_or(current.clone());
                        return Ok((revoked, flags));
                    }
                }
                // C7: the code, then readiness.
                if code.is_some() && current.status != "connected" {
                    let state = current.provider_ref.clone().unwrap_or_else(|| current.provider.clone());
                    connector
                        .complete_sign_in(&context, &current.provider, &state, code.as_deref())
                        .await
                        .map_err(ConnectionError::Provider)?;
                }
                let ready_account = synthetic_account(
                    &existing.connector_id,
                    &context,
                    &current.provider,
                    current.provider_ref.as_deref().unwrap_or(&current.provider),
                );
                if !connector.connection_ready(&context, &ready_account).await.map_err(ConnectionError::Provider)? {
                    return Ok((current, flags));
                }
                // C8-C10: which account, with its waits.
                let mut resolved_account_id: Option<String> = None;
                if connector.traits().resolve_account {
                    let correlated = current.provider_ref.as_deref().is_some_and(|reference| reference != current.provider);
                    if owner.organization_id.is_some()
                        && !correlated
                        && connector.traits().cancel_authorization
                    {
                        return Ok((current, flags));
                    }
                    let siblings = if correlated {
                        Vec::new()
                    } else {
                        active_siblings(conn, &owner, &existing, &current.id).await?
                    };
                    let prior_account_ids: Option<Vec<String>> = if owner.organization_id.is_some()
                        && !correlated
                        && connector.traits().before_sign_in
                    {
                        read_hosted_sign_in(&current.metadata).and_then(|sign_in| sign_in.prior_account_ids)
                    } else {
                        None
                    };
                    if owner.organization_id.is_some()
                        && !correlated
                        && connector.traits().before_sign_in
                        && prior_account_ids.is_none()
                    {
                        return Ok((current, flags));
                    }
                    let mut exclude_ids: Vec<String> = prior_account_ids.clone().unwrap_or_default();
                    let mut waiting = false;
                    for sibling in &siblings {
                        let Some(reference) = sibling.provider_ref.as_deref().map(str::trim).filter(|r| !r.is_empty()) else {
                            if sibling.status == "pending"
                                && (current.status == "connected"
                                    || current.provider_ref.as_deref().is_none_or(|r| r == current.provider))
                            {
                                waiting = true;
                                break;
                            }
                            continue;
                        };
                        if reference == sibling.provider {
                            if sibling.status == "pending"
                                && (current.status == "connected"
                                    || current.provider_ref.as_deref().is_none_or(|r| r == current.provider))
                            {
                                waiting = true;
                                break;
                            }
                            continue;
                        }
                        if sibling.status == "pending" && connector.traits().cancel_authorization {
                            continue;
                        }
                        if prior_account_ids.as_ref().is_some_and(|prior| prior.iter().any(|id| id == reference)) {
                            continue;
                        }
                        match connector.resolve_account_id_excluding(&context, &existing.provider, Some(reference), &[]).await {
                            Ok(Some(resolved)) => exclude_ids.push(resolved),
                            Ok(None) => {
                                waiting = true;
                                break;
                            }
                            Err(error) => {
                                tracing::warn!(
                                    connection_id = %current.id,
                                    connector_id = %existing.connector_id,
                                    provider = %existing.provider,
                                    error = %error,
                                    "connections.complete could not resolve the connected account"
                                );
                                waiting = true;
                                break;
                            }
                        }
                    }
                    if waiting {
                        return Ok((current, flags));
                    }
                    match connector
                        .resolve_account_id_excluding(&context, &existing.provider, current.provider_ref.as_deref(), &exclude_ids)
                        .await
                    {
                        Ok(resolved) => resolved_account_id = resolved,
                        Err(error) => {
                            tracing::warn!(
                                connection_id = %current.id,
                                connector_id = %existing.connector_id,
                                provider = %existing.provider,
                                error = %error,
                                "connections.complete could not resolve the connected account"
                            );
                            return Ok((current, flags));
                        }
                    }
                    if resolved_account_id.is_none()
                        && (owner.organization_id.is_some()
                            || correlated
                            || (current.status != "connected" && !siblings.is_empty()))
                    {
                        return Ok((current, flags));
                    }
                }
                let provider_ref = resolved_account_id.clone().or_else(|| current.provider_ref.clone());
                // C11: the ref is already held.
                if let Some(reference) = &provider_ref {
                    let taken = find_ref_holder(
                        conn,
                        &owner,
                        &existing,
                        &current.id,
                        reference,
                        resolved_account_id.is_some(),
                    )
                    .await?;
                    if let Some(taken) = taken {
                        if resolved_account_id.is_some() && taken.status == "connected" {
                            sqlx::query(
                                "UPDATE connections SET status = 'revoked', \"providerRef\" = $1, \
                                        \"updatedAt\" = clock_timestamp() WHERE id = $2",
                            )
                            .bind(resolved_account_id.as_deref())
                            .bind(&current.id)
                            .execute(&mut *conn)
                            .await?;
                            flags.duplicate_found = true;
                            return Ok((taken, flags));
                        }
                        return Ok((current, flags));
                    }
                }
                // C12/D1: the same person twice.
                if let Some(account_id) = &resolved_account_id {
                    let scope = ConnectionScope {
                        space_id: owner.space_id.clone(),
                        user_id: owner.user_id.clone(),
                        organization_id: owner.organization_id.clone(),
                        connector_id: current.connector_id.clone(),
                        provider: current.provider.clone(),
                    };
                    match find_duplicate_account(conn, connector.as_ref(), &scope, &current.id, account_id, &context).await? {
                        DuplicateOutcome::Retry => return Ok((current, flags)),
                        DuplicateOutcome::Found(sibling_id) => {
                            sqlx::query(
                                "UPDATE connections SET status = 'revoked', \"providerRef\" = $1, \
                                        \"updatedAt\" = clock_timestamp() WHERE id = $2",
                            )
                            .bind(account_id.as_str())
                            .bind(&current.id)
                            .execute(&mut *conn)
                            .await?;
                            let payload = ConnectionCleanup {
                                space_id: owner.space_id.clone(),
                                user_id: owner.user_id.clone(),
                                organization_id: owner.organization_id.clone(),
                                connector_id: current.connector_id.clone(),
                                provider: current.provider.clone(),
                                reference: Some(account_id.clone()),
                                ..Default::default()
                            };
                            let sibling = find_owned(conn, &owner, &sibling_id).await?.unwrap_or(current.clone());
                            let spec = CleanupJobSpec::cleanup(payload, None);
                            PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                                .await
                                .map_err(super::queue_sqlx)?;
                            flags.duplicate_found = true;
                            return Ok((sibling, flags));
                        }
                        DuplicateOutcome::None => {}
                    }
                }
                // C13: a personal row needs the policy.
                if current.status != "connected" && owner.organization_id.is_none() {
                    let allowed = crate::space_policy::allow_connected_tool(
                        conn,
                        &bypass_key,
                        &owner.space_id,
                        &owner.user_id,
                        &[space_tool_key(SpaceToolKind::App, &current.provider)],
                    )
                    .await;
                    if let Err(error) = allowed {
                        match error {
                            crate::space_policy::SpacePolicyError::ToolNotAllowed(message) => {
                                if let Some(reference) = &provider_ref {
                                    sqlx::query(
                                        "UPDATE connections SET status = 'revoked', \"providerRef\" = $1, \
                                                \"updatedAt\" = clock_timestamp() WHERE id = $2",
                                    )
                                    .bind(reference)
                                    .bind(&current.id)
                                    .execute(&mut *conn)
                                    .await?;
                                } else {
                                    sqlx::query(
                                        "UPDATE connections SET status = 'revoked', \
                                                \"updatedAt\" = clock_timestamp() WHERE id = $1",
                                    )
                                    .bind(&current.id)
                                    .execute(&mut *conn)
                                    .await?;
                                }
                                if let Some(reference) = &provider_ref {
                                    let payload = ConnectionCleanup {
                                        space_id: owner.space_id.clone(),
                                        user_id: owner.user_id.clone(),
                                        organization_id: None,
                                        connector_id: current.connector_id.clone(),
                                        provider: current.provider.clone(),
                                        reference: Some(reference.clone()),
                                        ..Default::default()
                                    };
                                    let spec = CleanupJobSpec::cleanup(payload, None);
                                    PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                                        .await
                                        .map_err(super::queue_sqlx)?;
                                }
                                flags.refused_message = Some(message);
                                let mut refused_row = current.clone();
                                refused_row.status = "revoked".to_string();
                                return Ok((refused_row, flags));
                            }
                            crate::space_policy::SpacePolicyError::Storage(db_error) => {
                                return Err(ConnectionError::Database(super::queue_sqlx(db_error)));
                            }
                            other => {
                                return Err(ConnectionError::Database(sqlx::Error::Configuration(
                                    format!("space policy: {other}").into(),
                                )));
                            }
                        }
                    }
                }
                // C14: connect only from the read status.
                let updated = if let Some(reference) = &provider_ref {
                    sqlx::query(
                        "UPDATE connections SET status = 'connected', \"providerRef\" = $1, \
                                \"updatedAt\" = clock_timestamp() WHERE id = $2 AND status = $3",
                    )
                    .bind(reference)
                    .bind(&current.id)
                    .bind(&current.status)
                    .execute(&mut *conn)
                    .await?
                } else {
                    sqlx::query(
                        "UPDATE connections SET status = 'connected', \
                                \"updatedAt\" = clock_timestamp() WHERE id = $1 AND status = $2",
                    )
                    .bind(&current.id)
                    .bind(&current.status)
                    .execute(&mut *conn)
                    .await?
                };
                flags.connected_now = updated.rows_affected() > 0 && current.status != "connected";
                if !flags.connected_now
                    && let Some(reference) = &provider_ref
                {
                    sqlx::query(
                        "UPDATE connections SET \"providerRef\" = $1, \
                                \"updatedAt\" = clock_timestamp() \
                         WHERE id = $2 AND status = 'connected'",
                    )
                    .bind(reference)
                    .bind(&current.id)
                    .execute(&mut *conn)
                    .await?;
                }
                let next = find_owned(conn, &owner, &current.id).await?.ok_or(ConnectionError::NotFound)?;
                Ok((next, flags))
            })
        },
    )
    .await;
    match outcome {
        Ok(pair) => Ok(pair),
        Err(ProviderLockError::Busy) => Ok((existing.clone(), CompleteFlags::default())),
        Err(ProviderLockError::Work(error)) => Err(error),
        Err(ProviderLockError::Timeout) => Err(ConnectionError::Database(
            sqlx::Error::Configuration("connection complete transaction timed out".into()),
        )),
        Err(ProviderLockError::Database(error)) => Err(ConnectionError::Database(error)),
    }
}

async fn active_siblings(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    existing: &ConnectionRow,
    excluding_id: &str,
) -> ConnectionResult<Vec<ConnectionRow>> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let sql = format!(
        "SELECT {COLS} FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
           AND id <> ${} AND status IN ('connected', 'pending', 'error')",
        owner.condition_sql(),
        binds.len() + 1,
        owner.provider_sql(provider_index),
        provider_index + 1,
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let rows = query
        .bind(&existing.connector_id)
        .bind(&existing.provider)
        .bind(excluding_id)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.iter().map(row_of).collect())
}

async fn find_ref_holder(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    existing: &ConnectionRow,
    excluding_id: &str,
    reference: &str,
    connected_only: bool,
) -> ConnectionResult<Option<ConnectionRow>> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let status_sql = if connected_only {
        "status = 'connected'"
    } else {
        "status IN ('connected', 'pending', 'error')"
    };
    let sql = format!(
        "SELECT {COLS} FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
           AND id <> ${} AND {status_sql} AND \"providerRef\" = ${}",
        owner.condition_sql(),
        binds.len() + 1,
        owner.provider_sql(provider_index),
        provider_index + 1,
        provider_index + 2,
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let row = query
        .bind(&existing.connector_id)
        .bind(&existing.provider)
        .bind(excluding_id)
        .bind(reference)
        .fetch_optional(&mut *conn)
        .await?;
    Ok(row.as_ref().map(row_of))
}

const COLS: &str = "id, \"spaceId\", \"userId\", \"organizationId\", \"connectorId\", \
    provider, \"displayName\", status, \"secretId\", \"providerRef\", metadata, \
    \"createdAt\", \"updatedAt\"";

fn row_of(row: &sqlx::postgres::PgRow) -> ConnectionRow {
    use sqlx::Row;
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
        metadata: row.try_get("metadata").unwrap_or_else(|_| serde_json::Value::Object(Default::default())),
        created_at: row.try_get("createdAt").unwrap_or_default(),
        updated_at: row.try_get("updatedAt").unwrap_or_default(),
    }
}

/// Reconnect an organization connection (O2-O5): a
/// pending row finishes first; a healthy connected row
/// answers itself; anything else begins again on the
/// same row, and the old authorization is removed after
/// the new one is saved (begin's `replaced`).
pub async fn reconnect_organization_connection(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connection_id: &str,
    web_origin: &str,
) -> ConnectionResult<BeginOutcome> {
    let row = {
        let mut conn = deps.pool.acquire().await?;
        find_managed(&mut conn, actor_space_id, actor_user_id, connection_id).await?
    }
    .filter(|row| row.organization_id.is_some() && row.status != "revoked")
    .ok_or(ConnectionError::NotFound)?;
    let organization_id = row.organization_id.clone().expect("organization row");
    if row.status == "pending" {
        if row.provider_ref.is_none() {
            return Err(ConnectionError::Conflict(PENDING_SIGN_IN_MESSAGE.to_string()));
        }
        let completed = complete_connection(deps, actor_space_id, actor_user_id, connection_id, None).await?;
        if completed.status == "connected" {
            return Ok(BeginOutcome {
                connection_id: completed.id,
                authorization_url: None,
            });
        }
        if completed.status == "revoked" {
            return Err(ConnectionError::NotFound);
        }
        return Err(ConnectionError::Conflict(PENDING_SIGN_IN_MESSAGE.to_string()));
    }
    if row.status == "connected" {
        let configured = deps
            .registry
            .managed(&row.connector_id)
            .ok_or(ConnectionError::IntegrationNotConfigured)?;
        let owner = ConnectionOwner::shared(actor_space_id, actor_user_id, &organization_id);
        let context = cleanup_context(&owner, "connections.reconnectOrganization");
        let active = configured
            .list_connected_refs(&context)
            .await
            .map_err(ConnectionError::Provider)?;
        let refs: Vec<String> = match &active {
            Some(refs) => refs.clone(),
            None => configured
                .list_reconnect_refs(&context)
                .await
                .map_err(ConnectionError::Provider)?,
        };
        let needs_reconnect = row
            .provider_ref
            .as_deref()
            .is_some_and(|reference| reference != row.provider)
            && match &active {
                Some(_) => !refs.iter().any(|r| Some(r.as_str()) == row.provider_ref.as_deref()),
                None => refs.iter().any(|r| Some(r.as_str()) == row.provider_ref.as_deref()),
            };
        if !needs_reconnect {
            return Ok(BeginOutcome {
                connection_id: connection_id.to_string(),
                authorization_url: None,
            });
        }
    }
    let request = BeginRequest {
        connector_id: Some(row.connector_id.clone()),
        provider: row.provider.clone(),
        display_name: row.display_name.clone(),
    };
    begin_connection(
        deps,
        actor_space_id,
        actor_user_id,
        &request,
        Some(organization_id),
        Some((&row).into()),
        web_origin,
    )
    .await
}
