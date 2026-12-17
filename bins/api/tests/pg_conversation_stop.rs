//! ORG-34 gated PG acceptance: stopping a conversation
//! (cancel_thread_runs + finish_stop, pure stop words).
//! Fixtures write canonical runs, mirror runs, tasks,
//! attempts, leases, jobs, messages, events, secrets
//! and effects directly; each test runs in its own
//! template database copy.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_api::run_stop::{HelperOutcome, HelperOutcomeKind, StopDeps, finish_stop};
use rakazo_core::messaging_commands::is_stop_word;
use rakazo_db::run_cancellation::settle_canonical_run;
use rakazo_db::thread_stop::{
    cancel_thread_runs, StopScope, StopTarget,
};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

struct Fixture {
    space: String,
    user: String,
    bot: String,
    thread: String,
}

async fn base(pool: &PgPool, tag: &str) -> Fixture {
    let run = nonce();
    let user = format!("user-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, 'User', $2, true, 'UTC', now(), now())"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    let org = format!("org-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind("Org")
    .execute(pool)
    .await
    .unwrap();
    let space = org.clone();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdAt")
           VALUES ($1, $1, 'Default', true, now())"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    let bot = format!("bot-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Bot', 'blue', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    let thread = format!("thread-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .execute(pool)
    .await
    .unwrap();
    Fixture {
        space,
        user,
        bot,
        thread,
    }
}

async fn add_thread(pool: &PgPool, fx: &Fixture, tag: &str) -> String {
    // One thread per bot (unique botId): a second bot owns an ordinary thread.
    let bot = format!("bot-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Bot2', 'green', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&bot)
    .execute(pool)
    .await
    .unwrap();
    thread
}

/// A helper's own thread: no botId (unique), the bot rides helperBotId.
async fn add_helper_thread(pool: &PgPool, fx: &Fixture, tag: &str) -> String {
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "helperBotId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .execute(pool)
    .await
    .unwrap();
    thread
}

/// One canonical run + task + mirror (and an attempt
/// while leased/running), with its queued job row.
async fn add_run(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    status: &str,
    trigger: &str,
    routine_id: Option<&str>,
    source_message_id: Option<&str>,
) -> String {
    let run_id = format!("run-{}", nonce());
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "modelProvider", "modelId", "thinkingLevel", "routineId", "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'test', 'test-model', 'medium', $9, $10, now(), now())"#,
    )
    .bind(&run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .bind(routine_id)
    .bind(source_message_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs
             (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
              task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, 'work', 'test', 'test-model', $4, '["queued"]'::jsonb,
                   $5, $6, $7, now(), now(), $8)"#,
    )
    .bind(&run_id)
    .bind(&fx.bot)
    .bind(thread)
    .bind(status)
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(trigger)
    .execute(pool)
    .await
    .unwrap();
    if status == "running" || status == "leased" {
        sqlx::query(
            r#"INSERT INTO attempts (id, "runId", fence, status)
               VALUES ($1, $2, 1, 'running')"#,
        )
        .bind(format!("attempt-{run_id}"))
        .bind(&run_id)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query("INSERT INTO rakazo_jobs (task, key) VALUES ('run', $1)")
        .bind(format!("run:{run_id}"))
        .execute(pool)
        .await
        .unwrap();
    run_id
}

async fn add_computer(pool: &PgPool, fx: &Fixture, tag: &str) -> String {
    let computer = format!("computer-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", "scopeKey", "homeKey", "updatedAt")
           VALUES ($1, $2, $3, 'docker', 'ref-1', $4, $5, now())"#,
    )
    .bind(&computer)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(format!("scope-{computer}"))
    .bind(format!("home-{computer}"))
    .execute(pool)
    .await
    .unwrap();
    computer
}

async fn add_lease(pool: &PgPool, fx: &Fixture, run_id: &str, computer: &str, fence: i64) -> String {
    let lease = format!("lease-{run_id}");
    sqlx::query(
        r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now() + interval '1 hour', now())"#,
    )
    .bind(&lease)
    .bind(computer)
    .bind(&fx.bot)
    .bind(run_id)
    .bind(fence as i32)
    .execute(pool)
    .await
    .unwrap();
    lease
}

#[allow(clippy::too_many_arguments)]
async fn add_message(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    seq: i32,
    role: &str,
    bot: Option<&str>,
    run_id: Option<&str>,
    blocks: Value,
) -> String {
    let id = format!("msg-{}-{seq}", nonce());
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "runId", "botId", "authorUserId")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8)"#,
    )
    .bind(&id)
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(run_id)
    .bind(bot)
    .bind(if role == "user" { Some(fx.user.as_str()) } else { None })
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn add_event(
    pool: &PgPool,
    thread: &str,
    bot: &str,
    seq: i32,
    ty: &str,
    payload: Value,
    run_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           VALUES ('evt-' || gen_random_uuid(), $1, $2, $3, $4, $5, $6::jsonb, $7)"#,
    )
    .bind(thread_space(pool, thread).await)
    .bind(thread)
    .bind(bot)
    .bind(seq)
    .bind(ty)
    .bind(payload.to_string())
    .bind(run_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn thread_space(pool: &PgPool, thread: &str) -> String {
    sqlx::query_scalar(r#"SELECT "spaceId" FROM threads WHERE id = $1"#)
        .bind(thread)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn run_status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn mirror_status(pool: &PgPool, run_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT status FROM rakazo_runs WHERE run_id = $1"#)
        .bind(run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn stop_all(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    note_bot: Option<&str>,
) -> rakazo_db::thread_stop::ThreadStop {
    let mut tx = pool.begin().await.unwrap();
    let stop = cancel_thread_runs(
        &mut tx,
        &StopTarget {
            space_id: &fx.space,
            thread_id: thread,
            bot_ids: std::slice::from_ref(&fx.bot),
        },
        StopScope::All,
        note_bot,
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    stop
}

#[derive(Default)]
struct RecordingHelper {
    calls: Mutex<Vec<(String, String, String)>>,
}

impl HelperOutcome for RecordingHelper {
    fn complete(&self, helper_thread_id: &str, run_id: &str, outcome: &HelperOutcomeKind) {
        let label = match outcome {
            HelperOutcomeKind::Stopped => "stopped",
        };
        self.calls
            .lock()
            .unwrap()
            .push((helper_thread_id.to_string(), run_id.to_string(), label.to_string()));
    }
}


/// Plan tests 1, 2, 4 (T1-T5, S1-S7): a chat with queued,
/// running (on a computer) and waiting runs, a routine
/// run, a helper in its own thread, and a run of the
/// same bot in another chat. One stop cancels the chat's
/// world exactly: both tables, task, attempts, approvals
/// denied, checkpoints and secrets gone, jobs deleted,
/// events only for this thread, notes written, steering
/// cleared here but not there — and the computer work
/// torn down through the supervisor before its lease
/// expires.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_cancels_chat_world() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "main").await;
        let thread = fx.thread.clone();
        let other_thread = add_thread(&pool, &fx, "other").await;
        let helper_thread = add_helper_thread(&pool, &fx, "helper").await;

        // Routine row for the note name.
        let routine_id = format!("routine-{}", nonce());
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, active, "inChat", "rememberItems", "webhookEnabled", "githubEnabled", "messageProvider", "emailSenders", "eventFilters", "modelProvider", "modelId", "thinkingLevel", watch, "updatedAt")
               VALUES ($1, $2, $3, $4, 'Morning brief', 'p', ARRAY[]::text[], true, true, false, false, false, 'none', ARRAY[]::text[], '[]'::jsonb, 'test', 'm', 'medium', '{}'::jsonb, now())"#,
        )
        .bind(&routine_id)
        .bind(&fx.space)
        .bind(&fx.bot)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();

        // The user's message the helper hangs from.
        let source_msg = add_message(&pool, &fx, &thread, 1, "user", None, None, json!([{"kind":"text","text":"look into it"}])).await;

        let queued = add_run(&pool, &fx, &thread, "queued", "user", None, None).await;
        let running = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
        let waiting = add_run(&pool, &fx, &thread, "waiting_input", "user", None, None).await;
        let routine_run = add_run(&pool, &fx, &thread, "running", "routine", Some(&routine_id), None).await;
        let helper = add_run(&pool, &fx, &helper_thread, "running", "helper", None, Some(&source_msg)).await;
        let outsider_run = add_run(&pool, &fx, &other_thread, "running", "user", None, None).await;

        // The waiting run's open approval card + checkpoint + secret.
        let effect_id = format!("effect-{}", nonce());
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'tool', $4, 'intended', '{}'::jsonb, now())"#,
        )
        .bind(&effect_id).bind(&fx.space).bind(&waiting).bind(format!("idem-{effect_id}"))
        .execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, "updatedAt")
               VALUES ($1, $2, $3, 'runtime_checkpoint', $4, 'runtime_checkpoint', '{}'::jsonb, now())"#,
        )
        .bind(format!("ckpt-{effect_id}")).bind(&fx.space).bind(&waiting).bind(format!("idem-ckpt-{effect_id}"))
        .execute(&pool).await.unwrap();
        add_message(&pool, &fx, &thread, 2, "bot", Some(&fx.bot), Some(&waiting),
            json!([{"kind":"ask","approvalEffectId":effect_id,"status":"pending"}])).await;
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, $3, $4, 'x')"#,
        )
        .bind(format!("secret-{waiting}")).bind(&fx.user).bind(&fx.space).bind(format!("run-secret:{waiting}"))
        .execute(&pool).await.unwrap();

        // Steering: one for this thread (goes), one whose
        // message is in the helper thread (stays).
        let steer_msg = add_message(&pool, &fx, &thread, 3, "user", None, None, json!([{"kind":"text","text":"also this"}])).await;
        sqlx::query(
            r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId") VALUES ('steer-1', $1, $2, $3)"#,
        )
        .bind(&steer_msg).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();
        let steer_msg2 = add_message(&pool, &fx, &helper_thread, 1, "user", None, None, json!([{"kind":"text","text":"helper steer"}])).await;
        sqlx::query(
            r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId") VALUES ('steer-2', $1, $2, $3)"#,
        )
        .bind(&steer_msg2).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();

        // Transient events of the running run + an unrelated one.
        add_event(&pool, &thread, &fx.bot, 10, "thread.progress", json!({"pct": 3}), Some(&running)).await;
        add_event(&pool, &thread, &fx.bot, 11, "thread.meta", json!({"activity":{"thinking":true}}), Some(&running)).await;
        add_event(&pool, &thread, &fx.bot, 12, "thread.meta", json!({"title":"Chat"}), Some(&running)).await;
        sqlx::query(r#"UPDATE threads SET "nextEventSeq" = 13 WHERE id = $1"#)
            .bind(&thread).execute(&pool).await.unwrap();

        // Computer + lease for the running run.
        let computer = add_computer(&pool, &fx, "main").await;
        add_lease(&pool, &fx, &running, &computer, 7).await;

        let stop = stop_all(&pool, &fx, &thread, Some(&fx.bot)).await;

        for run in [&queued, &running, &waiting, &routine_run, &helper] {
            assert_eq!(run_status(&pool, run).await, "cancelled", "{run}");
            assert_eq!(mirror_status(&pool, run).await, "cancelled", "{run} mirror");
        }
        assert_eq!(run_status(&pool, &outsider_run).await, "running", "other chat untouched");
        assert_eq!(mirror_status(&pool, &outsider_run).await, "running");
        // Task of the running run and its attempt settled.
        let task_status: String = sqlx::query_scalar(
            r#"SELECT status FROM tasks WHERE "threadId" = $1 AND status = 'queued'"#,
        )
        .bind(&thread).fetch_optional(&pool).await.ok().flatten().unwrap_or_default();
        assert_eq!(task_status, "");
        let attempt_status: String = sqlx::query_scalar(
            r#"SELECT status FROM attempts WHERE "runId" = $1"#,
        )
        .bind(&running).fetch_one(&pool).await.unwrap();
        assert_eq!(attempt_status, "cancelled");
        // Approval denied, checkpoint and secret gone.
        let effect_status: String = sqlx::query_scalar(
            r#"SELECT status FROM external_effects WHERE id = $1"#,
        )
        .bind(&effect_id).fetch_one(&pool).await.unwrap();
        assert_eq!(effect_status, "denied");
        let ckpt_left: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM external_effects WHERE kind = 'runtime_checkpoint' AND "runId" = $1"#,
        )
        .bind(&waiting).fetch_one(&pool).await.unwrap();
        assert_eq!(ckpt_left, 0);
        let secret_left: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM secrets WHERE kind = $1"#,
        )
        .bind(format!("run-secret:{waiting}")).fetch_one(&pool).await.unwrap();
        assert_eq!(secret_left, 0);
        // Events: run.cancelled only for target-thread runs.
        let cancelled_events: Vec<String> = sqlx::query_scalar(
            r#"SELECT "runId" FROM events WHERE "threadId" = $1 AND type = 'run.cancelled' ORDER BY seq"#,
        )
        .bind(&thread).fetch_all(&pool).await.unwrap();
        assert_eq!(cancelled_events.len(), 4, "{cancelled_events:?}");
        assert!(!cancelled_events.contains(&helper));
        // Transient purged; unrelated meta survives; seqs above 12.
        let progress_left: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "runId" = $1 AND type = 'thread.progress'"#,
        )
        .bind(&running).fetch_one(&pool).await.unwrap();
        assert_eq!(progress_left, 0);
        let meta_left: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "runId" = $1 AND type = 'thread.meta'"#,
        )
        .bind(&running).fetch_one(&pool).await.unwrap();
        assert_eq!(meta_left, 1);
        assert!(stop.event_seq.unwrap() > 12, "seq after pre-stop max");
        // Notes: routine note + stopped note, one each.
        let notes: Vec<String> = sqlx::query_scalar(
            r#"SELECT blocks::text FROM messages WHERE "threadId" = $1 AND role = 'system'"#,
        )
        .bind(&thread).fetch_all(&pool).await.unwrap();
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("Stopped the routine")), "{notes:?}");
        assert!(notes.iter().any(|n| n.contains("Stopped. Anything already done stays done.")), "{notes:?}");
        // Steering: this thread's gone, helper thread's stays.
        let steer_left: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM steering_messages ORDER BY id"#,
        )
        .fetch_all(&pool).await.unwrap();
        assert_eq!(steer_left, vec!["steer-2".to_string()]);
        // Stopped helpers named exactly the helper run.
        assert_eq!(stop.stopped_helpers.len(), 1);
        assert_eq!(stop.stopped_helpers[0].id, helper);

        // After-commit half: teardown through the supervisor,
        // the lease at the epoch with its fence kept, the
        // helper outcome recorded.
        let supervisor = Arc::new(rakazo_api::rpc_computer2::FakeSupervisor::new());
        let recording = Arc::new(RecordingHelper::default());
        finish_stop(
            &StopDeps {
                pool: &pool,
                supervisor: supervisor.as_ref(),
                helper: Some(recording.as_ref()),
            },
            &fx.space,
            &fx.user,
            &thread,
            stop,
        )
        .await;
        let log = supervisor.calls();
        assert!(
            log.iter().any(|l| l.starts_with("cancel-run-work:") && l.contains(&running)),
            "{log:?}"
        );
        assert!(
            log.iter().any(|l| l.starts_with("release-screen:") && l.contains("0:7") || l.contains(&format!("{running}:7"))),
            "{log:?}"
        );
        let lease: (String, i32) = sqlx::query_as(
            r#"SELECT "expiresAt"::text, fence FROM computer_execution_leases WHERE "runId" = $1"#,
        )
        .bind(&running).fetch_one(&pool).await.unwrap();
        assert!(lease.0.starts_with("1970-01-01"), "{lease:?}");
        assert_eq!(lease.1, 7);
        let calls = recording.calls.lock().unwrap().clone();
        assert_eq!(calls, vec![(helper_thread.clone(), helper.clone(), "stopped".to_string())]);
        // Employment: jobs of stopped runs gone, outsider's stays.
        for run in [&queued, &running, &waiting, &routine_run, &helper] {
            let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
                .bind(format!("run:{run}")).fetch_one(&pool).await.unwrap();
            assert_eq!(jobs, 0, "job for {run}");
        }
        let outsider_jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
            .bind(format!("run:{outsider_run}")).fetch_one(&pool).await.unwrap();
        assert_eq!(outsider_jobs, 1);

    })
    .await;
}

