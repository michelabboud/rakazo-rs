//! ACC-16 worker side: the `device.invocation-expire` job
//! handler (J1). The bot tool itself lands with TOOL-1/5
//! (plan build step 5); this file holds the job-handler proof
//! under the plan's worker test name.

use std::sync::Arc;

use chrono::Utc;
use rakazo_adapters::AbortSignal;
use rakazo_db::{ClaimedJob, PgJobQueue};
use rakazo_worker::device_expire::{DEVICE_EXPIRE_TASK, device_expire_handler};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::queue::WorkerQueue;
use serde_json::json;
use sqlx::PgPool;

#[path = "../../api/src/pg_test_schema.rs"]
mod pg_test_schema;

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

struct Seed {
    space_id: String,
    device_id: String,
}

async fn seed_chain(pool: &PgPool, run: &str) -> Seed {
    let org = format!("org-{run}");
    let space = format!("space-{run}");
    let user = format!("user-{run}");
    let bot = format!("bot-{run}");
    let thread = format!("thread-{run}");
    let task = format!("task-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'PhoneJob', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name)
           VALUES ($1, $2, 'PhoneJob') ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "updatedAt")
           VALUES ($1, 'Phone Job', $2, now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots ("id", "spaceId", "userId", "name", "color", "updatedAt")
           VALUES ($1, $2, $3, 'PhoneJob Bot', 'blue', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads ("id", "spaceId", "userId", "botId")
           VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO tasks
           ("id", "spaceId", "threadId", "botId", "userId", "status", "prompt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'running', 'phone job task', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task)
    .bind(&space)
    .bind(&thread)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    let run_id = format!("run-{run}");
    sqlx::query(
        r#"INSERT INTO "runs"
           ("id", "spaceId", "botId", "threadId", "taskId", "userId",
            "status", "trigger", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'chat_turn', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&run_id)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&task)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    let effect_id = format!("effect-{run}");
    sqlx::query(
        r#"INSERT INTO external_effects
           (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'phone_app_usage', $4, 'executing', '{}'::jsonb, now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&effect_id)
    .bind(&space)
    .bind(&run_id)
    .bind(format!("idem-{run}"))
    .execute(pool)
    .await
    .unwrap();
    let device_id = format!("device-{run}");
    sqlx::query(
        r#"INSERT INTO user_devices (id, "userId", name, platform, "tokenHash", "sessionId", kind)
           VALUES ($1, $2, 'Phone', 'android', $3, 'session-job', 'mobile')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&device_id)
    .bind(&user)
    .bind(format!("hash-{run}"))
    .execute(pool)
    .await
    .unwrap();
    Seed {
        space_id: space,
        device_id,
    }
}

async fn seed_invocation(
    pool: &PgPool,
    seed: &Seed,
    run: &str,
    effect_suffix: &str,
    phase: &str,
    deadline: chrono::NaiveDateTime,
) -> String {
    let invocation_id = format!("inv-{run}-{effect_suffix}");
    let effect_id = format!("effect-{run}-{effect_suffix}");
    sqlx::query(
        r#"INSERT INTO external_effects
           (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'phone_app_usage', $4, 'executing', '{}'::jsonb, now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&effect_id)
    .bind(&seed.space_id)
    .bind(format!("run-{run}"))
    .bind(format!("idem-{run}-{effect_suffix}"))
    .execute(pool)
    .await
    .unwrap();
    let user = format!("user-{run}");
    sqlx::query(
        r#"INSERT INTO device_invocations
               (id, "effectId", "deviceId", "userId", "spaceId", "runId", action,
                "actionVersion", input, deadline, phase, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, 'app_usage.today', 1, '{}'::jsonb,
                $8, $7, now(), now())
               ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&invocation_id)
    .bind(&effect_id)
    .bind(&seed.device_id)
    .bind(&user)
    .bind(&seed.space_id)
    .bind(format!("run-{run}"))
    .bind(phase)
    .bind(deadline)
    .execute(pool)
    .await
    .unwrap();
    invocation_id
}

fn job_for(invocation_id: &str) -> ClaimedJob {
    ClaimedJob {
        id: 1,
        name: DEVICE_EXPIRE_TASK.to_string(),
        payload: json!({ "invocationId": invocation_id }),
        queue_name: None,
        attempts: 0,
        max_attempts: 5,
        replace_key: Some(format!("device.invocation-expire:{invocation_id}")),
        locked_by: "test-worker".to_string(),
    }
}

/// Test 7 (J1): before the deadline the job retries at the
/// deadline; a settled or missing row acks; a paused space
/// does not hold back settlement.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_device_expire_job_outcomes() {
    let _url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    pg_test_schema::with_schema(async |pool| {
        let run = nonce();
        let seed = seed_chain(&pool, &run).await;
        let handler = device_expire_handler(pool.clone());
        let ctx = JobContext {
            worker_id: "test-worker".to_string(),
            stopping: AbortSignal::new(),
            drain: AbortSignal::new(),
            queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone()))),
        };

        // Before the deadline: retry at the deadline.
        let inv = seed_invocation(
            &pool,
            &seed,
            &run,
            "future",
            "queued",
            Utc::now().naive_utc() + chrono::Duration::seconds(90),
        )
        .await;
        let outcome = handler(ctx.clone(), job_for(&inv)).await.unwrap();
        match outcome {
            HandlerOutcome::Retry { delay_secs } => {
                assert!(
                    (60..=120).contains(&delay_secs),
                    "retry at the deadline, got {delay_secs}s"
                );
            }
            other => panic!("future deadline must retry, got {other:?}"),
        }

        // Past the deadline, queued: settles expired.
        let inv = seed_invocation(
            &pool,
            &seed,
            &run,
            "past",
            "queued",
            Utc::now().naive_utc() - chrono::Duration::seconds(1),
        )
        .await;
        let outcome = handler(ctx.clone(), job_for(&inv)).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Ack),
            "settled acks: {outcome:?}"
        );
        let phase: String =
            sqlx::query_scalar("SELECT phase FROM device_invocations WHERE id = $1")
                .bind(&inv)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(phase, "expired");

        // Settled row: nothing happens.
        let outcome = handler(ctx.clone(), job_for(&inv)).await.unwrap();
        assert!(matches!(outcome, HandlerOutcome::Ack));

        // No row at all: done.
        let outcome = handler(ctx.clone(), job_for("inv-missing")).await.unwrap();
        assert!(matches!(outcome, HandlerOutcome::Ack));

        // A paused space does not hold back settlement.
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&seed.space_id)
            .execute(&pool)
            .await
            .unwrap();
        let inv = seed_invocation(
            &pool,
            &seed,
            &run,
            "paused",
            "claimed",
            Utc::now().naive_utc() - chrono::Duration::seconds(1),
        )
        .await;
        let outcome = handler(ctx, job_for(&inv)).await.unwrap();
        assert!(
            matches!(outcome, HandlerOutcome::Ack),
            "paused settles: {outcome:?}"
        );
        let phase: String =
            sqlx::query_scalar("SELECT phase FROM device_invocations WHERE id = $1")
                .bind(&inv)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(phase, "uncertain", "paused space still settles");
    })
    .await;
}
