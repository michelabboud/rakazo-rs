//! TS source: ~/projects/rakazo/packages/db/src/database/deferred-migrations.ts
//! TS source: ~/projects/rakazo/packages/db/src/database/migrate.ts
//!
//! SQLx migration runner for the embedded base schema
//! (`migrations/0001_base.sql`, exposed as `BASE_SCHEMA_SQL`). Applies
//! pending migrations idempotently: every applied migration is recorded in
//! `rakazo_schema_migrations` (name + checksum of its SQL) inside the same
//! transaction as the migration itself, so a second run is a no-op and a
//! changed migration file is detected instead of silently skipped.
//!
//! Deferred migrations keep the TS rule from `deferred.rs`: a migration
//! whose SQL starts with `-- deferred` is held back one release (recorded
//! via `RECORD_DEFERRED_SEEN_SQL`) and applied on a later run, and a failed
//! run forgets the hold (`FORGET_DEFERRED_SQL`). A database with no applied
//! migrations holds nothing back.
//!
//! The runner is deliberately engine-only (no binary wiring): callers pass
//! any `PgPool` — the migration-owner pool from `pool.rs` in production, or
//! a plain sqlx pool from a CLI/test — via [`migrate_all`], which needs no
//! `bins/api` involvement. Concurrent deploy runs are serialized with a
//! session advisory lock.

use std::collections::HashSet;
use std::time::Duration;

use sqlx::Row;
use sqlx::postgres::PgConnection;
use sqlx::{AssertSqlSafe, Connection, PgPool};

use crate::deferred::{
    CREATE_DEFERRED_MIGRATIONS_TABLE_SQL, FORGET_DEFERRED_SQL, RECORD_DEFERRED_SEEN_SQL,
    deferred_names, held_back, is_one_transaction,
};
use crate::error::{DbError, Result};
use crate::schema_export::BASE_SCHEMA_SQL;

/// Name recorded for the embedded base migration.
pub const BASE_MIGRATION_NAME: &str = "0001_base";
/// Tracking table holding one row per applied migration.
pub const SCHEMA_MIGRATIONS_TABLE: &str = "rakazo_schema_migrations";
/// Creates the tracking table (`name` PK, SQL `checksum`, apply time).
pub const CREATE_SCHEMA_MIGRATIONS_TABLE_SQL: &str = "CREATE TABLE IF NOT EXISTS \"rakazo_schema_migrations\" (name TEXT PRIMARY KEY, checksum TEXT NOT NULL, applied_at TIMESTAMPTZ NOT NULL DEFAULT now())";
/// Lists applied migration names and their recorded checksums.
pub const LIST_APPLIED_SQL: &str =
    "SELECT name, checksum FROM \"rakazo_schema_migrations\" ORDER BY name";
/// Lists migrations whose deferred hold has been recorded.
pub const LIST_DEFERRED_SEEN_SQL: &str = "SELECT name FROM \"_deferred_migrations\" ORDER BY name";
/// Records one applied migration. `ON CONFLICT DO NOTHING` keeps a racing
/// second insert harmless (the advisory lock already serializes runners).
pub const RECORD_MIGRATION_SQL: &str = "INSERT INTO \"rakazo_schema_migrations\" (name, checksum) VALUES ($1, $2) ON CONFLICT DO NOTHING";
/// Session advisory-lock key serializing migration runs ("RAKAZOMIG").
pub const MIGRATION_LOCK_KEY: i64 = 0x5241_4B5A_4F4D_4947;

/// One named migration: SQL applied at most once, tracked by `name`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Migration {
    pub name: String,
    pub sql: String,
}

impl Migration {
    pub fn new(name: &str, sql: &str) -> Self {
        Self {
            name: name.to_owned(),
            sql: sql.to_owned(),
        }
    }

    /// FNV-1a checksum of the SQL, as 16 lowercase hex digits.
    pub fn checksum(&self) -> String {
        checksum_of(&self.sql)
    }
}

/// FNV-1a 64-bit hash of `sql` (no extra dependency; drift detection only,
/// not a security digest).
pub fn checksum_of(sql: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in sql.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The migrations this crate ships: the embedded 183-table base schema.
pub fn base_migrations() -> Vec<Migration> {
    vec![Migration::new(BASE_MIGRATION_NAME, BASE_SCHEMA_SQL)]
}

/// Pure planning result for one run: what to apply now, what stays held
/// back one release, and which held names still need recording as seen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationPlan {
    /// Pending migrations to apply this run, in name order.
    pub to_apply: Vec<Migration>,
    /// Deferred migrations held back this run, in name order.
    pub held_back: Vec<String>,
    /// Held names not yet in `_deferred_migrations`; record these via
    /// `RECORD_DEFERRED_SEEN_SQL` before applying.
    pub deferred_first_seen: Vec<String>,
}

