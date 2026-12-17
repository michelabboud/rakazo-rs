//! TOOL-11 step 6 gated PG acceptance: typed-message
//! answers and question retirement inside the send
//! transaction (plan cases 10–11).

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_db::run_input::text_answer::{TextSendInput, handle_text_send_in};
use rakazo_db::run_input::{PauseInput, RunLeaseRef, pause_run_in};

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

/// Pause the run onto a card; returns (message id, seq).
async fn pause_card(pool: &PgPool, fx: &Fx, blocks: Vec<Value>) -> (String, i32) {
    let mut tx = pool.begin().await.unwrap();
    pause_run_in(
        &mut tx,
        None,
        PauseInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: &fx.bot,
            run_id: &fx.run_id,
            attempt_id: Some(&fx.attempt_id),
            lease: RunLeaseRef {
                owner: "worker-test",
                fence: 7,
            },
            blocks,
            offered_actions: None,
            request_thread_id: None,
        },
        None,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sqlx::query("SELECT id, seq FROM messages WHERE \"threadId\" = $1 AND role = 'bot' ORDER BY seq DESC LIMIT 1")
        .bind(&fx.thread)
        .fetch_one(pool)
        .await
        .map(|row| {
            use sqlx::Row;
            (row.get::<String, _>("id"), row.get::<i32, _>("seq"))
        })
        .unwrap()
}

async fn insert_message(
    pool: &PgPool,
    fx: &Fx,
    seq: i32,
    role: &str,
    blocks: Value,
    run_id: Option<&str>,
    reply_to: Option<&str>,
) -> String {
    let id = format!("msg_{}_{}", nonce(), seq);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "runId", "replyToMessageId", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, '{}', now())"#,
    )
    .bind(&id)
    .bind(&fx.thread)
    .bind(seq)
    .bind(role)
    .bind(&blocks)
    .bind(&fx.bot)
    .bind(&fx.user)
    .bind(run_id)
    .bind(reply_to)
    .execute(pool)
    .await
    .unwrap();
    id
}

/// One send-transaction hook run: stores the user
/// message first (like the real send), then handles.
async fn send_text(
    pool: &PgPool,
    fx: &Fx,
    answer: &str,
    answer_seq: i32,
    reply_to: Option<&str>,
) -> (String, rakazo_db::run_input::text_answer::TextSendOutcome) {
    let mut tx = pool.begin().await.unwrap();
    let message_id = format!("msg_answer_{answer_seq}");
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "replyToMessageId", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'user', $4, $5, $6, $7, '{}', now())"#,
    )
    .bind(&message_id)
    .bind(&fx.thread)
    .bind(answer_seq)
    .bind(json!([{"kind": "text", "text": answer}]))
    .bind(&fx.bot)
    .bind(&fx.user)
    .bind(reply_to)
    .execute(&mut *tx)
    .await
    .unwrap();
    let outcome = handle_text_send_in(
        &mut tx,
        None,
        &TextSendInput {
            space_id: &fx.space,
            thread_id: &fx.thread,
            bot_id: Some(&fx.bot),
            answered_by: &fx.user,
            answer,
            answer_message_id: &message_id,
            before_message_seq: answer_seq,
            reply_to_message_id: reply_to,
        },
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    (message_id, outcome)
}

async fn run_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(&fx.run_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn card_block(pool: &PgPool, message_id: &str) -> Value {
    let blocks: Value = sqlx::query_scalar("SELECT blocks FROM messages WHERE id = $1")
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap();
    blocks[0].clone()
}

fn ask_card() -> Vec<Value> {
    vec![json!({"kind": "ask", "text": "Pick one", "status": "pending", "actions": [
        {"id": "choice-1", "label": "One"},
        {"id": "choice-2", "label": "Two"},
    ]})]
}

/// Case 10a: a typed message right after the card answers it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_typed_message_answers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtans").await;
        let (card_id, card_seq) = pause_card(&pool, &fx, ask_card()).await;
        let (answer_id, outcome) = send_text(&pool, &fx, "Two", card_seq + 1, None).await;
        let answered = outcome.answered.expect("answered");
        assert_eq!(answered.run_id, fx.run_id);
        assert!(outcome.retired.is_empty());
        assert_eq!(run_status(&pool, &fx).await, "queued");
        let block = card_block(&pool, &card_id).await;
        assert_eq!(block["status"], "answered");
        // Choice by label records the choice id (step-3 semantics).
        assert_eq!(block["answer"], "choice-2");
        assert_eq!(block["answerMessageId"], answer_id);
    })
    .await;
}

