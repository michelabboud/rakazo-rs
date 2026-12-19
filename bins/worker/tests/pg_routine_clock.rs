//! MEM-19 acceptance: the routine clock end to end — one run per
//! occurrence under two workers, wakeup/scan agreement, downtime
//! catch-up without a storm, coalescing (C1-C6), skips (W4/W5),
//! ends (F1/F2), paused spaces, broken crons, skill expansion in
//! the fired prompt, and the scan index.

use rakazo_db::{ClaimOutcome, RoutineRepository, timer_nonce};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

/// 2026-01-01T12:00:00Z.
const NOW: i64 = 1_767_268_800_000;
const MIN: i64 = 60_000;

fn dt(ms: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp_millis(ms).unwrap()
}

struct Fx {
    pool: PgPool,
    repo: RoutineRepository,
    space: String,
    bot: String,
    user: String,
    thread: String,
}

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    rakazo_db::PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

async fn fixture(pool: PgPool, tag: &str) -> Fx {
    let run = format!(
        "{}-{}-{}",
        tag,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let space = format!("space_{run}");
    let bot = format!("bot_{run}");
    let user = format!("user_{run}");
    let thread = format!("thread_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Clock org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(&pool)
    .await
    .expect("seed organization");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Clock') ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&space)
    .execute(&pool)
    .await
    .expect("seed space");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1,$2,$3,'ClockBot','blue',now()) ON CONFLICT (id) DO NOTHING"#,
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
    Fx {
        repo: RoutineRepository::new(pool.clone()),
        pool,
        space,
        bot,
        user,
        thread,
    }
}

async fn cleanup(fx: &Fx) {
    for sql in [
        "DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE \"spaceId\" = $1) OR key LIKE 'routine:%'",
        "DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE \"spaceId\" = $1)",
        "DELETE FROM computer_execution_leases WHERE \"runId\" IN (SELECT id FROM runs WHERE \"spaceId\" = $1)",
        "DELETE FROM attempts WHERE \"runId\" IN (SELECT id FROM runs WHERE \"spaceId\" = $1)",
        "DELETE FROM events WHERE \"spaceId\" = $1",
        "DELETE FROM messages WHERE \"threadId\" IN (SELECT id FROM threads WHERE \"spaceId\" = $1)",
        "DELETE FROM runs WHERE \"spaceId\" = $1",
        "DELETE FROM tasks WHERE \"spaceId\" = $1",
        "DELETE FROM agent_skills WHERE \"spaceId\" = $1",
        "DELETE FROM routines WHERE \"spaceId\" = $1",
        "DELETE FROM threads WHERE \"spaceId\" = $1",
        "DELETE FROM computers WHERE \"spaceId\" = $1",
        "DELETE FROM bots WHERE \"spaceId\" = $1",
        "DELETE FROM \"user\" WHERE id = $1",
        "DELETE FROM spaces WHERE id = $1",
        "DELETE FROM organization WHERE id = $1",
    ] {
        let _ = sqlx::query(sql)
            .bind(if sql.contains("\"user\"") {
                &fx.user
            } else {
                &fx.space
            })
            .execute(&fx.pool)
            .await;
    }
}

#[allow(clippy::too_many_arguments)]
async fn seed_routine(
    fx: &Fx,
    id: &str,
    prompt: &str,
    crons: &[&str],
    next_ms: Option<i64>,
    ends_ms: Option<i64>,
    watch: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "nextRunAt", "endsAt", watch, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,'UTC',true,$8,$9,$10::jsonb,now())"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.user)
    .bind(id)
    .bind(prompt)
    .bind(crons)
    .bind(next_ms.map(dt))
    .bind(ends_ms.map(dt))
    .bind(watch)
    .execute(&fx.pool)
    .await
    .expect("seed routine");
}