impl MigrationPlan {
    pub fn is_noop(&self) -> bool {
        self.to_apply.is_empty()
    }
}

/// Plans one run from the candidate migrations and the recorded state
/// (`applied` names, `_deferred_migrations` rows, and optionally the
/// previous deployment's migration inventory). Candidates are applied in
/// name order; duplicates keep the first SQL seen for a name. Deferred
/// selection is delegated to [`held_back`]: with no applied migrations
/// nothing is held, so a fresh database takes the base schema (deferred
/// or not) right away.
pub fn plan_migrations(
    candidates: &[Migration],
    applied: &HashSet<String>,
    seen_before: &HashSet<String>,
    previous: Option<&HashSet<String>>,
) -> MigrationPlan {
    let mut ordered: Vec<&Migration> = Vec::new();
    let mut names: HashSet<&str> = HashSet::new();
    let mut sorted: Vec<&Migration> = candidates.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    for migration in sorted {
        if names.insert(migration.name.as_str()) {
            ordered.push(migration);
        }
    }
    let deferred = deferred_names(ordered.iter().map(|m| (m.name.as_str(), m.sql.as_str())));
    let applied_arg = if applied.is_empty() {
        None
    } else {
        Some(applied)
    };
    let held = held_back(&deferred, applied_arg, seen_before, previous);
    let held_set: HashSet<&str> = held.iter().map(String::as_str).collect();
    let to_apply: Vec<Migration> = ordered
        .iter()
        .filter(|m| !applied.contains(&m.name) && !held_set.contains(m.name.as_str()))
        .map(|m| (*m).clone())
        .collect();
    let deferred_first_seen: Vec<String> = held
        .iter()
        .filter(|name| !seen_before.contains(*name))
        .cloned()
        .collect();
    MigrationPlan {
        to_apply,
        held_back: held,
        deferred_first_seen,
    }
}

/// Outcome of [`migrate_all`]: what this run applied, what was already
/// recorded before it started, and what remains held back one release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub applied_now: Vec<String>,
    pub already_applied: Vec<String>,
    pub held_back: Vec<String>,
}

fn configuration_error(message: String) -> DbError {
    DbError::Sqlx(sqlx::Error::Configuration(message.into()))
}

/// Applies the embedded base migration (`0001_base`) to `pool`, recording
/// it in `rakazo_schema_migrations`. Idempotent: when the base migration is
/// already recorded (with a matching checksum) this is a no-op. Runs on a
/// single connection under a session advisory lock, so concurrent deploy
/// runs serialize instead of racing the DDL. Intended for the
/// migration-owner pool; needs no `bins/api` wiring, so a standalone CLI
/// can call it directly (`migrate_all(&pool).await`).
pub async fn migrate_all(pool: &PgPool) -> Result<MigrationReport> {
    migrate_with(pool, &base_migrations(), None).await
}

/// [`migrate_all`] over an explicit candidate list, with the optional
/// previous-deployment inventory from `deferred.rs`. Deferred candidates
/// are recorded via `RECORD_DEFERRED_SEEN_SQL` and held back one release;
/// if applying any migration fails, this run's holds are forgotten
/// (`FORGET_DEFERRED_SQL`) before the error is returned.
pub async fn migrate_with(
    pool: &PgPool,
    candidates: &[Migration],
    previous: Option<&HashSet<String>>,
) -> Result<MigrationReport> {
    let mut conn = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await?;
    let result = run_locked(&mut conn, candidates, previous).await;
    // Session lock: released explicitly here, and by the server if this
    // connection closes for any other reason.
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    result
}

