//! TOOL-22 acceptance: delegated outcomes reaching the
//! asking bot once — direct returns, quiet returns, the
//! failure-after-result notice, wait notices, and the
//! reconciler pass for runs whose return never landed.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_db::bot_messages::{
    BotRunRef, BotSender, MessageBotInput, ReturnFrom, message_bot,
};
use rakazo_worker::bot_outcomes::{
    QuietReturn, is_loop_guard_stop_text, peer_update_ends_quietly, reconcile_bot_outcomes,
    report_bot_message_wait, return_bot_message_outcome, return_delegated_reply_quietly,
};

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
    user: String,
    space: String,
    bot_a: String,
    bot_b: String,
    thread_a: String,
    thread_b: String,
    run_a: String,
    seq: std::sync::atomic::AtomicU32,
}

impl Fx {
    fn id(&self, prefix: &str) -> String {
        let n = self.seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        format!("{prefix}_{n}")
    }
}

const LEASE: Option<(&str, i32)> = Some(("worker-test", 7));

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot_a: format!("botA_{tag}_{run}"),
        bot_b: format!("botB_{tag}_{run}"),
        thread_a: format!("threadA_{tag}_{run}"),
        thread_b: format!("threadB_{tag}_{run}"),
        run_a: format!("runA_{tag}_{run}"),
        seq: std::sync::atomic::AtomicU32::new(0),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&org).bind(&fx.user).execute(pool).await.unwrap();
    for (bot, thread, name) in [(&fx.bot_a, &fx.thread_a, "Alpha"), (&fx.bot_b, &fx.thread_b, "Beta")] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).bind(name).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(&fx.space).bind(&fx.user).bind(bot).execute(pool).await.unwrap();
    }
    seed_run(pool, &fx, &fx.bot_a, &fx.thread_a, "user", "running", None, Some(&fx.run_a)).await;
    fx
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    pool: &PgPool,
    fx: &Fx,
    bot: &str,
    thread: &str,
    trigger: &str,
    status: &str,
    source: Option<&str>,
    fixed: Option<&str>,
) -> String {
    let run_id = fixed.map(str::to_owned).unwrap_or_else(|| fx.id("run"));
    let task_id = fx.id("task");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task_id).bind(&fx.space).bind(bot).bind(thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'worker-test', 7, now(), now())"#)
        .bind(&run_id).bind(&fx.space).bind(bot).bind(thread).bind(&task_id).bind(&fx.user)
        .bind(status).bind(trigger).bind(source).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', $4, $5::jsonb, $6, $7, $8, now(), now(), $9)"#)
        .bind(&run_id).bind(bot).bind(thread).bind(status)
        .bind(json!([status]).to_string()).bind(&task_id).bind(&fx.space).bind(&fx.user).bind(trigger)
        .execute(pool).await.unwrap();
    run_id
}

