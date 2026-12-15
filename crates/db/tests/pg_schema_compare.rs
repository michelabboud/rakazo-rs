//! OPS-1 B7 live check: `schema_compare::describe` renders a migrated
//! database and `diff` spots a changed schema (acceptance item 5).
//!
//! Gated like the other `*_postgres.rs` suites: `#[ignore]`d, runs only
//! when `TEST_DATABASE_URL` is set (point it at a disposable Postgres,
//! e.g. the rakazo-pg18-test container, whose role needs CREATEDB).
//! Unlike the schema-scoped suites this one builds a dedicated database
//! because `describe` always reads `public` and `rakazo_private`.

use rakazo_db::migrate_all;
use rakazo_db::schema_compare::{describe, diff};
use sqlx::{
    AssertSqlSafe, PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn connect(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "needs a disposable PostgreSQL (TEST_DATABASE_URL)"]
async fn describe_covers_base_and_diff_finds_a_new_index() {
    let base: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let unique = format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let dbname = format!("rakazo_compare_{unique}");

    let admin = connect(base.clone().database("postgres")).await;
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();

    let pool = connect(base.clone().database(&dbname)).await;
    let test_pool = pool.clone();
    let exercise = async move {
        let pool = test_pool;
        migrate_all(&pool).await.unwrap();

        let mut conn = pool.acquire().await.unwrap();
        let first = describe(&mut conn).await.unwrap();
        drop(conn);

        // The 0001 base renders completely, and migration-history tables
        // never appear (they record history, not schema).
        assert!(first.lines.len() > 1000, "lines: {}", first.lines.len());
        assert!(first.lines.iter().any(|line| line == "table|public|spaces"));
        assert!(
            first
                .lines
                .iter()
                .any(|line| line.starts_with("column|public|spaces|id|")),
            "spaces.id column line missing"
        );
        assert!(
            first
                .lines
                .iter()
                .any(|line| line.starts_with("rls|public|audit_events|")),
            "audit_events RLS line missing"
        );
        for excluded in ["_prisma_migrations", "rakazo_schema_migrations"] {
            assert!(
                !first.lines.iter().any(|line| line.contains(excluded)),
                "{excluded} must be excluded from describe"
            );
        }
        // Sorted and deduplicated.
        let mut sorted = first.lines.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(first.lines, sorted);

        // A fresh description of the same database diffs empty.
        let mut conn = pool.acquire().await.unwrap();
        let again = describe(&mut conn).await.unwrap();
        assert!(diff(&first, &again).is_empty());
        drop(conn);

        // One added index is found, and dropping it restores equality.
        sqlx::query("CREATE INDEX compare_probe_idx ON public.spaces (id)")
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let changed = describe(&mut conn).await.unwrap();
        drop(conn);
        let found = diff(&first, &changed);
        assert_eq!(found.len(), 1, "diff: {found:?}");
        assert!(
            found[0].starts_with("+ index|public|spaces|compare_probe_idx|"),
            "diff line: {}",
            found[0]
        );

        sqlx::query("DROP INDEX public.compare_probe_idx")
            .execute(&pool)
            .await
            .unwrap();
        let mut conn = pool.acquire().await.unwrap();
        let restored = describe(&mut conn).await.unwrap();
        assert!(diff(&first, &restored).is_empty());
    };
    let check = tokio::spawn(exercise).await;

    pool.close().await;
    sqlx::query(AssertSqlSafe(format!(
        "DROP DATABASE IF EXISTS \"{dbname}\" WITH (FORCE)"
    )))
    .execute(&admin)
    .await
    .unwrap();
    admin.close().await;
    check.unwrap();
}