async fn routine_row(fx: &Fx, id: &str) -> Option<(bool, Option<i64>, Option<i64>)> {
    let row = sqlx::query(r#"SELECT active, "nextRunAt", "lastRunAt" FROM routines WHERE id = $1"#)
        .bind(id)
        .fetch_optional(&fx.pool)
        .await
        .expect("read routine");
    row.map(|row| {
        (
            row.get::<bool, _>("active"),
            row.get::<Option<chrono::NaiveDateTime>, _>("nextRunAt")
                .map(|d| d.and_utc().timestamp_millis()),
            row.get::<Option<chrono::NaiveDateTime>, _>("lastRunAt")
                .map(|d| d.and_utc().timestamp_millis()),
        )
    })
}

async fn run_count(fx: &Fx, routine_id: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE "routineId" = $1"#)
        .bind(routine_id)
        .fetch_one(&fx.pool)
        .await
        .expect("count runs")
}

async fn queued_run(
    fx: &Fx,
    routine_id: &str,
    run_id: &str,
    slot_ms: i64,
    prompt: &str,
    created_ms: i64,
) {
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'queued',$7,$7)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.user)
    .bind(prompt)
    .bind(dt(created_ms))
    .execute(&fx.pool)
    .await
    .expect("seed task");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "clientNonce", "routineId", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,'queued','routine',$7,$8,$9,$9)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(timer_nonce(routine_id, slot_ms).expect("nonce"))
    .bind(routine_id)
    .bind(dt(created_ms))
    .execute(&fx.pool)
    .await
    .expect("seed run");
}

// Acceptance 1: two workers, 200 due routines, 20 rounds.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn two_workers_one_run_per_occurrence() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clock200").await;
    let worker_b = RoutineRepository::new(pool.clone());
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "nextRunAt", "updatedAt")
           SELECT 'routine200-' || g || '-' || $1, $2, $3, $4, 'bulk', 'do it',
                  ARRAY['*/10 * * * *'], 'UTC', true, $5, now()
           FROM generate_series(1, 200) AS g"#,
    )
    .bind(&fx.space)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.user)
    .bind(dt(NOW - MIN))
    .execute(&pool)
    .await
    .expect("seed 200 routines");
    for _round in 0..20 {
        let (a, b) = tokio::join!(fx.repo.claim_due(NOW, 25), worker_b.claim_due(NOW, 25));
        a.expect("worker a claim");
        b.expect("worker b claim");
    }
    let total: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM runs WHERE "spaceId" = $1 AND trigger = 'routine'"#,
    )
    .bind(&fx.space)
    .fetch_one(&pool)
    .await
    .expect("count runs");
    assert_eq!(total, 200, "one run per occurrence");
    let distinct: i64 =
        sqlx::query_scalar(r#"SELECT count(DISTINCT "routineId") FROM runs WHERE "spaceId" = $1"#)
            .bind(&fx.space)
            .fetch_one(&pool)
            .await
            .expect("count distinct routines");
    assert_eq!(distinct, 200);
    cleanup(&fx).await;
}

// Acceptance 2: wakeup job and scan at the same moment.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn wakeup_and_scan_race_one_run() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockrace").await;
    let routine = format!("routine_race_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let other = RoutineRepository::new(pool.clone());
    let slot = NOW - MIN;
    let (by_id, scanned) = tokio::join!(
        fx.repo.claim_routine_by_id(&routine, slot, NOW),
        other.claim_due(NOW, 25)
    );
    let by_id = by_id.expect("claim by id");
    let scanned = scanned.expect("scan claim");
    let fires = scanned.fires.len()
        + if matches!(by_id, ClaimOutcome::Fired(_)) {
            1
        } else {
            0
        };
    assert_eq!(
        fires, 1,
        "scan and wakeup together fire once: {by_id:?} {scanned:?}"
    );
    assert_eq!(run_count(&fx, &routine).await, 1);
    // A doubled wakeup for the spent slot is a no-op.
    let again = fx
        .repo
        .claim_routine_by_id(&routine, slot, NOW)
        .await
        .expect("second wakeup");
    assert!(matches!(again, ClaimOutcome::Missed), "{again:?}");
    assert_eq!(run_count(&fx, &routine).await, 1);
    cleanup(&fx).await;
}

// Acceptance 3: worker off for 3 hours, routine every 10 minutes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn three_hours_down_one_run_future_next() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockdown").await;
    let routine = format!("routine_down_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - 3 * 60 * MIN),
        None,
        None,
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert_eq!(
        outcome
            .fires
            .iter()
            .filter(|fire| fire.routine_id == routine)
            .count(),
        1,
        "one catch-up run, not eighteen: {outcome:?}"
    );
    let (active, next, _) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(active);
    assert!(
        next.expect("next date") > NOW,
        "next occurrence in the future"
    );
    cleanup(&fx).await;
}

