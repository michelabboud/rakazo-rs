//! Starting a connection sign-in (CON-11 B1-B17, E1):
//! TS `beginConnection` in
//! `apps/api/src/integrations/connection-flows.ts` and
//! `expireHostedSignIn` beside it. The first transaction
//! reserves the row, the provider signs in outside any
//! transaction, and the second transaction writes the
//! result only while the row is still this attempt's.

use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use serde_json::json;
use sqlx::PgConnection;

use rakazo_adapters::apps::cleanup::cleanup_context;
use rakazo_adapters::apps::provider::{AppConnector, AppError};
use rakazo_adapters::apps::scope::{
    CONNECTION_CLEANUP_BACKUP_MS, CleanupJobSpec, CleanupOutcome, ConnectionCleanup,
    ConnectionOwner, ConnectionScope, advisory_lock2, lock_scope,
    provider_scope_key,
};
use rakazo_contracts::spaces::{SpaceToolKind, space_tool_key};

use super::begin_rows::{
    apply_begin, count_pending_others, existing_rows, find_owned_after, mark_failed,
    organization_names, parse_iso_ms, reserve_row, revoked_slug_rows,
};
use super::cleanup_engine::drop_leftover_authorization;
use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ConnectionRow, ProviderLockError,
    connection_label_from, expire_hosted_sign_in, job_from_spec,
    on_tool_connected, provider_lock_transaction, record_connection_created,
    require_connection_organization,
};
use crate::queue::PgJobQueue;
use crate::space_policy;

/// The pending sign-in refusal (B4).
pub const PENDING_SIGN_IN_MESSAGE: &str =
    "Finish or remove the pending sign-in for this app first.";
/// The invalid sign-in address refusal (B8).
pub const INVALID_SIGN_IN_URL_MESSAGE: &str = "The app returned an invalid sign-in URL.";
/// The hosted link without an end (B9).
pub const NO_EXPIRATION_MESSAGE: &str = "The sign-in link has no expiration.";
/// The previous hosted sign-in could not be verified (B9).
pub const UNVERIFIED_MESSAGE: &str = "The previous sign-in could not be verified.";
/// A reconnect whose row changed underneath (B13).
pub const CHANGED_MESSAGE: &str = "This connection changed. Try again.";

/// One begin request (TS `ConnectionBeginInput`).
#[derive(Clone, Debug)]
pub struct BeginRequest {
    pub connector_id: Option<String>,
    pub provider: String,
    pub display_name: String,
}

/// The row a reconnect begins again from (O5).
#[derive(Clone, Debug)]
pub struct ReconnectingRow {
    pub id: String,
    pub provider: String,
    pub status: String,
    pub provider_ref: Option<String>,
    pub updated_at: chrono::NaiveDateTime,
}

impl From<&ConnectionRow> for ReconnectingRow {
    fn from(row: &ConnectionRow) -> Self {
        Self {
            id: row.id.clone(),
            provider: row.provider.clone(),
            status: row.status.clone(),
            provider_ref: row.provider_ref.clone(),
            updated_at: row.updated_at,
        }
    }
}

/// What a begin answered (B16).
#[derive(Clone, Debug)]
pub struct BeginOutcome {
    pub connection_id: String,
    pub authorization_url: Option<String>,
}

fn log_setup(outcome: &str, connection_id: Option<&str>, attempt: &str, started: Instant, provider: &str) {
    tracing::info!(
        "tool connection setup connection.id={connection_id} \
         connection.attempt_id={attempt} connection.app={provider} \
         connection.setup_outcome={outcome} \
         connection.elapsed_ms={elapsed_ms}",
        connection_id = connection_id.unwrap_or(""),
        attempt = attempt,
        provider = provider,
        outcome = outcome,
        elapsed_ms = started.elapsed().as_millis() as i64,
    );
}

