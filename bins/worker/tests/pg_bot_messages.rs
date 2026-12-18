//! MSG-27 acceptance at the db layer (B11-B20, B17, B21-B29):
//! addressing, the delivery transaction and its replay key,
//! private/shared routing, hop exhaustion, `return_from`
//! statuses, the open-request search, handoffs and posts.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_db::bot_messages::group_handoff::{HandoffInput, handoff_to_group_bot};
use rakazo_db::bot_messages::group_post::{
    PostGroupRef, PostToGroupInput, find_postable_group, post_to_group,
};
use rakazo_db::bot_messages::{
    BotRunRef, BotSender, MessageBotInput, ReturnFrom, message_bot,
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
    org: String,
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

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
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
        .bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
        .bind(&fx.user).bind(format!("{}@example.test", fx.user)).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
        .bind(format!("member_{}", fx.user)).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(format!("sm_{}", fx.user)).bind(&fx.space).bind(&fx.org).bind(&fx.user).execute(pool).await.unwrap();
    for (bot, thread, name) in [(&fx.bot_a, &fx.thread_a, "Alpha"), (&fx.bot_b, &fx.thread_b, "Beta")] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).bind(name).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(&fx.space).bind(&fx.user).bind(bot).execute(pool).await.unwrap();
    }
    let _ = seed_run(pool, &fx, &fx.bot_a, &fx.thread_a, "user", "running", None, Some(&fx.run_a)).await;
    fx
}

/// Insert a task + canonical run + mirror; returns the run id.
#[allow(clippy::too_many_arguments)]
async fn seed_run(
    pool: &PgPool,
    fx: &Fx,
    bot: &str,
    thread: &str,
    trigger: &str,
    status: &str,
    source_message_id: Option<&str>,
    fixed_run_id: Option<&str>,
) -> String {
    let run_id = fixed_run_id.map(str::to_owned).unwrap_or_else(|| fx.id("run"));
    let task_id = fx.id("task");
    sqlx::query(r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#)
        .bind(&task_id).bind(&fx.space).bind(bot).bind(thread).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "leaseOwner", "leaseFence", "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'worker-test', 7, now(), now())"#)
        .bind(&run_id).bind(&fx.space).bind(bot).bind(thread).bind(&task_id).bind(&fx.user)
        .bind(status).bind(trigger).bind(source_message_id).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, task_id, space_id, user_id, created_at, updated_at, trigger) VALUES ($1, $2, $3, 'work', $4, $5::jsonb, $6, $7, $8, now(), now(), $9)"#)
        .bind(&run_id).bind(bot).bind(thread).bind(status)
        .bind(json!([status]).to_string()).bind(&task_id).bind(&fx.space).bind(&fx.user).bind(trigger)
        .execute(pool).await.unwrap();
    run_id
}