async fn run_locked(
    conn: &mut PgConnection,
    candidates: &[Migration],
    previous: Option<&HashSet<String>>,
) -> Result<MigrationReport> {
    sqlx::raw_sql(CREATE_SCHEMA_MIGRATIONS_TABLE_SQL)
        .execute(&mut *conn)
        .await?;
    sqlx::raw_sql(CREATE_DEFERRED_MIGRATIONS_TABLE_SQL)
        .execute(&mut *conn)
        .await?;

    let applied_rows = sqlx::query(LIST_APPLIED_SQL).fetch_all(&mut *conn).await?;
    let mut applied: HashSet<String> = HashSet::new();
    let mut recorded_checksums: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for row in &applied_rows {
        let name: String = row.try_get("name")?;
        let checksum: String = row.try_get("checksum")?;
        applied.insert(name.clone());
        recorded_checksums.insert(name, checksum);
    }

    // A recorded migration whose SQL changed since it was applied must
    // never pass silently: fail the run before applying anything new.
    for migration in candidates {
        if let Some(recorded) = recorded_checksums.get(&migration.name)
            && *recorded != migration.checksum()
        {
            return Err(configuration_error(format!(
                "migration {} checksum drift: recorded {recorded}, current {}",
                migration.name,
                migration.checksum()
            )));
        }
    }

    let seen_rows = sqlx::query(LIST_DEFERRED_SEEN_SQL)
        .fetch_all(&mut *conn)
        .await?;
    let seen_before: HashSet<String> = seen_rows
        .iter()
        .map(|row| row.try_get::<String, _>("name"))
        .collect::<std::result::Result<_, _>>()?;

    let plan = plan_migrations(candidates, &applied, &seen_before, previous);

    if !plan.deferred_first_seen.is_empty() {
        sqlx::query(RECORD_DEFERRED_SEEN_SQL)
            .bind(&plan.deferred_first_seen)
            .execute(&mut *conn)
            .await?;
    }

    let mut applied_now: Vec<String> = Vec::new();
    for migration in &plan.to_apply {
        if let Err(error) = apply_one(conn, migration).await {
            if !plan.held_back.is_empty() {
                let _ = sqlx::query(FORGET_DEFERRED_SQL)
                    .bind(&plan.held_back)
                    .execute(&mut *conn)
                    .await;
            }
            return Err(error.into());
        }
        applied_now.push(migration.name.clone());
    }

    if !applied_now.is_empty() || !plan.held_back.is_empty() {
        tracing::info!(
            applied_now = ?applied_now,
            held_back = ?plan.held_back,
            "rakazo migrations applied"
        );
    }

    let mut already_applied: Vec<String> = applied.into_iter().collect();
    already_applied.sort();
    Ok(MigrationReport {
        applied_now,
        already_applied,
        held_back: plan.held_back,
    })
}

/// Waits between lock-conflict retries of a one-transaction step (M5).
const LOCK_RETRY_WAITS: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(10)];

fn is_lock_conflict(error: &sqlx::Error) -> bool {
    matches!(
        error.as_database_error().and_then(|db| db.code()).as_deref(),
        Some("40P01" | "55P03")
    )
}

