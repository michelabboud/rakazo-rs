//! Adopting a database TS made (OPS-2 T1-T6).
//!
//! A database this release has not seen is either empty (created from
//! the base, T1), made by the TypeScript migrations to exactly the
//! state this release's base dump describes (adopted by recording
//! `0001_base` without running it, T2, after the T5 schema comparison
//! warnings), or refused with the operator text of T1/T3/T4 and
//! nothing changed. `_prisma_migrations` is never written (T6).

use sqlx::postgres::PgPoolOptions;
use sqlx::{AssertSqlSafe, Connection as _, PgConnection, PgPool, Row};

use crate::error::{DbError, Result};
use crate::migrate::{
    CREATE_SCHEMA_MIGRATIONS_TABLE_SQL, MIGRATION_LOCK_KEY, RECORD_MIGRATION_SQL, checksum_of,
};
use crate::own_migrations::base_migration;
use crate::schema_compare::{describe, diff};
use crate::schema_export::{BASE_SCHEMA_SQL, BASE_TS_MIGRATIONS};

/// Whether adoption may write (record `0001_base`) or only report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdoptMode {
    Apply,
    Check,
}

/// Outcome of a successful adoption decision.
#[derive(Debug, Default)]
pub struct AdoptOutcome {
    /// True when the database is empty and the base will be created
    /// by the ordinary migration run (T1).
    pub fresh: bool,
    /// True when this call recorded `0001_base` (T2).
    pub adopted_now: bool,
    /// T5 comparison differences, at most 50 lines.
    pub warnings: Vec<String>,
}

fn refusal(text: impl Into<String>) -> DbError {
    DbError::Message(text.into())
}

async fn table_exists(conn: &mut PgConnection, name: &str) -> Result<bool> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(name)
        .fetch_one(&mut *conn)
        .await
        .map_err(DbError::from)
}

/// Tables in `public` besides the migration tracking tables.
async fn foreign_table_count(conn: &mut PgConnection) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT count(*) FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p') \
           AND c.relname NOT IN ('rakazo_schema_migrations', '_deferred_migrations')",
    )
    .fetch_one(&mut *conn)
    .await
    .map_err(DbError::from)
}

struct PrismaRow {
    name: String,
    checksum: String,
    finished: bool,
    rolled_back: bool,
}

async fn prisma_rows(conn: &mut PgConnection) -> Result<Vec<PrismaRow>> {
    let rows = sqlx::query(
        "SELECT migration_name, checksum, finished_at IS NOT NULL AS finished, \
                rolled_back_at IS NOT NULL AS rolled_back \
         FROM public.\"_prisma_migrations\" ORDER BY migration_name",
    )
    .fetch_all(&mut *conn)
    .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(PrismaRow {
            name: row.try_get("migration_name")?,
            checksum: row.try_get("checksum")?,
            finished: row.try_get("finished")?,
            rolled_back: row.try_get("rolled_back")?,
        });
    }
    Ok(out)
}

/// Pure T3/T4 comparison of finished TS rows against the shipped base
/// inventory. Returns the refusal text, or `None` when the rows match
/// exactly (every name present, checksums equal, nothing unfinished).
fn compare_prisma_rows(rows: &[PrismaRow]) -> Option<String> {
    if let Some(row) = rows.iter().find(|r| !r.finished) {
        return Some(format!(
            "Migration {} did not finish: repair it with the TypeScript release first.",
            row.name
        ));
    }
    let finished: Vec<&PrismaRow> = rows
        .iter()
        .filter(|r| r.finished && !r.rolled_back)
        .collect();
    let known: std::collections::HashMap<&str, &str> = BASE_TS_MIGRATIONS
        .iter()
        .map(|(name, checksum)| (*name, *checksum))
        .collect();
    let present: std::collections::HashSet<&str> =
        finished.iter().map(|r| r.name.as_str()).collect();

    let missing: Vec<&str> = BASE_TS_MIGRATIONS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| !present.contains(name))
        .collect();
    if !missing.is_empty() {
        let shown = missing[..missing.len().min(5)].join(", ");
        let more = if missing.len() > 5 {
            format!(" and {} more", missing.len() - 5)
        } else {
            String::new()
        };
        return Some(format!(
            "This database is older than this release expects: run the TypeScript \
             release {} once (pnpm db:migrate), then this again. \
             Missing: {shown}{more}.",
            BASE_TS_MIGRATIONS
                .last()
                .map(|(name, _)| *name)
                .unwrap_or_default()
        ));
    }

    let unknown: Vec<&str> = finished
        .iter()
        .map(|r| r.name.as_str())
        .filter(|name| !known.contains_key(name))
        .collect();
    if !unknown.is_empty() {
        return Some(format!(
            "This database is newer than this release: use a release that knows {}.",
            unknown.join(", ")
        ));
    }

    for row in &finished {
        if known.get(row.name.as_str()).copied() != Some(row.checksum.as_str()) {
            return Some(format!(
                "Migration {} differs from the one this release knows.",
                row.name
            ));
        }
    }
    None
}

