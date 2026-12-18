//! Listing, reconciling, renaming, and an app's tools
//! (CON-24 L1, M1-M6, N1, T1-T4): TS
//! `routes/connections.ts` (list/catalog reconcile
//! pass, rename, tools). Provider calls happen before
//! the reconcile transaction, never inside it; every
//! write names space, user, and the old status.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use rakazo_adapters::apps::provider::{AppConnector, AppContext, ConnectedAccount};
use rakazo_adapters::apps::reconcile::{SyncRow, plan_live_connection_sync};
use rakazo_adapters::apps::scope::ConnectionOwner;
use rakazo_contracts::integrations::AppPermissionTool;
use rakazo_contracts::spaces::{SpaceToolKind, space_tool_key};

use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ConnectionRow, find_managed,
    on_tool_connected, record_connection_created,
};
use crate::space_policy;

const COLS: &str = "id, \"spaceId\", \"userId\", \"organizationId\", \"connectorId\", \
    provider, \"displayName\", status, \"secretId\", \"providerRef\", metadata, \
    \"createdAt\", \"updatedAt\"";

fn row_of(row: &sqlx::postgres::PgRow) -> ConnectionRow {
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
        metadata: row
            .try_get("metadata")
            .unwrap_or_else(|_| Value::Object(Default::default())),
        created_at: row.try_get("createdAt").unwrap_or_default(),
        updated_at: row.try_get("updatedAt").unwrap_or_default(),
    }
}

/// Every row the caller may see (L1): their own rows of
/// this Space and all rows of its sharing organization,
/// in every state. The organization id is read first so
/// both sides of the OR read through indexes (TS
/// `connectionListIn`).
pub async fn list_connections(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
) -> ConnectionResult<Vec<ConnectionRow>> {
    let mut conn = deps.pool.acquire().await?;
    let sharing =
        crate::space_policy::sharing_organization_id(&mut conn, actor_space_id, actor_user_id)
            .await
            .map_err(|error| ConnectionError::Database(super::queue_sqlx(match error {
                crate::space_policy::SpacePolicyError::Storage(db_error) => db_error,
                other => crate::error::DbError::Message(other.to_string()),
            })))?;
    let rows = match &sharing {
        Some(organization_id) => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM connections \
                 WHERE (\"spaceId\" = $1 AND \"userId\" = $2) OR \"organizationId\" = $3 \
                 ORDER BY \"createdAt\", id"
            )))
            .bind(actor_space_id)
            .bind(actor_user_id)
            .bind(organization_id)
            .fetch_all(&mut *conn)
            .await?
        }
        None => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM connections \
                 WHERE \"spaceId\" = $1 AND \"userId\" = $2 \
                 ORDER BY \"createdAt\", id"
            )))
            .bind(actor_space_id)
            .bind(actor_user_id)
            .fetch_all(&mut *conn)
            .await?
        }
    };
    Ok(rows.iter().map(row_of).collect())
}

