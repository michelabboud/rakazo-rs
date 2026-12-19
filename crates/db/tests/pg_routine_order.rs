use rakazo_db::{PgJobQueue, RoutineRepository};
use sqlx::{AssertSqlSafe, PgPool, Row, postgres::{PgConnectOptions, PgPoolOptions}};

const CLAIM_SQL: &str = include_str!("../src/routine_claim.sql");

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_batches_visit_member_threads_in_the_same_order() {
    let url = std::env::var("TEST_DATABASE_URL").ok()
        .filter(|url| !url.trim().is_empty())
        .expect("requires TEST_DATABASE_URL");
    let options: PgConnectOptions = url.parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.expect("connect TEST_DATABASE_URL");
    PgJobQueue::new(admin.clone()).migrate().await.unwrap();
    rakazo_db::public_tasks::ensure_run_schema(&admin).await.unwrap();
    let dbname: String = sqlx::query_scalar("SELECT 'routine_order_' || replace(gen_random_uuid()::text, '-', '')")
        .fetch_one(&admin).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin).await.unwrap();
    let pool = PgPoolOptions::new().max_connections(2)
        .connect_lazy_with(options.database(&dbname));

    let checked = tokio::spawn(check_claims(pool.clone(), dbname.clone())).await;
    pool.close().await;
    let prefix = format!("run-routine-{dbname}-");
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE starts_with(payload->>'runId', $1)")
        .bind(&prefix).execute(&admin).await.unwrap();
    sqlx::query("DELETE FROM public.rakazo_runs WHERE starts_with(run_id, $1)")
        .bind(&prefix).execute(&admin).await.unwrap();
    sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()")
        .bind(&dbname).execute(&admin).await.unwrap();
    sqlx::query(AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin).await.unwrap();
    checked.unwrap();
}

async fn check_claims(pool: PgPool, prefix: String) {
    rakazo_db::migrate_all(&pool).await.unwrap();
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    rakazo_db::public_tasks::ensure_run_schema(&pool).await.unwrap();
    let now = chrono::DateTime::UNIX_EPOCH;
    sqlx::query(r#"INSERT INTO organization (id,slug,name,"createdAt") VALUES ('org','org','Org',now())"#)
        .execute(&pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id,"organizationId",name) VALUES ('space','org','Routine order')"#)
        .execute(&pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id,name,email,"updatedAt")
           VALUES ('a','A','a@example.invalid',$1), ('b','B','b@example.invalid',$1)"#,
    )
    .bind(now).execute(&pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO member (id,"organizationId","userId",role,"createdAt")
           VALUES ('ma','org','a','member',$1), ('mb','org','b','member',$1)"#,
    )
    .bind(now).execute(&pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id,"spaceId","organizationId","userId","createdAt")
           VALUES ('a','space','org','a',$1), ('b','space','org','b',$1)"#,
    )
    .bind(now).execute(&pool).await.unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id,"spaceId","userId",name,color,"conversationMode","updatedAt")
           VALUES ('bot','space','a','Bot','blue','private',$1)"#,
    )
    .bind(now).execute(&pool).await.unwrap();
    let ids = [format!("{prefix}-0"), format!("{prefix}-1"), format!("{prefix}-2"), format!("{prefix}-3")];
    for (index, (id, user)) in ids.iter().zip(["b", "a", "a", "b"]).enumerate() {
        let due = now - chrono::TimeDelta::seconds((ids.len() - index) as i64);
        sqlx::query(
            r#"INSERT INTO routines (id,"spaceId","botId","userId",name,prompt,crons,active,"nextRunAt","updatedAt")
               VALUES ($1,'space','bot',$2,$1,'Run checks',ARRAY['@once'],true,$3,$4)"#,
        )
        .bind(id).bind(user).bind(due).bind(now).execute(&pool).await.unwrap();
    }

    // The scan query visits due rows oldest first in both batches.
    let mut first = pool.begin().await.unwrap();
    let mut second = pool.begin().await.unwrap();
    let mut order = Vec::new();
    for tx in [&mut first, &mut second] {
        let rows = sqlx::query(CLAIM_SQL).bind(now).bind(2_i64).bind(Vec::<String>::new()).fetch_all(&mut **tx).await.unwrap();
        order.push(rows.iter().map(|row| row.get::<String, _>("id")).collect::<Vec<_>>());
    }
    first.rollback().await.unwrap();
    second.rollback().await.unwrap();
    assert_eq!(order, [vec![ids[0].clone(), ids[1].clone()], vec![ids[0].clone(), ids[1].clone()]]);

    // MEM-19 W1: a claim pass drains full batches, so the two
    // workers between them fire every due routine exactly once.
    let repo = RoutineRepository::new(pool.clone());
    let (first, second) = tokio::join!(repo.claim_due(now.timestamp_millis(), 2), repo.claim_due(now.timestamp_millis(), 2));
    let mut fired = Vec::new();
    for outcome in [first.unwrap(), second.unwrap()] {
        assert!(
            outcome.fires.windows(2).all(|pair| pair[0].scheduled_for_ms < pair[1].scheduled_for_ms),
            "fires stay in slot order: {:?}",
            outcome.fires.iter().map(|fire| fire.routine_id.as_str()).collect::<Vec<_>>()
        );
        fired.extend(outcome.fires.into_iter().map(|fire| fire.routine_id));
    }
    fired.sort_unstable();
    assert_eq!(fired, ids);
    let destinations: Vec<(String, i64, i64)> = sqlx::query_as(
        r#"SELECT r."userId", count(*), count(DISTINCT r."threadId")
           FROM runs r JOIN threads t ON t.id = r."threadId" AND t."memberUserId" = r."userId"
           WHERE t."memberBotId" = 'bot' GROUP BY r."userId" ORDER BY r."userId""#,
    ).fetch_all(&pool).await.unwrap();
    assert_eq!(destinations, [("a".into(), 2, 1), ("b".into(), 2, 1)]);
    assert!(repo.claim_due(now.timestamp_millis(), 2).await.unwrap().fires.is_empty());
}