// Acceptance 4 (+ lease) and 5: coalescing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn coalescing_keeps_oldest_and_cancels_redundant() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockcoal").await;
    let routine = format!("routine_coal_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let r1 = format!("run_coal_1_{}", fx.space);
    let r2 = format!("run_coal_2_{}", fx.space);
    let r3 = format!("run_coal_3_{}", fx.space);
    queued_run(&fx, &routine, &r1, NOW - 30 * MIN, "do it", NOW - 30 * MIN).await;
    queued_run(&fx, &routine, &r2, NOW - 20 * MIN, "do it", NOW - 20 * MIN).await;
    queued_run(&fx, &routine, &r3, NOW - 10 * MIN, "do it", NOW - 10 * MIN).await;
    // The middle run has an attempt: it is not pristine and stays.
    sqlx::query(
        r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1,$2,7,'running',now())"#,
    )
    .bind(format!("attempt_{}", fx.space))
    .bind(&r2)
    .execute(&pool)
    .await
    .expect("seed attempt");
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    let fire = outcome
        .fires
        .iter()
        .find(|fire| fire.routine_id == routine)
        .expect("occurrence joined the waiting run");
    assert!(fire.coalesced, "{fire:?}");
    assert_eq!(fire.run_id, r1, "oldest pristine run kept");
    let r2_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&r2)
        .fetch_one(&pool)
        .await
        .expect("r2 status");
    assert_eq!(r2_status, "queued", "attempted run untouched");
    let r3_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&r3)
        .fetch_one(&pool)
        .await
        .expect("r3 status");
    assert_eq!(r3_status, "cancelled", "redundant run cancelled");
    let event: Option<serde_json::Value> = sqlx::query_scalar(
        r#"SELECT payload FROM events WHERE "runId" = $1 AND type = 'run.cancelled'"#,
    )
    .bind(&r3)
    .fetch_optional(&pool)
    .await
    .expect("cancel event");
    let event = event.expect("run.cancelled event written");
    assert_eq!(event["reason"], "routine_coalesced");
    assert_eq!(event["supersededByRunId"], r1.as_str());
    assert_eq!(run_count(&fx, &routine).await, 3, "no fourth run created");

    // Lease-held: a waiting run holding a live computer lease stays.
    let routine_b = format!("routine_lease_{}", fx.space);
    seed_routine(
        &fx,
        &routine_b,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let b1 = format!("run_lease_1_{}", fx.space);
    let b2 = format!("run_lease_2_{}", fx.space);
    queued_run(
        &fx,
        &routine_b,
        &b1,
        NOW - 20 * MIN,
        "do it",
        NOW - 20 * MIN,
    )
    .await;
    queued_run(
        &fx,
        &routine_b,
        &b2,
        NOW - 10 * MIN,
        "do it",
        NOW - 10 * MIN,
    )
    .await;
    let computer = format!("computer_{}", fx.space);
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, state,
               "homeRevision", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,'dedicated',$4,$4,'fake','stopped','rev1',now(),now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&computer)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(format!("bot:{computer}"))
    .execute(&pool)
    .await
    .expect("seed computer");
    sqlx::query(
        r#"INSERT INTO computer_execution_leases (id, "computerId", "runId", "botId", "expiresAt", "createdAt", "updatedAt")
           VALUES ($1,$2,$3,$4, now() + interval '5 minutes', now(), now())"#,
    )
    .bind(format!("lease_{}", fx.space))
    .bind(&computer)
    .bind(&b2)
    .bind(&fx.bot)
    .execute(&pool)
    .await
    .expect("seed lease");
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim b");
    let fire_b = outcome
        .fires
        .iter()
        .find(|fire| fire.routine_id == routine_b)
        .expect("b joined");
    assert_eq!(fire_b.run_id, b1);
    let b2_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&b2)
        .fetch_one(&pool)
        .await
        .expect("b2 status");
    assert_eq!(b2_status, "queued", "lease-held run left alone");
    cleanup(&fx).await;
}