/// Plan test 5 (S3): with the helper scope, the chat's
/// own runs and steering stay; only the helper is
/// cancelled.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_helper_scope_keeps_chat() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "scope").await;
        let thread = fx.thread.clone();
        let helper_thread = add_helper_thread(&pool, &fx, "helper").await;
        let source_msg = add_message(&pool, &fx, &thread, 1, "user", None, None, json!([{"kind":"text","text":"delegate"}])).await;
        let chat_run = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
        let helper_run = add_run(&pool, &fx, &helper_thread, "running", "helper", None, Some(&source_msg)).await;
        let steer_msg = add_message(&pool, &fx, &thread, 2, "user", None, None, json!([{"kind":"text","text":"steer"}])).await;
        sqlx::query(
            r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId") VALUES ('steer-scope', $1, $2, $3)"#,
        )
        .bind(&steer_msg).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        let stop = cancel_thread_runs(
            &mut tx,
            &StopTarget {
                space_id: &fx.space,
                thread_id: &thread,
                bot_ids: std::slice::from_ref(&fx.bot),
            },
            StopScope::HelperOf(&source_msg),
            None,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();

        assert_eq!(run_status(&pool, &helper_run).await, "cancelled");
        assert_eq!(run_status(&pool, &chat_run).await, "running");
        assert_eq!(stop.stopped_helpers.len(), 1);
        assert_eq!(stop.stopped_helpers[0].id, helper_run);
        let steer_left: i64 = sqlx::query_scalar("SELECT count(*) FROM steering_messages")
            .fetch_one(&pool).await.unwrap();
        assert_eq!(steer_left, 1);
        // No note in the chat for a helper-only stop.
        let notes: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND role = 'system'"#,
        )
        .bind(&thread).fetch_one(&pool).await.unwrap();
        assert_eq!(notes, 0);
    })
    .await;
}