#[allow(clippy::too_many_arguments)]
async fn insert_message(
    pool: &PgPool,
    thread: &str,
    role: &str,
    bot_id: Option<&str>,
    author: Option<&str>,
    run_id: Option<&str>,
    reply_to: Option<&str>,
    nonce: Option<&str>,
    blocks: Value,
) -> String {
    static MSG_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = format!(
        "msg_{}",
        MSG_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    );
    let seq: i32 = sqlx::query_scalar(r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1 WHERE id = $1 RETURNING "nextMessageSeq" - 1"#)
        .bind(thread).fetch_one(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "replyToMessageId", "replyQuote", "replyQuotes", "runId", "clientNonce", "searchTokens", "createdAt") VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, NULL, NULL, $9, $10, $11, now())"#)
        .bind(&id).bind(thread).bind(seq).bind(role).bind(blocks.to_string())
        .bind(bot_id).bind(author).bind(reply_to).bind(run_id).bind(nonce)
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

const LEASE: Option<(&str, i32)> = Some(("worker-test", 7));

async fn messages_in(pool: &PgPool, thread: &str) -> Vec<(String, Value, Option<String>)> {
    let rows = sqlx::query(
        r#"SELECT id, blocks, "replyToMessageId" FROM messages WHERE "threadId" = $1 ORDER BY seq ASC"#,
    )
    .bind(thread)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.into_iter()
        .map(|row| {
            (
                row.try_get("id").unwrap(),
                row.try_get::<Value, _>("blocks").unwrap(),
                row.try_get("replyToMessageId").unwrap(),
            )
        })
        .collect()
}

fn first_block(blocks: &Value) -> Value {
    blocks.as_array().and_then(|items| items.first()).cloned().unwrap_or(Value::Null)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn request_creates_run_and_result_links_back() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reqres").await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let input = MessageBotInput {
            bot_id: Some(fx.bot_b.clone()),
            message: "chart the q3 numbers".to_owned(),
            intent: Some(BotMessageIntent::Request),
            delivery_key: Some("k1".to_owned()),
            ..Default::default()
        };
        let outcome = message_bot(&pool, None, &run_a, &sender_a(&fx), &input, None, false, LEASE)
            .await
            .unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(outcome.bot_id.as_deref(), Some(fx.bot_b.as_str()));
        assert!(outcome.note.unwrap().contains("queued a run"));

        let in_a = messages_in(&pool, &fx.thread_a).await;
        assert_eq!(in_a.len(), 1);
        let sent = first_block(&in_a[0].1);
        assert_eq!(sent["kind"], "bot_message_sent");
        assert_eq!(sent["toBotId"], fx.bot_b);
        assert_eq!(sent["intent"], "request");

        let in_b = messages_in(&pool, &fx.thread_b).await;
        assert_eq!(in_b.len(), 1);
        let received = first_block(&in_b[0].1);
        assert_eq!(received["kind"], "bot_message_received");
        assert_eq!(received["fromBotId"], fx.bot_a);
        assert_eq!(received["hop"], 1);
        assert_eq!(received["returnToMessageId"], in_a[0].0);

        // The recipient run exists, woken by the inbound.
        let run_row = sqlx::query(
            r#"SELECT trigger, "sourceMessageId", status FROM runs WHERE "threadId" = $1"#,
        )
        .bind(&fx.thread_b)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(run_row.get::<String, _>("trigger"), "bot_message");
        assert_eq!(run_row.get::<String, _>("sourceMessageId"), in_b[0].0);
        assert_eq!(run_row.get::<String, _>("status"), "queued");
        let inbound_run: Option<String> =
            sqlx::query_scalar(r#"SELECT "runId" FROM messages WHERE id = $1"#)
                .bind(&in_b[0].0)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(inbound_run.is_some(), "inbound names its run");

        // Beta answers: its run ends, the result returns to Alpha
        // and links the original request echo.
        let beta_run_id: String =
            sqlx::query_scalar(r#"SELECT id FROM runs WHERE "threadId" = $1"#)
                .bind(&fx.thread_b)
                .fetch_one(&pool)
                .await
                .unwrap();
        sqlx::query("UPDATE runs SET \"leaseOwner\" = 'worker-test', \"leaseFence\" = 7, status = 'completed' WHERE id = $1")
            .bind(&beta_run_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("UPDATE rakazo_runs SET status = 'completed' WHERE run_id = $1")
            .bind(&beta_run_id)
            .execute(&pool)
            .await
            .unwrap();
        let beta_run = run_ref(&fx, &beta_run_id, &fx.thread_b, &fx.bot_b, Some(&in_b[0].0));
        let reply = MessageBotInput {
            bot_id: Some(fx.bot_a.clone()),
            message: "Q3 is up 4%".to_owned(),
            intent: Some(BotMessageIntent::Result),
            delivery_key: Some("auto-outcome".to_owned()),
            ..Default::default()
        };
        let outcome = message_bot(
            &pool,
            None,
            &beta_run,
            &sender_b(&fx),
            &reply,
            Some(ReturnFrom::Ended),
            false,
            LEASE,
        )
        .await
        .unwrap();
        assert!(outcome.ok, "{outcome:?}");
        let in_a2 = messages_in(&pool, &fx.thread_a).await;
        assert_eq!(in_a2.len(), 2);
        let received_back = first_block(&in_a2[1].1);
        assert_eq!(received_back["kind"], "bot_message_received");
        assert_eq!(received_back["intent"], "result");
        assert_eq!(
            in_a2[1].2.as_deref(),
            Some(in_a[0].0.as_str()),
            "the result links the request echo"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn same_key_concurrently_delivers_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "replay").await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let make = |fx: &Fx| MessageBotInput {
            bot_id: Some(fx.bot_b.clone()),
            message: "hello".to_owned(),
            delivery_key: Some("dup".to_owned()),
            ..Default::default()
        };
        let sa = sender_a(&fx);
        let i1 = make(&fx);
        let i2 = make(&fx);
        let (first, second) = tokio::join!(
            message_bot(&pool, None, &run_a, &sa, &i1, None, false, LEASE),
            message_bot(&pool, None, &run_a, &sa, &i2, None, false, LEASE),
        );
        let first = first.unwrap();
        let second = second.unwrap();
        assert!(first.ok && second.ok, "{first:?} {second:?}");
        assert!(
            first.replayed != second.replayed,
            "exactly one is the replay: {first:?} {second:?}"
        );
        let replayed = if first.replayed { &first } else { &second };
        assert!(replayed
            .note
            .as_deref()
            .unwrap()
            .contains("Already sent to Beta in this turn; it was not sent again."));
        assert_eq!(messages_in(&pool, &fx.thread_b).await.len(), 1);
        let runs: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM runs WHERE "threadId" = $1"#)
            .bind(&fx.thread_b)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 1);
        // And a sequential repeat replays too.
        let third = message_bot(&pool, None, &run_a, &sender_a(&fx), &make(&fx), None, false, LEASE)
            .await
            .unwrap();
        assert!(third.ok && third.replayed);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn two_bots_at_once_no_deadlock() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cross").await;
        let run_b = seed_run(&pool, &fx, &fx.bot_b, &fx.thread_b, "user", "running", None, None).await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let run_b_ref = run_ref(&fx, &run_b, &fx.thread_b, &fx.bot_b, None);
        let to_b = MessageBotInput {
            bot_id: Some(fx.bot_b.clone()),
            message: "ping".to_owned(),
            ..Default::default()
        };
        let to_a = MessageBotInput {
            bot_id: Some(fx.bot_a.clone()),
            message: "pong".to_owned(),
            ..Default::default()
        };
        let sa = sender_a(&fx);
        let sb = sender_b(&fx);
        let (a, b) = tokio::join!(
            message_bot(&pool, None, &run_a, &sa, &to_b, None, false, LEASE),
            message_bot(&pool, None, &run_b_ref, &sb, &to_a, None, false, LEASE),
        );
        assert!(a.unwrap().ok);
        assert!(b.unwrap().ok);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn addressing_and_guards() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "addr").await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let send = |message: &str, bot_id: Option<String>, name: Option<String>| MessageBotInput {
            bot_id,
            confirm_name: name,
            message: message.to_owned(),
            ..Default::default()
        };
        // By exact name.
        let by_name = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send("hi", None, Some("Beta".to_owned())), None, false, LEASE,
        )
        .await
        .unwrap();
        assert!(by_name.ok, "{by_name:?}");
        // Unknown name lists the reachable alternative (B5).
        let unknown = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send("hi", None, Some("Nobody".to_owned())), None, false, LEASE,
        )
        .await
        .unwrap();
        let expected = format!(
            "no bot found with that id or name. Bots reachable from this space (use bot_id): Beta ({})",
            fx.bot_b
        );
        assert_eq!(unknown.error.as_deref(), Some(expected.as_str()));
        // Itself.
        let itself = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send("hi", Some(fx.bot_a.clone()), None), None, false, LEASE,
        )
        .await
        .unwrap();
        assert_eq!(itself.error.as_deref(), Some("a bot cannot message itself"));
        // Empty and too long (B3).
        let empty = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send("  ", Some(fx.bot_b.clone()), None), None, false, LEASE,
        )
        .await
        .unwrap();
        assert_eq!(empty.error.as_deref(), Some("message is required"));
        let long = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send(&"x".repeat(8001), Some(fx.bot_b.clone()), None), None, false, LEASE,
        )
        .await
        .unwrap();
        assert!(long.error.unwrap().contains("exceeds the 8000 character limit"));
        // Stopped sender run (B11/B12).
        sqlx::query("UPDATE runs SET status = 'completed' WHERE id = $1")
            .bind(&fx.run_a)
            .execute(&pool)
            .await
            .unwrap();
        let stopped = message_bot(
            &pool, None, &run_a, &sender_a(&fx),
            &send("hi", Some(fx.bot_b.clone()), None), None, false, LEASE,
        )
        .await
        .unwrap();
        assert_eq!(stopped.error.as_deref(), Some("source run is no longer active"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_and_shared_routing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "priv").await;
        // A private bot Gamma and a member private thread with Alpha.
        let bot_g = fx.id("botG");
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'Gamma', 'green', 'private', now(), now())"#)
            .bind(&bot_g).bind(&fx.space).bind(&fx.user).execute(&pool).await.unwrap();
        let member_thread = fx.id("threadM");
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt") VALUES ($1, $2, $3, $4, $3, now())"#)
            .bind(&member_thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot_a).execute(&pool).await.unwrap();
        let member_run_id = seed_run(&pool, &fx, &fx.bot_a, &member_thread, "user", "running", None, None).await;
        let member_run = run_ref(&fx, &member_run_id, &member_thread, &fx.bot_a, None);
        let to = |bot: String| MessageBotInput {
            bot_id: Some(bot),
            message: "hello".to_owned(),
            ..Default::default()
        };
        // Member chat -> shared bot: refused (B6).
        let refused = message_bot(&pool, None, &member_run, &sender_a(&fx), &to(fx.bot_b.clone()), None, false, LEASE).await.unwrap();
        assert_eq!(
            refused.error.as_deref(),
            Some("this chat is private, so it can only message bots that keep a private chat with each member, and Beta does not")
        );
        // Member chat -> private bot: lands in the member's Gamma chat.
        let ok = message_bot(&pool, None, &member_run, &sender_a(&fx), &to(bot_g.clone()), None, false, LEASE).await.unwrap();
        assert!(ok.ok, "{ok:?}");
        let landed: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages m JOIN threads t ON t.id = m."threadId"
               WHERE t."memberBotId" = $1 AND t."memberUserId" = $2"#,
        )
        .bind(&bot_g).bind(&fx.user).fetch_one(&pool).await.unwrap();
        assert_eq!(landed, 1);
        // Shared chat -> private bot: refused.
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let refused = message_bot(&pool, None, &run_a, &sender_a(&fx), &to(bot_g), None, false, LEASE).await.unwrap();
        assert_eq!(
            refused.error.as_deref(),
            Some("Gamma keeps a private chat with each member, so only a member's own private chat can message it")
        );
        // Shared bot with no chat: seed Delta without a thread.
        let bot_d = fx.id("botD");
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'Delta', 'red', 'shared', now(), now())"#)
            .bind(&bot_d).bind(&fx.space).bind(&fx.user).execute(&pool).await.unwrap();
        let no_chat = message_bot(&pool, None, &run_a, &sender_a(&fx), &to(bot_d), None, false, LEASE).await.unwrap();
        assert_eq!(no_chat.error.as_deref(), Some("Delta has no chat to deliver to"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn hop_limit_and_return_exception() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hop").await;
        // Alpha's run was woken at hop 100 by Beta.
        let waker = insert_message(
            &pool, &fx.thread_a, "user", None, None, None, None, None,
            json!([{ "kind": "bot_message_received", "fromBotId": fx.bot_b, "fromBotName": "Beta", "text": "old", "hop": 100, "intent": "question", "returnToMessageId": "somewhere" }]),
        )
        .await;
        let run_id = seed_run(&pool, &fx, &fx.bot_a, &fx.thread_a, "bot_message", "running", Some(&waker), None).await;
        let run = run_ref(&fx, &run_id, &fx.thread_a, &fx.bot_a, Some(&waker));
        // A fresh request at hop 101 is refused (B7)...
        let refused = message_bot(
            &pool, None, &run, &sender_a(&fx),
            &MessageBotInput { bot_id: Some(fx.bot_b.clone()), message: "next".to_owned(), ..Default::default() },
            None, false, LEASE,
        )
        .await
        .unwrap();
        assert_eq!(
            refused.error.as_deref(),
            Some("bot-to-bot message limit reached for this chain; report back to the user instead of messaging another bot")
        );
        // ...but returning the answer to the asker at 101 is allowed.
        let returned = message_bot(
            &pool, None, &run, &sender_a(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_b.clone()),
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
        assert!(returned.ok, "{returned:?}");
        let in_b = messages_in(&pool, &fx.thread_b).await;
        assert_eq!(first_block(&in_b[0].1)["hop"], 101);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn waiting_return_and_force_unread() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait").await;
        // Beta asked Alpha; Alpha's run now waits for the user.
        let waker = insert_message(
            &pool, &fx.thread_a, "user", None, None, None, None, None,
            json!([{ "kind": "bot_message_received", "fromBotId": fx.bot_b, "fromBotName": "Beta", "text": "do it", "hop": 1, "intent": "request", "returnToMessageId": "echo-b" }]),
        )
        .await;
        let run_id = seed_run(&pool, &fx, &fx.bot_a, &fx.thread_a, "bot_message", "waiting_input", Some(&waker), None).await;
        let run = run_ref(&fx, &run_id, &fx.thread_a, &fx.bot_a, Some(&waker));
        let outcome = message_bot(
            &pool, None, &run, &sender_a(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_b.clone()),
                message: "Paused until the user responds in my chat: which draft?".to_owned(),
                intent: Some(BotMessageIntent::Status),
                delivery_key: Some("waiting:att1".to_owned()),
                ..Default::default()
            },
            Some(ReturnFrom::Waiting),
            true,
            LEASE,
        )
        .await
        .unwrap();
        assert!(outcome.ok, "{outcome:?}");
        let in_b = messages_in(&pool, &fx.thread_b).await;
        let received = first_block(&in_b[0].1);
        assert_eq!(received["intent"], "status");
        assert_eq!(received["markUnread"], true);
        let in_a = messages_in(&pool, &fx.thread_a).await;
        let sent = first_block(&in_a.last().unwrap().1);
        assert_eq!(sent["markUnread"], true);
        // A waiting return from a running run is refused (B11).
        sqlx::query("UPDATE runs SET status = 'running' WHERE id = $1")
            .bind(&run_id).execute(&pool).await.unwrap();
        sqlx::query("UPDATE rakazo_runs SET status = 'running' WHERE run_id = $1")
            .bind(&run_id).execute(&pool).await.unwrap();
        let refused = message_bot(
            &pool, None, &run, &sender_a(&fx),
            &MessageBotInput {
                bot_id: Some(fx.bot_b.clone()),
                message: "again".to_owned(),
                intent: Some(BotMessageIntent::Status),
                delivery_key: Some("waiting:att2".to_owned()),
                ..Default::default()
            },
            Some(ReturnFrom::Waiting),
            true,
            LEASE,
        )
        .await
        .unwrap();
        assert_eq!(refused.error.as_deref(), Some("source run is no longer active"));
    })
    .await;
}


