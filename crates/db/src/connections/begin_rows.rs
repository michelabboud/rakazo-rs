//! The connection rows a begin writes and reads
//! (CON-11 B3/B9/B11/B12 helpers): reserve/reuse,
//! organization names, pending counts, and the guarded
//! second write. Split from `begin.rs` for the file cap.

use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use super::begin::ReconnectingRow;
use super::{
    ConnectionDeps, ConnectionError, ConnectionResult, ConnectionRow, find_owned,
};
use rakazo_adapters::apps::scope::ConnectionOwner;

pub(super) async fn mark_failed(
    deps: &ConnectionDeps,
    owner: &ConnectionOwner,
    row_id: &str,
    attempt: &str,
    reconnecting: bool,
) {
    if reconnecting {
        return;
    }
    let binds = owner.condition_binds();
    let metadata_index = binds.len() + 2;
    let sql = format!(
        "UPDATE connections SET status = 'error', \"updatedAt\" = clock_timestamp() \
         WHERE {} AND id = ${} AND status = 'pending' AND metadata = ${}::jsonb",
        owner.condition_sql(),
        binds.len() + 1,
        metadata_index,
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let result = query
        .bind(row_id)
        .bind(json!({ "attempt": attempt }))
        .execute(&deps.pool)
        .await;
    if let Err(error) = result {
        tracing::warn!(connection_id = %row_id, error = %error, "connections.begin could not mark its connection failed");
    }
}

pub(super) fn is_name_taken(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("23505"))
}


pub(super) async fn find_owned_after(
    deps: &ConnectionDeps,
    owner: &ConnectionOwner,
    id: &str,
) -> ConnectionResult<Option<ConnectionRow>> {
    let mut conn = deps.pool.acquire().await?;
    find_owned(&mut conn, owner, id).await
}

pub(super) fn parse_iso_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|value| value.timestamp_millis())
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.fZ")
                .ok()
                .map(rakazo_adapters::apps::cleanup::naive_to_unix_ms)
        })
}

pub(super) async fn existing_rows(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
) -> ConnectionResult<Vec<ConnectionRow>> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let sql = format!(
        "SELECT {COLS} FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
         ORDER BY \"updatedAt\" DESC, id DESC",
        owner.condition_sql(),
        binds.len() + 1,
        owner.provider_sql(provider_index),
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let rows = query.bind(connector_id).bind(provider).fetch_all(&mut *conn).await?;
    Ok(rows.iter().map(row_of).collect())
}

pub(super) const COLS: &str = "id, \"spaceId\", \"userId\", \"organizationId\", \"connectorId\", \
    provider, \"displayName\", status, \"secretId\", \"providerRef\", metadata, \
    \"createdAt\", \"updatedAt\"";

pub(super) fn row_of(row: &sqlx::postgres::PgRow) -> ConnectionRow {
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
        created_at: row.try_get("createdAt").unwrap_or_default(),
        updated_at: row.try_get("updatedAt").unwrap_or_default(),
    }
}

pub(super) async fn organization_names(
    conn: &mut PgConnection,
    organization_id: &str,
    excluding_id: Option<&str>,
) -> ConnectionResult<std::collections::HashSet<String>> {
    let query = sqlx::query(
        "SELECT \"displayName\" FROM connections WHERE \"organizationId\" = $1 \
           AND status <> 'revoked'",
    )
    .bind(organization_id);
    let rows = query.fetch_all(&mut *conn).await?;
    // The reusable row's own name must not be taken away:
    // it is filtered in Rust by re-reading its name here.
    let reusable_name: Option<String> = match excluding_id {
        Some(id) => sqlx::query_scalar("SELECT \"displayName\" FROM connections WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?,
        None => None,
    };
    Ok(rows
        .iter()
        .map(|row| row.try_get::<String, _>("displayName").unwrap_or_default())
        .filter(|name| Some(name) != reusable_name.as_ref())
        .map(|name| name.to_lowercase())
        .collect())
}

pub(super) async fn reserve_row(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
    display_name: &str,
    attempt: &str,
    reusable_id: Option<&str>,
) -> ConnectionResult<ConnectionRow> {
    let metadata = json!({ "attempt": attempt });
    if let Some(id) = reusable_id {
        let updated = sqlx::query(
            "UPDATE connections SET \"displayName\" = $1, status = 'pending', \
                    \"providerRef\" = NULL, metadata = $2::jsonb, \
                    \"updatedAt\" = clock_timestamp() WHERE id = $3 RETURNING *",
        )
        .bind(display_name)
        .bind(&metadata)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|error| {
            if is_name_taken(&error) {
                ConnectionError::NameTaken
            } else {
                ConnectionError::Database(error)
            }
        })?;
        return Ok(updated.map(|row| row_of(&row)).expect("reusable row exists"));
    }
    let id = crate::chat_blocks::new_id("conn_");
    let (space_bind, user_bind): (Option<String>, Option<String>) =
        match &owner.organization_id {
            Some(_) => (None, None),
            None => (
                Some(owner.space_id.clone()),
                Some(owner.user_id.clone()),
            ),
        };
    let inserted = sqlx::query(
        "INSERT INTO connections (id, \"spaceId\", \"userId\", \"organizationId\", \
                \"connectorId\", provider, \"displayName\", status, metadata, \
                \"createdAt\", \"updatedAt\") \
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8::jsonb, clock_timestamp(), clock_timestamp()) \
         RETURNING *",
    )
    .bind(&id)
    .bind(space_bind.as_deref())
    .bind(user_bind.as_deref())
    .bind(&owner.organization_id)
    .bind(connector_id)
    .bind(provider)
    .bind(display_name)
    .bind(&metadata)
    .fetch_one(&mut *conn)
    .await
    .map_err(|error| {
        if is_name_taken(&error) {
            ConnectionError::NameTaken
        } else {
            ConnectionError::Database(error)
        }
    })?;
    Ok(row_of(&inserted))
}