async fn insert_message(
    pool: &PgPool,
    thread: &str,
    role: &str,
    bot_id: Option<&str>,
    run_id: Option<&str>,
    nonce: Option<&str>,
    blocks: Value,
) -> String {
    static MSG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!("msg_{}", MSG_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let seq: i32 = sqlx::query_scalar(r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1 WHERE id = $1 RETURNING "nextMessageSeq" - 1"#)
        .bind(thread).fetch_one(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "replyToMessageId", "replyQuote", "replyQuotes", "runId", "clientNonce", "searchTokens", "createdAt") VALUES ($1, $2, $3, $4, $5::jsonb, $6, NULL, NULL, NULL, NULL, $7, $8, $9, now())"#)
        .bind(&id).bind(thread).bind(seq).bind(role).bind(blocks.to_string())
        .bind(bot_id).bind(run_id).bind(nonce)
        .bind(Vec::<i32>::new()).execute(pool).await.unwrap();
    id
}

fn run_ref(fx: &Fx, run_id: &str, thread: &str, bot: &str, source: Option<&str>) -> BotRunRef {
    BotRunRef {
        id: run_id.to_owned(),
        space_id: fx.space.clone(),
        thread_id: thread.to_owned(),
        bot_id: bot.to_owned(),
        user_id: fx.user.clone(),
        source_message_id: source.map(str::to_owned),
    }
}

fn sender_a(fx: &Fx) -> BotSender {
    BotSender { id: fx.bot_a.clone(), name: "Alpha".to_owned() }
}

fn sender_b(fx: &Fx) -> BotSender {
    BotSender { id: fx.bot_b.clone(), name: "Beta".to_owned() }
}

async fn received_in(pool: &PgPool, thread: &str) -> Vec<Value> {
    let rows = sqlx::query(
        r#"SELECT blocks FROM messages WHERE "threadId" = $1 ORDER BY seq ASC"#,
    )
    .bind(thread)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|row| row.try_get::<Value, _>("blocks").unwrap())
        .collect()
}

fn first_block(blocks: &Value) -> Value {
    blocks.as_array().and_then(|i| i.first()).cloned().unwrap_or(Value::Null)
}

async fn set_status(pool: &PgPool, run_id: &str, status: &str) {
    sqlx::query("UPDATE runs SET status = $2 WHERE id = $1")
        .bind(run_id).bind(status).execute(pool).await.unwrap();
    sqlx::query("UPDATE rakazo_runs SET status = $2 WHERE run_id = $1")
        .bind(run_id).bind(status).execute(pool).await.unwrap();
}

async fn marked(pool: &PgPool, run_id: &str) -> bool {
    sqlx::query_scalar::<_, Option<chrono::NaiveDateTime>>(
        r#"SELECT "botOutcomeReturnedAt" FROM runs WHERE id = $1"#,
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap()
    .is_some()
}

/// Alpha asks Beta; returns (beta run id, beta source message id).
async fn ask(pool: &PgPool, fx: &Fx, text: &str, intent: BotMessageIntent) -> (String, String) {
    let run_a = run_ref(fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
    let input = MessageBotInput {
        bot_id: Some(fx.bot_b.clone()),
        message: text.to_owned(),
        intent: Some(intent),
        delivery_key: Some(format!("ask-{}", fx.id("k"))),
        ..Default::default()
    };
    let outcome = message_bot(pool, None, &run_a, &sender_a(fx), &input, None, false, LEASE)
        .await
        .unwrap();
    assert!(outcome.ok, "{outcome:?}");
    let row = sqlx::query(
        r#"SELECT r.id AS run_id, m.id AS message_id FROM runs r
           JOIN messages m ON m.id = r."sourceMessageId" WHERE r."threadId" = $1
           ORDER BY r."createdAt" DESC, r.id DESC LIMIT 1"#,
    )
    .bind(&fx.thread_b)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.try_get("run_id").unwrap(), row.try_get("message_id").unwrap())
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn direct_return_once_and_marked() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "direct").await;
        let (beta_run, source) = ask(&pool, &fx, "do the thing", BotMessageIntent::Request).await;
        // A return for a still-running run refuses and marks nothing.
        let run_b = run_ref(&fx, &beta_run, &fx.thread_b, &fx.bot_b, Some(&source));
        // Claim the created run as the executor would.
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta_run).execute(&pool).await.unwrap();
        let early = return_bot_message_outcome(
            &pool, None, &run_b, &sender_b(&fx), "soon", BotMessageIntent::Result, false, false, LEASE,
        )
        .await
        .unwrap();
        assert!(!early, "running run cannot return yet");
        assert!(!marked(&pool, &beta_run).await);
        set_status(&pool, &beta_run, "completed").await;
        let sent = return_bot_message_outcome(
            &pool, None, &run_b, &sender_b(&fx), "done: 42", BotMessageIntent::Result, false, false, LEASE,
        )
        .await
        .unwrap();
        assert!(sent);
        assert!(marked(&pool, &beta_run).await);
        let in_a = received_in(&pool, &fx.thread_a).await;
        let results: Vec<Value> = in_a.iter()
            .map(first_block)
            .filter(|b| b["kind"] == "bot_message_received" && b["text"] == "done: 42")
            .collect();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["intent"], "result");
        // A second direct return sends nothing more (already returned).
        let again = return_bot_message_outcome(
            &pool, None, &run_b, &sender_b(&fx), "done: 42", BotMessageIntent::Result, false, false, LEASE,
        )
        .await
        .unwrap();
        assert!(again);
        let in_a = received_in(&pool, &fx.thread_a).await;
        let count = in_a.iter().map(first_block).filter(|b| b["text"] == "done: 42").count();
        assert_eq!(count, 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn tool_answer_then_clean_and_failed_returns() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "toolans").await;
        let (beta_run, source) = ask(&pool, &fx, "compute", BotMessageIntent::Request).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta_run).execute(&pool).await.unwrap();
        let run_b = run_ref(&fx, &beta_run, &fx.thread_b, &fx.bot_b, Some(&source));
        // Beta answers in-turn with message_bot (Running return).
        let answered = message_bot(
            &pool, None, &run_b, &sender_b(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_a.clone()),
                message: "the answer".to_owned(),
                intent: Some(BotMessageIntent::Result),
                ..Default::default()
            },
            Some(ReturnFrom::Running),
            false,
            LEASE,
        )
        .await
        .unwrap();
        assert!(answered.ok, "{answered:?}");
        set_status(&pool, &beta_run, "completed").await;
        // Clean completion: outcome return only marks.
        let clean = return_bot_message_outcome(
            &pool, None, &run_b, &sender_b(&fx), "the answer", BotMessageIntent::Result, false, false, LEASE,
        )
        .await
        .unwrap();
        assert!(clean);
        assert!(marked(&pool, &beta_run).await);
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert_eq!(in_a.iter().map(first_block).filter(|b| b["text"] == "the answer").count(), 1);
        // Failure after the result: one status notice, replayed safely.
        let (beta2, source2) = ask(&pool, &fx, "compute more", BotMessageIntent::Request).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta2).execute(&pool).await.unwrap();
        let run_b2 = run_ref(&fx, &beta2, &fx.thread_b, &fx.bot_b, Some(&source2));
        let answered2 = message_bot(
            &pool, None, &run_b2, &sender_b(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_a.clone()),
                message: "partial".to_owned(),
                intent: Some(BotMessageIntent::Result),
                ..Default::default()
            },
            Some(ReturnFrom::Running),
            false,
            LEASE,
        )
        .await
        .unwrap();
        assert!(answered2.ok, "{answered2:?}");
        set_status(&pool, &beta2, "failed").await;
        sqlx::query("UPDATE runs SET error = 'boom' WHERE id = $1")
            .bind(&beta2).execute(&pool).await.unwrap();
        let failed = return_bot_message_outcome(
            &pool, None, &run_b2, &sender_b(&fx), "boom", BotMessageIntent::Status, true, true, LEASE,
        )
        .await
        .unwrap();
        assert!(failed);
        assert!(marked(&pool, &beta2).await);
        let in_a = received_in(&pool, &fx.thread_a).await;
        let notices: Vec<Value> = in_a.iter().map(first_block)
            .filter(|b| b["text"] == "I sent a result before this turn failed. boom")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["intent"], "status");
        assert_eq!(notices[0]["markUnread"], true);
        let again = return_bot_message_outcome(
            &pool, None, &run_b2, &sender_b(&fx), "boom", BotMessageIntent::Status, true, true, LEASE,
        )
        .await
        .unwrap();
        assert!(again);
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert_eq!(
            in_a.iter().map(first_block).filter(|b| b["text"] == "I sent a result before this turn failed. boom").count(),
            1
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn quiet_return_and_turned_to_user() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "quiet").await;
        // FYI from Alpha: Beta may end quietly.
        let (beta_run, source) = ask(&pool, &fx, "heads up", BotMessageIntent::Fyi).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta_run).execute(&pool).await.unwrap();
        let run_b = run_ref(&fx, &beta_run, &fx.thread_b, &fx.bot_b, Some(&source));
        assert!(peer_update_ends_quietly(&pool, None, &run_b).await.unwrap());
        // An FYI is not a quiet-reply case: a written reply
        // stays visible in Beta's chat (TS answersQuietly).
        let quiet = return_delegated_reply_quietly(
            &pool, None, &run_b, &sender_b(&fx), "noted, no action needed", LEASE,
        )
        .await
        .unwrap();
        assert_eq!(quiet, QuietReturn::Skipped);
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert!(in_a.iter().map(first_block).all(|b| b["text"] != "noted, no action needed"));

        // A run that turned to the user keeps its reply visible.
        let (beta2, source2) = ask(&pool, &fx, "also a request", BotMessageIntent::Request).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta2).execute(&pool).await.unwrap();
        insert_message(
            &pool, &fx.thread_b, "bot", Some(&fx.bot_b), Some(&beta2), None,
            json!([{ "kind": "text", "text": "telling the user now" }]),
        )
        .await;
        let run_b2 = run_ref(&fx, &beta2, &fx.thread_b, &fx.bot_b, Some(&source2));
        assert!(!peer_update_ends_quietly(&pool, None, &run_b2).await.unwrap());
        let skipped = return_delegated_reply_quietly(
            &pool, None, &run_b2, &sender_b(&fx), "quiet answer", LEASE,
        )
        .await
        .unwrap();
        assert_eq!(skipped, QuietReturn::Skipped);

        // A question (unknown intent at dispatch) still answers quietly.
        let (beta3, source3) = ask(&pool, &fx, "what time?", BotMessageIntent::Question).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta3).execute(&pool).await.unwrap();
        let run_b3 = run_ref(&fx, &beta3, &fx.thread_b, &fx.bot_b, Some(&source3));
        let quiet3 = return_delegated_reply_quietly(
            &pool, None, &run_b3, &sender_b(&fx), "noon", LEASE,
        )
        .await
        .unwrap();
        assert_eq!(quiet3, QuietReturn::Sent);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn wait_notices_once_per_pause() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait").await;
        let (beta_run, source) = ask(&pool, &fx, "pick one", BotMessageIntent::Request).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'waiting_input' WHERE id = $1")
            .bind(&beta_run).execute(&pool).await.unwrap();
        let run_b = run_ref(&fx, &beta_run, &fx.thread_b, &fx.bot_b, Some(&source));
        report_bot_message_wait(
            &pool, None, &run_b, &sender_b(&fx), "bot_message", "which draft?", "att1", LEASE,
        )
        .await
        .unwrap();
        report_bot_message_wait(
            &pool, None, &run_b, &sender_b(&fx), "bot_message", "which draft?", "att1", LEASE,
        )
        .await
        .unwrap();
        let in_a = received_in(&pool, &fx.thread_a).await;
        let notices: Vec<Value> = in_a.iter().map(first_block)
            .filter(|b| b["text"] == "Paused until the user responds in my chat: which draft?")
            .collect();
        assert_eq!(notices.len(), 1, "same pause, one notice: {notices:?}");
        assert_eq!(notices[0]["intent"], "status");
        assert_eq!(notices[0]["markUnread"], true);
        // A new pause attempt may notice again.
        report_bot_message_wait(
            &pool, None, &run_b, &sender_b(&fx), "bot_message", "which draft?", "att2", LEASE,
        )
        .await
        .unwrap();
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert_eq!(
            in_a.iter().map(first_block).filter(|b| b["text"] == "Paused until the user responds in my chat: which draft?").count(),
            2
        );
        // Non-delegated runs never notice the requester.
        report_bot_message_wait(
            &pool, None, &run_b, &sender_b(&fx), "user", "which draft?", "att3", LEASE,
        )
        .await
        .unwrap();
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert_eq!(
            in_a.iter().map(first_block).filter(|b| b["text"] == "Paused until the user responds in my chat: which draft?").count(),
            2
        );
    })
    .await;
}