// Acceptance 5: the prompt was edited after a run queued under
// the old text. The old-prompt run is passed over and untouched;
// the occurrence joins the waiting run carrying the new prompt
// (TS `routine-coalescing.test.ts`: "passes over queued work
// started under an older prompt").
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn edited_prompt_passes_over_older_prompt_run() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockedit").await;
    let routine = format!("routine_edit_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "new prompt",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let older = format!("run_edit_old_{}", fx.space);
    let newer = format!("run_edit_new_{}", fx.space);
    queued_run(
        &fx,
        &routine,
        &older,
        NOW - 20 * MIN,
        "old prompt",
        NOW - 20 * MIN,
    )
    .await;
    queued_run(
        &fx,
        &routine,
        &newer,
        NOW - 10 * MIN,
        "new prompt",
        NOW - 10 * MIN,
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    let fire = outcome
        .fires
        .iter()
        .find(|fire| fire.routine_id == routine)
        .expect("occurrence fired");
    assert!(fire.coalesced, "joined the current-prompt run: {fire:?}");
    assert_eq!(
        fire.run_id, newer,
        "the older-prompt run is passed over, not kept"
    );
    let older_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&older)
        .fetch_one(&pool)
        .await
        .expect("older status");
    assert_eq!(older_status, "queued", "old-prompt run untouched");
    assert_eq!(run_count(&fx, &routine).await, 2, "no extra run created");
    cleanup(&fx).await;
}

// Acceptance 6: a run waits for an answer; the timer still moves on.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn waiting_run_holds_the_timer() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockwait").await;
    let routine = format!("routine_wait_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let waiting = format!("run_wait_{}", fx.space);
    queued_run(
        &fx,
        &routine,
        &waiting,
        NOW - 10 * MIN,
        "do it",
        NOW - 10 * MIN,
    )
    .await;
    sqlx::query("UPDATE runs SET status = 'waiting_input' WHERE id = $1")
        .bind(&waiting)
        .execute(&pool)
        .await
        .expect("mark waiting");
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(
        outcome.fires.iter().all(|fire| fire.routine_id != routine),
        "no new run while one waits: {outcome:?}"
    );
    assert_eq!(
        outcome
            .skipped
            .iter()
            .filter(|skipped| skipped.routine_id == routine)
            .count(),
        1,
        "one skipped occurrence"
    );
    let (active, next, last) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(active);
    assert!(next.expect("next date") > NOW, "date moved on");
    assert_eq!(last, Some(NOW), "lastRunAt stamps on a joined occurrence");
    assert_eq!(run_count(&fx, &routine).await, 1);
    cleanup(&fx).await;
}

// Acceptance 7: an edit rewound the schedule onto a spent slot (C5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rewound_slot_does_not_refire() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockrewind").await;
    let routine = format!("routine_rewind_{}", fx.space);
    let slot = NOW - 10 * MIN;
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(slot),
        None,
        None,
    )
    .await;
    let done = format!("run_rewind_done_{}", fx.space);
    queued_run(&fx, &routine, &done, slot, "do it", slot).await;
    sqlx::query("UPDATE runs SET status = 'completed' WHERE id = $1")
        .bind(&done)
        .execute(&pool)
        .await
        .expect("mark completed");
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(
        outcome.fires.iter().all(|fire| fire.routine_id != routine),
        "spent slot does not refire: {outcome:?}"
    );
    assert_eq!(run_count(&fx, &routine).await, 1);
    let (_, next, _) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(
        next.expect("next date") > NOW,
        "schedule moved past the spent slot"
    );
    cleanup(&fx).await;
}

// Acceptance 8: ends — last run before the end, past-end delete,
// past-end with an active run kept.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ends_last_run_then_delete_or_keep() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockends").await;
    // a. Last occurrence before the end: fires, stays active, no date.
    let last = format!("routine_end_last_{}", fx.space);
    seed_routine(
        &fx,
        &last,
        "do it",
        &["0 * * * *"],
        Some(NOW - MIN),
        Some(NOW + 30 * MIN),
        None,
    )
    .await;
    // b. Past the end, no active run: deleted with one notice.
    let past = format!("routine_end_past_{}", fx.space);
    seed_routine(
        &fx,
        &past,
        "do it",
        &["0 * * * *"],
        Some(NOW - MIN),
        Some(NOW - 2 * MIN),
        None,
    )
    .await;
    // c. Past the end with an active run: kept, next date cleared.
    let kept = format!("routine_end_kept_{}", fx.space);
    seed_routine(
        &fx,
        &kept,
        "do it",
        &["0 * * * *"],
        Some(NOW - MIN),
        Some(NOW - 2 * MIN),
        None,
    )
    .await;
    let active_run = format!("run_end_active_{}", fx.space);
    queued_run(
        &fx,
        &kept,
        &active_run,
        NOW - 20 * MIN,
        "do it",
        NOW - 20 * MIN,
    )
    .await;

    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(
        outcome.fires.iter().any(|fire| fire.routine_id == last),
        "last occurrence before the end fires: {outcome:?}"
    );
    let (active, next, _) = routine_row(&fx, &last).await.expect("last row");
    assert!(active, "last-run routine stays active");
    assert_eq!(next, None, "…with no next date");
    assert!(
        routine_row(&fx, &past).await.is_none(),
        "past-end routine deleted"
    );
    let notices: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messages
           WHERE "threadId" = $1 AND role = 'system'
             AND blocks->0->>'kind' = 'routine_event' AND blocks->0->>'change' = 'ended'"#,
    )
    .bind(&fx.thread)
    .fetch_one(&pool)
    .await
    .expect("count notices");
    assert_eq!(notices, 1, "exactly one ended notice");
    let (active, next, _) = routine_row(&fx, &kept).await.expect("kept row");
    assert!(active, "routine with an active run is kept");
    assert_eq!(next, None, "…its next date cleared");
    cleanup(&fx).await;
}

