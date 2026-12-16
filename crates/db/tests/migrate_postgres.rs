//! Gated integration test for the SQLx migration runner (`migrate_all`):
//! runs only when TEST_DATABASE_URL is set (point it at a disposable
//! Postgres, e.g. `postgres:18-alpine`, whose role needs CREATEDB); when
//! unset it passes as skipped, mirroring `queue_pg_postgres.rs`.
//!
//! The base migration is applied into a unique throwaway database, so
//! the test never touches a shared database: fresh database ->
//! `migrate_all` -> every base table exists -> second run is a no-op.
//! The database is dropped at the end. (The base dump is
//! schema-qualified for `public`/`rakazo_private`, so the old
//! throwaway-schema isolation via search_path no longer works.)

use std::time::{SystemTime, UNIX_EPOCH};

use rakazo_db::{BASE_TABLE_COUNT, migrate_all};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

async fn base_table_count(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM information_schema.tables \
         WHERE table_schema IN ('public', 'rakazo_private') AND table_type = 'BASE TABLE' \
         AND table_name NOT IN ('rakazo_schema_migrations', '_deferred_migrations')",
    )
    .fetch_one(pool)
    .await
    .expect("count base tables")
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn migrate_all_fresh_then_noop() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");

    let dbname = format!("rakazo_migtest_{}", nonce().replace('-', "_"));
    let options: PgConnectOptions = url.parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .expect("connect TEST_DATABASE_URL");
    // `dbname` is generated above from [a-z0-9_], never user input.
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .expect("create throwaway database");

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.database(&dbname))
        .await
        .expect("connect throwaway database");

    let expected_tables = i64::try_from(BASE_TABLE_COUNT).expect("table count fits i64");

    // Fresh database: the base migration applies exactly once.
    let first = migrate_all(&pool).await.expect("first migrate_all");
    assert_eq!(first.applied_now, vec!["0001_base"]);
    assert!(first.already_applied.is_empty());
    assert!(first.held_back.is_empty());
    assert_eq!(
        base_table_count(&pool).await,
        expected_tables,
        "base migration created every model table"
    );

    let tracked: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM rakazo_schema_migrations WHERE name = '0001_base'",
    )
    .fetch_one(&pool)
    .await
    .expect("count tracked migrations");
    assert_eq!(tracked, 1, "0001_base recorded exactly once");

    // Second run: no-op, same table count.
    let second = migrate_all(&pool).await.expect("second migrate_all");
    assert!(second.applied_now.is_empty(), "second run applies nothing");
    assert_eq!(second.already_applied, vec!["0001_base"]);
    assert!(second.held_back.is_empty());
    assert_eq!(base_table_count(&pool).await, expected_tables);

    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .expect("terminate throwaway backends");
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .expect("drop throwaway database");
    admin.close().await;
}