/// The reconcile pass of one catalog load (M1-M6),
/// for one connector: connect what the provider
/// reports live, revoke what the plan retires, and
/// mark dead accounts error. The caller logs failures;
/// a failed account listing changes nothing (M2).
pub async fn reconcile_connections(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connector: &Arc<dyn AppConnector>,
    context: &AppContext,
    connected_providers: &[String],
    reconnect_refs: &[String],
) -> ConnectionResult<()> {
    let connector_id = connector.connector_id().to_string();
    let mut conn = deps.pool.acquire().await?;
    let found = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM connections \
         WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"connectorId\" = $3 \
           AND status IN ('pending', 'connected') \
         ORDER BY \"createdAt\" DESC, id DESC"
    )))
    .bind(actor_space_id)
    .bind(actor_user_id)
    .bind(&connector_id)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    let connected_keys: std::collections::HashSet<String> = connected_providers
        .iter()
        .map(|provider| provider.trim().to_lowercase())
        .collect();
    let rows: Vec<ConnectionRow> = found
        .iter()
        .map(row_of)
        .filter(|row| connected_keys.contains(&row.provider.trim().to_lowercase()))
        .collect();
    if rows.is_empty() && reconnect_refs.is_empty() {
        return Ok(());
    }
    // M2: the live account list is asked only when a
    // sign-in waits; its failure changes nothing.
    let sync_rows: Vec<SyncRow> = rows
        .iter()
        .map(|row| SyncRow {
            id: row.id.clone(),
            provider: row.provider.clone(),
            status: row.status.clone(),
            updated_at_ms: Some(
                rakazo_adapters::apps::cleanup::naive_to_unix_ms(row.updated_at),
            ),
            provider_ref: row.provider_ref.clone(),
        })
        .collect();
    let (connect_ids, revoke_ids) = if rows.iter().any(|row| row.status == "pending") {
        match connector.list_connected_refs(context).await {
            Ok(live_refs) => {
                let live = live_refs.unwrap_or_default();
                plan_live_connection_sync(
                    &sync_rows,
                    connected_providers,
                    chrono::Utc::now().timestamp_millis(),
                    Some(&live),
                )
            }
            Err(error) => {
                tracing::warn!(
                    connector_id = %connector_id,
                    error = %error,
                    "signed-in accounts could not be listed"
                );
                (Vec::new(), Vec::new())
            }
        }
    } else {
        plan_live_connection_sync(
            &sync_rows,
            connected_providers,
            chrono::Utc::now().timestamp_millis(),
            None,
        )
    };
    if connect_ids.is_empty() && revoke_ids.is_empty() && reconnect_refs.is_empty() {
        return Ok(());
    }
    let owner = ConnectionOwner::personal(actor_space_id, actor_user_id);
    let mut connected_ids: Vec<String> = Vec::new();
    let bypass_key = deps.bypass_key.clone();
    {
        let mut tx = deps.pool.begin().await?;
        if !connect_ids.is_empty() {
            sqlx::query("SELECT id FROM connections WHERE id = ANY($1::text[]) ORDER BY id FOR UPDATE")
                .bind(&connect_ids)
                .execute(&mut *tx)
                .await?;
        }
        for id in &connect_ids {
            let Some(row) = rows.iter().find(|row| &row.id == id) else {
                continue;
            };
            let allowed = {
                let conn: &mut PgConnection = &mut tx;
                space_policy::allow_connected_tool(
                    conn,
                    &bypass_key,
                    actor_space_id,
                    actor_user_id,
                    &[space_tool_key(SpaceToolKind::App, &row.provider)],
                )
                .await
            };
            match allowed {
                Ok(()) => {}
                Err(space_policy::SpacePolicyError::ToolNotAllowed(_)) => continue,
                Err(space_policy::SpacePolicyError::Storage(db_error)) => {
                    return Err(ConnectionError::Database(super::queue_sqlx(db_error)));
                }
                Err(other) => {
                    return Err(ConnectionError::Database(sqlx::Error::Configuration(
                        format!("space policy: {other}").into(),
                    )));
                }
            }
            let updated = sqlx::query(
                "UPDATE connections SET status = 'connected', \"updatedAt\" = clock_timestamp() \
                 WHERE id = $1 AND \"spaceId\" = $2 AND \"userId\" = $3 AND status = 'pending'",
            )
            .bind(id)
            .bind(actor_space_id)
            .bind(actor_user_id)
            .execute(&mut *tx)
            .await?;
            if updated.rows_affected() > 0 {
                connected_ids.push(id.clone());
            }
        }
        if !revoke_ids.is_empty() {
            sqlx::query(
                "UPDATE connections SET status = 'revoked', \"updatedAt\" = clock_timestamp() \
                 WHERE id = ANY($1::text[]) AND \"spaceId\" = $2 AND \"userId\" = $3 \
                   AND status = 'pending'",
            )
            .bind(&revoke_ids)
            .bind(actor_space_id)
            .bind(actor_user_id)
            .execute(&mut *tx)
            .await?;
        }
        if !reconnect_refs.is_empty() {
            sqlx::query(
                "UPDATE connections SET status = 'error', \"updatedAt\" = clock_timestamp() \
                 WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND \"connectorId\" = $3 \
                   AND status = 'connected' AND \"providerRef\" = ANY($4::text[])",
            )
            .bind(actor_space_id)
            .bind(actor_user_id)
            .bind(&connector_id)
            .bind(reconnect_refs)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    let _ = owner;
    // M6: one creation event per row this call connected.
    for id in &connected_ids {
        record_connection_created(
            &deps.pool,
            "connections.catalog",
            id,
            actor_user_id,
            actor_space_id,
        )
        .await;
        if let Some(row) = rows.iter().find(|row| &row.id == id) {
            on_tool_connected(row);
        }
    }
    Ok(())
}

/// Rename one connection (N1): the managed-row read
/// (with its role demand), the write in that
/// transaction, a taken organization label answered as
/// the name conflict, and the integrations publish.
pub async fn rename_connection(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connection_id: &str,
    display_name: &str,
) -> ConnectionResult<ConnectionRow> {
    let mut tx = deps.pool.begin().await?;
    let existing = find_managed(&mut tx, actor_space_id, actor_user_id, connection_id)
        .await?
        .ok_or(ConnectionError::NotFound)?;
    let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE connections SET \"displayName\" = $1, \"updatedAt\" = clock_timestamp() \
         WHERE id = $2 RETURNING {COLS}"
    )))
    .bind(display_name)
    .bind(&existing.id)
    .fetch_one(&mut *tx)
    .await
    .map_err(|error| {
        if matches!(&error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505")) {
            ConnectionError::NameTaken
        } else {
            ConnectionError::Database(error)
        }
    })?;
    let row = row_of(&updated);
    tx.commit().await?;
    super::publish_integrations_change(
        &deps.pool,
        actor_space_id,
        row.organization_id.as_deref(),
    )
    .await;
    Ok(row)
}

