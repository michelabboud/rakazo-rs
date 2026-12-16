//! OPS-1 acceptance: the embedded base dump applied to an empty
//! database reproduces the TypeScript schema the script counted
//! (docs/plans/muse/operations/OPS-1-real-base-schema.md, acceptance
//! items 1-7).
//!
//! Gated like the other `*_postgres.rs` suites: items 1-6 are
//! `#[ignore]`d and run only when `TEST_DATABASE_URL` is set (point it
//! at a disposable Postgres whose role needs CREATEDB); item 7 reads
//! the TS migrations folder when present and passes as skipped when it
//! is not. Each live test builds its own throwaway database(s) and
//! drops them afterwards.

use std::time::{SystemTime, UNIX_EPOCH};

use rakazo_db::schema_compare::{describe, diff};
use rakazo_db::{
    BASE_TS_FOREIGN_KEY_COUNT, BASE_TS_FUNCTION_COUNT, BASE_TS_POLICY_COUNT, BASE_TS_TABLE_COUNT,
    BASE_TS_TRIGGER_COUNT, migrate_all,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{AssertSqlSafe, PgPool};

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

async fn connect(options: PgConnectOptions) -> PgPool {
    PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
        .unwrap()
}

/// Create a unique throwaway database on the test server; returns its
/// name and a pool connected to it. Drop it with [`drop_database`].
async fn create_database(admin: &PgPool, prefix: &str) -> (String, PgPool) {
    let dbname = format!("{prefix}_{}", nonce().replace('-', "_"));
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(admin)
        .await
        .unwrap();
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect_with(options.database(&dbname))
        .await
        .unwrap();
    (dbname, pool)
}

async fn drop_database(admin: &PgPool, dbname: &str) {
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(dbname)
    .execute(admin)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(admin)
        .await
        .unwrap();
}

async fn admin_pool() -> PgPool {
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    connect(options).await
}

const COUNTED_SCHEMAS: &str = "('public', 'rakazo_private')";
const EXCLUDED_TABLES: &str = "('_prisma_migrations', '_deferred_migrations', \
    'rakazo_schema_migrations')";

async fn catalog_counts(pool: &PgPool) -> (i64, i64, i64, i64, i64) {
    async fn count(pool: &PgPool, sql: String) -> i64 {
        sqlx::query_scalar::<_, i64>(AssertSqlSafe(sql))
            .fetch_one(pool)
            .await
            .unwrap()
    }
    let tables = count(
        pool,
        format!(
            "SELECT count(*)::bigint FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relkind = 'r' AND n.nspname IN {COUNTED_SCHEMAS} \
               AND c.relname NOT IN {EXCLUDED_TABLES}"
        ),
    )
    .await;
    let policies = count(
        pool,
        format!(
            "SELECT count(*)::bigint FROM pg_policies WHERE schemaname IN {COUNTED_SCHEMAS} \
               AND tablename NOT IN {EXCLUDED_TABLES}"
        ),
    )
    .await;
    let triggers = count(
        pool,
        format!(
            "SELECT count(*)::bigint FROM pg_trigger tg JOIN pg_class c ON c.oid = tg.tgrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE NOT tg.tgisinternal AND n.nspname IN {COUNTED_SCHEMAS} \
               AND c.relname NOT IN {EXCLUDED_TABLES}"
        ),
    )
    .await;
    let functions = count(
        pool,
        format!(
            "SELECT count(*)::bigint FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname IN {COUNTED_SCHEMAS}"
        ),
    )
    .await;
    let foreign_keys = count(
        pool,
        format!(
            "SELECT count(*)::bigint FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid \
             JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE con.contype = 'f' AND n.nspname IN {COUNTED_SCHEMAS} \
               AND c.relname NOT IN {EXCLUDED_TABLES}"
        ),
    )
    .await;
    (tables, policies, triggers, functions, foreign_keys)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn base_counts_match_the_dump_head_and_leases_sequence_exists() {
    let admin = admin_pool().await;
    let (dbname, pool) = create_database(&admin, "rakazo_base1").await;
    migrate_all(&pool).await.unwrap();

    let (tables, policies, triggers, functions, foreign_keys) = catalog_counts(&pool).await;
    assert_eq!(tables, i64::try_from(BASE_TS_TABLE_COUNT).unwrap(), "tables");
    assert_eq!(policies, i64::try_from(BASE_TS_POLICY_COUNT).unwrap(), "policies");
    assert_eq!(triggers, i64::try_from(BASE_TS_TRIGGER_COUNT).unwrap(), "triggers");
    assert_eq!(functions, i64::try_from(BASE_TS_FUNCTION_COUNT).unwrap(), "functions");
    assert_eq!(
        foreign_keys,
        i64::try_from(BASE_TS_FOREIGN_KEY_COUNT).unwrap(),
        "foreign keys"
    );

    let sequence: i64 = sqlx::query_scalar(
        "SELECT count(*)::bigint FROM pg_sequences \
         WHERE schemaname = 'public' AND sequencename = 'leases_fence_seq'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sequence, 1, "leases_fence_seq exists");

    pool.close().await;
    drop_database(&admin, &dbname).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn second_database_applies_while_the_role_exists() {
    let admin = admin_pool().await;
    let (db_a, pool_a) = create_database(&admin, "rakazo_base2a").await;
    migrate_all(&pool_a).await.unwrap();
    let role: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM pg_roles WHERE rolname = 'rakazo_app'")
            .fetch_one(&pool_a)
            .await
            .unwrap();
    assert_eq!(role, 1, "first apply created rakazo_app");

    let (db_b, pool_b) = create_database(&admin, "rakazo_base2b").await;
    let applied = migrate_all(&pool_b).await.unwrap();
    assert_eq!(applied.applied_now, vec!["0001_base"], "second database applies cleanly");

    pool_a.close().await;
    pool_b.close().await;
    drop_database(&admin, &db_a).await;
    drop_database(&admin, &db_b).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn same_connection_afterwards_resolves_unqualified_names() {
    let admin = admin_pool().await;
    let (dbname, pool) = create_database(&admin, "rakazo_base3").await;
    migrate_all(&pool).await.unwrap();

    let mut conn = pool.acquire().await.unwrap();
    let spaces: i64 = sqlx::query_scalar("SELECT count(*) FROM spaces")
        .fetch_one(&mut *conn)
        .await
        .unwrap();
    assert_eq!(spaces, 0, "unqualified spaces resolves on the same connection");

    drop(conn);
    pool.close().await;
    drop_database(&admin, &dbname).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL (and TEST_TS_DATABASE_URL for the comparison)"]
async fn diff_against_ts_database_is_empty_apart_from_history_tables() {
    let Some(ts_url) = std::env::var("TEST_TS_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    else {
        eprintln!("skipped: TEST_TS_DATABASE_URL is not set");
        return;
    };
    let admin = admin_pool().await;
    let (dbname, pool) = create_database(&admin, "rakazo_base4").await;
    migrate_all(&pool).await.unwrap();

    let ts_options: PgConnectOptions = ts_url.parse().expect("parse TEST_TS_DATABASE_URL");
    let ts_pool = connect(ts_options).await;
    let mut rust_conn = pool.acquire().await.unwrap();
    let rust_desc = describe(&mut rust_conn).await.unwrap();
    drop(rust_conn);
    let mut ts_conn = ts_pool.acquire().await.unwrap();
    let ts_desc = describe(&mut ts_conn).await.unwrap();
    drop(ts_conn);

    let differences = diff(&rust_desc, &ts_desc);
    let unexpected: Vec<&String> = differences
        .iter()
        .filter(|line| {
            !line.contains("_prisma_migrations") && !line.contains("_deferred_migrations")
        })
        .collect();
    assert!(
        unexpected.is_empty(),
        "Rust base differs from the TS database beyond history tables: {unexpected:?}"
    );

    ts_pool.close().await;
    pool.close().await;
    drop_database(&admin, &dbname).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn diff_finds_dropped_index_changed_default_missing_policy_and_function_body() {
    let admin = admin_pool().await;
    let (dbname, pool) = create_database(&admin, "rakazo_base5").await;
    migrate_all(&pool).await.unwrap();

    async fn describe_pool(pool: &PgPool) -> rakazo_db::schema_compare::SchemaDescription {
        let mut conn = pool.acquire().await.unwrap();
        describe(&mut conn).await.unwrap()
    }
    let baseline = describe_pool(&pool).await;

    // Dropped index.
    let index: String = sqlx::query_scalar(
        "SELECT indexname FROM pg_indexes WHERE schemaname = 'public' \
         AND indexname NOT LIKE '%_pkey' ORDER BY indexname LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP INDEX public.\"{index}\"")))
        .execute(&pool)
        .await
        .unwrap();
    let after = describe_pool(&pool).await;
    let found = diff(&baseline, &after);
    assert!(
        found.iter().any(|line| line.starts_with("- index|") && line.contains(&index)),
        "diff must name the dropped index {index}: {found:?}"
    );

    // Changed default.
    sqlx::query("ALTER TABLE spaces ALTER COLUMN name SET DEFAULT 'changed'")
        .execute(&pool)
        .await
        .unwrap();
    let after = describe_pool(&pool).await;
    let found = diff(&baseline, &after);
    assert!(
        found.iter().any(|line| line.contains("column|public|spaces|name|")),
        "diff must name the changed spaces.name default: {found:?}"
    );

    // Missing policy.
    let (policy, table): (String, String) = sqlx::query_as(
        "SELECT policyname, tablename FROM pg_policies WHERE schemaname = 'public' \
         ORDER BY tablename, policyname LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    sqlx::query(AssertSqlSafe(format!(
        "DROP POLICY \"{policy}\" ON \"{table}\""
    )))
    .execute(&pool)
    .await
    .unwrap();
    let after = describe_pool(&pool).await;
    let found = diff(&baseline, &after);
    assert!(
        found.iter().any(|line| line.starts_with("- policy|") && line.contains(&policy)),
        "diff must name the missing policy {policy}: {found:?}"
    );

    // Changed function body.
    sqlx::query(
        "CREATE OR REPLACE FUNCTION public.app_rls_bypass() RETURNS boolean \
         LANGUAGE sql STABLE AS $$SELECT true$$",
    )
    .execute(&pool)
    .await
    .unwrap();
    let after = describe_pool(&pool).await;
    let found = diff(&baseline, &after);
    assert!(
        found.iter().any(|line| line.contains("function|public|app_rls_bypass()|")),
        "diff must name the changed app_rls_bypass body: {found:?}"
    );

    pool.close().await;
    drop_database(&admin, &dbname).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn deleting_bot_cascades_threads_and_message_without_thread_fails() {
    let admin = admin_pool().await;
    let (dbname, pool) = create_database(&admin, "rakazo_base6").await;
    migrate_all(&pool).await.unwrap();

    sqlx::raw_sql(
        "INSERT INTO organization (id, slug, name, \"createdAt\") \
             VALUES ('org', 'org', 'Org', now()); \
         INSERT INTO \"user\" (id, email, name, \"updatedAt\") \
             VALUES ('owner', 'owner@example.invalid', 'Owner', now()); \
         INSERT INTO spaces (id, \"organizationId\", name) \
             VALUES ('space', 'org', 'Space'); \
         INSERT INTO bots (id, \"spaceId\", \"userId\", name, color, \"conversationMode\", \"updatedAt\") \
             VALUES ('bot', 'space', 'owner', 'Bot', 'blue', 'shared', now()); \
         INSERT INTO threads (id, \"spaceId\", \"userId\", \"botId\") \
             VALUES ('thread', 'space', 'owner', 'bot');",
    )
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query("DELETE FROM bots WHERE id = 'bot'")
        .execute(&pool)
        .await
        .unwrap();
    let threads: i64 = sqlx::query_scalar("SELECT count(*)::bigint FROM threads")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(threads, 0, "deleting the bot cascaded its threads away");

    let orphan = sqlx::query(
        "INSERT INTO messages (id, \"threadId\", seq, role, \"searchTokens\", blocks) \
         VALUES ('orphan', 'missing-thread', 1, 'user', '{}', '[]')",
    )
    .execute(&pool)
    .await;
    let error = orphan.expect_err("message without a thread must fail");
    match error {
        sqlx::Error::Database(db_error) => {
            assert_eq!(db_error.code().as_deref(), Some("23503"), "foreign key violation")
        }
        other => panic!("expected a database foreign-key error, got {other:?}"),
    }

    pool.close().await;
    drop_database(&admin, &dbname).await;
}

#[test]
fn constants_match_the_ts_migrations_folder_when_present() {
    use sha2::{Digest, Sha256};

    let dir = std::path::Path::new("/home/michel/projects/rakazo/packages/db/prisma/migrations");
    if !dir.is_dir() {
        eprintln!("skipped: TS migrations folder {dir:?} is not present");
        return;
    }
    let mut on_disk: Vec<(String, String)> = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read TS migrations folder") {
        let entry = entry.expect("read migration entry");
        let path = entry.path();
        let sql_path = path.join("migration.sql");
        if !path.is_dir() || !sql_path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let bytes = std::fs::read(&sql_path).expect("read migration.sql");
        let checksum = Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        on_disk.push((name, checksum));
    }
    on_disk.sort();
    let ours: Vec<(String, String)> = rakazo_db::BASE_TS_MIGRATIONS
        .iter()
        .map(|(name, checksum)| ((*name).to_owned(), (*checksum).to_owned()))
        .collect();
    assert_eq!(on_disk, ours, "BASE_TS_MIGRATIONS must match the TS folder");
}
