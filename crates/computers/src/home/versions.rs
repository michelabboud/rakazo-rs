//! A stored home's kept revisions (TS `home-versions.ts`):
//! which saves stay restorable, recording them, pruning
//! the rest, and making an earlier one current again.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, NaiveDateTime, Utc};
use rakazo_contracts::computers::COMPUTER_RUNNING_ERROR;
use rakazo_contracts::runs::COMPUTER_RECOVERY_REQUIRED_ERROR;
use rakazo_db::system_tx::{self, Isolation};
use sqlx::{PgConnection, PgPool};

use super::random_hex;

/// The newest saves are kept whatever their day, so a bad
/// last save can be undone at once.
pub const RECENT_HOME_VERSIONS: usize = 2;
/// The first save of each of this many UTC days is kept
/// too: a computer that saves every few minutes would
/// otherwise push every good copy out within hours of
/// being damaged, and a day's first save is from before
/// anything that went wrong later that day.
pub const HOME_VERSION_DAYS: i64 = 7;
const DAY_MS: i64 = 24 * 60 * 60_000;
/// Only a computer that is not running can have its home
/// replaced.
const IDLE_STATES: [&str; 3] = ["stopped", "suspended", "error"];

/// One kept revision and when it was saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeVersion {
    pub revision: String,
    pub saved_at: DateTime<Utc>,
}

/// The stored home's current revision and its kept
/// revisions, current included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeVersions {
    pub storage_id: String,
    pub current: Option<String>,
    pub versions: Vec<HomeVersion>,
}

/// Why a version operation failed, with the client codes
/// TS names (TOOL-31's procedures map them).
#[derive(Debug, thiserror::Error)]
pub enum HomeVersionError {
    #[error("That version is no longer kept")]
    NotFound,
    #[error("Stop the computer before restoring an earlier version")]
    Running,
    #[error("The computer's files changed meanwhile. Try again.")]
    Changed,
    #[error("{0}")]
    RecoveryRequired(String),
    /// A storage or database failure surfaced raw (TS
    /// lets it propagate).
    #[error("{0}")]
    Internal(String),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

impl HomeVersionError {
    /// The client error code (TS `ClientError` first arg).
    pub fn code(&self) -> &'static str {
        match self {
            HomeVersionError::NotFound => "NOT_FOUND",
            HomeVersionError::Internal(_) | HomeVersionError::Db(_) => "INTERNAL",
            _ => "CONFLICT",
        }
    }

    /// The client error code's companion (TS third arg).
    pub fn error_code(&self) -> Option<&'static str> {
        match self {
            HomeVersionError::Running => Some(COMPUTER_RUNNING_ERROR),
            _ => None,
        }
    }
}

/// The revisions a save keeps: the current one, the
/// newest few, and the first save of each recent day.
/// Saves spread across days survive a burst of saves of a
/// damaged home.
pub fn kept_home_revisions(
    versions: &[HomeVersion],
    current: Option<&str>,
    now: DateTime<Utc>,
) -> HashSet<String> {
    let mut kept: HashSet<String> = current.map(str::to_owned).into_iter().collect();
    let mut newest: Vec<&HomeVersion> = versions.iter().collect();
    newest.sort_by_key(|version| std::cmp::Reverse(version.saved_at));
    for version in newest.iter().take(RECENT_HOME_VERSIONS) {
        kept.insert(version.revision.clone());
    }
    let first_day = now.timestamp_millis().div_euclid(DAY_MS) - (HOME_VERSION_DAYS - 1);
    let mut first_of_day: HashMap<i64, &HomeVersion> = HashMap::new();
    // Newest first, so the last one seen for a day is its
    // first save.
    for version in &newest {
        let day = version.saved_at.timestamp_millis().div_euclid(DAY_MS);
        if day >= first_day {
            first_of_day.insert(day, version);
        }
    }
    for version in first_of_day.values() {
        kept.insert(version.revision.clone());
    }
    kept
}

fn utc(millis_from_naive: NaiveDateTime) -> DateTime<Utc> {
    millis_from_naive.and_utc()
}

type StorageRow = (String, Option<String>, Option<String>);

const STORAGE_ROW_SQL: &str = r#"SELECT "id", "homeStorageId", "homeStorageRevision"
    FROM "computers" WHERE "homeKey" = $1"#;