/// Plan test 6 (S5, S6): two runs of one routine make one
/// note; a note asked for with only routine runs makes
/// no second note.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_routine_notes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "notes").await;
        let thread = fx.thread.clone();
        let routine_id = format!("routine-{}", nonce());
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, active, "inChat", "rememberItems", "webhookEnabled", "githubEnabled", "messageProvider", "emailSenders", "eventFilters", "modelProvider", "modelId", "thinkingLevel", watch, "updatedAt")
               VALUES ($1, $2, $3, $4, 'Weekly sweep', 'p', ARRAY[]::text[], true, true, false, false, false, 'none', ARRAY[]::text[], '[]'::jsonb, 'test', 'm', 'medium', '{}'::jsonb, now())"#,
        )
        .bind(&routine_id).bind(&fx.space).bind(&fx.bot).bind(&fx.user)
        .execute(&pool).await.unwrap();
        add_run(&pool, &fx, &thread, "running", "routine", Some(&routine_id), None).await;
        add_run(&pool, &fx, &thread, "queued", "routine", Some(&routine_id), None).await;

        stop_all(&pool, &fx, &thread, Some(&fx.bot)).await;
        let notes: Vec<String> = sqlx::query_scalar(
            r#"SELECT blocks::text FROM messages WHERE "threadId" = $1 AND role = 'system'"#,
        )
        .bind(&thread).fetch_all(&pool).await.unwrap();
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("Weekly sweep"), "{notes:?}");
    })
    .await;
}

