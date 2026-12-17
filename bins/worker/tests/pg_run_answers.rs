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

use rakazo_db::run_input::answer::{AnswerInput, answer_run_input};

fn answer_input<'a>(
    fx: &'a Fx,
    message_id: &'a str,
    answered_by: String,
    answer: &str,
) -> AnswerInput<'a> {
    AnswerInput {
        answer_message_id: None,
        space_id: &fx.space,
        thread_id: &fx.thread,
        run_id: &fx.run_id,
        message_id,
        answered_by,
        answer: answer.to_owned(),
        client_nonce: None,
        login_fields: None,
        username: None,
        remember: None,
        dismiss: false,
        expired: false,
    }
}

async fn pause_card(pool: &PgPool, fx: &Fx, blocks: Vec<Value>, with_actions: bool) {
    let mut input = pause_input(fx, 7, blocks);
    if !with_actions {
        input.offered_actions = None;
    }
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(&mut tx, None, input, None).await.unwrap();
    tx.commit().await.unwrap();
}

async fn card_message_id(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot' ORDER BY seq DESC LIMIT 1"#,
    )
    .bind(&fx.thread)
    .bind(&fx.run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn task_prompt(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar("SELECT prompt FROM tasks WHERE id = $1")
        .bind(&fx.task)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn run_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn reset_to_running(pool: &PgPool, fx: &Fx) {
    sqlx::query(
        r#"UPDATE runs SET status = 'running', "leaseOwner" = 'worker-test',
             "leaseFence" = 7, checkpoint = NULL WHERE id = $1"#,
    )
    .bind(&fx.run_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("UPDATE rakazo_runs SET status = 'running' WHERE run_id = $1")
        .bind(&fx.run_id)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"UPDATE attempts SET status = 'running', "finishedAt" = NULL WHERE id = $1"#,
    )
    .bind(&fx.attempt_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn stored_card(pool: &PgPool, message_id: &str) -> Value {
    sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE id = $1"#)
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Case 2: a free-text answer queues the run, replaces
/// the prompt (conversational), edits only the card
/// block, and emits the update event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_free_question() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansfree").await;
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Favourite colour?"})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        let answered = answer_run_input(
            &pool,
            None,
            &[],
            &answer_input(&fx, &card_id, fx.user.clone(), "Blue"),
        )
        .await
        .unwrap();
        let answered = answered.expect("answer lands");
        assert_eq!(answered.thread_id, fx.thread);
        assert_eq!(run_status(&pool, &fx).await, "queued");
        let mirror: String = sqlx::query_scalar("SELECT status FROM rakazo_runs WHERE run_id = $1")
            .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(mirror, "queued");
        assert_eq!(task_prompt(&pool, &fx).await, "Blue");
        let blocks = stored_card(&pool, &card_id).await;
        assert_eq!(blocks[0]["status"], json!("answered"));
        assert_eq!(blocks[0]["answer"], json!("Blue"));
        let updated: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM events WHERE "threadId" = $1 AND type = 'thread.message.updated'"#,
        )
        .bind(&fx.thread).fetch_one(&pool).await.unwrap();
        assert_eq!(updated, 1);
    })
    .await;
}

/// Case 3: choice by id, by label, and by other text.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_choice_forms() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "anschoice").await;
        let cases: [(&str, &str, &str); 3] = [
            ("a", "a", "Selected choice a: One"),
            ("two", "b", "Selected choice b: Two"),
            ("maybe", "maybe", "maybe"),
        ];
        for (given, recorded, prompt) in cases {
            pause_card(&pool, &fx, ask_blocks(), true).await;
            let card_id = card_message_id(&pool, &fx).await;
            let answered = answer_run_input(
                &pool,
                None,
                &[],
                &answer_input(&fx, &card_id, fx.user.clone(), given),
            )
            .await
            .unwrap()
            .expect("choice lands");
            assert_eq!(answered.seq > 0, true);
            let blocks = stored_card(&pool, &card_id).await;
            assert_eq!(blocks[0]["answer"], json!(recorded), "given {given}");
            assert_eq!(task_prompt(&pool, &fx).await, prompt, "given {given}");
            let checkpoint: Option<String> =
                sqlx::query_scalar("SELECT checkpoint FROM runs WHERE id = $1")
                    .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
            assert_eq!(checkpoint, None, "choice checkpoint cleared");
            reset_to_running(&pool, &fx).await;
        }
    })
    .await;
}

/// Case 4: two answers at once — one lands, one is
/// refused, one prompt stands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_concurrent_only_one_lands() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansrace").await;
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Say something"})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        let mut handles = Vec::new();
        for text in ["first", "second"] {
            let pool = pool.clone();
            let space = fx.space.clone();
            let thread = fx.thread.clone();
            let run_id = fx.run_id.clone();
            let user = fx.user.clone();
            let card_id = card_id.clone();
            handles.push(tokio::spawn(async move {
                let input = AnswerInput {
                    answer_message_id: None,
                    space_id: &space,
                    thread_id: &thread,
                    run_id: &run_id,
                    message_id: &card_id,
                    answered_by: user,
                    answer: text.to_owned(),
                    client_nonce: None,
                    login_fields: None,
                    username: None,
                    remember: None,
                    dismiss: false,
                    expired: false,
                };
                answer_run_input(&pool, None, &[], &input).await.unwrap().is_some()
            }));
        }
        let mut results: Vec<bool> = Vec::new();
        for handle in handles {
            results.push(handle.await.unwrap());
        }
        assert_eq!(results.iter().filter(|landed| **landed).count(), 1, "{results:?}");
        let prompt = task_prompt(&pool, &fx).await;
        assert!(prompt == "first" || prompt == "second", "one prompt stands: {prompt}");
    })
    .await;
}

