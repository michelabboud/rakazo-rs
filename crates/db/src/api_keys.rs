//! Postgres api-key rows (H9a).
//! TS source: ~/projects/rakazo/packages/auth/src/api-keys.ts (Better Auth
//! `apiKey` plugin, model `apiKey`): only the SHA-256 hash is stored
//! (`key` column, base64url-no-pad TS form; legacy hex rows still verify
//! through the auth crate's matcher).
//!
//! One repository serves both sides that used to disagree: account
//! issuance (`apiKeys.create` in rpc_account) writes rows here, and the
//! public API verifies presented keys against the same rows.

use rakazo_auth::api_keys::StoredApiKey;
use sqlx::PgPool;

use crate::error::{DbError, Result};

use crate::pg_row::column;
use crate::pg_timestamp::{from_epoch_millis, optional_utc_timestamp, utc_timestamp};

const COLUMNS: &str = r#"
  id, name, start, "referenceId", prefix, key, enabled,
  "rateLimitEnabled", "rateLimitTimeWindow", "rateLimitMax",
  "requestCount", "lastRequest", "expiresAt", "createdAt", "updatedAt"
"#;

fn unsigned_column<T: TryFrom<i32>>(row: &sqlx::postgres::PgRow, name: &str) -> Result<Option<T>> {
    column::<Option<i32>>(row, name)?
        .map(|number| {
            T::try_from(number).map_err(|_| sqlx::Error::ColumnDecode {
                index: name.to_owned(),
                source: "expected a nonnegative API key counter or limit".into(),
            })
        })
        .transpose()
        .map_err(DbError::from)
}

fn key_counter<T: TryInto<i32>>(value: T) -> Result<i32> {
    let value = value.try_into().map_err(|_| {
        sqlx::Error::Protocol("API key counter or limit is out of range".to_owned())
    })?;
    if value < 0 {
        return Err(
            sqlx::Error::Protocol("API key counter or limit is negative".to_owned()).into(),
        );
    }
    Ok(value)
}

fn record_from_row(row: &sqlx::postgres::PgRow) -> Result<StoredApiKey> {
    Ok(StoredApiKey {
        id: column(row, "id")?,
        name: column(row, "name")?,
        start: column(row, "start")?,
        reference_id: column(row, "referenceId")?,
        prefix: column(row, "prefix")?,
        key: column(row, "key")?,
        enabled: column(row, "enabled")?,
        rate_limit_enabled: column(row, "rateLimitEnabled")?,
        rate_limit_time_window: unsigned_column(row, "rateLimitTimeWindow")?,
        rate_limit_max: unsigned_column(row, "rateLimitMax")?,
        request_count: unsigned_column(row, "requestCount")?,
        expires_at_ms: optional_utc_timestamp(row, "expiresAt")?.map(|dt| dt.timestamp_millis()),
        created_at_ms: utc_timestamp(row, "createdAt")?.timestamp_millis(),
        updated_at_ms: utc_timestamp(row, "updatedAt")?.timestamp_millis(),
        last_request_ms: optional_utc_timestamp(row, "lastRequest")?
            .map(|dt| dt.timestamp_millis()),
    })
}

/// Postgres-backed `api_keys` rows.
#[derive(Clone)]
pub struct ApiKeyRepository {
    pool: PgPool,
}

impl ApiKeyRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Insert one key row (hash only — plaintext never reaches here).
    pub async fn create(&self, rec: &StoredApiKey) -> Result<StoredApiKey> {
        let mut tx = self.pool.begin().await?;
        let inserted = Self::create_on(&mut *tx, rec).await?;
        tx.commit().await?;
        Ok(inserted)
    }

    /// Insert on the caller's connection so account checks and issuance can be atomic.
    pub async fn create_on(
        conn: impl sqlx::PgExecutor<'_>,
        rec: &StoredApiKey,
    ) -> Result<StoredApiKey> {
        let sql = format!(
            r#"INSERT INTO api_keys (
              id, name, start, "referenceId", prefix, key, enabled,
              "rateLimitEnabled", "rateLimitTimeWindow", "rateLimitMax",
              "requestCount", "lastRequest", "expiresAt", "createdAt", "updatedAt"
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15)
            RETURNING {cols}"#,
            cols = COLUMNS
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(&rec.id)
            .bind(&rec.name)
            .bind(&rec.start)
            .bind(&rec.reference_id)
            .bind(&rec.prefix)
            .bind(&rec.key)
            .bind(rec.enabled)
            .bind(rec.rate_limit_enabled)
            .bind(rec.rate_limit_time_window.map(key_counter).transpose()?)
            .bind(rec.rate_limit_max.map(key_counter).transpose()?)
            .bind(rec.request_count.map(key_counter).transpose()?)
            .bind(rec.last_request_ms.map(from_epoch_millis).transpose()?)
            .bind(rec.expires_at_ms.map(from_epoch_millis).transpose()?)
            .bind(from_epoch_millis(rec.created_at_ms)?)
            .bind(from_epoch_millis(rec.updated_at_ms)?)
            .fetch_one(conn)
            .await
            .map_err(DbError::from)?;
        record_from_row(&row)
    }

    /// One user's keys, newest first (the settings list order).
    pub async fn list_for_reference(&self, reference_id: &str) -> Result<Vec<StoredApiKey>> {
        let sql = format!(
            r#"SELECT {cols} FROM api_keys WHERE "referenceId" = $1
               ORDER BY "createdAt" DESC, id DESC"#,
            cols = COLUMNS
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(reference_id)
            .fetch_all(&self.pool)
            .await
            .map_err(DbError::from)?;
        rows.iter().map(record_from_row).collect()
    }

    /// Delete one of the user's keys. Returns whether a row went away.
    pub async fn delete(&self, id: &str, reference_id: &str) -> Result<bool> {
        let done = sqlx::query(r#"DELETE FROM api_keys WHERE id = $1 AND "referenceId" = $2"#)
            .bind(id)
            .bind(reference_id)
            .execute(&self.pool)
            .await
            .map_err(DbError::from)?;
        Ok(done.rows_affected() > 0)
    }

    /// The row whose stored hash is one of `hashes` (TS b64url form and
    /// the legacy hex form), for the public verify path.
    pub async fn find_by_hashes(&self, hashes: &[String]) -> Result<Option<StoredApiKey>> {
        if hashes.is_empty() {
            return Ok(None);
        }
        let sql = format!(
            r#"SELECT {cols} FROM api_keys WHERE key = ANY($1) ORDER BY "createdAt" DESC, id DESC LIMIT 1"#,
            cols = COLUMNS
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(hashes)
            .fetch_optional(&self.pool)
            .await
            .map_err(DbError::from)?;
        row.as_ref().map(record_from_row).transpose()
    }

    /// Record a verified presentation: bump the request counter and
    /// stamp `lastRequest` (BA `verifyApiKey` bookkeeping).
    pub async fn touch(
        &self,
        id: &str,
        request_count: i64,
        last_request_ms: i64,
        updated_at_ms: i64,
    ) -> Result<()> {
        sqlx::query(
            r#"UPDATE api_keys
               SET "requestCount" = $2, "lastRequest" = $3, "updatedAt" = $4
               WHERE id = $1"#,
        )
        .bind(id)
        .bind(key_counter(request_count)?)
        .bind(from_epoch_millis(last_request_ms)?)
        .bind(from_epoch_millis(updated_at_ms)?)
        .execute(&self.pool)
        .await
        .map_err(DbError::from)?;
        Ok(())
    }
}