/// Plan test 7 (S7): after the stop, new event numbers
/// exceed every number issued before it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_event_seq_monotonic() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "seq").await;
        let thread = fx.thread.clone();
        let run = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
        // Progress at high seqs, then the counter behind them.
        add_event(&pool, &thread, &fx.bot, 90, "thread.progress", json!({"pct":1}), Some(&run)).await;
        add_event(&pool, &thread, &fx.bot, 91, "thread.progress", json!({"pct":2}), Some(&run)).await;
        sqlx::query(r#"UPDATE threads SET "nextEventSeq" = 5 WHERE id = $1"#)
            .bind(&thread).execute(&pool).await.unwrap();

        let stop = stop_all(&pool, &fx, &thread, None).await;
        assert!(stop.event_seq.unwrap() > 91, "seq jumps past deleted rows");
        let max_seq: i32 = sqlx::query_scalar(
            r#"SELECT COALESCE(MAX(seq), 0) FROM events WHERE "threadId" = $1"#,
        )
        .bind(&thread).fetch_one(&pool).await.unwrap();
        assert_eq!(max_seq, stop.event_seq.unwrap());
    })
    .await;
}

/// Plan test 8 (S1, S8): nothing running — empty answer,
/// no rows written, no supervisor calls.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_nothing_running() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "idle").await;
        let thread = fx.thread.clone();
        let stop = stop_all(&pool, &fx, &thread, Some(&fx.bot)).await;
        assert!(stop.work.run_ids.is_empty());
        assert!(stop.work.computers.is_empty());
        assert_eq!(stop.event_seq, None);
        assert!(stop.stopped_helpers.is_empty());
        let events: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1"#,
        )
        .bind(&thread).fetch_one(&pool).await.unwrap();
        assert_eq!(events, 0);
        let messages: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND role = 'system'"#,
        )
        .bind(&thread).fetch_one(&pool).await.unwrap();
        assert_eq!(messages, 0);

        let supervisor = Arc::new(rakazo_api::rpc_computer2::FakeSupervisor::new());
        finish_stop(
            &StopDeps { pool: &pool, supervisor: supervisor.as_ref(), helper: None },
            &fx.space,
            &fx.user,
            &thread,
            stop,
        )
        .await;
        assert!(supervisor.calls().is_empty());
    })
    .await;
}

