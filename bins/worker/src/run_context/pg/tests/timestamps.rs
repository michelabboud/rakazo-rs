use sqlx::{AssertSqlSafe, postgres::PgConnectOptions};

use super::*;

const NON_UTC: &str = "Pacific/Auckland";
const EARLIER: i32 = 60;
const CURRENT: i32 = 120;
const LATER: i32 = 180;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_context_uses_both_timestamp_layouts_and_rejects_unreadable_dates() {
    let options: PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("requires TEST_DATABASE_URL")
        .parse()
        .expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    for prisma in [false, true] {
        // The real base dump names its schemas explicitly, so each
        // layout gets its own database instead of a scratch schema.
        let dbname: String = sqlx::query_scalar(
            "SELECT 'context_dates_' || replace(gen_random_uuid()::text, '-', '')",
        )
        .fetch_one(&admin)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
            .execute(&admin)
            .await
            .unwrap();
        let options = options
            .clone()
            .database(&dbname)
            .options([("TimeZone", NON_UTC)]);
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.clone())
            .await
            .unwrap();
        let checked = AssertUnwindSafe(async {
            rakazo_db::migrate_all(&pool).await.unwrap();
            PgJobQueue::new(pool.clone()).migrate().await.unwrap();
            crate::run_store::ensure_run_schema(&pool).await.unwrap();
            if prisma {
                sqlx::raw_sql(
                    r#"
                    ALTER TABLE runs
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC',
                        ALTER "lateSince" TYPE timestamp(3) USING "lateSince" AT TIME ZONE 'UTC';
                    ALTER TABLE messages
                        ALTER "createdAt" TYPE timestamp(3) USING "createdAt" AT TIME ZONE 'UTC';
                "#,
                )
                .execute(&pool)
                .await
                .unwrap();
            }
            let fixture = Fixture::seed(pool.clone()).await;
            let result = AssertUnwindSafe(check_context(&fixture, options))
                .catch_unwind()
                .await;
            fixture.cleanup().await;
            result
        })
        .catch_unwind()
        .await;
        pool.close().await;
        sqlx::query(AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{dbname}\" WITH (FORCE)"
        )))
        .execute(&admin)
        .await
        .unwrap();
        match checked {
            Ok(Ok(())) => {}
            Ok(Err(payload)) | Err(payload) => resume_unwind(payload),
        }
    }
}

async fn check_context(fixture: &Fixture, options: PgConnectOptions) {
    let db = &fixture.pool;
    let run = fixture
        .run(
            "current",
            &fixture.thread,
            &fixture.owner,
            "user",
            i64::from(CURRENT),
            "Current input",
        )
        .await;
    fixture
        .canonical_run(&run, &fixture.owner, "user", None)
        .await;
    sqlx::query(r#"UPDATE runs SET "createdAt" = $2, "lateSince" = $3 WHERE id = $1"#)
        .bind(&run.run_id)
        .bind(baseline(i64::from(CURRENT)))
        .bind(baseline(i64::from(EARLIER)))
        .execute(db)
        .await
        .unwrap();
    let earlier = fixture
        .user_text(
            &fixture.thread,
            EARLIER,
            &fixture.owner,
            None,
            "Before cutoff",
        )
        .await;
    fixture
        .user_text(&fixture.thread, LATER, &fixture.owner, None, "After cutoff")
        .await;

    let raw = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(|conn, _| Box::pin(async move {
            sqlx::query(AssertSqlSafe(format!("SET TIME ZONE '{NON_UTC}'"))).execute(conn).await?;
            Ok(())
        }))
        .connect_with(options)
        .await
        .unwrap();
    let zone: String = sqlx::query_scalar("SHOW TimeZone")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(zone, NON_UTC);
    let scope = sqlx::query_as::<_, Scope>(SCOPE_SQL)
        .bind(&run.run_id)
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(
        scope.created_at().unwrap(),
        Some(baseline(i64::from(CURRENT)))
    );
    assert_eq!(scope.late_since.0, Some(baseline(i64::from(EARLIER))));
    raw.close().await;

    let turn = load(db, &run, None, None, None, false).await.unwrap();
    assert_eq!(turn.messages.len(), 1);
    assert_eq!(turn.messages[0].id, earlier);
    assert_eq!(turn.messages[0].at, baseline(i64::from(EARLIER)));

    let source = fixture
        .user_text(
            &fixture.thread,
            CURRENT,
            &fixture.owner,
            Some(&run.run_id),
            "Current input",
        )
        .await;
    sqlx::query(r#"UPDATE runs SET "sourceMessageId" = $2 WHERE id = $1"#)
        .bind(&run.run_id)
        .bind(&source)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(r#"ALTER TABLE messages ALTER "createdAt" DROP NOT NULL"#)
        .execute(db)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE messages SET "createdAt" = NULL WHERE id = $1"#)
        .bind(&earlier)
        .execute(db)
        .await
        .unwrap();
    assert!(matches!(
        load(db, &run, None, None, None, false).await,
        Err(ContextError::Row)
    ));

    sqlx::query(r#"UPDATE messages SET "createdAt" = $2 WHERE id = $1"#)
        .bind(&earlier)
        .bind(baseline(i64::from(EARLIER)))
        .execute(db)
        .await
        .unwrap();
    sqlx::query(r#"UPDATE messages SET "createdAt" = NULL WHERE id = $1"#)
        .bind(&source)
        .execute(db)
        .await
        .unwrap();
    assert!(matches!(
        load(db, &run, None, None, None, false).await,
        Err(ContextError::Row)
    ));

    sqlx::query(r#"UPDATE messages SET "createdAt" = $2 WHERE id = $1"#)
        .bind(&source)
        .bind(baseline(i64::from(CURRENT)))
        .execute(db)
        .await
        .unwrap();
    sqlx::raw_sql(
        r#"ALTER TABLE runs ALTER "createdAt" DROP NOT NULL; UPDATE runs SET "createdAt" = NULL"#,
    )
    .execute(db)
    .await
    .unwrap();
    assert!(matches!(
        load(db, &run, None, None, None, false).await,
        Err(ContextError::Row)
    ));
}
