//! The database side of stored homes (TS
//! `PrismaAgentHomeRecords`): where a home is stored and
//! the key that seals it, one row per home, deleted with
//! its computer. Data keys live on the home's computer
//! row, wrapped by the space's content key, bound to that
//! row and the storage id.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use base64::Engine as _;
use chrono::{DateTime, NaiveDateTime, Utc};
use rakazo_auth::content_crypto::{
    ContentLocation, DataKey, ciphertext_key_id, decrypt_text, encrypt_text,
};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::leases::{HeldLease, LeaseError, assert_held};
use rakazo_db::system_tx::{self, Isolation};
use sqlx::PgPool;

use super::versions::{self, HomeVersionError, HomeVersions, VersionComputer};
use super::{HomeError, random_hex};

/// Why a records operation failed. `LeaseLost` is kept
/// apart because a save discards its upload for it alone
/// (TS `LeaseLostError`).
#[derive(Debug, thiserror::Error)]
pub enum RecordsError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    #[error("{0}")]
    Content(String),
    #[error(transparent)]
    Versions(#[from] HomeVersionError),
    #[error("Lost the lease on {0}")]
    LeaseLost(String),
    #[error("{0}")]
    Message(String),
}

impl From<RecordsError> for HomeVersionError {
    fn from(error: RecordsError) -> Self {
        match error {
            RecordsError::Versions(version) => version,
            RecordsError::Db(error) => HomeVersionError::Db(error),
            RecordsError::Content(message) => HomeVersionError::Internal(message),
            RecordsError::LeaseLost(key) => {
                HomeVersionError::Internal(format!("Lost the lease on {key}"))
            }
            RecordsError::Message(message) => HomeVersionError::Internal(message),
        }
    }
}

fn lease_lost(error: LeaseError) -> RecordsError {
    match error {
        LeaseError::Lost(key) => RecordsError::LeaseLost(key),
        LeaseError::Database(error) => RecordsError::Db(error),
        LeaseError::Held(key) => RecordsError::LeaseLost(key),
    }
}

/// Where a home's revisions are stored and the key that
/// seals them (TS `StoredHome`).
#[derive(Clone, Debug)]
pub struct StoredHome {
    /// Random, so object keys say nothing about the bot,
    /// user or space.
    pub storage_id: String,
    /// The current revision, or `None` before the first save.
    pub revision: Option<String>,
    pub key: DataKey,
}

/// A mounted home's save checkpoint (TS
/// `MountedHomeCheckpoint`): the lease it runs under, when
/// it started, and the screen generation it must still be.
#[derive(Clone, Debug)]
pub struct MountedCheckpoint {
    pub lease: HeldLease,
    pub at: DateTime<Utc>,
    pub screen_generation: i32,
}

/// What a save publishes as it lands its move (TS
/// `HomePublication`): the marker write, committed with
/// the move or not at all, and the checkpoint when the
/// copy is one a machine mounts.
pub struct HomePublication<'a> {
    pub write_proposal: &'a mut (dyn FnMut() -> Result<(), HomeError> + Send + 'a),
    pub checkpoint: Option<MountedCheckpoint>,
}

type StorageRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<NaiveDateTime>,
    NaiveDateTime,
);

const STORAGE_ROW_SQL: &str = r#"SELECT id, "spaceId", "homeStorageId", "homeStorageKey",
    "homeStorageRevision", "homeRevisionAt", "updatedAt"
    FROM "computers" WHERE "homeKey" = $1"#;

fn key_location(computer_id: &str, storage_id: &str) -> ContentLocation {
    ContentLocation {
        table: "computers".into(),
        column: "homeStorageKey".into(),
        row_id: computer_id.to_owned(),
        owner: storage_id.to_owned(),
    }
}

/// The database side of stored homes.
pub struct PgHomeRecords {
    pool: PgPool,
    ring: Arc<ContentKeyRing>,
}

impl PgHomeRecords {
    pub fn new(pool: PgPool, ring: Arc<ContentKeyRing>) -> Self {
        Self { pool, ring }
    }

