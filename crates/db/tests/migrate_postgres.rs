//! Gated integration test for the SQLx migration runner (`migrate_all`):
//! runs only when TEST_DATABASE_URL is set (point it at a disposable
//! Postgres, e.g. `postgres:18-alpine`); when unset it passes as skipped,
//! mirroring `queue_pg_postgres.rs`.
//!
//! The base migration is applied into a unique throwaway schema (the
//! connection URL gains `-c search_path=<schema>`), so the test never
//! touches the `public` schema of a shared database: fresh schema ->
//! `migrate_all` -> 182 base tables exist -> second run is a no-op. The
//! schema is dropped at the end.

use std::time::{SystemTime, UNIX_EPOCH};

use rakazo_db::{BASE_TABLE_COUNT, migrate_all};
use sqlx::AssertSqlSafe;
use sqlx::postgres::PgPoolOptions;

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

/// Appends `-c search_path=<schema>` to the connection URL's `options`
/// parameter, mirroring `deferred::with_lock_timeout`.
fn with_search_path(url: &str, schema: &str) -> String {
    let token = format!("-c+search_path%3D{schema}");
    let (base, fragment) = match url.split_once('#') {
        Some((b, f)) => (b, format!("#{f}")),
        None => (url, String::new()),
    };
    let Some((head, query)) = base.split_once('?') else {
        return format!("{base}?options={token}{fragment}");
    };
    let mut parts: Vec<String> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    match parts.iter_mut().find(|p| p.starts_with("options=")) {
        Some(p) => {
            p.push('+');
            p.push_str(&token);
        }
        None => parts.push(format!("options={token}")),
    }
    format!("{head}?{}{fragment}", parts.join("&"))
}

async fn base_table_count(pool: &sqlx::PgPool, schema: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*)::bigint FROM information_schema.tables \
         WHERE table_schema = $1 AND table_type = 'BASE TABLE' \
         AND table_name NOT IN ('rakazo_schema_migrations', '_deferred_migrations')",
    )
    .bind(schema)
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

    let schema = format!("rakazo_migtest_{}", nonce().replace('-', "_"));
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    // `schema` is generated above from [a-z0-9_], never user input.
    sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .expect("create throwaway schema");

    let scoped_url = with_search_path(&url, &schema);
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&scoped_url)
        .await
        .expect("connect with search_path");

    // Fresh schema: the base migration applies exactly once.
    let first = migrate_all(&pool).await.expect("first migrate_all");
    assert_eq!(first.applied_now, vec!["0001_base"]);
    assert!(first.already_applied.is_empty());
    assert!(first.held_back.is_empty());
    assert_eq!(
        base_table_count(&pool, &schema).await,
        i64::try_from(BASE_TABLE_COUNT).expect("table count fits i64"),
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
    assert_eq!(base_table_count(&pool, &schema).await, 182);

    pool.close().await;
    sqlx::query(AssertSqlSafe(format!("DROP SCHEMA \"{schema}\" CASCADE")))
        .execute(&admin)
        .await
        .expect("drop throwaway schema");
    admin.close().await;
}