/// T5: compare the database with the base schema, in a scratch
/// database holding the base. Any failure (the migration role may not
/// create databases) degrades to one warning line; adoption proceeds.
async fn base_diff_warnings(pool: &PgPool) -> Vec<String> {
    match base_diff_warnings_inner(pool).await {
        Ok(lines) => lines.into_iter().take(50).collect(),
        Err(error) => vec![format!(
            "could not compare the database with the base schema ({error}); adoption continues"
        )],
    }
}

async fn base_diff_warnings_inner(pool: &PgPool) -> Result<Vec<String>> {
    let options = (*pool.connect_options()).clone();
    let database = options.get_database().unwrap_or("postgres").to_owned();
    let scratch = format!(
        "{}_adopt_check_{}",
        database.replace('-', "_"),
        std::process::id()
    );
    let scratch = scratch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    let mut admin = pool.acquire().await?;
    sqlx::query(AssertSqlSafe(format!(
        "CREATE DATABASE \"{scratch}\" TEMPLATE template0"
    )))
    .execute(&mut *admin)
    .await?;
    let result = async {
        let scratch_options = options.clone().database(&scratch);
        let scratch_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(scratch_options)
            .await?;
        sqlx::raw_sql(AssertSqlSafe(BASE_SCHEMA_SQL))
            .execute(&scratch_pool)
            .await?;
        let mut base_conn = scratch_pool.acquire().await?;
        let base = describe(&mut base_conn).await?;
        drop(base_conn);
        scratch_pool.close().await;
        let mut target_conn = pool.acquire().await?;
        let target = describe(&mut target_conn).await?;
        Ok::<Vec<String>, crate::error::DbError>(diff(&base, &target))
    }
    .await;
    let _ = sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{scratch}\" WITH (FORCE)"
    )))
    .execute(&mut *admin)
    .await;
    result
}

/// Decide adoption for the database behind `pool` (T1/T2). Runs under
/// the migration session lock; in [`AdoptMode::Apply`] records
/// `0001_base` when adopting, in [`AdoptMode::Check`] changes nothing.
pub async fn adopt(pool: &PgPool, mode: AdoptMode) -> Result<AdoptOutcome> {
    let mut conn = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await?;
    let outcome = adopt_locked(&mut conn, pool, mode).await;
    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(MIGRATION_LOCK_KEY)
        .execute(&mut *conn)
        .await;
    outcome
}

