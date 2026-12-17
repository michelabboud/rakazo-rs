//! TOOL-11 gated PG acceptance: pause and answer flows
//! for run-input cards. (Plan cases 1–11; the API-level
//! cases live in `pg_threads_answer.rs`.)

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_db::run_input::ask_block::{find_pending_ask, is_text_answerable_ask};
use rakazo_db::run_input::{PauseInput, RunInputError, RunLeaseRef, pause_run_in};

#[path = "../../api/src/pg_test_schema.rs"]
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
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

struct Fx {
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    task: String,
    run_id: String,
    attempt_id: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        task: format!("task_{tag}_{run}"),
        run_id: format!("run_{tag}_{run}"),
        attempt_id: format!("attempt_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&fx.task).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, 'running', 'user', 'worker-test', 7, now(), now())"#)
        .bind(&fx.run_id).bind(&fx.space).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.user)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO attempts (id, "runId", fence, status, "startedAt") VALUES ($1, $2, 7, 'running', now())"#)
        .bind(&fx.attempt_id).bind(&fx.run_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', 'running', '["running"]'::jsonb, $4, $5, $6, now(), now(), 'user')"#)
        .bind(&fx.run_id).bind(&fx.bot).bind(&fx.thread).bind(&fx.task).bind(&fx.space).bind(&fx.user)
        .execute(pool).await.unwrap();
    fx
}

fn pause_input<'a>(fx: &'a Fx, fence: i32, blocks: Vec<Value>) -> PauseInput<'a> {
    PauseInput {
        space_id: &fx.space,
        thread_id: &fx.thread,
        bot_id: &fx.bot,
        run_id: &fx.run_id,
        attempt_id: Some(&fx.attempt_id),
        lease: RunLeaseRef { owner: "worker-test", fence },
        blocks,
        offered_actions: Some(vec![
            ("a".to_owned(), "One".to_owned()),
            ("b".to_owned(), "Two".to_owned()),
        ]),
        request_thread_id: None,
    }
}

fn ask_blocks() -> Vec<Value> {
    vec![json!({"kind": "ask", "text": "Pick one", "actions": [
        {"id": "a", "label": "One"},
        {"id": "b", "label": "Two"},
    ]})]
}