/// The current revision and kept revisions of one home,
/// or `None` when it is not stored.
pub async fn load_home_versions(
    pool: &PgPool,
    home_key: &str,
) -> Result<Option<HomeVersions>, HomeVersionError> {
    let mut tx = system_tx::begin(
        pool,
        "list an agent home's kept versions",
        Isolation::ReadCommitted,
    )
    .await?;
    let computer: Option<StorageRow> = sqlx::query_as(STORAGE_ROW_SQL)
        .bind(home_key)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((computer_id, Some(storage_id), current)) = computer else {
        return Ok(None);
    };
    let rows: Vec<(String, NaiveDateTime)> = sqlx::query_as(
        r#"SELECT revision, "savedAt" FROM "computer_home_versions"
           WHERE "computerId" = $1 AND "storageId" = $2
           ORDER BY "savedAt" DESC"#,
    )
    .bind(&computer_id)
    .bind(&storage_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(Some(HomeVersions {
        storage_id,
        current,
        versions: rows
            .into_iter()
            .map(|(revision, saved_at)| HomeVersion {
                revision,
                saved_at: utc(saved_at),
            })
            .collect(),
    }))
}

/// What `record_home_version` needs of the computer row
/// before a save's move (TS's `computer` argument).
pub struct VersionComputer<'a> {
    pub id: &'a str,
    pub home_revision_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
}

async fn insert_version(
    conn: &mut PgConnection,
    computer_id: &str,
    storage_id: &str,
    revision: &str,
    saved_at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        r#"INSERT INTO "computer_home_versions"
             ("id", "computerId", "storageId", revision, "savedAt")
           VALUES ($1, $2, $3, $4, $5)
           ON CONFLICT ("storageId", revision) DO NOTHING"#,
    )
    .bind(format!("vh_{}", random_hex(16)))
    .bind(computer_id)
    .bind(storage_id)
    .bind(revision)
    .bind(saved_at.naive_utc())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Records `to` as a kept version saved now. A home saved
/// before versions were recorded has no row for its
/// previous revision yet; it is recorded with the time
/// that save finished.
pub async fn record_home_version(
    conn: &mut PgConnection,
    computer: &VersionComputer<'_>,
    storage_id: &str,
    from: Option<&str>,
    to: &str,
    now: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    if let Some(from) = from {
        insert_version(
            conn,
            computer.id,
            storage_id,
            from,
            computer.home_revision_at.unwrap_or(computer.updated_at),
        )
        .await?;
    }
    insert_version(conn, computer.id, storage_id, to, now).await
}