async fn answer_from_beta(pool: &PgPool, fx: &Fx, text: &str) -> rakazo_db::bot_messages::BotMessageOutcome {
    let run_id = seed_run(pool, fx, &fx.bot_b, &fx.thread_b, "user", "completed", None, None).await;
    let run = run_ref(fx, &run_id, &fx.thread_b, &fx.bot_b, None);
    let sb = sender_b(fx);
    let input = MessageBotInput {
        bot_id: Some(fx.bot_a.clone()),
        message: text.to_owned(),
        intent: Some(BotMessageIntent::Result),
        delivery_key: Some(format!("ans-{text}")),
        ..Default::default()
    };
    message_bot(pool, None, &run, &sb, &input, Some(ReturnFrom::Ended), false, LEASE)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn unlinked_results_settle_requests() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "settle").await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let ask = |text: &str| MessageBotInput {
            bot_id: Some(fx.bot_b.clone()),
            message: text.to_owned(),
            intent: Some(BotMessageIntent::Request),
            delivery_key: Some(format!("ask-{text}")),
            ..Default::default()
        };
        assert!(message_bot(&pool, None, &run_a, &sender_a(&fx), &ask("one"), None, false, LEASE).await.unwrap().ok);
        assert!(message_bot(&pool, None, &run_a, &sender_a(&fx), &ask("two"), None, false, LEASE).await.unwrap().ok);
        // Beta answers twice from fresh runs (no return link).
        let first = answer_from_beta(&pool, &fx, "first answer").await;
        assert!(first.ok, "{first:?}");
        let in_a = messages_in(&pool, &fx.thread_a).await;
        let echoed_requests: Vec<&str> = in_a.iter()
            .filter(|(_, blocks, _)| first_block(blocks)["kind"] == "bot_message_sent")
            .map(|(id, _, _)| id.as_str())
            .collect();
        assert_eq!(echoed_requests.len(), 2);
        let got_first = in_a.iter().find(|(_, blocks, _)| first_block(blocks)["text"] == "first answer").unwrap();
        assert_eq!(got_first.2.as_deref(), Some(echoed_requests[1]), "the newest open request settles first");
        let second = answer_from_beta(&pool, &fx, "second answer").await;
        assert!(second.ok, "{second:?}");
        let in_a = messages_in(&pool, &fx.thread_a).await;
        let got_second = in_a.iter().find(|(_, blocks, _)| first_block(blocks)["text"] == "second answer").unwrap();
        assert_eq!(got_second.2.as_deref(), Some(echoed_requests[0]), "then the older request");
        let third = answer_from_beta(&pool, &fx, "third answer").await;
        assert!(third.ok, "{third:?}");
        let in_a = messages_in(&pool, &fx.thread_a).await;
        let got_third = in_a.iter().find(|(_, blocks, _)| first_block(blocks)["text"] == "third answer").unwrap();
        assert_eq!(got_third.2, None, "nothing open left to settle");
    })
    .await;
}