/// The lazy catalog's control tools (T2's left-outs).
const CATALOG_CONTROL_TOOLS: [&str; 3] = ["__catalog_search", "__catalog_load", "__catalog_execute"];

fn app_tool_approval_key(route: &rakazo_adapters::apps::provider::ConnectorRoute) -> Option<String> {
    let resource_id = route.resource_id.as_ref()?;
    route.connection_id.as_ref()?;
    Some(format!(
        "app-tool/{}",
        json!([route.connector_id, resource_id, route.tool_name])
    ))
}

/// One app's tools for the permission picker (T1-T4).
pub async fn list_app_tools(
    deps: &ConnectionDeps,
    actor_space_id: &str,
    actor_user_id: &str,
    connector_id: &str,
    provider: &str,
) -> ConnectionResult<Vec<AppPermissionTool>> {
    let Some(connector) = deps.registry.managed(connector_id) else {
        return Ok(Vec::new());
    };
    let sharing = {
        let mut conn = deps.pool.acquire().await?;
        crate::space_policy::sharing_organization_id(&mut conn, actor_space_id, actor_user_id)
            .await
            .map_err(|error| ConnectionError::Database(super::queue_sqlx(match error {
                crate::space_policy::SpacePolicyError::Storage(db_error) => db_error,
                other => crate::error::DbError::Message(other.to_string()),
            })))?
    };
    let found = match &sharing {
        Some(organization_id) => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM connections \
                 WHERE ((\"spaceId\" = $1 AND \"userId\" = $2) OR \"organizationId\" = $3) \
                   AND \"connectorId\" = $4 AND provider ILIKE $5 AND status = 'connected' \
                 ORDER BY \"createdAt\", id"
            )))
            .bind(actor_space_id)
            .bind(actor_user_id)
            .bind(organization_id)
            .bind(connector_id)
            .bind(provider)
            .fetch_all(&deps.pool)
            .await?
        }
        None => {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "SELECT {COLS} FROM connections \
                 WHERE \"spaceId\" = $1 AND \"userId\" = $2 \
                   AND \"connectorId\" = $3 AND provider ILIKE $4 AND status = 'connected' \
                 ORDER BY \"createdAt\", id"
            )))
            .bind(actor_space_id)
            .bind(actor_user_id)
            .bind(connector_id)
            .bind(provider)
            .fetch_all(&deps.pool)
            .await?
        }
    };
    let rows: Vec<ConnectionRow> = found.iter().map(row_of).collect();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    // Personal rows first (TS `connectedContext` sort).
    let mut accounts: Vec<ConnectedAccount> = rows
        .iter()
        .map(|row| ConnectedAccount {
            connection_id: row.id.clone(),
            connector_id: row.connector_id.clone(),
            external_id: row.provider.clone(),
            subject: row.provider_ref.clone().unwrap_or_default(),
            display_name: row.display_name.clone(),
            provider_ref: row.provider_ref.clone(),
            organization_id: row.organization_id.clone(),
        })
        .collect();
    accounts.sort_by_key(|account| account.organization_id.is_some());
    let mut context = AppContext::new(actor_space_id, actor_user_id, accounts);
    context.operation_id = "connections.tools".to_string();
    if context.is_cancelled() {
        return Ok(Vec::new());
    }
    let listing = if connector.traits().app_tools {
        connector.list_app_tools(&context, provider).await
    } else {
        connector.discover_tools(&context).await
    };
    let tools = match listing {
        Ok(tools) => tools,
        Err(error) => {
            if context.is_cancelled() {
                tracing::warn!(
                    connector_id = %connector_id,
                    provider = %provider,
                    error = %error,
                    "connections.tools cancelled"
                );
                return Ok(Vec::new());
            }
            return Err(ConnectionError::Provider(error));
        }
    };
    if context.is_cancelled() {
        return Ok(Vec::new());
    }
    let mut by_key: Vec<AppPermissionTool> = Vec::new();
    for tool in &tools {
        if tool.batch.is_some() {
            continue;
        }
        if let Some(route) = &tool.route
            && route.resource_id.is_none()
            && CATALOG_CONTROL_TOOLS.contains(&route.tool_name.as_str())
        {
            continue;
        }
        let approval_key = tool
            .route
            .as_ref()
            .and_then(|route| app_tool_approval_key(route))
            .unwrap_or_else(|| tool.name.clone());
        let key = approval_key.to_lowercase();
        if let Some(existing) = by_key
            .iter_mut()
            .find(|entry| entry.approval_key.as_deref().is_some_and(|k| k.to_lowercase() == key))
        {
            if tool.read_only == Some(false) {
                existing.read_only = Some(false);
            }
            continue;
        }
        let name = match &tool.route {
            Some(route) if route.connection_id.is_some() => route.tool_name.clone(),
            _ => tool.name.clone(),
        };
        by_key.push(AppPermissionTool {
            name,
            description: tool.description.clone(),
            read_only: tool.read_only,
            approval_key: Some(approval_key),
        });
    }
    Ok(by_key)
}