/// Plan test 9 (T4): one computer does not answer — the
/// other is still stopped, both leases expire, and the
/// call returns.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_supervisor_failure_isolated() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "fail").await;
        let thread = fx.thread.clone();
        let run_a = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
        let run_b = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
        let comp_a = add_computer(&pool, &fx, "a").await;
        let comp_b = add_computer(&pool, &fx, "b").await;
        add_lease(&pool, &fx, &run_a, &comp_a, 3).await;
        add_lease(&pool, &fx, &run_b, &comp_b, 4).await;

        let stop = stop_all(&pool, &fx, &thread, None).await;
        assert_eq!(stop.work.run_ids.len(), 2);

        let failing = Arc::new(FailingSupervisor::default());
        finish_stop(
            &StopDeps { pool: &pool, supervisor: failing.as_ref(), helper: None },
            &fx.space,
            &fx.user,
            &thread,
            stop,
        )
        .await;
        let attempts = failing.calls.lock().unwrap().clone();
        // Both computers were attempted despite the failures.
        assert_eq!(attempts.len(), 4, "{attempts:?}");
        for run in [&run_a, &run_b] {
            let expires: String = sqlx::query_scalar(
                r#"SELECT "expiresAt"::text FROM computer_execution_leases WHERE "runId" = $1"#,
            )
            .bind(run).fetch_one(&pool).await.unwrap();
            assert!(expires.starts_with("1970-01-01"), "{run}: {expires}");
        }
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE key IN ($1, $2)"#,
        )
        .bind(format!("run:{run_a}")).bind(format!("run:{run_b}"))
        .fetch_one(&pool).await.unwrap();
        assert_eq!(jobs, 0);
    })
    .await;
}

