//! Space-key loading/minting for content sealing outside the API store
//! (routine writers and the content migration). Mirrors the API PgStore
//! (`load_space_keys` / `ensure_current_key` in `store_pg.rs`) and TS
//! `ContentKeyRing.current`: load every `space_keys` row for the space,
//! mint+persist the first key when the space has none.

use std::sync::Arc;

use rakazo_auth::content_crypto::DataKey;
use rakazo_auth::content_rows::ContentKeyRing;
use sqlx::PgPool;
use sqlx::Row;

use crate::error::{DbError, Result};

/// Load (and cache) every space-key row for one space. Returns the max
/// version seen (0 when the space has none or no ring work is needed).
pub async fn load_space_keys(
    pool: &PgPool,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<i64> {
    let rows = sqlx::query(
        r#"SELECT "id", "version", "masterKeyId", "wrappedKey"
           FROM "space_keys" WHERE "spaceId" = $1 ORDER BY "version" ASC"#,
    )
    .bind(space_id)
    .fetch_all(pool)
    .await
    .map_err(DbError::from)?;
    let mut max_version: i64 = 0;
    for row in &rows {
        let id: String = row.try_get("id").map_err(DbError::from)?;
        let version: i32 = row.try_get("version").map_err(DbError::from)?;
        max_version = max_version.max(i64::from(version));
        let master_key_id: String = row.try_get("masterKeyId").map_err(DbError::from)?;
        let wrapped_key: String = row.try_get("wrappedKey").map_err(DbError::from)?;
        ring.register_record(&id, space_id, i64::from(version), &master_key_id, &wrapped_key)
            .map_err(DbError::KeyError)?;
    }
    Ok(max_version)
}

/// Current space key for writes, minting+persisting the first key when
/// the space has none. The id is deterministic per space+version, so
/// concurrent minters converge on one row (losers reload the winner).
pub async fn ensure_current_key(
    pool: &PgPool,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<Option<DataKey>> {
    if let Some(key) = ring.current_for_space(space_id) {
        return Ok(Some(key));
    }
    let max_version = load_space_keys(pool, ring, space_id).await?;
    if let Some(key) = ring.current_for_space(space_id) {
        return Ok(Some(key));
    }
    let version = max_version + 1;
    let id = format!("key_{space_id}_{version}");
    let (key, master_key_id, wrapped) = ring.mint_space_key(&id, space_id, version);
    let inserted = sqlx::query(
        r#"INSERT INTO "space_keys" ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
           VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING"#,
    )
    .bind(&id)
    .bind(space_id)
    .bind(version as i32)
    .bind(&master_key_id)
    .bind(&wrapped)
    .execute(pool)
    .await
    .map_err(DbError::from)?;
    if inserted.rows_affected() == 0 {
        load_space_keys(pool, ring, space_id).await?;
    }
    Ok(Some(ring.current_for_space(space_id).unwrap_or(key)))
}

/// Shared ring handle alias used by repository builders.
pub type SharedKeyRing = Arc<ContentKeyRing>;
