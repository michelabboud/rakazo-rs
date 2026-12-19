//! The database side of remote-disk homes (TS
//! `PrismaRemoteDiskHomeRecords`): which disk a homeKey is
//! attached to and its active mount token. Lifecycle claims
//! fence on `updatedAt`, so every write here writes the stamp
//! back unchanged, retrying when a claim moved it (the
//! TOOL-41 records pattern).

use std::collections::HashSet;

use chrono::{DateTime, NaiveDateTime, Utc};
use rakazo_db::system_tx::{self, Isolation};
use sqlx::PgPool;

use super::{BoxFuture, HomeError};

/// One computer's remote-disk record (TS
/// `RemoteDiskHomeRecord`).
#[derive(Clone, Debug)]
pub struct RemoteDiskHomeRecord {
    pub provider: String,
    pub disk_id: String,
    pub mount_token_id: Option<String>,
    pub home_revision: Option<String>,
}

/// Stale mount tokens to retry (homeKey, diskId, tokenId).
pub type StaleMountTokens = Vec<(String, String, String)>;

/// Persistence for remote home disks and mount tokens.
pub trait RemoteDiskHomeRecords: Send + Sync {
    fn load<'a>(
        &'a self,
        home_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteDiskHomeRecord>, HomeError>>;

    /// Attaches a disk only when the computer has none.
    fn attach<'a>(
        &'a self,
        home_key: &'a str,
        provider: &'a str,
        disk_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, HomeError>>;

    /// Records the mount token only when disk and expected
    /// token still match.
    fn set_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        disk_id: &'a str,
        expected: Option<&'a str>,
        token_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, HomeError>>;

    /// Clears the stored token only when it still matches.
    fn clear_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        token_id: &'a str,
    ) -> BoxFuture<'a, Result<(), HomeError>>;

    /// The subset of `disk_ids` a computer row still names.
    fn owned_disk_ids<'a>(
        &'a self,
        disk_ids: &'a [String],
    ) -> BoxFuture<'a, Result<HashSet<String>, HomeError>>;

    /// Stopped/suspended computers still holding a mount
    /// token past the grace age (homeKey, diskId, tokenId).
    fn stale_mount_tokens<'a>(
        &'a self,
        provider: &'a str,
        older_than_ms: i64,
    ) -> BoxFuture<'a, Result<StaleMountTokens, HomeError>>;
}

/// The Postgres records.
pub struct PgRemoteDiskRecords {
    pool: PgPool,
}

type ClaimRow = (String, NaiveDateTime);

/// (provider, disk id, mount token id, home revision).
type DiskRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn db_err(error: sqlx::Error) -> HomeError {
    HomeError::Message(error.to_string())
}

impl PgRemoteDiskRecords {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn read_claim(&self, home_key: &str) -> Result<Option<ClaimRow>, HomeError> {
        let mut tx = system_tx::begin(
            &self.pool,
            "read computer claim stamp",
            Isolation::ReadCommitted,
        )
        .await
        .map_err(db_err)?;
        let row: Option<ClaimRow> =
            sqlx::query_as(r#"SELECT id, "updatedAt" FROM computers WHERE "homeKey" = $1"#)
                .bind(home_key)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        Ok(row)
    }

    /// Runs `write(id, stamp)` until it lands, the row goes,
    /// or the condition stops matching at the same stamp;
    /// retries while a claim keeps moving the stamp (TS
    /// `updateKeepingClaim`, five attempts).
    async fn update_keeping_claim<F, Fut>(
        &self,
        home_key: &str,
        mut write: F,
    ) -> Result<bool, HomeError>
    where
        F: FnMut(&str, NaiveDateTime) -> Fut,
        Fut: std::future::Future<Output = Result<u64, HomeError>>,
    {
        for _attempt in 0..5 {
            let Some((id, stamp)) = self.read_claim(home_key).await? else {
                return Ok(false);
            };
            if write(&id, stamp).await? == 1 {
                return Ok(true);
            }
            match self.read_claim(home_key).await? {
                None => return Ok(false),
                Some((_, current)) if current == stamp => return Ok(false),
                Some(_) => continue,
            }
        }
        Ok(false)
    }
}

impl RemoteDiskHomeRecords for PgRemoteDiskRecords {
    fn load<'a>(
        &'a self,
        home_key: &'a str,
    ) -> BoxFuture<'a, Result<Option<RemoteDiskHomeRecord>, HomeError>> {
        Box::pin(async move {
            let mut tx = system_tx::begin(
                &self.pool,
                "read computer remote disk record",
                Isolation::ReadCommitted,
            )
            .await
            .map_err(db_err)?;
            let row: Option<DiskRow> = sqlx::query_as(
                r#"SELECT "homeDiskProvider", "homeDiskId",
                          "homeDiskMountTokenId", "homeRevision"
                   FROM computers WHERE "homeKey" = $1"#,
            )
            .bind(home_key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
            let Some((provider, disk_id, mount_token_id, home_revision)) = row else {
                return Ok(None);
            };
            let (Some(provider), Some(disk_id)) = (provider, disk_id) else {
                return Ok(None);
            };
            Ok(Some(RemoteDiskHomeRecord {
                provider,
                disk_id,
                mount_token_id,
                home_revision,
            }))
        })
    }