/// Removes what a begin whose result was not saved left
/// at the provider (B15): the keyed backup job is the
/// durable record, the direct attempt runs under the
/// scope lock, and the caller's own error is never hidden.
async fn remove_leftover_authorization(
    deps: &ConnectionDeps,
    connector: Arc<dyn AppConnector>,
    leftover: &ConnectionCleanup,
    backed_up: bool,
) {
    let queue = PgJobQueue::new(deps.pool.clone());
    let mut recorded = backed_up;
    if !recorded {
        recorded = record_backup(&queue, leftover, backup_at()).await;
    }
    let direct =
        drop_leftover_authorization(deps, connector, leftover, "connections.begin").await;
    match direct {
        Ok(CleanupOutcome::Done) => {}
        Ok(outcome) => {
            let retry_ms = outcome.retry_delay_ms().unwrap_or(0);
            let at = Utc::now() + chrono::Duration::milliseconds(retry_ms);
            if !record_backup(&queue, leftover, Some(at)).await && !recorded {
                log_no_backup(leftover);
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "connections.begin leftover cleanup failed; retrying");
            if !record_backup(&queue, leftover, None).await && !recorded {
                log_no_backup(leftover);
            }
        }
    }
}

fn backup_at() -> Option<chrono::DateTime<Utc>> {
    Some(Utc::now() + chrono::Duration::milliseconds(CONNECTION_CLEANUP_BACKUP_MS))
}

async fn record_backup(
    queue: &PgJobQueue,
    leftover: &ConnectionCleanup,
    available_at: Option<chrono::DateTime<Utc>>,
) -> bool {
    let spec = CleanupJobSpec::cleanup(leftover.clone(), available_at);
    match queue.enqueue(&job_from_spec(&spec)).await {
        Ok(()) => true,
        Err(error) => {
            tracing::warn!(
                error = %error,
                connector_id = leftover.connector_id,
                provider = leftover.provider,
                "connections.begin could not record its leftover cleanup"
            );
            false
        }
    }
}

fn log_no_backup(leftover: &ConnectionCleanup) {
    tracing::error!(
        "connections.begin leftover cleanup has no backup job; \
         remove the authorization at the provider by hand \
         space={space_id} user={user_id} connector={connector_id} provider={provider}",
        space_id = leftover.space_id,
        user_id = leftover.user_id,
        connector_id = leftover.connector_id,
        provider = leftover.provider,
    );
}

/// The latest row a begin may use again (B5, TS
/// `pickReusableConnection`): only when the scope has no
/// connected and no pending row.
fn pick_reusable(rows: &[ConnectionRow]) -> Option<&ConnectionRow> {
    if rows
        .iter()
        .any(|row| matches!(row.status.as_str(), "connected" | "pending"))
    {
        return None;
    }
    rows.iter()
        .find(|row| matches!(row.status.as_str(), "revoked" | "error"))
}

