//! Isolated schema from the production migrations for PostgreSQL tests.

pub(crate) async fn with_schema(exercise: impl AsyncFnOnce(sqlx::PgPool)) {
    use futures_util::FutureExt;
    use sqlx::postgres::PgPoolOptions;
    use std::panic::{AssertUnwindSafe, resume_unwind};

    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .expect("requires TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(url.trim())
        .await
        .expect("connect TEST_DATABASE_URL");
    let nonce = rakazo_auth::generate_session_token().expect("test schema nonce");
    let schema = format!(
        "api_test_{}",
        &rakazo_auth::hash_session_token(&nonce)[..16]
    );
    // The schema identifier consists of a fixed prefix and a generated hex nonce.
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE SCHEMA \"{schema}\"")))
        .execute(&admin)
        .await
        .expect("create test schema");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .after_connect({
            let schema = schema.clone();
            move |conn, _| {
                let schema = schema.clone();
                Box::pin(async move {
                    sqlx::query(
                        "SELECT set_config('search_path', $1, false), set_config('TimeZone', 'UTC', false)",
                    )
                        .bind(schema)
                        .execute(conn)
                        .await?;
                    Ok(())
                })
            }
        })
        .connect_lazy(url.trim())
        .expect("parse TEST_DATABASE_URL");
    let result = AssertUnwindSafe(async {
        rakazo_db::migrate::migrate_all(&pool)
            .await
            .expect("migrate test schema");
        exercise(pool.clone()).await;
    })
    .catch_unwind()
    .await;
    pool.close().await;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "DROP SCHEMA \"{schema}\" CASCADE"
    )))
    .execute(&admin)
    .await
    .expect("drop test schema");
    admin.close().await;
    if let Err(panic) = result {
        resume_unwind(panic);
    }
}