async fn adopt_locked(
    conn: &mut PgConnection,
    pool: &PgPool,
    mode: AdoptMode,
) -> Result<AdoptOutcome> {
    let prisma = table_exists(conn, "public.\"_prisma_migrations\"").await?;
    let ours = table_exists(conn, "public.\"rakazo_schema_migrations\"").await?;

    let base_recorded = if ours {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM public.\"rakazo_schema_migrations\" WHERE name = $1)",
        )
        .bind(crate::migrate::BASE_MIGRATION_NAME)
        .fetch_one(&mut *conn)
        .await?
    } else {
        false
    };
    if base_recorded {
        return Ok(AdoptOutcome::default());
    }

    if !prisma {
        // T1: empty means fresh; foreign tables mean not ours.
        if foreign_table_count(conn).await? == 0 {
            return Ok(AdoptOutcome {
                fresh: true,
                ..AdoptOutcome::default()
            });
        }
        return Err(refusal(
            "This database was not made by Rakazo; nothing was changed.",
        ));
    }

    // T2-T4: a TS-made database adopts only at exactly the base state.
    let rows = prisma_rows(conn).await?;
    if let Some(text) = compare_prisma_rows(&rows) {
        return Err(refusal(text));
    }

    // T5 warnings never stop adoption.
    let warnings = if mode == AdoptMode::Apply {
        base_diff_warnings(pool).await
    } else {
        Vec::new()
    };

    let adopted_now = if mode == AdoptMode::Apply {
        let base = base_migration();
        let mut tx = conn.begin().await?;
        sqlx::raw_sql(AssertSqlSafe(CREATE_SCHEMA_MIGRATIONS_TABLE_SQL))
            .execute(&mut *tx)
            .await?;
        sqlx::raw_sql(AssertSqlSafe(
            crate::deferred::CREATE_DEFERRED_MIGRATIONS_TABLE_SQL,
        ))
        .execute(&mut *tx)
        .await?;
        sqlx::query(RECORD_MIGRATION_SQL)
            .bind(&base.name)
            .bind(checksum_of(&base.sql))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        true
    } else {
        false
    };

    let _ = conn;
    Ok(AdoptOutcome {
        fresh: false,
        adopted_now,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(name: &str, checksum: &str, finished: bool, rolled: bool) -> PrismaRow {
        PrismaRow {
            name: name.to_owned(),
            checksum: checksum.to_owned(),
            finished,
            rolled_back: rolled,
        }
    }

    fn exact_rows() -> Vec<PrismaRow> {
        BASE_TS_MIGRATIONS
            .iter()
            .map(|(name, checksum)| row(name, checksum, true, false))
            .collect()
    }

    #[test]
    fn exact_ts_state_compares_clean() {
        assert!(compare_prisma_rows(&exact_rows()).is_none());
    }

    #[test]
    fn missing_names_use_t3_text() {
        let mut rows = exact_rows();
        rows.retain(|r| r.name != BASE_TS_MIGRATIONS[3].0);
        rows.retain(|r| r.name != BASE_TS_MIGRATIONS[40].0);
        let text = compare_prisma_rows(&rows).expect("refusal");
        assert!(
            text.starts_with("This database is older than this release expects:"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "Missing: {}, {}.",
                BASE_TS_MIGRATIONS[3].0, BASE_TS_MIGRATIONS[40].0
            )),
            "{text}"
        );
        assert!(
            text.contains(BASE_TS_MIGRATIONS.last().unwrap().0),
            "{text}"
        );
    }

    #[test]
    fn unknown_name_uses_t4_newer_text() {
        let mut rows = exact_rows();
        rows.push(row("9999_future", "abc", true, false));
        let text = compare_prisma_rows(&rows).expect("refusal");
        assert_eq!(
            text,
            "This database is newer than this release: use a release that knows 9999_future."
        );
    }

    #[test]
    fn checksum_mismatch_uses_t4_differs_text() {
        let mut rows = exact_rows();
        rows[5].checksum = "deadbeef".to_owned();
        let text = compare_prisma_rows(&rows).expect("refusal");
        assert_eq!(
            text,
            format!(
                "Migration {} differs from the one this release knows.",
                rows[5].name
            )
        );
    }

    #[test]
    fn unfinished_row_uses_t4_unfinished_text() {
        let mut rows = exact_rows();
        rows[7].finished = false;
        let text = compare_prisma_rows(&rows).expect("refusal");
        assert_eq!(
            text,
            format!(
                "Migration {} did not finish: repair it with the TypeScript release first.",
                rows[7].name
            )
        );
    }

    #[test]
    fn rolled_back_row_counts_as_missing() {
        let mut rows = exact_rows();
        rows[9].rolled_back = true;
        let text = compare_prisma_rows(&rows).expect("refusal");
        assert!(text.contains("Missing:"), "{text}");
    }
}