/// Case 10b: a newer bot message in between — the text
/// does not answer; the question retires instead.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_newer_bot_message_retires() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtret").await;
        let (card_id, card_seq) = pause_card(&pool, &fx, ask_card()).await;
        insert_message(
            &pool,
            &fx,
            card_seq + 1,
            "bot",
            json!([{"kind": "text", "text": "unrelated update"}]),
            Some(&fx.run_id),
            None,
        )
        .await;
        let (answer_id, outcome) =
            send_text(&pool, &fx, "Two", card_seq + 2, None).await;
        assert!(outcome.answered.is_none());
        assert_eq!(outcome.retired, vec![fx.run_id.clone()]);
        assert_eq!(run_status(&pool, &fx).await, "cancelled");
        let block = card_block(&pool, &card_id).await;
        assert_eq!(block["status"], "answered");
        assert_eq!(block["answer"], "Two");
        assert_eq!(block["answerMessageId"], answer_id);
        let attempt: String = sqlx::query_scalar(r#"SELECT status FROM attempts WHERE id = $1"#)
            .bind(&fx.attempt_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attempt, "cancelled");
        let task: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
            .bind(&fx.task)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(task, "cancelled");
        let cancelled_events: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1 AND type = 'run.cancelled' AND "runId" = $2"#,
        )
        .bind(&fx.thread)
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(cancelled_events >= 1);
    })
    .await;
}

/// Case 10c: a reaction in between is passed over; a
/// reply quoting the card answers despite newer messages.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reaction_and_quote_answer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtreact").await;
        let (card_id, card_seq) = pause_card(&pool, &fx, ask_card()).await;
        insert_message(
            &pool,
            &fx,
            card_seq + 1,
            "user",
            json!([{"kind": "text", "text": "👍"}]),
            None,
            Some(&card_id),
        )
        .await;
        let (_id, outcome) = send_text(&pool, &fx, "One", card_seq + 2, None).await;
        assert!(outcome.answered.is_some(), "reaction passed over: {outcome:?}");
    })
    .await;

    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtquote").await;
        let (card_id, card_seq) = pause_card(&pool, &fx, ask_card()).await;
        insert_message(
            &pool,
            &fx,
            card_seq + 1,
            "bot",
            json!([{"kind": "text", "text": "unrelated update"}]),
            Some(&fx.run_id),
            None,
        )
        .await;
        let (_id, outcome) =
            send_text(&pool, &fx, "One", card_seq + 2, Some(&card_id)).await;
        assert!(outcome.answered.is_some(), "quote answers: {outcome:?}");
    })
    .await;
}

/// Case 11: retirement never happens for approval or
/// secret cards; the run keeps waiting, block pending.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retire_never_for_approval_or_secret() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtappr").await;
        let (card_id, card_seq) = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Approve?", "status": "pending", "approvalEffectId": "eff_1", "actions": [
                {"id": "allow", "label": "Allow"},
                {"id": "deny", "label": "Deny"},
            ]})],
        )
        .await;
        let (_id, outcome) = send_text(&pool, &fx, "allow", card_seq + 1, None).await;
        assert!(outcome.answered.is_none());
        assert!(outcome.retired.is_empty());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        assert_eq!(card_block(&pool, &card_id).await["status"], "pending");
    })
    .await;

    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtsec").await;
        let (card_id, card_seq) = pause_card(
            &pool,
            &fx,
            vec![json!({"kind": "ask", "text": "Password?", "status": "pending", "input": "secret"})],
        )
        .await;
        let (_id, outcome) =
            send_text(&pool, &fx, "hunter2-hunter2", card_seq + 1, None).await;
        assert!(outcome.answered.is_none());
        assert!(outcome.retired.is_empty());
        assert_eq!(run_status(&pool, &fx).await, "waiting_input");
        assert_eq!(card_block(&pool, &card_id).await["status"], "pending");
    })
    .await;
}

/// Case 11b: retirement deletes the saved turn.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retire_deletes_saved_turn() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "txtsave").await;
        let (card_id, card_seq) = pause_card(&pool, &fx, ask_card()).await;
        sqlx::query(
            r#"INSERT INTO external_effects (id, "spaceId", "runId", kind, "idempotencyKey", status, request, result, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'runtime_checkpoint', $4, 'runtime_checkpoint', '{}'::jsonb, '{}'::jsonb, now(), now())"#,
        )
        .bind(format!("eff_{}", nonce()))
        .bind(&fx.space)
        .bind(&fx.run_id)
        .bind(format!("turn_{}", fx.run_id))
        .execute(&pool)
        .await
        .unwrap();
        insert_message(
            &pool,
            &fx,
            card_seq + 1,
            "bot",
            json!([{"kind": "text", "text": "moved on"}]),
            Some(&fx.run_id),
            None,
        )
        .await;
        let (_id, outcome) = send_text(&pool, &fx, "never mind", card_seq + 2, None).await;
        assert_eq!(outcome.retired.len(), 1);
        let remaining: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM external_effects WHERE "runId" = $1 AND kind = 'runtime_checkpoint'"#,
        )
        .bind(&fx.run_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        let _ = card_id;
    })
    .await;
}
