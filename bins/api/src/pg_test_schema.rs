//! Isolated database from the production migrations for PostgreSQL tests.
//!
//! The base dump names `public` and `rakazo_private` explicitly, so a
//! test can no longer live in its own schema via search_path. Instead,
//! once per server a template database is created with the base schema
//! (named by the TS fingerprint, guarded by an advisory lock, kept when
//! it exists), and each test copies it (`CREATE DATABASE ... TEMPLATE`),
//! runs against the copy, and drops it afterwards — pass or panic.

pub(crate) async fn with_schema(exercise: impl AsyncFnOnce(sqlx::PgPool)) {
    use futures_util::FutureExt;
    use sqlx::postgres::PgPoolOptions;
    use std::panic::{AssertUnwindSafe, resume_unwind};

    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("requires TEST_DATABASE_URL");
    let options: sqlx::postgres::PgConnectOptions =
        url.trim().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .expect("connect TEST_DATABASE_URL");

    let template = ensure_template(&options).await;

    let nonce = rakazo_auth::generate_session_token().expect("test database nonce");
    let dbname = format!(
        "api_test_{}",
        &rakazo_auth::hash_session_token(&nonce)[..16]
    );
    // `dbname` and `template` are fixed-prefix generated identifiers.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE \"{dbname}\" TEMPLATE \"{template}\""
    )))
    .execute(&admin)
    .await
    .expect("create test database from template");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect(|conn, _| {
            Box::pin(async move {
                sqlx::query("SELECT set_config('TimeZone', 'UTC', false)")
                    .execute(conn)
                    .await?;
                Ok(())
            })
        })
        .connect_lazy_with(options.database(&dbname));
    let result = AssertUnwindSafe(async {
        // No-op on a template copy (every shipped step is already
        // recorded), kept so the fixture matches the
        // migrated-template contract.
        rakazo_db::migrate::migrate_with(
            &pool,
            &rakazo_db::own_migrations::shipped_migrations(),
            None,
        )
        .await
        .expect("migrate test database");
        exercise(pool.clone()).await;
    })
    .catch_unwind()
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .expect("terminate test backends");
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .expect("drop test database");
    admin.close().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

/// Like [`with_schema`], but the exercise receives two pools to the
/// same throwaway database (for two-store tests).
#[allow(dead_code)]
pub(crate) async fn with_two_pools(exercise: impl AsyncFnOnce(sqlx::PgPool, sqlx::PgPool)) {
    use futures_util::FutureExt;
    use sqlx::postgres::PgPoolOptions;
    use std::panic::{AssertUnwindSafe, resume_unwind};

    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("requires TEST_DATABASE_URL");
    let options: sqlx::postgres::PgConnectOptions =
        url.trim().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .expect("connect TEST_DATABASE_URL");

    let template = ensure_template(&options).await;

    let nonce = rakazo_auth::generate_session_token().expect("test database nonce");
    let dbname = format!(
        "api_test_{}",
        &rakazo_auth::hash_session_token(&nonce)[..16]
    );
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE DATABASE \"{dbname}\" TEMPLATE \"{template}\""
    )))
    .execute(&admin)
    .await
    .expect("create test database from template");
    let make_pool = || {
        PgPoolOptions::new()
            .max_connections(2)
            .after_connect(|conn, _| {
                Box::pin(async move {
                    sqlx::query("SELECT set_config('TimeZone', 'UTC', false)")
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            })
            .connect_lazy_with(options.clone().database(&dbname))
    };
    let first = make_pool();
    let second = make_pool();
    let result = AssertUnwindSafe(async {
        rakazo_db::migrate::migrate_with(
            &first,
            &rakazo_db::own_migrations::shipped_migrations(),
            None,
        )
        .await
        .expect("migrate test database");
        exercise(first.clone(), second.clone()).await;
    })
    .catch_unwind()
    .await;
    first.close().await;
    second.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .expect("terminate test backends");
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .expect("drop test database");
    admin.close().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}

/// The shared template database name for the current shipped steps:
/// the TS fingerprint plus a digest over every shipped migration's
/// SQL, so a new Rust step (0010+) rebuilds the template instead of
/// reusing one that lacks it.
fn template_name() -> String {
    let shipped_sql: String = rakazo_db::own_migrations::shipped_migrations()
        .iter()
        .map(|m| m.sql.as_str())
        .collect();
    format!(
        "rakazo_test_template_{}_{}",
        &rakazo_db::BASE_TS_FINGERPRINT[..8],
        &rakazo_db::migrate::checksum_of(&shipped_sql)[..8]
    )
}

/// Create the template database with the base schema when it does not
/// exist yet, serialized across processes by a session advisory lock on
/// a dedicated connection. Returns the template name. The template pool
/// is closed before returning so copies can be made from it.
async fn ensure_template(options: &sqlx::postgres::PgConnectOptions) -> String {
    use sqlx::{ConnectOptions, postgres::PgPoolOptions};

    let template = template_name();
    let mut lock_conn = options
        .clone()
        .connect()
        .await
        .expect("connect for template lock");
    sqlx::query("SELECT pg_advisory_lock(hashtextextended('rakazo_test_template', 0))")
        .execute(&mut lock_conn)
        .await
        .expect("take template advisory lock");
    let exists: i64 =
        sqlx::query_scalar("SELECT count(*)::bigint FROM pg_database WHERE datname = $1")
            .bind(&template)
            .fetch_one(&mut lock_conn)
            .await
            .expect("check template database");
    if exists == 0 {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "CREATE DATABASE \"{template}\""
        )))
        .execute(&mut lock_conn)
        .await
        .expect("create template database");
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.clone().database(&template))
            .await
            .expect("connect template database");
        rakazo_db::migrate::migrate_with(
            &pool,
            &rakazo_db::own_migrations::shipped_migrations(),
            None,
        )
        .await
        .expect("migrate template database");
        pool.close().await;
    }
    sqlx::query("SELECT pg_advisory_unlock(hashtextextended('rakazo_test_template', 0))")
        .execute(&mut lock_conn)
        .await
        .expect("release template advisory lock");
    template
}