    // The caller already decided who may use this home;
    // the row only says where it is stored.
    async fn row(&self, home_key: &str) -> Result<Option<StorageRow>, RecordsError> {
        let mut tx = system_tx::begin(
            &self.pool,
            "resolve where an agent home is stored",
            Isolation::ReadCommitted,
        )
        .await?;
        let row: Option<StorageRow> = sqlx::query_as(STORAGE_ROW_SQL)
            .bind(home_key)
            .fetch_optional(&mut *tx)
            .await?;
        Ok(row)
    }

    /// The space key by id, loaded from `space_keys` on a
    /// ring miss (TS ring `byId`).
    async fn key_by_id(&self, key_id: &str) -> Result<DataKey, RecordsError> {
        if let Some(key) = self.ring.key_by_id(key_id) {
            return Ok(key);
        }
        let mut tx = system_tx::begin(
            &self.pool,
            "resolve a stored home's space key",
            Isolation::ReadCommitted,
        )
        .await?;
        let row: Option<(String, String, i32, String, String)> = sqlx::query_as(
            r#"SELECT id, "spaceId", version, "masterKeyId", "wrappedKey"
               FROM "space_keys" WHERE id = $1"#,
        )
        .bind(key_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some((id, space_id, version, master, wrapped)) = row else {
            return Err(RecordsError::Content(
                "Encrypted content names a space key that no longer exists".into(),
            ));
        };
        let key = self
            .ring
            .register_record(&id, &space_id, i64::from(version), &master, &wrapped)
            .map_err(RecordsError::Content)?;
        Ok(key)
    }

    /// A wrapped key copied to another computer row, or
    /// another space, fails to unwrap.
    async fn unwrap(
        &self,
        computer_id: &str,
        space_id: &str,
        storage_id: &str,
        wrapped: &str,
    ) -> Result<DataKey, RecordsError> {
        let malformed = || RecordsError::Content("Stored home key is malformed".into());
        let Some(space_key_id) = ciphertext_key_id(wrapped) else {
            return Err(malformed());
        };
        let space_key = self.key_by_id(space_key_id).await?;
        if space_key.space_id != space_id {
            return Err(RecordsError::Content(
                "Stored home key belongs to another space".into(),
            ));
        }
        let text = decrypt_text(&space_key, &key_location(computer_id, storage_id), wrapped)
            .map_err(|error| RecordsError::Content(error.0))?;
        let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
        let key_bytes = base64::engine::general_purpose::STANDARD
            .decode(compact)
            .map_err(|_| malformed())?;
        if key_bytes.len() != 32 {
            return Err(malformed());
        }
        Ok(DataKey {
            id: storage_id.to_owned(),
            space_id: space_id.to_owned(),
            version: 1,
            key: key_bytes,
        })
    }

    /// Undefined until the home is first saved, or when it
    /// has no computer.
    pub async fn load(&self, home_key: &str) -> Result<Option<StoredHome>, RecordsError> {
        let Some(row) = self.row(home_key).await? else {
            return Ok(None);
        };
        let (computer_id, space_id, storage_id, wrapped, revision, _, _) = row;
        let (Some(storage_id), Some(wrapped)) = (storage_id, wrapped) else {
            return Ok(None);
        };
        let key = self
            .unwrap(&computer_id, &space_id, &storage_id, &wrapped)
            .await?;
        Ok(Some(StoredHome {
            storage_id,
            revision,
            key,
        }))
    }

    /// Creates the storage id and data key on first save.
    /// Undefined when there is no computer.
    pub async fn create(&self, home_key: &str) -> Result<Option<StoredHome>, RecordsError> {
        let Some(row) = self.row(home_key).await? else {
            return Ok(None);
        };
        if row.2.is_none() {
            let storage_id = random_hex(16);
            let mut conn = self.pool.acquire().await?;
            let space_key =
                rakazo_db::home_rows::home_memory_key(&mut conn, &self.ring, &row.1).await?;
            let mut key_bytes = [0u8; 32];
            getrandom::fill(&mut key_bytes).expect("system random source unavailable");
            let wrapped = encrypt_text(
                &space_key,
                &key_location(&row.0, &storage_id),
                &base64::engine::general_purpose::STANDARD.encode(key_bytes),
            );
            // Two first saves can race; the loser uses the
            // winner's key. Lifecycle claims fence on
            // `updatedAt`, so the write writes it back and
            // requires the value it read, retrying if a
            // claim moved it.
            for _attempt in 0..5 {
                let Some(before) = self.row(home_key).await? else {
                    break;
                };
                let mut tx = system_tx::begin(
                    &self.pool,
                    "create an agent home's storage key",
                    Isolation::ReadCommitted,
                )
                .await?;
                let updated = sqlx::query(
                    r#"UPDATE "computers"
                       SET "homeStorageId" = $1, "homeStorageKey" = $2,
                           "homeStorageRevision" = NULL, "updatedAt" = $3
                       WHERE id = $4 AND "updatedAt" = $3
                         AND "homeStorageId" IS NULL"#,
                )
                .bind(&storage_id)
                .bind(&wrapped)
                .bind(before.6)
                .bind(&before.0)
                .execute(&mut *tx)
                .await?;
                let landed = updated.rows_affected() == 1;
                tx.commit().await?;
                if landed {
                    break;
                }
                let current = self.row(home_key).await?;
                match current {
                    None => break,
                    Some(current) if current.6 == before.6 => break,
                    Some(_) => continue,
                }
            }
        }
        self.load(home_key).await
    }

    /// Moves the current revision from `from` to `to` and
    /// keeps `to` as a version; false when another save got
    /// there first. With a checkpoint the move also needs
    /// the lease held and the same screen generation, and
    /// the marker proposal is written inside the same
    /// transaction, after the move (the row lock is held
    /// until commit, so a losing save never writes it).
    pub async fn advance(
        &self,
        home_key: &str,
        storage_id: &str,
        from: Option<&str>,
        to: &str,
        mut publication: Option<HomePublication<'_>>,
    ) -> Result<bool, RecordsError> {
        let checkpoint = publication
            .as_ref()
            .and_then(|publication| publication.checkpoint.clone());
        for _attempt in 0..5 {
            let Some(row) = self.row(home_key).await? else {
                return Ok(false);
            };
            let mut tx = system_tx::begin(
                &self.pool,
                "record an agent home's saved revision",
                Isolation::ReadCommitted,
            )
            .await?;
            if let Some(checkpoint) = &checkpoint {
                checkpoint.lease.assert_live().map_err(lease_lost)?;
                assert_held(&mut tx, &checkpoint.lease)
                    .await
                    .map_err(lease_lost)?;
            }
            let updated = match &checkpoint {
                Some(checkpoint) => {
                    sqlx::query(
                        r#"UPDATE "computers"
                           SET "homeStorageRevision" = $1, "homeRevision" = $1,
                               "homeRevisionAt" = $2, "updatedAt" = $3
                           WHERE id = $4 AND "updatedAt" = $3
                             AND "homeStorageId" = $5
                             AND "homeStorageRevision" IS NOT DISTINCT FROM $6
                             AND state = 'running' AND "screenGeneration" = $7"#,
                    )
                    .bind(to)
                    .bind(checkpoint.at.naive_utc())
                    .bind(row.6)
                    .bind(&row.0)
                    .bind(storage_id)
                    .bind(from)
                    .bind(checkpoint.screen_generation)
                    .execute(&mut *tx)
                    .await?
                }
                None => {
                    sqlx::query(
                        r#"UPDATE "computers"
                           SET "homeStorageRevision" = $1, "updatedAt" = $2
                           WHERE id = $3 AND "updatedAt" = $2
                             AND "homeStorageId" = $4
                             AND "homeStorageRevision" IS NOT DISTINCT FROM $5"#,
                    )
                    .bind(to)
                    .bind(row.6)
                    .bind(&row.0)
                    .bind(storage_id)
                    .bind(from)
                    .execute(&mut *tx)
                    .await?
                }
            };
            if updated.rows_affected() == 1 {
                let computer = VersionComputer {
                    id: &row.0,
                    home_revision_at: row.5.map(|at| at.and_utc()),
                    updated_at: row.6.and_utc(),
                };
                versions::record_home_version(&mut tx, &computer, storage_id, from, to, Utc::now())
                    .await?;
                if let Some(checkpoint) = &checkpoint {
                    checkpoint.lease.assert_live().map_err(lease_lost)?;
                }
                if let Some(publication) = publication.as_mut() {
                    // The successful move holds the row lock
                    // until commit; a lost commit reply still
                    // leaves the recoverable proposal.
                    (publication.write_proposal)()
                        .map_err(|error| RecordsError::Message(error.to_string()))?;
                }
                tx.commit().await?;
                return Ok(true);
            }
            drop(tx);
            let current = self.row(home_key).await?;
            match current {
                None => return Ok(false),
                Some(current) if current.6 == row.6 => return Ok(false),
                Some(_) => continue,
            }
        }
        Ok(false)
    }

    /// Forgets the versions no longer kept and returns
    /// their revisions, never the current one.
    pub async fn prune(
        &self,
        home_key: &str,
        storage_id: &str,
        now: DateTime<Utc>,
    ) -> Result<Vec<String>, RecordsError> {
        Ok(versions::prune_home_versions(&self.pool, home_key, storage_id, now).await?)
    }

    /// The kept versions, current included. Undefined when
    /// the home is not stored.
    pub async fn versions(&self, home_key: &str) -> Result<Option<HomeVersions>, RecordsError> {
        Ok(versions::load_home_versions(&self.pool, home_key).await?)
    }

    /// Makes a kept version current, keeping the one it
    /// replaces.
    pub async fn restore(
        &self,
        home_key: &str,
        storage_id: &str,
        revision: &str,
    ) -> Result<(), RecordsError> {
        Ok(versions::restore_home_version(&self.pool, home_key, storage_id, revision).await?)
    }

    /// The computer kind of each home that still has a
    /// computer.
    pub async fn kinds(
        &self,
        home_keys: &[String],
    ) -> Result<HashMap<String, String>, RecordsError> {
        let mut kinds = HashMap::new();
        for chunk in home_keys.chunks(1000) {
            let mut tx = system_tx::begin(
                &self.pool,
                "find which cached agent homes this host may remove",
                Isolation::ReadCommitted,
            )
            .await?;
            let rows: Vec<(String, String)> = sqlx::query_as(
                r#"SELECT "homeKey", kind FROM "computers" WHERE "homeKey" = ANY($1)"#,
            )
            .bind(chunk)
            .fetch_all(&mut *tx)
            .await?;
            for (home_key, kind) in rows {
                kinds.insert(home_key, kind);
            }
        }
        Ok(kinds)
    }

    /// The current and kept revisions of each storage id
    /// that still belongs to a home.
    pub async fn revisions(
        &self,
        storage_ids: &[String],
    ) -> Result<HashMap<String, HashSet<String>>, RecordsError> {
        let mut kept: HashMap<String, HashSet<String>> = HashMap::new();
        for chunk in storage_ids.chunks(1000) {
            let mut tx = system_tx::begin(
                &self.pool,
                "find which stored agent homes still exist",
                Isolation::ReadCommitted,
            )
            .await?;
            type RevisionRow = (
                Option<String>,
                Option<String>,
                Option<String>,
                Option<String>,
            );
            let rows: Vec<RevisionRow> = sqlx::query_as(
                r#"SELECT c."homeStorageId", c."homeStorageRevision",
                          v."storageId", v.revision
                   FROM "computers" c
                   LEFT JOIN "computer_home_versions" v
                     ON v."computerId" = c.id AND v."storageId" = ANY($1)
                   WHERE c."homeStorageId" = ANY($1)"#,
            )
            .bind(chunk)
            .fetch_all(&mut *tx)
            .await?;
            for (storage_id, current, version_storage, version_revision) in rows {
                let Some(storage_id) = storage_id else {
                    continue;
                };
                let revisions = kept.entry(storage_id.clone()).or_default();
                if let Some(current) = current {
                    revisions.insert(current);
                }
                if version_storage.as_deref() == Some(storage_id.as_str())
                    && let Some(revision) = version_revision
                {
                    revisions.insert(revision);
                }
            }
        }
        Ok(kept)
    }
}