/// Forgets the versions the policy no longer keeps and
/// returns their revisions, whose objects the caller then
/// deletes. Never returns the current revision, even when
/// a restore makes one of them current meanwhile: a
/// restore locks the version's row first, so this either
/// deletes it before the restore looks or sees it current
/// afterwards and gives up.
pub async fn prune_home_versions(
    pool: &PgPool,
    home_key: &str,
    storage_id: &str,
    now: DateTime<Utc>,
) -> Result<Vec<String>, HomeVersionError> {
    let mut tx = system_tx::begin(
        pool,
        "prune an agent home's kept versions",
        Isolation::ReadCommitted,
    )
    .await?;
    let computer: Option<StorageRow> = sqlx::query_as(STORAGE_ROW_SQL)
        .bind(home_key)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((computer_id, Some(row_storage_id), current)) = computer else {
        return Ok(Vec::new());
    };
    if row_storage_id != storage_id {
        return Ok(Vec::new());
    }
    let rows: Vec<(String, String, NaiveDateTime)> = sqlx::query_as(
        r#"SELECT id, revision, "savedAt" FROM "computer_home_versions"
           WHERE "computerId" = $1 AND "storageId" = $2"#,
    )
    .bind(&computer_id)
    .bind(storage_id)
    .fetch_all(&mut *tx)
    .await?;
    let versions: Vec<HomeVersion> = rows
        .iter()
        .map(|(_, revision, saved_at)| HomeVersion {
            revision: revision.clone(),
            saved_at: utc(*saved_at),
        })
        .collect();
    let kept = kept_home_revisions(&versions, current.as_deref(), now);
    let dropped: Vec<&(String, String, NaiveDateTime)> = rows
        .iter()
        .filter(|(_, revision, _)| !kept.contains(revision))
        .collect();
    if dropped.is_empty() {
        return Ok(Vec::new());
    }
    let ids: Vec<&str> = dropped.iter().map(|(id, _, _)| id.as_str()).collect();
    sqlx::query(r#"DELETE FROM "computer_home_versions" WHERE id = ANY($1)"#)
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    let after: Option<Option<String>> =
        sqlx::query_scalar(r#"SELECT "homeStorageRevision" FROM "computers" WHERE id = $1"#)
            .bind(&computer_id)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(Some(current_now)) = after
        && dropped
            .iter()
            .any(|(_, revision, _)| revision == &current_now)
    {
        // A restore made one of them current meanwhile:
        // roll the prune back and report nothing.
        tx.rollback().await?;
        return Ok(Vec::new());
    }
    tx.commit().await?;
    Ok(dropped
        .iter()
        .map(|(_, revision, _)| revision.clone())
        .collect())
}

type RestoreRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    bool,
    Option<String>,
    Option<String>,
    Option<NaiveDateTime>,
    NaiveDateTime,
);

const RESTORE_ROW_SQL: &str = r#"SELECT id, state, "maintenanceId", "providerRef",
    "restorePending", "homeStorageId", "homeStorageRevision", "homeRevisionAt", "updatedAt"
    FROM "computers" WHERE "homeKey" = $1"#;

/// Makes a kept revision the current one, keeping the
/// revision it replaces restorable. Only a computer that
/// is not running qualifies; its next start puts the
/// restored files on it.
pub async fn restore_home_version(
    pool: &PgPool,
    home_key: &str,
    storage_id: &str,
    revision: &str,
) -> Result<(), HomeVersionError> {
    let mut tx = system_tx::begin(
        pool,
        "restore an earlier version of an agent home",
        Isolation::ReadCommitted,
    )
    .await?;
    let computer: Option<RestoreRow> = sqlx::query_as(RESTORE_ROW_SQL)
        .bind(home_key)
        .fetch_optional(&mut *tx)
        .await?;
    let Some((
        computer_id,
        state,
        maintenance_id,
        provider_ref,
        restore_pending,
        row_storage_id,
        current,
        home_revision_at,
        updated_at,
    )) = computer
    else {
        return Err(HomeVersionError::NotFound);
    };
    if row_storage_id.as_deref() != Some(storage_id) {
        return Err(HomeVersionError::NotFound);
    }
    if state == "quarantined" {
        return Err(HomeVersionError::RecoveryRequired(
            COMPUTER_RECOVERY_REQUIRED_ERROR.into(),
        ));
    }
    if !IDLE_STATES.contains(&state.as_str()) || maintenance_id.is_some() {
        return Err(HomeVersionError::Running);
    }
    if current.as_deref() == Some(revision) {
        return Ok(());
    }
    // Writing the row locks it, so a prune deleting it
    // meanwhile commits first or gives up.
    let locked = sqlx::query(
        r#"UPDATE "computer_home_versions" SET "storageId" = "storageId"
           WHERE "computerId" = $1 AND "storageId" = $2 AND revision = $3"#,
    )
    .bind(&computer_id)
    .bind(storage_id)
    .bind(revision)
    .execute(&mut *tx)
    .await?;
    if locked.rows_affected() != 1 {
        return Err(HomeVersionError::NotFound);
    }
    if let Some(current_revision) = &current {
        insert_version(
            &mut tx,
            &computer_id,
            storage_id,
            current_revision,
            home_revision_at.map(utc).unwrap_or_else(|| utc(updated_at)),
        )
        .await?;
    }
    let moved = sqlx::query(
        r#"UPDATE "computers"
           SET "homeStorageRevision" = $1, "homeRevision" = $1, "restorePending" = $2
           WHERE id = $3 AND state = $4 AND "maintenanceId" IS NULL
             AND "homeStorageId" = $5
             AND "homeStorageRevision" IS NOT DISTINCT FROM $6"#,
    )
    .bind(revision)
    .bind(restore_pending || provider_ref.is_some())
    .bind(&computer_id)
    .bind(&state)
    .bind(storage_id)
    .bind(&current)
    .execute(&mut *tx)
    .await?;
    if moved.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(());
    }
    // Another transaction changed the computer meanwhile:
    // say what it was.
    let now_row: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        r#"SELECT state, "maintenanceId", "homeStorageId" FROM "computers" WHERE id = $1"#,
    )
    .bind(&computer_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((now_state, now_maintenance, now_storage)) = now_row else {
        return Err(HomeVersionError::NotFound);
    };
    if now_storage.as_deref() != Some(storage_id) {
        return Err(HomeVersionError::NotFound);
    }
    if now_state == "quarantined" {
        return Err(HomeVersionError::RecoveryRequired(
            COMPUTER_RECOVERY_REQUIRED_ERROR.into(),
        ));
    }
    if !IDLE_STATES.contains(&now_state.as_str()) || now_maintenance.is_some() {
        return Err(HomeVersionError::Running);
    }
    Err(HomeVersionError::Changed)
}