async fn apply_one(
    conn: &mut PgConnection,
    migration: &Migration,
) -> std::result::Result<(), sqlx::Error> {
    let checksum = migration.checksum();
    if is_one_transaction(&migration.sql) {
        // M5: a step waits at most 5 s for a lock; a lock conflict
        // (40P01/55P03) on a one-transaction step retries after 2 s and
        // after 10 s, so the old release keeps running beside this run.
        let mut waits = LOCK_RETRY_WAITS.iter();
        loop {
            match apply_one_transaction(conn, migration, &checksum).await {
                Ok(()) => return Ok(()),
                Err(error) => match waits.next() {
                    Some(wait) if is_lock_conflict(&error) => {
                        tokio::time::sleep(*wait).await;
                    }
                    _ => return Err(error),
                },
            }
        }
    } else {
        // Migration SQL is trusted embedded/caller DDL, never user input.
        sqlx::raw_sql(AssertSqlSafe(migration.sql.as_str()))
            .execute(&mut *conn)
            .await?;
        sqlx::query(RECORD_MIGRATION_SQL)
            .bind(&migration.name)
            .bind(&checksum)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn apply_one_transaction(
    conn: &mut PgConnection,
    migration: &Migration,
    checksum: &str,
) -> std::result::Result<(), sqlx::Error> {
    let mut tx = conn.begin().await?;
    sqlx::query("SET LOCAL lock_timeout = '5s'")
        .execute(&mut *tx)
        .await?;
    // Migration SQL is trusted embedded/caller DDL, never user input.
    sqlx::raw_sql(AssertSqlSafe(migration.sql.as_str()))
        .execute(&mut *tx)
        .await?;
    sqlx::query(RECORD_MIGRATION_SQL)
        .bind(&migration.name)
        .bind(checksum)
        .execute(&mut *tx)
        .await?;
    tx.commit().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| (*n).to_owned()).collect()
    }

    fn names(migrations: &[Migration]) -> Vec<String> {
        migrations.iter().map(|m| m.name.clone()).collect()
    }

    #[test]
    fn base_migrations_is_the_183_table_base() {
        let migrations = base_migrations();
        assert_eq!(migrations.len(), 1);
        assert_eq!(migrations[0].name, BASE_MIGRATION_NAME);
        assert_eq!(migrations[0].sql, BASE_SCHEMA_SQL);
        assert_eq!(
            migrations[0].sql.matches("CREATE TABLE public.").count()
                + migrations[0].sql.matches("CREATE TABLE rakazo_private.").count(),
            crate::schema_export::BASE_TABLE_COUNT
        );
        assert!(!crate::deferred::is_deferred(&migrations[0].sql));
        assert!(is_one_transaction(&migrations[0].sql));
    }

    #[test]
    fn fresh_database_applies_base_immediately() {
        let plan = plan_migrations(&base_migrations(), &HashSet::new(), &HashSet::new(), None);
        assert_eq!(names(&plan.to_apply), vec![BASE_MIGRATION_NAME]);
        assert!(plan.held_back.is_empty());
        assert!(plan.deferred_first_seen.is_empty());
        assert!(!plan.is_noop());
    }

    #[test]
    fn already_applied_is_noop() {
        let plan = plan_migrations(
            &base_migrations(),
            &set(&[BASE_MIGRATION_NAME]),
            &HashSet::new(),
            None,
        );
        assert!(plan.is_noop());
        assert!(plan.to_apply.is_empty());
    }

    #[test]
    fn deferred_held_one_release_then_applied() {
        let candidates = vec![
            Migration::new("0001_add", "ALTER TABLE t ADD COLUMN c INT;"),
            Migration::new("0002_drop", "-- deferred\nALTER TABLE t DROP COLUMN c;"),
        ];
        // First sight on a non-fresh database: drop held, add applies.
        let plan = plan_migrations(&candidates, &set(&["0000_init"]), &HashSet::new(), None);
        assert_eq!(names(&plan.to_apply), vec!["0001_add"]);
        assert_eq!(plan.held_back, vec!["0002_drop"]);
        assert_eq!(plan.deferred_first_seen, vec!["0002_drop"]);
        // Second run (seen recorded): the drop applies.
        let plan = plan_migrations(
            &candidates,
            &set(&["0000_init", "0001_add"]),
            &set(&["0002_drop"]),
            None,
        );
        assert_eq!(names(&plan.to_apply), vec!["0002_drop"]);
        assert!(plan.held_back.is_empty());
        assert!(plan.deferred_first_seen.is_empty());
    }

    #[test]
    fn fresh_database_never_holds_deferred() {
        let candidates = vec![Migration::new(
            "0001_drop",
            "-- deferred\nALTER TABLE t DROP COLUMN c;",
        )];
        let plan = plan_migrations(&candidates, &HashSet::new(), &HashSet::new(), None);
        assert_eq!(names(&plan.to_apply), vec!["0001_drop"]);
        assert!(plan.held_back.is_empty());
    }

    #[test]
    fn previous_inventory_forces_hold_in_plan() {
        let candidates = vec![Migration::new(
            "0002_drop",
            "-- deferred\nALTER TABLE t DROP COLUMN c;",
        )];
        let plan = plan_migrations(
            &candidates,
            &set(&["0001_add"]),
            &set(&["0002_drop"]),
            Some(&set(&["0001_add"])),
        );
        assert!(plan.to_apply.is_empty());
        assert_eq!(plan.held_back, vec!["0002_drop"]);
        // Already seen, so nothing new to record this run.
        assert!(plan.deferred_first_seen.is_empty());
    }

    #[test]
    fn plan_orders_and_deduplicates_candidates() {
        let candidates = vec![
            Migration::new("b_second", "SELECT 2;"),
            Migration::new("a_first", "SELECT 1;"),
            Migration::new("a_first", "SELECT 99;"),
        ];
        let plan = plan_migrations(&candidates, &HashSet::new(), &HashSet::new(), None);
        assert_eq!(names(&plan.to_apply), vec!["a_first", "b_second"]);
        assert_eq!(plan.to_apply[0].sql, "SELECT 1;");
    }

    #[test]
    fn checksum_stable_and_content_sensitive() {
        assert_eq!(checksum_of("SELECT 1;"), checksum_of("SELECT 1;"));
        assert_ne!(checksum_of("SELECT 1;"), checksum_of("SELECT 2;"));
        let checksum = checksum_of("SELECT 1;");
        assert_eq!(checksum.len(), 16);
        assert!(
            checksum
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_eq!(
            Migration::new("x", "SELECT 1;").checksum(),
            checksum_of("SELECT 1;")
        );
    }

    #[test]
    fn tracking_sql_shapes() {
        assert!(CREATE_SCHEMA_MIGRATIONS_TABLE_SQL.contains(SCHEMA_MIGRATIONS_TABLE));
        assert!(CREATE_SCHEMA_MIGRATIONS_TABLE_SQL.contains("PRIMARY KEY"));
        assert!(LIST_APPLIED_SQL.contains(SCHEMA_MIGRATIONS_TABLE));
        assert!(RECORD_MIGRATION_SQL.contains(SCHEMA_MIGRATIONS_TABLE));
        assert!(RECORD_DEFERRED_SEEN_SQL.contains("_deferred_migrations"));
        assert!(LIST_DEFERRED_SEEN_SQL.contains("_deferred_migrations"));
    }
}