async fn seed_group(pool: &PgPool, fx: &Fx, name: &str, members: &[&str]) -> (String, String) {
    let group_id = fx.id("group");
    let thread_id = fx.id("gthread");
    sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt") VALUES ($1, $2, $3, $4, now(), now() - interval '1 day')"#)
        .bind(&group_id).bind(&fx.space).bind(&fx.user).bind(name).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&thread_id).bind(&fx.space).bind(&fx.user).bind(&group_id).execute(pool).await.unwrap();
    for bot in members {
        sqlx::query(r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#)
            .bind(fx.id("gm")).bind(&group_id).bind(bot).execute(pool).await.unwrap();
    }
    (group_id, thread_id)
}

fn handoff_input(bot: &str) -> HandoffInput {
    HandoffInput {
        bot_id: Some(bot.to_owned()),
        message: "take the next stage".to_owned(),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handoff_inside_and_outside() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hoff").await;
        let (group_id, group_thread) = seed_group(&pool, &fx, "Team", &[&fx.bot_a, &fx.bot_b]).await;
        let updated_before: chrono::NaiveDateTime =
            sqlx::query_scalar(r#"SELECT "updatedAt" FROM chat_groups WHERE id = $1"#)
                .bind(&group_id).fetch_one(&pool).await.unwrap();
        // Inside the group thread.
        let run_id = seed_run(&pool, &fx, &fx.bot_a, &group_thread, "user", "running", None, None).await;
        let run = run_ref(&fx, &run_id, &group_thread, &fx.bot_a, None);
        let outcome = handoff_to_group_bot(&pool, None, &run, &group_id, &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert!(outcome.in_group);
        assert_eq!(outcome.group_name.as_deref(), Some("Team"));
        let in_group = messages_in(&pool, &group_thread).await;
        assert_eq!(in_group.len(), 1);
        let block = first_block(&in_group[0].1);
        assert_eq!(block["kind"], "handoff");
        assert_eq!(block["fromBotId"], fx.bot_a);
        assert_eq!(block["toBotId"], fx.bot_b);
        assert_eq!(block["hop"], 1);
        let next: (String, String) = sqlx::query_as(
            r#"SELECT trigger, status FROM runs WHERE "sourceMessageId" = $1"#,
        )
        .bind(&in_group[0].0)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next, ("follow_up".to_owned(), "queued".to_owned()));
        assert_eq!(outcome.run_id.as_deref(), Some(next_run_id(&pool, &in_group[0].0).await.as_str()));
        let events: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1 AND type = 'group.handoff'"#,
        )
        .bind(&group_thread).fetch_one(&pool).await.unwrap();
        assert_eq!(events, 1);
        let updated_after: chrono::NaiveDateTime =
            sqlx::query_scalar(r#"SELECT "updatedAt" FROM chat_groups WHERE id = $1"#)
                .bind(&group_id).fetch_one(&pool).await.unwrap();
        assert!(updated_after > updated_before, "group time moved");
        // Repeat inside: the same stage, not a second handoff.
        let again = handoff_to_group_bot(&pool, None, &run, &group_id, &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert!(again.ok, "{again:?}");
        assert_eq!(again.run_id, outcome.run_id);
        assert_eq!(messages_in(&pool, &group_thread).await.len(), 1);

        // Outside the group, by group_id.
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let mut input = handoff_input(&fx.bot_b);
        input.delivery_key = Some("outside1".to_owned());
        let outside = handoff_to_group_bot(&pool, None, &run_a, &group_id, &input, LEASE).await.unwrap();
        assert!(outside.ok, "{outside:?}");
        assert!(!outside.in_group);
        let in_group = messages_in(&pool, &group_thread).await;
        assert_eq!(in_group.len(), 2);
        let sender_run: Option<String> =
            sqlx::query_scalar(r#"SELECT "runId" FROM messages WHERE id = $1"#)
                .bind(&in_group[1].0).fetch_one(&pool).await.unwrap();
        assert_eq!(sender_run, None, "outside handoff names no sender run");
    })
    .await;
}

async fn next_run_id(pool: &PgPool, message_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT id FROM runs WHERE "sourceMessageId" = $1"#)
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn handoff_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hofferr").await;
        let (group1, thread1) = seed_group(&pool, &fx, "One", &[&fx.bot_a, &fx.bot_b]).await;
        let (group2, _thread2) = seed_group(&pool, &fx, "Two", &[&fx.bot_a, &fx.bot_b]).await;
        let run_id = seed_run(&pool, &fx, &fx.bot_a, &thread1, "user", "running", None, None).await;
        let run = run_ref(&fx, &run_id, &thread1, &fx.bot_a, None);
        // Foreign group from inside.
        let foreign = handoff_to_group_bot(&pool, None, &run, &group2, &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert_eq!(foreign.error.as_deref(), Some("group handoffs must stay in the current group"));
        // Itself.
        let itself = handoff_to_group_bot(&pool, None, &run, &group1, &handoff_input(&fx.bot_a), LEASE).await.unwrap();
        assert_eq!(itself.error.as_deref(), Some("cannot hand off to yourself"));
        // Not a member target (B is not in group2 when only A+C... use a third bot).
        let bot_c = fx.id("botC");
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'Gamma', 'green', 'shared', now(), now())"#)
            .bind(&bot_c).bind(&fx.space).bind(&fx.user).execute(&pool).await.unwrap();
        let not_member = handoff_to_group_bot(&pool, None, &run, &group2, &handoff_input(&bot_c), LEASE).await.unwrap();
        // From inside group1 the foreign-group refusal fires first.
        assert_eq!(not_member.error.as_deref(), Some("group handoffs must stay in the current group"));
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        let not_member = handoff_to_group_bot(&pool, None, &run_a, &group2, &handoff_input(&bot_c), LEASE).await.unwrap();
        assert_eq!(not_member.error.as_deref(), Some("handoff target is not a group member"));
        // Sender not a member.
        let (group3, _t3) = seed_group(&pool, &fx, "Three", &[&fx.bot_b]).await;
        let not_sender = handoff_to_group_bot(&pool, None, &run_a, &group3, &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert_eq!(not_sender.error.as_deref(), Some("source bot is no longer a group member"));
        // Damaged source blocks.
        let damaged = insert_message(
            &pool, &fx.thread_a, "user", None, Some(&fx.user), None, None, None,
            json!([{ "kind": "bogus_kind", "text": "x" }]),
        )
        .await;
        let run_d = seed_run(&pool, &fx, &fx.bot_a, &fx.thread_a, "user", "running", Some(&damaged), None).await;
        let run_d = run_ref(&fx, &run_d, &fx.thread_a, &fx.bot_a, Some(&damaged));
        let broken = handoff_to_group_bot(&pool, None, &run_d, &group1, &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert_eq!(broken.error.as_deref(), Some("cannot verify the group handoff chain"));
        // Unknown group.
        let gone = handoff_to_group_bot(&pool, None, &run_a, "group_missing", &handoff_input(&fx.bot_b), LEASE).await.unwrap();
        assert_eq!(gone.error.as_deref(), Some("group is no longer available"));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn post_to_group_and_find_errors() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "post").await;
        let (group_id, group_thread) = seed_group(&pool, &fx, "Team", &[&fx.bot_a, &fx.bot_b]).await;
        let run_a = run_ref(&fx, &fx.run_a, &fx.thread_a, &fx.bot_a, None);
        // findPostableGroup texts (B27).
        let both = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: Some(group_id.clone()),
            group_name: Some("Team".to_owned()),
        })
        .await
        .unwrap();
        assert_eq!(both.unwrap_err(), "pass group_id or group_name, not both");
        let neither = find_postable_group(&pool, &run_a, &PostGroupRef::default()).await.unwrap();
        assert_eq!(neither.unwrap_err(), "pass group_id or group_name");
        let missing_id = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: Some("group_missing".to_owned()),
            group_name: None,
        })
        .await
        .unwrap();
        assert_eq!(missing_id.unwrap_err(), "no group with that id");
        let missing_name = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: None,
            group_name: Some("Nope".to_owned()),
        })
        .await
        .unwrap();
        assert_eq!(missing_name.unwrap_err(), "no group named \"Nope\"");
        let (solo_id, _solo_thread) = seed_group(&pool, &fx, "Solo", &[&fx.bot_b]).await;
        let not_member = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: Some(solo_id),
            group_name: None,
        })
        .await
        .unwrap();
        assert_eq!(not_member.unwrap_err(), "you are not a member of that group");
        let inside_run = seed_run(&pool, &fx, &fx.bot_a, &group_thread, "user", "running", None, None).await;
        let inside = run_ref(&fx, &inside_run, &group_thread, &fx.bot_a, None);
        let own = find_postable_group(&pool, &inside, &PostGroupRef {
            group_id: Some(group_id.clone()),
            group_name: None,
        })
        .await
        .unwrap();
        assert_eq!(own.unwrap_err(), "you are already in this group; reply here instead");
        let (dup1, _dt1) = seed_group(&pool, &fx, "Dup", &[&fx.bot_a]).await;
        let (dup2, _dt2) = seed_group(&pool, &fx, "Dup", &[&fx.bot_a]).await;
        let _ = (dup1, dup2);
        let dup = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: None,
            group_name: Some("Dup".to_owned()),
        })
        .await
        .unwrap();
        assert_eq!(dup.unwrap_err(), "more than one of your groups is named \"Dup\"; pass group_id");

        // The post itself (B28/B29): no run started, replay returns first.
        let group = find_postable_group(&pool, &run_a, &PostGroupRef {
            group_id: Some(group_id.clone()),
            group_name: None,
        })
        .await
        .unwrap()
        .unwrap();
        let runs_before: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM runs WHERE "threadId" = $1"#,
        )
        .bind(&group_thread).fetch_one(&pool).await.unwrap();
        let input = PostToGroupInput {
            message: "standup notes".to_owned(),
            delivery_key: Some("p1".to_owned()),
            files: Vec::new(),
        };
        let posted = post_to_group(&pool, None, &run_a, &group, &input, LEASE).await.unwrap();
        assert!(posted.ok, "{posted:?}");
        assert_eq!(posted.group.as_deref(), Some("Team"));
        assert_eq!(
            posted.note.as_deref(),
            Some("Posted in Team. It started no member.")
        );
        let in_group = messages_in(&pool, &group_thread).await;
        assert_eq!(in_group.len(), 1);
        assert_eq!(first_block(&in_group[0].1)["kind"], "text");
        assert_eq!(first_block(&in_group[0].1)["text"], "standup notes");
        let runs_after: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM runs WHERE "threadId" = $1"#,
        )
        .bind(&group_thread).fetch_one(&pool).await.unwrap();
        assert_eq!(runs_after, runs_before, "a post starts no member");
        let replay = post_to_group(&pool, None, &run_a, &group, &input, LEASE).await.unwrap();
        assert!(replay.ok);
        assert_eq!(replay.message_id, posted.message_id);
        assert_eq!(messages_in(&pool, &group_thread).await.len(), 1);
        // A stale lease posts nothing.
        let stale = post_to_group(&pool, None, &run_a, &group, &PostToGroupInput {
            message: "late".to_owned(),
            delivery_key: Some("p2".to_owned()),
            files: Vec::new(),
        }, Some(("someone-else", 99)))
        .await;
        assert!(matches!(stale, Err(rakazo_db::bot_messages::BotMessagesError::HistoryWrite)));
    })
    .await;
}