/// Begin a sign-in (B1-B17). `reconnecting` carries the
/// row an organization reconnect starts from (O5); its
/// reserve transaction is skipped and the second write is
/// guarded by the row's unchanged status and `updatedAt`.
pub async fn begin_connection(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    request: &BeginRequest,
    organization_id: Option<String>,
    reconnecting: Option<ReconnectingRow>,
    web_origin: &str,
) -> ConnectionResult<BeginOutcome> {
    // B1: the Space policy gates every begin.
    {
        let mut conn = deps.pool.acquire().await?;
        space_policy::assert_tool_allowed(
            &mut conn,
            actor_space_id,
            actor_user_id,
            &[space_tool_key(SpaceToolKind::App, &request.provider)],
        )
        .await
        .map_err(|error| match error {
            space_policy::SpacePolicyError::ToolNotAllowed(message) => {
                ConnectionError::ToolNotAllowed(message)
            }
            space_policy::SpacePolicyError::Storage(db_error) => {
                ConnectionError::Database(super::queue_sqlx(db_error))
            }
            other => ConnectionError::Database(sqlx::Error::Configuration(
                format!("space policy: {other}").into(),
            )),
        })?;
    }
    let owner = ConnectionOwner {
        space_id: actor_space_id.to_string(),
        user_id: actor_user_id.to_string(),
        organization_id: organization_id.clone(),
    };
    // B2: the connector from the request or the default.
    let connector_id = match &request.connector_id {
        Some(id) => id.clone(),
        None => deps
            .registry
            .managed_or_default(None)
            .map(|connector| connector.connector_id().to_string())
            .unwrap_or_else(|| rakazo_adapters::apps::registry::DEFAULT_CONNECTOR_ID.to_string()),
    };
    let connector = deps
        .settings
        .resolve(&connector_id)
        .await
        .map_err(|message| ConnectionError::Provider(AppError::Unavailable(message)))?
        .ok_or_else(|| ConnectionError::NotConfigured(connector_id.clone()))?;
    let attempt = rakazo_auth::generate_session_token().unwrap_or_else(|_| "attempt".to_string());
    let started = Instant::now();
    let is_reconnecting = reconnecting.is_some();

    // B3: the reserve transaction.
    let reserve_connector = connector.clone();
    let reserve = async {
        let key = provider_scope_key(&owner, &connector_id, &request.provider);
        let owner = owner.clone();
        let connector_id = connector_id.clone();
        let provider = request.provider.clone();
        let display_name = request.display_name.clone();
        let attempt = attempt.clone();
        provider_lock_transaction(
            &deps.gate,
            &deps.pool,
            &key,
            Duration::from_secs(60),
            organization_id.as_ref().map(|_| "connection begin"),
            move |tx| {
                let owner = owner.clone();
                let connector_id = connector_id.clone();
                let provider = provider.clone();
                let display_name = display_name.clone();
                let attempt = attempt.clone();
                let connector = reserve_connector.clone();
                Box::pin(async move {
                    let conn: &mut PgConnection = tx;
                    lock_scope(conn, &owner, &connector_id, &provider).await?;
                    if owner.organization_id.is_some() {
                        require_connection_organization(
                            conn,
                            &owner.space_id,
                            &owner.user_id,
                            owner.organization_id.as_deref().expect("organization owner"),
                        )
                        .await?;
                    }
                    let existing = existing_rows(conn, &owner, &connector_id, &provider).await?;
                    // B4: pending hosted rows must be over.
                    if owner.organization_id.is_some() && connector.traits().before_sign_in {
                        for previous in existing.iter().filter(|row| row.status == "pending") {
                            let context = cleanup_context(&owner, "connections.begin");
                            let expired = expire_hosted_sign_in(
                                conn,
                                &owner,
                                connector.as_ref(),
                                &context,
                                previous,
                            )
                            .await?;
                            if !expired {
                                return Err(ConnectionError::Conflict(
                                    PENDING_SIGN_IN_MESSAGE.to_string(),
                                ));
                            }
                        }
                    }
                    // B5: reuse a lone revoked/error row,
                    // never for a hosted organization.
                    let reusable = if owner.organization_id.is_some()
                        && connector.traits().before_sign_in
                    {
                        None
                    } else {
                        pick_reusable(&existing).map(|row| row.id.clone())
                    };
                    // B6: the organization's name, numbered.
                    let mut label = display_name.clone();
                    if let Some(organization) = &owner.organization_id {
                        crate::spaces::lock_organization_spaces(conn, organization)
                            .await
                            .map_err(|error| {
                                ConnectionError::Database(sqlx::Error::Configuration(
                                    format!("organization spaces lock: {error:?}").into(),
                                ))
                            })?;
                        require_connection_organization(
                            conn,
                            &owner.space_id,
                            &owner.user_id,
                            organization,
                        )
                        .await?;
                        advisory_lock2(conn, "organization-connection-label", organization).await?;
                        let names = organization_names(
                            conn,
                            organization,
                            reusable.as_deref(),
                        )
                        .await?;
                        let mut number = 2;
                        while names.contains(&label.to_lowercase()) {
                            label = connection_label_from(
                                &display_name,
                                &provider,
                                &format!(" {number}"),
                            );
                            number += 1;
                        }
                    }
                    reserve_row(
                        conn,
                        &owner,
                        &connector_id,
                        &provider,
                        &label,
                        &attempt,
                        reusable.as_deref(),
                    )
                    .await
                })
            },
        )
        .await
        .map_err(|error| match error {
            ProviderLockError::Work(error) => error,
            ProviderLockError::Busy | ProviderLockError::Timeout => ConnectionError::Busy,
            ProviderLockError::Database(error) => ConnectionError::Database(error),
        })
    };
    let row = match reconnecting.clone() {
        Some(reconnecting_row) => ConnectionRow {
            id: reconnecting_row.id.clone(),
            space_id: Some(actor_space_id.to_string()),
            user_id: Some(actor_user_id.to_string()),
            organization_id: organization_id.clone(),
            connector_id: connector_id.clone(),
            provider: request.provider.clone(),
            display_name: request.display_name.clone(),
            status: "pending".to_string(),
            secret_id: None,
            provider_ref: None,
            metadata: json!({ "attempt": attempt }),
            created_at: chrono::NaiveDateTime::default(),
            updated_at: reconnecting_row.updated_at,
        },
        None => match reserve.await {
            Ok(row) => row,
            Err(error) => {
                log_setup("initial_save_failed", None, &attempt, started, &request.provider);
                return Err(error);
            }
        },
    };
    let connection_id = row.id.clone();

    // B7: the provider signs in outside any transaction.
    let redirect_url = format!("{web_origin}/integrations/callback");
    let context = cleanup_context(&owner, "connections.begin");
    let auth = match connector.begin_sign_in(&context, &request.provider, &redirect_url).await {
        Ok(auth) => auth,
        Err(AppError::AuthUnavailable) => {
            tracing::warn!(
                connector_id = connector_id,
                provider = request.provider,
                "connections.begin app has no usable auth config"
            );
            mark_failed(deps, &owner, &connection_id, &attempt, is_reconnecting).await;
            log_setup("auth_config_unavailable", Some(&connection_id), &attempt, started, &request.provider);
            return Err(ConnectionError::AuthUnavailable);
        }
        Err(error) => {
            let outcome = if context.is_cancelled() {
                "request_aborted"
            } else {
                "provider_failed"
            };
            log_setup(outcome, Some(&connection_id), &attempt, started, &request.provider);
            mark_failed(deps, &owner, &connection_id, &attempt, is_reconnecting).await;
            return Err(ConnectionError::Provider(error));
        }
    };
    let scope = ConnectionScope {
        space_id: owner.space_id.clone(),
        user_id: owner.user_id.clone(),
        organization_id: organization_id.clone(),
        connector_id: connector_id.clone(),
        provider: request.provider.clone(),
    };
    let hosted = organization_id.is_some() && connector.traits().before_sign_in;
    let leftover = if hosted {
        None
    } else {
        rakazo_adapters::apps::cleanup::leftover_authorization(
            connector.as_ref(),
            &scope,
            Some(&auth.state),
        )
    };
    let replaced = match &reconnecting {
        Some(reconnecting_row) => {
            let replaced_ref = reconnecting_row.provider_ref.clone();
            match replaced_ref {
                Some(replaced_ref)
                    if replaced_ref != auth.state
                        && (!hosted || replaced_ref != request.provider) =>
                {
                    let state = if !hosted && auth.state == request.provider {
                        auth.state.clone()
                    } else {
                        replaced_ref
                    };
                    rakazo_adapters::apps::cleanup::leftover_authorization(
                        connector.as_ref(),
                        &scope,
                        Some(&state),
                    )
                }
                _ => None,
            }
        }
        None => None,
    };
    // B8: only http(s) addresses reach native handlers.
    let authorization_url = match &auth.authorization_url {
        Some(url) => match rakazo_core::sites::normalized_http_url(url) {
            Some(normalized) => Some(normalized),
            None => {
                log_setup("invalid_authorization_url", Some(&connection_id), &attempt, started, &request.provider);
                mark_failed(deps, &owner, &connection_id, &attempt, is_reconnecting).await;
                if let Some(leftover) = &leftover {
                    remove_leftover_authorization(deps, connector.clone(), leftover, false).await;
                }
                return Err(ConnectionError::ServiceUnavailable(
                    INVALID_SIGN_IN_URL_MESSAGE.to_string(),
                ));
            }
        },
        None => None,
    };
    let pending = authorization_url.is_some() || auth.requires_completion;
    // B9-B12: the second transaction.
    let applied = {
        let key = provider_scope_key(&owner, &connector_id, &request.provider);
        let owner_tx = owner.clone();
        let connector_id_tx = connector_id.clone();
        let provider_tx = request.provider.clone();
        let attempt_tx = attempt.clone();
        let connection_id_tx = connection_id.clone();
        let state_tx = auth.state.clone();
        let expires_at_tx = auth.expires_at.clone();
        let connector_tx = connector.clone();
        let leftover_tx = leftover.clone();
        let replaced_tx = replaced.clone();
        let reconnecting_tx = reconnecting.clone();
        let bypass_key_tx = deps.bypass_key.clone();
        let actor_space_tx = actor_space_id.to_string();
        let actor_user_tx = actor_user_id.to_string();
        let org_for_tx = organization_id.clone();
        let result = provider_lock_transaction(
            &deps.gate,
            &deps.pool,
            &key,
            Duration::from_secs(60),
            org_for_tx.as_ref().map(|_| "connection begin"),
            move |tx| {
                let owner = owner_tx.clone();
                let connector_id = connector_id_tx.clone();
                let provider = provider_tx.clone();
                let attempt = attempt_tx.clone();
                let connection_id = connection_id_tx.clone();
                let state = state_tx.clone();
                let expires_at = expires_at_tx.clone();
                let connector = connector_tx.clone();
                let leftover = leftover_tx.clone();
                let replaced = replaced_tx.clone();
                let reconnecting = reconnecting_tx.clone();
                let bypass_key = bypass_key_tx.clone();
                let actor_space = actor_space_tx.clone();
                let actor_user = actor_user_tx.clone();
                Box::pin(async move {
                    let conn: &mut PgConnection = tx;
                    lock_scope(conn, &owner, &connector_id, &provider).await?;
                    if owner.organization_id.is_some() {
                        require_connection_organization(
                            conn,
                            &actor_space,
                            &actor_user,
                            owner.organization_id.as_deref().expect("organization owner"),
                        )
                        .await?;
                    }
                    let mut prior_account_ids: Option<Vec<String>> = None;
                    if owner.organization_id.is_some()
                        && pending
                        && connector.traits().before_sign_in
                    {
                        let others = count_pending_others(
                            conn,
                            &owner,
                            &connector_id,
                            &provider,
                            &connection_id,
                        )
                        .await?;
                        if others > 0 {
                            return Err(ConnectionError::Conflict(
                                PENDING_SIGN_IN_MESSAGE.to_string(),
                            ));
                        }
                        let expiry_ok = expires_at
                            .as_deref()
                            .is_some_and(|text| parse_iso_ms(text).is_some());
                        if !expiry_ok {
                            return Err(ConnectionError::ServiceUnavailable(
                                NO_EXPIRATION_MESSAGE.to_string(),
                            ));
                        }
                        let revoked_slug = revoked_slug_rows(
                            conn,
                            &owner,
                            &connector_id,
                            &provider,
                        )
                        .await?;
                        let hosted_context = cleanup_context(&owner, "connections.begin");
                        for previous in &revoked_slug {
                            let hosted_row =
                                rakazo_adapters::apps::cleanup::HostedSignInRow {
                                    id: previous.id.clone(),
                                    provider: previous.provider.clone(),
                                    provider_ref: previous.provider_ref.clone(),
                                    metadata: previous.metadata.clone(),
                                    updated_at: previous.updated_at,
                                    connector_id: previous.connector_id.clone(),
                                };
                            let settled = rakazo_adapters::apps::cleanup::settle_revoked_hosted_sign_in(
                                conn,
                                connector.as_ref(),
                                &hosted_row,
                                &hosted_context,
                            )
                            .await
                            .map_err(|error| match error {
                                rakazo_adapters::apps::cleanup::CleanupError::Conflict(
                                    message,
                                ) => ConnectionError::Conflict(message),
                                rakazo_adapters::apps::cleanup::CleanupError::Provider(
                                    provider_error,
                                ) => ConnectionError::Provider(provider_error),
                                rakazo_adapters::apps::cleanup::CleanupError::Database(
                                    db_error,
                                ) => ConnectionError::Database(db_error),
                            })?;
                            if !settled {
                                return Err(ConnectionError::Conflict(
                                    UNVERIFIED_MESSAGE.to_string(),
                                ));
                            }
                        }
                        let listed = connector
                            .list_account_ids_before_sign_in(&hosted_context, &provider)
                            .await
                            .map_err(ConnectionError::Provider)?;
                        prior_account_ids = Some(listed.unwrap_or_default());
                    }
                    if let Some(organization) = &owner.organization_id {
                        crate::spaces::lock_organization_spaces(conn, organization)
                            .await
                            .map_err(|error| {
                                ConnectionError::Database(sqlx::Error::Configuration(
                                    format!("organization spaces lock: {error:?}").into(),
                                ))
                            })?;
                        require_connection_organization(
                            conn,
                            &actor_space,
                            &actor_user,
                            organization,
                        )
                        .await?;
                    }
                    let mut metadata = json!({ "state": state, "attempt": attempt });
                    if let Some(prior) = &prior_account_ids {
                        metadata["priorAccountIds"] = json!(prior);
                        metadata["expiresAt"] = json!(expires_at);
                    }
                    let updated = apply_begin(
                        conn,
                        &owner,
                        &connection_id,
                        &reconnecting,
                        &attempt,
                        pending,
                        &state,
                        &metadata,
                    )
                    .await?;
                    if updated > 0 {
                        crate::space_policy::allow_connected_tool(
                            conn,
                            &bypass_key,
                            &actor_space,
                            &actor_user,
                            &[space_tool_key(SpaceToolKind::App, &provider)],
                        )
                        .await
                        .map_err(|error| match error {
                            space_policy::SpacePolicyError::ToolNotAllowed(message) => {
                                ConnectionError::ToolNotAllowed(message)
                            }
                            space_policy::SpacePolicyError::Storage(db_error) => {
                                ConnectionError::Database(super::queue_sqlx(db_error))
                            }
                            other => ConnectionError::Database(sqlx::Error::Configuration(
                                format!("space policy: {other}").into(),
                            )),
                        })?;
                        if let Some(replaced) = &replaced {
                            let spec = CleanupJobSpec::cleanup(
                                replaced.clone(),
                                Some(Utc::now() + chrono::Duration::milliseconds(CONNECTION_CLEANUP_BACKUP_MS)),
                            );
                            PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                                .await
                                .map_err(super::queue_sqlx)?;
                        }
                        return Ok(true);
                    }
                    if let Some(leftover) = &leftover {
                        let spec = CleanupJobSpec::cleanup(
                            leftover.clone(),
                            Some(Utc::now() + chrono::Duration::milliseconds(CONNECTION_CLEANUP_BACKUP_MS)),
                        );
                        PgJobQueue::enqueue_in(tx, &job_from_spec(&spec))
                            .await
                            .map_err(super::queue_sqlx)?;
                    }
                    Ok(false)
                })
            },
        )
        .await;
        match result {
            Ok(applied) => applied,
            Err(error) => {
                // B14: mark failed first, then the leftover.
                log_setup("save_failed", Some(&connection_id), &attempt, started, &request.provider);
                mark_failed(deps, &owner, &connection_id, &attempt, is_reconnecting).await;
                if let Some(leftover) = &leftover {
                    remove_leftover_authorization(deps, connector.clone(), leftover, false).await;
                }
                return Err(match error {
                    ProviderLockError::Work(error) => error,
                    ProviderLockError::Busy | ProviderLockError::Timeout => ConnectionError::Busy,
                    ProviderLockError::Database(error) => ConnectionError::Database(error),
                });
            }
        }
    };
    if !applied {
        // B13: superseded.
        log_setup("superseded", Some(&connection_id), &attempt, started, &request.provider);
        if let Some(leftover) = &leftover {
            remove_leftover_authorization(deps, connector.clone(), leftover, true).await;
        }
        return Err(if is_reconnecting {
            ConnectionError::Conflict(CHANGED_MESSAGE.to_string())
        } else {
            ConnectionError::NotFound
        });
    }
    // B16: connected at once records once; always publish.
    if !pending {
        if let Ok(Some(saved)) = find_owned_after(deps, &owner, &connection_id).await {
            record_connection_created(
                &deps.pool,
                "connections.begin",
                &connection_id,
                actor_user_id,
                actor_space_id,
            )
            .await;
            on_tool_connected(&saved);
        }
        log_setup("connected", Some(&connection_id), &attempt, started, &request.provider);
    } else {
        log_setup("authorization_ready", Some(&connection_id), &attempt, started, &request.provider);
    }
    super::publish_integrations_change(
        &deps.pool,
        actor_space_id,
        organization_id.as_deref(),
    )
    .await;
    Ok(BeginOutcome {
        connection_id,
        authorization_url,
    })
}