#[test]
fn loop_guard_stop_text_cases() {
    let stop = "I got stuck calling read_file with the same input 5 times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach.";
    assert!(is_loop_guard_stop_text(stop));
    assert!(is_loop_guard_stop_text(
        "I got stuck calling shell with nearly the same input 12 times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach."
    ));
    assert!(is_loop_guard_stop_text(
        "I got stuck calling web_search with too many actions 3 times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach."
    ));
    assert!(!is_loop_guard_stop_text("I got stuck calling read_file"));
    assert!(!is_loop_guard_stop_text(
        "I got stuck calling read_file with other input 5 times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach."
    ));
    assert!(!is_loop_guard_stop_text("a normal final answer"));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn sweep_returns_missed_outcome_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sweep").await;
        // Beta finished but the worker died before returning.
        let (beta_run, source) = ask(&pool, &fx, "long task", BotMessageIntent::Request).await;
        insert_message(
            &pool, &fx.thread_b, "bot", Some(&fx.bot_b), Some(&beta_run), None,
            json!([{ "kind": "text", "text": "sweep result" }]),
        )
        .await;
        set_status(&pool, &beta_run, "completed").await;
        let _ = source;
        let returned = reconcile_bot_outcomes(&pool, None).await.unwrap();
        assert_eq!(returned, 1);
        assert!(marked(&pool, &beta_run).await);
        let in_a = received_in(&pool, &fx.thread_a).await;
        let got: Vec<Value> = in_a.iter().map(first_block).filter(|b| b["text"] == "sweep result").collect();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["intent"], "result");
        // The pass is idempotent.
        let again = reconcile_bot_outcomes(&pool, None).await.unwrap();
        assert_eq!(again, 0);
        let in_a = received_in(&pool, &fx.thread_a).await;
        assert_eq!(in_a.iter().map(first_block).filter(|b| b["text"] == "sweep result").count(), 1);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn sweep_fallbacks_progress_and_loop_stop() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sweepfb").await;
        // Completed with no written reply: the empty notice, as status.
        let (empty_run, _s1) = ask(&pool, &fx, "q1", BotMessageIntent::Request).await;
        set_status(&pool, &empty_run, "completed").await;
        // Progress-only run: beats joined, as status.
        let (prog_run, _s2) = ask(&pool, &fx, "q2", BotMessageIntent::Request).await;
        insert_message(
            &pool, &fx.thread_b, "bot", Some(&fx.bot_b), Some(&prog_run),
            Some(&format!("user-progress:{prog_run}:0:x")),
            json!([{ "kind": "text", "text": "step one" }]),
        )
        .await;
        insert_message(
            &pool, &fx.thread_b, "bot", Some(&fx.bot_b), Some(&prog_run),
            Some(&format!("user-progress:{prog_run}:1:y")),
            json!([{ "kind": "text", "text": "step two" }]),
        )
        .await;
        set_status(&pool, &prog_run, "completed").await;
        // Loop-stop final text: back as a result.
        let (loop_run, _s3) = ask(&pool, &fx, "q3", BotMessageIntent::Request).await;
        let stop_text = "I got stuck calling read_file with the same input 5 times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach.";
        insert_message(
            &pool, &fx.thread_b, "bot", Some(&fx.bot_b), Some(&loop_run), None,
            json!([{ "kind": "text", "text": stop_text }]),
        )
        .await;
        set_status(&pool, &loop_run, "completed").await;
        // Stuck-cancelled: the stored error goes back unread.
        let (stuck_run, _s4) = ask(&pool, &fx, "q4", BotMessageIntent::Request).await;
        set_status(&pool, &stuck_run, "cancelled").await;
        sqlx::query("UPDATE runs SET error = 'Stopped. This stayed queued without starting.' WHERE id = $1")
            .bind(&stuck_run).execute(&pool).await.unwrap();

        let returned = reconcile_bot_outcomes(&pool, None).await.unwrap();
        assert_eq!(returned, 4);
        let in_a = received_in(&pool, &fx.thread_a).await;
        let blocks: Vec<Value> = in_a.iter().map(first_block).filter(|b| b["kind"] == "bot_message_received").collect();
        let find = |text: &str| blocks.iter().find(|b| b["text"] == text);
        let notice = find("The delegated bot completed its turn without a written summary.").expect("empty notice");
        assert_eq!(notice["intent"], "status");
        let progress = find("step one\n\nstep two").expect("progress joined");
        assert_eq!(progress["intent"], "status");
        let looped = find(stop_text).expect("loop stop returned");
        assert_eq!(looped["intent"], "result");
        let stuck = find("Stopped. This stayed queued without starting.").expect("stuck text");
        assert_eq!(stuck["intent"], "status");
        assert_eq!(stuck["markUnread"], true);
        assert!(marked(&pool, &empty_run).await);
        assert!(marked(&pool, &stuck_run).await);
        assert_eq!(reconcile_bot_outcomes(&pool, None).await.unwrap(), 0);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn returned_result_clears_the_open_request() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "clearreq").await;
        let (beta_run, source) = ask(&pool, &fx, "first question", BotMessageIntent::Question).await;
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'running' WHERE id = $1")
            .bind(&beta_run).execute(&pool).await.unwrap();
        let run_b = run_ref(&fx, &beta_run, &fx.thread_b, &fx.bot_b, Some(&source));
        set_status(&pool, &beta_run, "completed").await;
        let sent = return_bot_message_outcome(
            &pool, None, &run_b, &sender_b(&fx), "the answer", BotMessageIntent::Result, false, false, LEASE,
        )
        .await
        .unwrap();
        assert!(sent);
        // Alpha's next unlinked result to Beta must not reuse the
        // settled request: it links nothing (B17 explicit-answer read).
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let second = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_b.clone()),
                message: "follow-up result".to_owned(),
                intent: Some(BotMessageIntent::Result),
                delivery_key: Some("second-result".to_owned()),
                ..Default::default()
            },
            None,
            false,
            LEASE,
        )
        .await
        .unwrap();
        assert!(second.ok, "{second:?}");
        let in_b = received_in(&pool, &fx.thread_b).await;
        let follow = in_b.iter().map(first_block).find(|b| b["text"] == "follow-up result").expect("follow-up landed");
        assert_eq!(follow["kind"], "bot_message_received");
        // The settled echo id is Alpha's outbound in its thread; the
        // follow-up's reply link (row column) must not point at the
        // first question's echo... it points at nothing open.
        let reply_to: Option<String> = sqlx::query_scalar(
            r#"SELECT "replyToMessageId" FROM messages WHERE "threadId" = $1 AND blocks @> '[{"kind":"bot_message_received"}]'::jsonb ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(reply_to, None, "settled request is not reused");
    })
    .await;
}