/// Case 1: every row of the pause lands; a pending
/// steering row starts its continuation run.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pause_writes_all_rows() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pause").await;
        // Computer lease, transient progress event, pending steering.
        sqlx::query(r#"INSERT INTO computers (id, "spaceId", "userId", kind, "scopeKey", "homeKey", "updatedAt") VALUES ('comp1', $1, $2, 'sandbox', 'scope', 'home', now())"#)
            .bind(&fx.space).bind(&fx.user).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "updatedAt") VALUES ($1, 'comp1', $2, $3, 1, now() + interval '1 hour', now())"#)
            .bind(format!("lease_{}", nonce())).bind(&fx.bot).bind(&fx.run_id).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt") VALUES ($1, $2, $3, $4, 90, 'thread.progress', '{"streaming":true,"text":"working"}'::jsonb, $5, now())"#)
            .bind(format!("evt_{}", nonce())).bind(&fx.space).bind(&fx.thread).bind(&fx.bot).bind(&fx.run_id)
            .execute(&pool).await.unwrap();
        let steering_msg = format!("msg_steer_{}", nonce());
        sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt") VALUES ($1, $2, 5, 'user', '[{"kind":"text","text":"meanwhile"}]'::jsonb, $3, $4, '{}', now())"#)
            .bind(&steering_msg).bind(&fx.thread).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();
        let steering_id = format!("steer_{}", nonce());
        sqlx::query(r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(&steering_id).bind(&steering_msg).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();

        let mut tx = pool.begin().await.unwrap();
        let paused = pause_run_in(&mut tx, None, pause_input(&fx, 7, ask_blocks()), None)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let run = sqlx::query(
            r#"SELECT status, "leaseOwner" AS owner, "wakeAt" AS wake, checkpoint FROM runs WHERE id = $1"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(run.get::<String, _>("status"), "waiting_input");
        assert_eq!(run.get::<Option<String>, _>("owner"), None);
        assert_eq!(run.get::<Option<chrono::NaiveDateTime>, _>("wake"), None);
        assert_eq!(
            run.get::<String, _>("checkpoint"),
            "{\"kind\":\"choice_ask_v1\",\"actions\":[{\"id\":\"a\",\"label\":\"One\"},{\"id\":\"b\",\"label\":\"Two\"}]}"
        );
        let mirror: String = sqlx::query_scalar("SELECT status FROM rakazo_runs WHERE run_id = $1")
            .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(mirror, "waiting_input", "worker copy left running in the same transaction");
        let attempt = sqlx::query(r#"SELECT status, "finishedAt" AS finished FROM attempts WHERE id = $1"#)
            .bind(&fx.attempt_id).fetch_one(&pool).await.unwrap();
        assert_eq!(attempt.get::<String, _>("status"), "waiting_input");
        assert!(attempt.get::<Option<chrono::NaiveDateTime>, _>("finished").is_some());
        let lease_expires: chrono::NaiveDateTime = sqlx::query_scalar(
            r#"SELECT "expiresAt" FROM computer_execution_leases WHERE "runId" = $1"#,
        )
        .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(lease_expires.to_string(), "1970-01-01 00:00:00");
        let progress_left: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM events WHERE "threadId" = $1 AND type = 'thread.progress'"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(progress_left, 0, "transient events deleted");

        let card: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'bot'"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        let entries = card.as_array().unwrap();
        let pending = find_pending_ask(entries).expect("card block stored");
        assert!(is_text_answerable_ask(&pending.ask));

        let waiting_payload: Value = sqlx::query_scalar(
            r#"SELECT payload FROM events WHERE "threadId" = $1 AND type = 'run.waiting_input'"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(waiting_payload["userId"], json!(fx.user));

        let continuation = paused.continuation_run_id.expect("steering continuation started");
        assert_eq!(paused.notify.thread_id, fx.thread);
        let waiting_seq: i32 = sqlx::query_scalar(
            r#"SELECT seq FROM events WHERE "threadId" = $1 AND type = 'run.waiting_input'"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(paused.notify.seq, waiting_seq);
        let cont_status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(&continuation).fetch_one(&pool).await.unwrap();
        assert_eq!(cont_status, "queued");
        let cont_mirror: String = sqlx::query_scalar("SELECT status FROM rakazo_runs WHERE run_id = $1")
            .bind(&continuation).fetch_one(&pool).await.unwrap();
        assert_eq!(cont_mirror, "queued");
        let stamped: Option<String> = sqlx::query_scalar(
            r#"SELECT "runId" FROM steering_messages WHERE id = $1"#,
        )
        .bind(&steering_id).fetch_one(&pool).await.unwrap();
        assert_eq!(stamped.as_deref(), Some(continuation.as_str()));
    })
    .await;
}

/// Case 1 (continued): wrong fence writes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pause_wrong_fence_writes_nothing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pausefence").await;
        let mut tx = pool.begin().await.unwrap();
        let refused = pause_run_in(&mut tx, None, pause_input(&fx, 8, ask_blocks()), None).await;
        assert!(matches!(refused, Err(RunInputError::RunLost)), "{refused:?}");
        drop(tx);
        let status: String = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(status, "running");
        let messages: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM messages WHERE "threadId" = $1"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(messages, 0);
        let attempt_status: String = sqlx::query_scalar("SELECT status FROM attempts WHERE id = $1")
            .bind(&fx.attempt_id).fetch_one(&pool).await.unwrap();
        assert_eq!(attempt_status, "running");
    })
    .await;
}

/// Case 1 (continued): without offered actions the run
/// checkpoint is left untouched.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pause_without_actions_keeps_checkpoint() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pausenone").await;
        sqlx::query("UPDATE runs SET checkpoint = 'previous' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let mut input = pause_input(&fx, 7, ask_blocks());
        input.offered_actions = None;
        let mut tx = pool.begin().await.unwrap();
        pause_run_in(&mut tx, None, input, None).await.unwrap();
        tx.commit().await.unwrap();
        let checkpoint: String = sqlx::query_scalar("SELECT checkpoint FROM runs WHERE id = $1")
            .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(checkpoint, "previous");
    })
    .await;
}