    fn attach<'a>(
        &'a self,
        home_key: &'a str,
        provider: &'a str,
        disk_id: &'a str,
    ) -> BoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let pool = &self.pool;
            self.update_keeping_claim(home_key, |id, stamp| {
                let id = id.to_owned();
                async move {
                    let mut tx = system_tx::begin(
                        pool,
                        "attach computer remote disk",
                        Isolation::ReadCommitted,
                    )
                    .await
                    .map_err(db_err)?;
                    let updated = sqlx::query(
                        r#"UPDATE "computers"
                           SET "homeDiskProvider" = $3, "homeDiskId" = $4,
                               "updatedAt" = $2
                           WHERE id = $1 AND "updatedAt" = $2
                             AND "homeDiskId" IS NULL"#,
                    )
                    .bind(&id)
                    .bind(stamp)
                    .bind(provider)
                    .bind(disk_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    let rows = updated.rows_affected();
                    tx.commit().await.map_err(db_err)?;
                    Ok(rows)
                }
            })
            .await
        })
    }

    fn set_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        disk_id: &'a str,
        expected: Option<&'a str>,
        token_id: Option<&'a str>,
    ) -> BoxFuture<'a, Result<bool, HomeError>> {
        Box::pin(async move {
            let pool = &self.pool;
            self.update_keeping_claim(home_key, |id, stamp| {
                let id = id.to_owned();
                async move {
                    let mut tx = system_tx::begin(
                        pool,
                        "record computer remote disk mount token",
                        Isolation::ReadCommitted,
                    )
                    .await
                    .map_err(db_err)?;
                    let updated = sqlx::query(
                        r#"UPDATE "computers"
                           SET "homeDiskMountTokenId" = $3, "updatedAt" = $2
                           WHERE id = $1 AND "updatedAt" = $2
                             AND "homeDiskId" = $4
                             AND "homeDiskMountTokenId" IS NOT DISTINCT FROM $5"#,
                    )
                    .bind(&id)
                    .bind(stamp)
                    .bind(token_id)
                    .bind(disk_id)
                    .bind(expected)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    let rows = updated.rows_affected();
                    tx.commit().await.map_err(db_err)?;
                    Ok(rows)
                }
            })
            .await
        })
    }

    fn clear_mount_token<'a>(
        &'a self,
        home_key: &'a str,
        token_id: &'a str,
    ) -> BoxFuture<'a, Result<(), HomeError>> {
        Box::pin(async move {
            let pool = &self.pool;
            self.update_keeping_claim(home_key, |id, stamp| {
                let id = id.to_owned();
                async move {
                    let mut tx = system_tx::begin(
                        pool,
                        "clear computer remote disk mount token",
                        Isolation::ReadCommitted,
                    )
                    .await
                    .map_err(db_err)?;
                    let updated = sqlx::query(
                        r#"UPDATE "computers"
                           SET "homeDiskMountTokenId" = NULL, "updatedAt" = $2
                           WHERE id = $1 AND "updatedAt" = $2
                             AND "homeDiskMountTokenId" = $3"#,
                    )
                    .bind(&id)
                    .bind(stamp)
                    .bind(token_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
                    let rows = updated.rows_affected();
                    tx.commit().await.map_err(db_err)?;
                    Ok(rows)
                }
            })
            .await?;
            Ok(())
        })
    }

    fn owned_disk_ids<'a>(
        &'a self,
        disk_ids: &'a [String],
    ) -> BoxFuture<'a, Result<HashSet<String>, HomeError>> {
        Box::pin(async move {
            let mut owned: HashSet<String> = HashSet::new();
            for batch in disk_ids.chunks(500) {
                let mut tx = system_tx::begin(
                    &self.pool,
                    "find owned computer remote disks",
                    Isolation::ReadCommitted,
                )
                .await
                .map_err(db_err)?;
                let rows: Vec<(String,)> = sqlx::query_as(
                    r#"SELECT "homeDiskId" FROM computers
                       WHERE "homeDiskId" = ANY($1)"#,
                )
                .bind(batch)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
                for (disk_id,) in rows {
                    owned.insert(disk_id);
                }
            }
            Ok(owned)
        })
    }

    fn stale_mount_tokens<'a>(
        &'a self,
        provider: &'a str,
        older_than_ms: i64,
    ) -> BoxFuture<'a, Result<StaleMountTokens, HomeError>> {
        Box::pin(async move {
            let older_than = DateTime::<Utc>::from_timestamp_millis(older_than_ms)
                .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
            let mut tx = system_tx::begin(
                &self.pool,
                "find stale computer remote disk mount tokens",
                Isolation::ReadCommitted,
            )
            .await
            .map_err(db_err)?;
            let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
                r#"SELECT "homeKey", "homeDiskId", "homeDiskMountTokenId"
                   FROM computers
                   WHERE state IN ('stopped', 'suspended')
                     AND "updatedAt" < $2
                     AND "homeDiskProvider" = $1
                     AND "homeDiskId" IS NOT NULL
                     AND "homeDiskMountTokenId" IS NOT NULL
                   LIMIT 500"#,
            )
            .bind(provider)
            .bind(older_than.naive_utc())
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;
            Ok(rows
                .into_iter()
                .filter_map(|(home_key, disk_id, token_id)| Some((home_key, disk_id?, token_id?)))
                .collect())
        })
    }
}
