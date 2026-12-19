//! H7 slice 2 gated PG proof for the worker scheduler claim: due rows
//! fire once under `FOR UPDATE SKIP LOCKED` with the schedule advanced in
//! the same transaction (timer nonce on the run, `rakazo_runs` mirror),
//! a spent one-shot deactivates, a slot past `endsAt` deactivates without
//! firing, and a second claim at the same instant finds nothing due.

use rakazo_db::{RoutineRepository, timer_nonce};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

/// 2026-01-01T12:00:00Z.
const NOW: i64 = 1_767_268_800_000;

fn dt(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap()
}

#[allow(clippy::too_many_arguments)]
async fn seed_routine(
    pool: &PgPool,
    id: &str,
    space: &str,
    bot: &str,
    user: &str,
    crons: &[&str],
    next_run_at: Option<i64>,
    ends_at: Option<i64>,
) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "nextRunAt", "endsAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'do it',$6,'UTC',true,$7,$8,now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(bot)
    .bind(user)
    .bind(id)
    .bind(crons)
    .bind(next_run_at.map(dt))
    .bind(ends_at.map(dt))
    .execute(pool)
    .await
    .expect("seed routine");
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routine_claim_fires_once_and_advances() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    rakazo_worker::run_store::ensure_run_schema(&pool)
        .await
        .expect("rakazo_runs schema");

    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let space = format!("space_claim_{run}");
    let bot = format!("bot_claim_{run}");
    let user = format!("user_claim_{run}");
    let thread = format!("thread_claim_{run}");
    sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Claim org',now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&space)
        .execute(&pool)
        .await
        .expect("seed organization");
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Claim') ON CONFLICT (id) DO NOTHING"#)
        .bind(&space)
        .bind(&space)
        .execute(&pool)
        .await
        .expect("seed space");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1,$2,$3,'ClaimBot','blue',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1,$2,$3,$4)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(&pool)
    .await
    .expect("seed thread");

    let recurring = format!("routine_rec_{run}");
    let once = format!("routine_once_{run}");
    let past_end = format!("routine_past_{run}");
    let future = format!("routine_future_{run}");
    seed_routine(&pool, &recurring, &space, &bot, &user, &["*/10 * * * *"], Some(NOW - 60_000), None).await;
    seed_routine(&pool, &once, &space, &bot, &user, &["@once"], Some(NOW - 30_000), None).await;
    seed_routine(&pool, &past_end, &space, &bot, &user, &["0 9 * * *"], Some(NOW - 10_000), Some(NOW - 20_000)).await;
    seed_routine(&pool, &future, &space, &bot, &user, &["0 9 * * *"], Some(NOW + 3_600_000), None).await;

    rakazo_db::PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .unwrap();
    let repo = RoutineRepository::new(pool.clone());
    let scheduled_at = NOW - 60_000;
    let expected_run = format!("run-routine-{recurring}-{scheduled_at}");
    let constraint = format!("fixture_routine_wake_{}", run.replace('-', "_"));
    // Refuse only this fixture's wake while checking what survives the failed claim.
    let add_constraint = format!(
        "ALTER TABLE public.rakazo_jobs ADD CONSTRAINT {constraint} CHECK ((payload->>'runId') IS DISTINCT FROM '{expected_run}') NOT VALID"
    );
    sqlx::query(sqlx::AssertSqlSafe(add_constraint.as_str()))
        .execute(&pool)
        .await
        .unwrap();
    let refused = repo.claim_due(NOW, 25).await;
    let drop_constraint = format!("ALTER TABLE public.rakazo_jobs DROP CONSTRAINT {constraint}");
    sqlx::query(sqlx::AssertSqlSafe(drop_constraint.as_str()))
        .execute(&pool)
        .await
        .unwrap();
    let after_refusal: (Option<chrono::NaiveDateTime>, i64, i64) = sqlx::query_as(
        r#"SELECT "nextRunAt", (SELECT count(*) FROM runs WHERE id = $2),
                  (SELECT count(*) FROM public.rakazo_runs WHERE run_id = $2)
           FROM routines WHERE id = $1"#,
    )
    .bind(&recurring)
    .bind(&expected_run)
    .fetch_one(&pool)
    .await
    .unwrap();
    let outcome = repo.claim_due(NOW, 25).await.expect("claim due routines");
    assert_eq!(outcome.skipped_past_end, 1, "past-end slot deactivated: {outcome:?}");
    assert_eq!(outcome.skipped_no_thread, 0);
    let fired_ids: Vec<&str> = outcome.fires.iter().map(|f| f.routine_id.as_str()).collect();
    assert!(fired_ids.contains(&recurring.as_str()), "recurring fired: {fired_ids:?}");
    assert!(fired_ids.contains(&once.as_str()), "one-shot fired: {fired_ids:?}");
    assert!(!fired_ids.contains(&past_end.as_str()), "past-end not fired");
    assert!(!fired_ids.contains(&future.as_str()), "future not fired");

    // Recurring: schedule advanced, lastRunAt stamped, still active.
    let row = sqlx::query(
        r#"SELECT active, "nextRunAt", "lastRunAt" FROM routines WHERE id = $1"#,
    )
    .bind(&recurring)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(row.get::<bool, _>("active"), "recurring stays active");
    let next_ms = row
        .get::<chrono::NaiveDateTime, _>("nextRunAt")
        .and_utc()
        .timestamp_millis();
    assert!(next_ms > NOW, "successor in the future: {next_ms}");
    assert_eq!(
        row.get::<chrono::NaiveDateTime, _>("lastRunAt").and_utc().timestamp_millis(),
        NOW,
        "lastRunAt stamped with claim time"
    );
    let fire = outcome
        .fires
        .iter()
        .find(|f| f.routine_id == recurring)
        .unwrap();
    assert_eq!(fire.next_run_at_ms, Some(next_ms));
    assert_eq!(fire.scheduled_for_ms, NOW - 60_000);

    // The occurrence committed task+run under the timer nonce, with the
    // worker mirror present.
    let expected_nonce = timer_nonce(&recurring, NOW - 60_000).unwrap();
    let run_row = sqlx::query(
        r#"SELECT id, trigger, "taskId" FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&space)
    .bind(&expected_nonce)
    .fetch_one(&pool)
    .await
    .expect("timer run persisted");
    assert_eq!(run_row.get::<String, _>("id"), fire.run_id);
    assert_eq!(run_row.get::<String, _>("trigger"), "routine");
    let task_count: i64 = sqlx::query("SELECT count(*) AS n FROM tasks WHERE id = $1")
        .bind(run_row.get::<String, _>("taskId"))
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(task_count, 1, "occurrence task committed");
    let mirror_count: i64 = sqlx::query("SELECT count(*) AS n FROM rakazo_runs WHERE run_id = $1")
        .bind(&fire.run_id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .get("n");
    assert_eq!(mirror_count, 1, "rakazo_runs mirror committed");

    let wake_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM public.rakazo_jobs WHERE key = $1 AND task = 'run.continue' AND payload->>'runId' = $2",
    )
    .bind(format!("run:{}", fire.run_id))
    .bind(&fire.run_id)
    .fetch_one(&pool)
    .await
    .unwrap();

    // One-shot: spent and deactivated, no nonce.
    let row = sqlx::query(r#"SELECT active, "nextRunAt" FROM routines WHERE id = $1"#)
        .bind(&once)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!row.get::<bool, _>("active"), "one-shot deactivated after firing");
    assert!(row.get::<Option<chrono::NaiveDateTime>, _>("nextRunAt").is_none());
    let once_runs: i64 = sqlx::query(
        r#"SELECT count(*) AS n FROM runs WHERE "routineId" = $1 AND "clientNonce" IS NULL"#,
    )
    .bind(&once)
    .fetch_one(&pool)
    .await
    .unwrap()
    .get("n");
    assert_eq!(once_runs, 1, "one-shot run committed without timer nonce");

    // Past-end (MEM-19 F1): deleted without firing, no run active.
    let gone: Option<String> = sqlx::query_scalar(r#"SELECT id FROM routines WHERE id = $1"#)
        .bind(&past_end)
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert!(gone.is_none(), "past-end routine deleted");

    // Second claim at the same instant: nothing left due.
    let again = repo.claim_due(NOW, 25).await.expect("second claim");
    assert!(again.fires.is_empty(), "no double fire: {again:?}");

    for sql in [
        "DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE \"spaceId\" = $1)",
        "DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE \"spaceId\" = $1)",
        "DELETE FROM runs WHERE \"spaceId\" = $1",
        "DELETE FROM tasks WHERE \"spaceId\" = $1",
        "DELETE FROM routines WHERE \"spaceId\" = $1",
        "DELETE FROM threads WHERE \"spaceId\" = $1",
        "DELETE FROM bots WHERE \"spaceId\" = $1",
        "DELETE FROM spaces WHERE id = $1",
        "DELETE FROM organization WHERE id = $1",
    ] {
        let _ = sqlx::query(sql).bind(&space).execute(&pool).await;
    }
    pool.close().await;
    assert!(refused.is_err(), "a failed wake must fail the claim");
    assert_eq!(
        after_refusal,
        (Some(dt(scheduled_at).naive_utc()), 0, 0),
        "the schedule and run share the queue transaction"
    );
    assert_eq!(wake_count, 1, "occurrence wake committed with the run");
}