pub(super) async fn count_pending_others(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
    excluding_id: &str,
) -> ConnectionResult<i64> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let sql = format!(
        "SELECT count(*) FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
           AND status = 'pending' AND id <> ${}",
        owner.condition_sql(),
        binds.len() + 1,
        owner.provider_sql(provider_index),
        binds.len() + 3,
    );
    let mut query = sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    Ok(query
        .bind(connector_id)
        .bind(provider)
        .bind(excluding_id)
        .fetch_one(&mut *conn)
        .await?)
}

pub(super) async fn revoked_slug_rows(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connector_id: &str,
    provider: &str,
) -> ConnectionResult<Vec<ConnectionRow>> {
    let binds = owner.condition_binds();
    let provider_index = binds.len() + 2;
    let sql = format!(
        "SELECT {COLS} FROM connections WHERE {} AND \"connectorId\" = ${} AND {} \
           AND \"providerRef\" ILIKE ${} AND status = 'revoked'",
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
        .bind(connector_id)
        .bind(provider)
        .bind(provider)
        .fetch_all(&mut *conn)
        .await?;
    Ok(rows.iter().map(row_of).collect())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_begin(
    conn: &mut PgConnection,
    owner: &ConnectionOwner,
    connection_id: &str,
    reconnecting: &Option<ReconnectingRow>,
    attempt: &str,
    pending: bool,
    state: &str,
    metadata: &Value,
) -> ConnectionResult<u64> {
    let binds = owner.condition_binds();
    let id_index = binds.len() + 1;
    let status_index = id_index + 1;
    let provider_ref = if state.is_empty() {
        None
    } else {
        Some(state.to_string())
    };
    let new_status = if pending { "pending" } else { "connected" };
    let mut sql = format!(
        "UPDATE connections SET status = ${status_index}, \"providerRef\" = ${}, \
                metadata = ${}::jsonb, \"updatedAt\" = clock_timestamp() \
         WHERE {} AND id = ${id_index}",
        status_index + 1,
        status_index + 2,
        owner.condition_sql(),
    );
    let tail_index = status_index + 3;
    match reconnecting {
        Some(_reconnecting_row) => {
            sql.push_str(&format!(
                " AND status = ${tail_index} AND \"updatedAt\" = ${}",
                tail_index + 1
            ));
        }
        None => {
            sql.push_str(&format!(
                " AND status = 'pending' AND metadata = ${tail_index}::jsonb"
            ));
        }
    }
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for bind in &binds {
        query = query.bind(bind);
    }
    let mut bound = query
        .bind(connection_id)
        .bind(new_status)
        .bind(&provider_ref)
        .bind(metadata);
    match reconnecting {
        Some(reconnecting_row) => {
            bound = bound.bind(&reconnecting_row.status).bind(reconnecting_row.updated_at);
        }
        None => {
            bound = bound.bind(json!({ "attempt": attempt }));
        }
    }
    let result = bound.execute(&mut *conn).await?;
    Ok(result.rows_affected())
}