#[derive(Default)]
struct FailingSupervisor {
    calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl rakazo_api::rpc_computer2::ComputerSupervisor for FailingSupervisor {
    async fn boot(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
    ) -> Result<Option<String>, rakazo_api::rpc_computer2::SupervisorError> {
        Ok(None)
    }
    async fn stop(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        Ok(())
    }
    async fn connect_screen(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
        _interactive: bool,
    ) -> Result<rakazo_api::rpc_computer2::ScreenSession, rakazo_api::rpc_computer2::SupervisorError> {
        Err(rakazo_api::rpc_computer2::SupervisorError::Unavailable("no".into()))
    }
    async fn connect_terminal(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
    ) -> Result<Option<String>, rakazo_api::rpc_computer2::SupervisorError> {
        Ok(None)
    }
    async fn observe(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
    ) -> Result<Option<rakazo_api::rpc_computer2::PreviewImage>, rakazo_api::rpc_computer2::SupervisorError> {
        Ok(None)
    }
    async fn apply_input(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
        _mapped: &Value,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        Ok(())
    }
    async fn cancel_run_work(
        &self,
        call: &rakazo_api::rpc_computer2::SupervisorCall,
        _computer_id: &str,
        run_id: &str,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        self.calls.lock().unwrap().push(format!("cancel:{run_id}"));
        let _ = call;
        Err(rakazo_api::rpc_computer2::SupervisorError::Unavailable("computer down".into()))
    }
    async fn release_screen(
        &self,
        _call: &rakazo_api::rpc_computer2::SupervisorCall,
        _cancel_run_work: bool,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        self.calls.lock().unwrap().push("release".to_string());
        Err(rakazo_api::rpc_computer2::SupervisorError::Unavailable("computer down".into()))
    }
    async fn verify_provider(
        &self,
        _provider: &str,
        _values: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        Ok(())
    }
    fn sign_in_url(
        &self,
        _provider: &str,
        _user_id: &str,
    ) -> Result<String, rakazo_api::rpc_computer2::SupervisorError> {
        Err(rakazo_api::rpc_computer2::SupervisorError::Unavailable("no".into()))
    }
    fn exchange_sign_in(
        &self,
        _provider: &str,
        _code: &str,
    ) -> Result<(), rakazo_api::rpc_computer2::SupervisorError> {
        Ok(())
    }
}

/// Plan test 3 (T2): stop racing the worker finishing a
/// run — 30 rounds, either outcome wins whole, no
/// deadlock, both tables agree.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_thread_stop_races_worker_finish() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "race").await;
        let thread = fx.thread.clone();
        for round in 0..30 {
            let run = add_run(&pool, &fx, &thread, "running", "user", None, None).await;
            let pool_a = pool.clone();
            let thread_a = thread.clone();
            let run_a = run.clone();
            let finisher = tokio::spawn(async move {
                // The worker finishes under the thread lock,
                // after a round-dependent pause.
                let mut tx = pool_a.begin().await.unwrap();
                sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
                    .bind(&thread_a)
                    .execute(&mut *tx)
                    .await
                    .unwrap();
                tokio::time::sleep(std::time::Duration::from_millis((round % 3) as u64)).await;
                let settled = settle_canonical_run(&mut tx, &run_a, "completed", None)
                    .await
                    .unwrap();
                // The worker's mirror settles with the
                // canonical row, under the same thread lock.
                if settled {
                    sqlx::query("UPDATE rakazo_runs SET status = 'completed' WHERE run_id = $1")
                        .bind(&run_a)
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                }
                tx.commit().await.unwrap();
            });
            // Let the finisher get going on odd rounds.
            if round % 2 == 1 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            let mut tx = pool.begin().await.unwrap();
            let stop = cancel_thread_runs(
                &mut tx,
                &StopTarget {
                    space_id: &fx.space,
                    thread_id: &thread,
                    bot_ids: std::slice::from_ref(&fx.bot),
                },
                StopScope::All,
                None,
                None,
            )
            .await
            .unwrap();
            tx.commit().await.unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), finisher)
                .await
                .expect("finisher must not deadlock")
                .unwrap();
            let canonical = run_status(&pool, &run).await;
            assert!(
                canonical == "completed" || canonical == "cancelled",
                "round {round}: canonical {canonical}"
            );
            assert_eq!(mirror_status(&pool, &run).await, canonical, "round {round} tables agree");
            let _ = stop;
        }
    })
    .await;
}

/// Plan test 10 (W1): the stop words.
#[test]
fn pg_stop_words() {
    for yes in ["stop", "Stop!", "¿stop?", "PRZESTAŃ"] {
        assert!(is_stop_word(yes), "{yes:?} must be a stop word");
    }
    for no in ["please stop", ""] {
        assert!(!is_stop_word(no), "{no:?} must not be a stop word");
    }
}