/// Case 6: another member's answer is refused and
/// changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_by_other_member_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansother").await;
        let other = format!("user_other_{}", nonce());
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(&other).bind(format!("{other}@example.test")).execute(&pool).await.unwrap();
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Favourite colour?"})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        let refused = answer_run_input(
            &pool,
            None,
            &[],
            &answer_input(&fx, &card_id, other, "Blue"),
        )
        .await
        .unwrap();
        assert!(refused.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let blocks = stored_card(&pool, &card_id).await;
        assert_eq!(blocks[0].get("status"), None, "block untouched");
        assert_eq!(task_prompt(&pool, &fx).await, "work");
    })
    .await;
}

/// Case 7: a routine's card keeps instructions and the
/// earlier exchange in the prompt.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_routine_prompt_keeps_context() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansroutine").await;
        sqlx::query("UPDATE runs SET trigger = 'routine' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE tasks SET prompt = 'Do the rounds.' WHERE id = $1")
            .bind(&fx.task).execute(&pool).await.unwrap();
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Any exceptions?"} )],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        answer_run_input(
            &pool,
            None,
            &[],
            &answer_input(&fx, &card_id, fx.user.clone(), "None today."),
        )
        .await
        .unwrap()
        .expect("answer lands");
        assert_eq!(
            task_prompt(&pool, &fx).await,
            "Do the rounds.\n\nAny exceptions?\nAnswer: None today."
        );
    })
    .await;
}

/// Case 8: a composer answer to the creation intro
/// becomes the user's turn and retires the saved intro.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_created_intro_becomes_user_turn() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "anscreated").await;
        sqlx::query("UPDATE runs SET trigger = 'created' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        // An intro effect plus a saved turn carrying it.
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ('eff_intro', $1, $2, 'send_email', '["send_email","e1"]', 'completed', '{}'::jsonb, '{}'::jsonb, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.run_id).execute(&pool).await.unwrap();
        rakazo_db::run_turns::save(
            &pool, None, &fx.run_id, &fx.space, "worker-test", 7, "intro blob",
        )
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        rakazo_db::run_turns::retire_in(&mut tx, &fx.run_id, &fx.space).await.unwrap();
        tx.commit().await.unwrap();

        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "What should I call you?"})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        let answer_msg = format!("msg_ans_{}", nonce());
        sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "searchTokens", "createdAt") VALUES ($1, $2, 7, 'user', '[{"kind":"text","text":"Sam"}]'::jsonb, $3, $4, '{}', now())"#)
            .bind(&answer_msg).bind(&fx.thread).bind(&fx.bot).bind(&fx.user).execute(&pool).await.unwrap();
        let mut input = answer_input(&fx, &card_id, fx.user.clone(), "Sam");
        input.answer_message_id = Some(&answer_msg);
        answer_run_input(&pool, None, &[], &input).await.unwrap().expect("lands");

        let row = sqlx::query(
            r#"SELECT trigger, "sourceMessageId" AS source FROM runs WHERE id = $1"#,
        )
        .bind(&fx.run_id).fetch_one(&pool).await.unwrap();
        assert_eq!(row.get::<String, _>("trigger"), "user");
        assert_eq!(row.get::<Option<String>, _>("source").as_deref(), Some(answer_msg.as_str()));
        let saved = rakazo_db::run_turns::load(&pool, None, &fx.run_id, &fx.space).await.unwrap();
        assert_eq!(saved.checkpoint, None, "retire nulls the saved text, receipts remain");
        assert_eq!(saved.intro_effects.len(), 1, "intro receipts snapshotted");
        assert_eq!(saved.intro_effects[0].kind, "send_email");
        let blocks = stored_card(&pool, &card_id).await;
        assert_eq!(blocks[0]["answerMessageId"], json!(answer_msg));
    })
    .await;
}

/// Case 9: unknown block fields survive the answer edit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_preserves_unknown_block_fields() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansunknown").await;
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "?", "futureField": {"x": [1, 2]}})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        answer_run_input(
            &pool,
            None,
            &[],
            &answer_input(&fx, &card_id, fx.user.clone(), "yes"),
        )
        .await
        .unwrap()
        .expect("lands");
        let blocks = stored_card(&pool, &card_id).await;
        assert_eq!(blocks[0]["futureField"], json!({"x": [1, 2]}));
        assert_eq!(blocks[0]["answer"], json!("yes"));
    })
    .await;
}

/// Case 13 (db half): an approval card has no branch yet
/// — the answer is refused and nothing changes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_answer_branchless_approval_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ansapproval").await;
        pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Run it?", "approvalEffectId": "eff_1",
                "actions": [{"id": "allow", "label": "Allow"}, {"id": "deny", "label": "Deny"}]})],
            false,
        )
        .await;
        let card_id = card_message_id(&pool, &fx).await;
        let refused = answer_run_input(
            &pool,
            None,
            &[],
            &answer_input(&fx, &card_id, fx.user.clone(), "allow"),
        )
        .await
        .unwrap();
        assert!(refused.is_none());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        let blocks = stored_card(&pool, &card_id).await;
        assert_eq!(blocks[0].get("status"), None);
    })
    .await;
}