// Acceptance 9: deactivated owner skips, reactivation runs again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn deactivated_owner_skips_then_runs() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockdeact").await;
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "deactivatedAt", "updatedAt")
           VALUES ($1,'Owner',$1 || '@example.invalid',now(),now())
           ON CONFLICT (id) DO UPDATE SET "deactivatedAt" = EXCLUDED."deactivatedAt""#,
    )
    .bind(&fx.user)
    .execute(&pool)
    .await
    .expect("seed deactivated user");
    let routine = format!("routine_deact_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(
        outcome.fires.iter().all(|fire| fire.routine_id != routine),
        "deactivated owner: no run"
    );
    assert_eq!(run_count(&fx, &routine).await, 0);
    let (active, next, _) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(active);
    assert!(next.expect("next date") > NOW, "date moved on");
    // Reactivate and rewind the slot to due: it runs again.
    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = NULL WHERE id = $1"#)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .expect("reactivate");
    sqlx::query(r#"UPDATE routines SET "nextRunAt" = $2 WHERE id = $1"#)
        .bind(&routine)
        .bind(dt(NOW - MIN))
        .execute(&pool)
        .await
        .expect("rewind slot");
    let outcome = fx
        .repo
        .claim_due(NOW, 25)
        .await
        .expect("claim after reactivation");
    assert_eq!(
        outcome
            .fires
            .iter()
            .filter(|fire| fire.routine_id == routine)
            .count(),
        1,
        "runs again after reactivation"
    );
    cleanup(&fx).await;
}

// Acceptance 10: archived bot pauses its routine (W5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn archived_bot_pauses_routine() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockarch").await;
    let routine = format!("routine_arch_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
        .bind(&fx.bot)
        .execute(&pool)
        .await
        .expect("archive bot");
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    let _ = outcome.paused_archived;
    assert_eq!(run_count(&fx, &routine).await, 0);
    let row =
        sqlx::query(r#"SELECT active, "nextRunAt", "resumeOnRestore" FROM routines WHERE id = $1"#)
            .bind(&routine)
            .fetch_one(&pool)
            .await
            .expect("routine row");
    assert!(!row.get::<bool, _>("active"));
    assert!(
        row.get::<Option<chrono::DateTime<chrono::Utc>>, _>("nextRunAt")
            .is_none()
    );
    assert!(row.get::<bool, _>("resumeOnRestore"));
    cleanup(&fx).await;
}

// Acceptance 11: paused space changes nothing; resumed fires once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_changes_nothing() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockpause").await;
    let routine = format!("routine_pause_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .expect("pause space");
    let outcome = fx
        .repo
        .claim_due(NOW, 25)
        .await
        .expect("claim while paused");
    assert!(
        outcome.fires.iter().all(|fire| fire.routine_id != routine),
        "paused space fires nothing"
    );
    assert_eq!(run_count(&fx, &routine).await, 0);
    let (active, next, last) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(active);
    assert_eq!(next, Some(NOW - MIN), "schedule untouched while paused");
    assert_eq!(last, None);
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = NULL WHERE id = $1"#)
        .bind(&fx.space)
        .execute(&pool)
        .await
        .expect("resume space");
    let outcome = fx
        .repo
        .claim_due(NOW, 25)
        .await
        .expect("claim after resume");
    assert_eq!(
        outcome
            .fires
            .iter()
            .filter(|fire| fire.routine_id == routine)
            .count(),
        1,
        "one run after resume"
    );
    cleanup(&fx).await;
}

// Acceptance 12: a broken cron fires once, then the routine rests.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn broken_cron_fires_once_then_inactive() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockbroken").await;
    let routine = format!("routine_broken_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["not a cron"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert_eq!(
        outcome
            .fires
            .iter()
            .filter(|fire| fire.routine_id == routine)
            .count(),
        1,
        "the due run fires once"
    );
    let (active, next, _) = routine_row(&fx, &routine).await.expect("routine row");
    assert!(!active, "then inactive, not crash-looping");
    assert_eq!(next, None);
    cleanup(&fx).await;
}

// Acceptance 13: a skill mention expands in the task, not the routine.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn skill_expands_in_task_not_routine() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockskill").await;
    sqlx::query(
        r#"INSERT INTO agent_skills (id, "spaceId", "userId", name, description, content, "updatedAt")
           VALUES ($1,$2,$3,'Demo','A demo skill','Demo body text',now())"#,
    )
    .bind(format!("skill_{}", fx.space))
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(&pool)
    .await
    .expect("seed skill");
    let routine = format!("routine_skill_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "@Demo please run",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        None,
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(outcome.fires.iter().any(|fire| fire.routine_id == routine));
    let task_prompt: String = sqlx::query_scalar(
        r#"SELECT t.prompt FROM tasks t JOIN runs r ON r."taskId" = t.id WHERE r."routineId" = $1"#,
    )
    .bind(&routine)
    .fetch_one(&pool)
    .await
    .expect("task prompt");
    assert!(
        task_prompt.contains("Use skill: Demo"),
        "expanded: {task_prompt}"
    );
    assert!(
        task_prompt.contains("Demo body text"),
        "skill body present: {task_prompt}"
    );
    let routine_prompt: String = sqlx::query_scalar("SELECT prompt FROM routines WHERE id = $1")
        .bind(&routine)
        .fetch_one(&pool)
        .await
        .expect("routine prompt");
    assert_eq!(
        routine_prompt, "@Demo please run",
        "routine prompt unchanged"
    );
    cleanup(&fx).await;
}

// Acceptance 15: a watch routine never fires through this clock (W9).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn watch_routine_left_due_for_watch_tick() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockwatch").await;
    let routine = format!("routine_watch_{}", fx.space);
    seed_routine(
        &fx,
        &routine,
        "do it",
        &["*/10 * * * *"],
        Some(NOW - MIN),
        None,
        Some(r#"{"url":"https://example.invalid/hook"}"#),
    )
    .await;
    let outcome = fx.repo.claim_due(NOW, 25).await.expect("claim");
    assert!(
        outcome.fires.iter().all(|fire| fire.routine_id != routine),
        "watch routine does not fire as a plain run"
    );
    assert_eq!(run_count(&fx, &routine).await, 0);
    let by_id = fx
        .repo
        .claim_routine_by_id(&routine, NOW - MIN, NOW)
        .await
        .expect("claim by id");
    assert!(matches!(by_id, ClaimOutcome::Watch), "{by_id:?}");
    cleanup(&fx).await;
}

// Trap check: the scan rides routines_active_nextRunAt_idx.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn scan_uses_active_next_run_index() {
    let pool = connect().await;
    let fx = fixture(pool.clone(), "clockidx").await;
    let mut conn = pool.acquire().await.expect("acquire");
    sqlx::query("BEGIN")
        .execute(&mut *conn)
        .await
        .expect("begin");
    sqlx::query("SET LOCAL enable_seqscan = off")
        .execute(&mut *conn)
        .await
        .expect("planner setting");
    let plan_rows: Vec<String> = sqlx::query_scalar(
        r#"EXPLAIN SELECT r.id, r."nextRunAt" FROM routines r
           WHERE r.active AND r.watch IS NULL AND r."nextRunAt" IS NOT NULL AND r."nextRunAt" <= $1
           ORDER BY r."nextRunAt" ASC, r.id ASC LIMIT 25"#,
    )
    .bind(dt(NOW))
    .fetch_all(&mut *conn)
    .await
    .expect("explain");
    let plan = plan_rows.join("\n");
    sqlx::query("ROLLBACK")
        .execute(&mut *conn)
        .await
        .expect("rollback");
    assert!(
        plan.contains("routines_active_nextRunAt_idx"),
        "scan should ride the active/nextRunAt index: {plan}"
    );
    cleanup(&fx).await;
}
