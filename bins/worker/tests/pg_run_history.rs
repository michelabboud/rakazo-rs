//! TOOL-2 gated PG acceptance: run-history writers —
//! numbering and sealing, lease refusal, first-response,
//! unread marks, tool-history split, background filter,
//! secret redaction, block replacement, contention, and
//! deleted-thread refusal. (Plan cases 1–13; case 12's
//! unpaired UTF-16 half cannot exist in a Rust string and
//! is covered by the sanitize unit tests; case 2 runs 20
//! concurrent writers over the shared test pool.)

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::types::AbortSignal;
use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey, open_json_located};
use rakazo_db::run_history::{
    HistoryError, NewMessage, Role, RunWrite, Written, add_message_in, append_event_in,
    add_or_replace_block_in, replace_block_in,
};
use rakazo_worker::run_tools::context::{
    RunLease, RunScope, RunSource, RunToolContext, RunToolScope, ToolDeps,
};
use rakazo_worker::run_tools::reply::ToolError;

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
    fx
}

fn write<'a>(fx: &'a Fx, thread_id: &'a str, lease: Option<(&'a str, i32)>) -> RunWrite<'a> {
    RunWrite {
        run_id: &fx.run_id,
        space_id: &fx.space,
        thread_id,
        bot_id: &fx.bot,
        lease,
    }
}

fn good_lease<'a>(fx: &'a Fx) -> RunWrite<'a> {
    write(fx, &fx.thread, Some(("worker-test", 7)))
}

async fn add_msg(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    blocks: Vec<Value>,
) -> Result<Written, HistoryError> {
    let message = NewMessage {
        role: Role::Bot,
        blocks,
        tool_history: None,
        mark_unread: None,
        client_nonce: None,
    };
    let mut tx = pool.begin().await.map_err(HistoryError::Storage)?;
    let result = add_message_in(&mut tx, ring, write, &message).await;
    match result {
        Ok(written) => {
            tx.commit().await.map_err(HistoryError::Storage)?;
            Ok(written)
        }
        Err(error) => Err(error),
    }
}

fn scope(fx: &Fx, trigger: &str) -> RunToolScope {
    RunToolScope {
        run: RunScope {
            run_id: fx.run_id.clone(),
            task_id: Some(fx.task.clone()),
            attempt_id: None,
            space_id: fx.space.clone(),
            organization_id: fx.org.clone(),
            bot_id: fx.bot.clone(),
            bot_name: "B".to_owned(),
            bot_owner_id: fx.user.clone(),
            user_id: fx.user.clone(),
            thread_id: fx.thread.clone(),
            group_id: None,
            private_member_id: None,
            trigger: trigger.to_owned(),
            routine_id: None,
            source_message_id: None,
            client_nonce: None,
            timezone: None,
        },
        source: RunSource::OwnerStarted,
        lease: Some(RunLease { owner: "worker-test".to_owned(), fence: 7, copy_fence: 1 }),
        disabled_tools: HashSet::new(),
        canonical: true,
        user_computer_owner: None,
        user_computer: rakazo_worker::run_tools::facts::UserComputerState::None,
        user_computer_connected: false,
        phone_app_usage: false,
        owner_computer_routine: false,
        user_computer_shell: false,
        user_computer_screen: false,
        media_images_enabled: false,
        media_video_enabled: false,
        has_teammates: false,
        agent_connections_enabled: false,
        payment_wallet_connected: false,
        has_groups: false,
        group_reply_optional: false,
        cloud_agent_configured: false,
        cloud_agent_cleanup: false,
        phone_read_enabled: false,
        phone_place_enabled: false,
        computer_off: false,
        model_sees_images: false,
        graphical_tools_allowed: false,
        in_computer_mode: false,
        page_browser_allowed: false,
        team_chat_broadcast: false,
        team_chat_links: false,
        team_chat_delete: false,
        email_inbox: false, email_send: false, email_claim: false,
    }
}

fn make_ctx(pool: &PgPool, fx: &Fx, trigger: &str, secrets: BTreeSet<String>) -> Arc<RunToolContext> {
    let deps = ToolDeps::from_pool(pool.clone(), None);
    Arc::new(RunToolContext::new(deps, scope(fx, trigger), AbortSignal::new(), secrets))
}

async fn message_blocks(pool: &PgPool, message_id: &str) -> Value {
    let row = sqlx::query(r#"SELECT blocks FROM "messages" WHERE id = $1"#)
        .bind(message_id)
        .fetch_one(pool)
        .await
        .unwrap();
    row.get("blocks")
}

async fn message_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM "messages" WHERE "threadId" = $1"#)
        .bind(&fx.thread)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn event_count(pool: &PgPool, fx: &Fx) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM "events" WHERE "threadId" = $1"#)
        .bind(&fx.thread)
        .fetch_one(pool)
        .await
        .unwrap()
}


async fn first_response_at(pool: &PgPool, run_id: &str) -> Option<chrono::NaiveDateTime> {
    sqlx::query_scalar::<_, Option<chrono::NaiveDateTime>>(
        r#"SELECT "firstResponseAt" FROM runs WHERE id = $1"#,
    )
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn unread_users(pool: &PgPool, thread_id: &str) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        r#"SELECT "userId" FROM thread_reads WHERE "threadId" = $1 AND unread ORDER BY "userId""#,
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

/// Case 1: a message and its event — numbers, sealed
/// columns, opened payload equal to the blocks.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_message_and_event_are_sealed_and_numbered() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sealed").await;
        let ring = Arc::new(ContentKeyRing::new(vec![MasterKey {
            id: "fixture".to_owned(),
            key: vec![7; 32],
        }]));
        ring.mint_space_key("key_sealed", &fx.space, 1);

        let blocks = vec![json!({"kind": "text", "text": "hello world"})];
        let written = add_msg(&pool, Some(&ring), &good_lease(&fx), blocks.clone())
            .await
            .unwrap();
        let message_id = written.message_id.expect("message id");
        assert_eq!(written.event_seq, Some(0));

        let row = sqlx::query(
            r#"SELECT seq, blocks FROM "messages" WHERE id = $1"#,
        )
        .bind(&message_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<i32, _>("seq"), 0);
        let stored: Value = row.get("blocks");
        assert!(
            !stored.to_string().contains("hello world"),
            "blocks must be sealed, got {stored}"
        );
        let opened = open_json_located(
            &ring,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.clone(),
                owner: fx.thread.clone(),
            },
            &fx.space,
            &stored,
        )
        .expect("blocks open");
        assert_eq!(opened, json!([{"kind": "text", "text": "hello world"}]));

        let event = sqlx::query(
            r#"SELECT id, seq, payload FROM "events" WHERE "threadId" = $1 AND type = 'thread.message.created'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(event.get::<i32, _>("seq"), 0);
        let event_id: String = event.get("id");
        let stored_payload: Value = event.get("payload");
        let opened_payload = open_json_located(
            &ring,
            &ContentLocation {
                table: "events".to_owned(),
                column: "payload".to_owned(),
                row_id: event_id,
                owner: fx.thread.clone(),
            },
            &fx.space,
            &stored_payload,
        )
        .expect("payload opens");
        assert_eq!(opened_payload["messageId"], json!(message_id));
        assert_eq!(opened_payload["role"], json!("bot"));
        assert_eq!(opened_payload["blocks"], json!([{"kind": "text", "text": "hello world"}]));

        let counters = sqlx::query(
            r#"SELECT "nextMessageSeq" AS m, "nextEventSeq" AS e FROM "threads" WHERE id = $1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(counters.get::<i32, _>("m"), 1);
        assert_eq!(counters.get::<i32, _>("e"), 1);
    })
    .await;
}

/// Case 2: 20 concurrent writers on one conversation —
/// no equal numbers, no error reaches the caller.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_twenty_writers_get_unique_numbers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "writers").await;
        let ctx = make_ctx(&pool, &fx, "user", BTreeSet::new());
        let mut handles = Vec::new();
        for i in 0..20 {
            let ctx = Arc::clone(&ctx);
            handles.push(tokio::spawn(async move {
                ctx.post_blocks(vec![json!({"kind": "text", "text": format!("msg {i}")})])
                    .await
            }));
        }
        for handle in handles {
            let posted = handle.await.unwrap().expect("post succeeds");
            assert!(posted.is_some());
        }
        let seqs: Vec<i32> = sqlx::query_scalar(
            r#"SELECT seq FROM "messages" WHERE "threadId" = $1 ORDER BY seq"#,
        )
        .bind(&fx.thread)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(seqs, (0..20).collect::<Vec<_>>());
        let event_seqs: Vec<i32> = sqlx::query_scalar(
            r#"SELECT seq FROM "events" WHERE "threadId" = $1 ORDER BY seq"#,
        )
        .bind(&fx.thread)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(event_seqs, (0..20).collect::<Vec<_>>());
    })
    .await;
}

/// Case 3: cancelled run, wrong fence, other owner write
/// nothing; null owner with the right fence writes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_lease_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lease").await;
        let blocks = || vec![json!({"kind": "text", "text": "x"})];

        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let refused = add_msg(&pool, None, &good_lease(&fx), blocks()).await;
        assert!(matches!(refused, Err(HistoryError::RunLost)), "cancelled: {refused:?}");

        sqlx::query("UPDATE runs SET status = 'running' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let refused = add_msg(
            &pool,
            None,
            &write(&fx, &fx.thread, Some(("worker-test", 8))),
            blocks(),
        )
        .await;
        assert!(matches!(refused, Err(HistoryError::RunLost)), "wrong fence: {refused:?}");

        let refused = add_msg(
            &pool,
            None,
            &write(&fx, &fx.thread, Some(("someone-else", 7))),
            blocks(),
        )
        .await;
        assert!(matches!(refused, Err(HistoryError::RunLost)), "other owner: {refused:?}");
        assert_eq!(message_count(&pool, &fx).await, 0);

        sqlx::query("UPDATE runs SET \"leaseOwner\" = NULL WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let written = add_msg(&pool, None, &good_lease(&fx), blocks()).await.unwrap();
        assert!(written.message_id.is_some(), "null owner with right fence writes");
        assert_eq!(message_count(&pool, &fx).await, 1);
    })
    .await;
}

/// Case 4: `run.cancelled` on a running run is refused;
/// on a cancelled run it is accepted.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_run_cancelled_event_refused_while_running() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cancelev").await;
        let mut tx = pool.begin().await.unwrap();
        let refused = append_event_in(
            &mut tx,
            None,
            &good_lease(&fx),
            "run.cancelled",
            &json!({}),
        )
        .await;
        assert!(matches!(refused, Err(HistoryError::RunLost)), "{refused:?}");
        drop(tx);

        sqlx::query("UPDATE runs SET status = 'cancelled' WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        let mut tx = pool.begin().await.unwrap();
        let appended = append_event_in(
            &mut tx,
            None,
            &good_lease(&fx),
            "run.cancelled",
            &json!({}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(appended.seq, 0);
    })
    .await;
}

/// Case 5: first answer sets `firstResponseAt` once;
/// activity progress does not set it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_first_response_set_once() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "first").await;
        let mut tx = pool.begin().await.unwrap();
        append_event_in(
            &mut tx,
            None,
            &good_lease(&fx),
            "thread.progress",
            &json!({"streaming": true, "activity": true, "text": "working"}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(first_response_at(&pool, &fx.run_id).await, None, "activity sets nothing");

        let mut tx = pool.begin().await.unwrap();
        let first = append_event_in(
            &mut tx,
            None,
            &good_lease(&fx),
            "thread.progress",
            &json!({"streaming": true, "text": "hi"}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(first.first_response);
        let stamp = first_response_at(&pool, &fx.run_id).await.expect("set by first text");

        let mut tx = pool.begin().await.unwrap();
        let second = append_event_in(
            &mut tx,
            None,
            &good_lease(&fx),
            "thread.progress",
            &json!({"streaming": true, "text": "more"}),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert!(!second.first_response);
        assert_eq!(first_response_at(&pool, &fx.run_id).await, Some(stamp), "second text changes nothing");
    })
    .await;
}

/// Case 6: unread — normal run marks every space member,
/// a private chat only its owner, a `bot_message` run
/// marks nobody by default.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_unread_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unread").await;
        let other_user = format!("user_unread2_{}", nonce());
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(&other_user).bind(format!("{other_user}@example.test")).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member_{other_user}")).bind(&fx.org).bind(&other_user)
            .execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("sm_{other_user}")).bind(&fx.space).bind(&fx.org).bind(&other_user)
            .execute(&pool).await.unwrap();

        // Normal run on the shared thread: every member unread.
        add_msg(&pool, None, &good_lease(&fx), vec![json!({"kind": "text", "text": "hi"})])
            .await
            .unwrap();
        let mut got = unread_users(&pool, &fx.thread).await;
        got.sort();
        let mut expected = vec![fx.user.clone(), other_user.clone()];
        expected.sort();
        assert_eq!(got, expected);

        // Private thread: only the owner member is marked.
        let private_thread = format!("thread_priv_{}", nonce());
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "memberBotId", "memberUserId", "createdAt") VALUES ($1, $2, $3, NULL, $4, $3, now())"#)
            .bind(&private_thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot)
            .execute(&pool).await.unwrap();
        add_msg(
            &pool,
            None,
            &write(&fx, &private_thread, Some(("worker-test", 7))),
            vec![json!({"kind": "text", "text": "secret"})],
        )
        .await
        .unwrap();
        assert_eq!(unread_users(&pool, &private_thread).await, vec![fx.user.clone()]);

        // bot_message trigger: default is no unread mark.
        let ctx = make_ctx(&pool, &fx, "bot_message", BTreeSet::new());
        sqlx::query("DELETE FROM thread_reads WHERE \"threadId\" = $1")
            .bind(&fx.thread).execute(&pool).await.unwrap();
        ctx.post_blocks(vec![json!({"kind": "text", "text": "peer reply"})])
            .await
            .unwrap();
        assert!(unread_users(&pool, &fx.thread).await.is_empty());
    })
    .await;
}

/// Case 7: kept call data lands in `toolHistory` only —
/// neither in `blocks` nor in the event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_steps_split_into_tool_history() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "steps").await;
        let kept = json!({"tool": "shell", "calls": [{"arguments": "{}", "result": "ok"}]});
        let blocks = vec![
            json!({"kind": "steps", "steps": [
                {"label": "Shell", "count": 1, "tool": "shell", "calls": [{"arguments": "{}", "result": "ok"}]},
                {"label": "Web fetch", "count": 2},
            ]}),
            json!({"kind": "text", "text": "Done."}),
        ];
        let written = add_msg(&pool, None, &good_lease(&fx), blocks).await.unwrap();
        let message_id = written.message_id.unwrap();

        let row = sqlx::query(r#"SELECT blocks, "toolHistory" AS history FROM "messages" WHERE id = $1"#)
            .bind(&message_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let stored: Value = row.get("blocks");
        let stored_text = stored.to_string();
        assert!(!stored_text.contains("\"calls\""), "shown blocks keep no calls: {stored_text}");
        assert!(!stored_text.contains("\"tool\""), "shown blocks keep no tool: {stored_text}");
        let history_text: Option<String> = row.get("history");
        let history: Value = serde_json::from_str(&history_text.expect("toolHistory present")).unwrap();
        assert_eq!(history, json!({"steps": [kept, null]}));

        let payload: Value = sqlx::query_scalar(
            r#"SELECT payload FROM "events" WHERE "threadId" = $1 AND type = 'thread.message.created'"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        let payload_text = payload.to_string();
        assert!(!payload_text.contains("\"calls\""), "event keeps no calls: {payload_text}");
        assert_eq!(payload["blocks"], stored);
    })
    .await;
}

/// Case 8: background run — a text block gives `None`
/// and writes nothing; an `ask` block is written.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_background_filter() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bg").await;
        let ctx = make_ctx(&pool, &fx, "tickets", BTreeSet::new());

        let text_only = ctx
            .post_blocks(vec![json!({"kind": "text", "text": "hello"})])
            .await
            .unwrap();
        assert_eq!(text_only, None);
        assert_eq!(message_count(&pool, &fx).await, 0);

        let ask = ctx
            .post_blocks(vec![
                json!({"kind": "text", "text": "dropped"}),
                json!({"kind": "ask", "text": "approve?"}),
            ])
            .await
            .unwrap();
        assert!(ask.is_some());
        assert_eq!(message_count(&pool, &fx).await, 1);
        let stored = message_blocks(&pool, ask.as_deref().unwrap()).await;
        assert_eq!(stored, json!([{"kind": "ask", "text": "approve?"}]));
    })
    .await;
}

/// Case 9: a known secret inside a step's argument value
/// is redacted there and the argument stays valid JSON.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_secret_redacted_in_step_arguments() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "secret").await;
        let ctx = make_ctx(&pool, &fx, "user", BTreeSet::new());
        ctx.add_secrets(["hunter2".to_owned()]);

        let message_id = ctx
            .post_blocks(vec![json!({"kind": "steps", "steps": [
                {"label": "ran hunter2", "tool": "shell", "calls": [
                    {"arguments": "{\"pw\": \"hunter2\", \"n\": 42}", "result": "got hunter2"},
                ]},
            ]})])
            .await
            .unwrap()
            .expect("message posted");

        let row = sqlx::query(r#"SELECT blocks, "toolHistory" AS history FROM "messages" WHERE id = $1"#)
            .bind(&message_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let stored_text = format!("{}|{}", row.get::<Value, _>("blocks"), row.get::<String, _>("history"));
        assert!(!stored_text.contains("hunter2"), "secret leaked: {stored_text}");
        let history: Value = serde_json::from_str(&row.get::<String, _>("history")).unwrap();
        let arguments: Value = serde_json::from_str(
            history["steps"][0]["calls"][0]["arguments"].as_str().unwrap(),
        )
        .expect("arguments stay valid JSON");
        assert_eq!(arguments, json!({"pw": "[redacted]", "n": 42}));
    })
    .await;
}

/// Case 10: replace — newest matching message only,
/// unknown sibling kept byte for byte, equal block writes
/// no event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_replace_rules() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "replace").await;
        let is_text = |block: &Value| block.get("kind") == Some(&Value::String("text".to_owned()));

        let first = add_msg(&pool, None, &good_lease(&fx), vec![json!({"kind": "text", "text": "one"})])
            .await
            .unwrap()
            .message_id
            .unwrap();
        let second = add_msg(&pool, None, &good_lease(&fx), vec![json!({"kind": "text", "text": "two"})])
            .await
            .unwrap()
            .message_id
            .unwrap();

        // Newest matching message only.
        let mut tx = pool.begin().await.unwrap();
        let replaced = add_or_replace_block_in(
            &mut tx,
            None,
            &good_lease(&fx),
            json!({"kind": "text", "text": "new"}),
            is_text,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(replaced.message_id.as_deref(), Some(second.as_str()));
        assert_eq!(message_blocks(&pool, &first).await, json!([{"kind": "text", "text": "one"}]));
        assert_eq!(message_blocks(&pool, &second).await, json!([{"kind": "text", "text": "new"}]));

        // Equal block: nothing written, no event.
        let events_before = event_count(&pool, &fx).await;
        let mut tx = pool.begin().await.unwrap();
        let unchanged = add_or_replace_block_in(
            &mut tx,
            None,
            &good_lease(&fx),
            json!({"kind": "text", "text": "new"}),
            is_text,
            None,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(unchanged.event_seq, None);
        assert_eq!(event_count(&pool, &fx).await, events_before);

        // Unknown sibling block survives byte for byte and
        // stays out of the shown blocks in the event.
        let unknown = json!({"kind": "future_thing", "data": {"x": 1}});
        let mixed = add_msg(
            &pool,
            None,
            &good_lease(&fx),
            vec![unknown.clone(), json!({"kind": "text", "text": "keep"})],
        )
        .await
        .unwrap()
        .message_id
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        replace_block_in(&mut tx, None, &good_lease(&fx), &mixed, |block| {
            if block.get("kind") == Some(&Value::String("text".to_owned())) {
                Some(json!({"kind": "text", "text": "changed"}))
            } else {
                None
            }
        })
        .await
        .unwrap();
        tx.commit().await.unwrap();
        assert_eq!(
            message_blocks(&pool, &mixed).await,
            json!([unknown, {"kind": "text", "text": "changed"}])
        );
        let row = sqlx::query(
            r#"SELECT type, payload FROM "events" WHERE "threadId" = $1 ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.get::<String, _>("type"), "thread.message.updated");
        let payload: Value = row.get("payload");
        assert_eq!(payload["blocks"], json!([{"kind": "text", "text": "changed"}]));
    })
    .await;
}



/// Case 11: two parallel `post_or_replace` with the same
/// match produce one message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_parallel_post_or_replace_one_message() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "parallel").await;
        let ctx = make_ctx(&pool, &fx, "user", BTreeSet::new());
        let mut handles = Vec::new();
        for _ in 0..2 {
            let ctx = Arc::clone(&ctx);
            handles.push(tokio::spawn(async move {
                ctx.post_or_replace(
                    json!({"kind": "card", "lines": [], "marker": "job-1"}),
                    |block: &Value| block.get("marker") == Some(&Value::String("job-1".to_owned())),
                )
                .await
            }));
        }
        let mut ids = Vec::new();
        for handle in handles {
            let posted = handle.await.unwrap().expect("post_or_replace succeeds");
            ids.push(posted);
        }
        assert_eq!(message_count(&pool, &fx).await, 1, "one message, got {ids:?}");
        let posted_ids: Vec<&String> = ids.iter().flatten().collect();
        assert_eq!(posted_ids.len(), 1, "the equal second write reports no change: {ids:?}");
        let stored_id: String = sqlx::query_scalar(r#"SELECT id FROM "messages" WHERE "threadId" = $1"#)
            .bind(&fx.thread)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(posted_ids[0].as_str(), stored_id);
    })
    .await;
}

/// Case 12: text with U+0000 is stored with U+FFFD in its
/// place (an unpaired UTF-16 half cannot exist in a Rust
/// string; the sanitize unit tests cover that half).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_nul_stored_as_replacement_char() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "nul").await;
        let written = add_msg(
            &pool,
            None,
            &good_lease(&fx),
            vec![json!({"kind": "text", "text": "a\u{0}b\u{0}c"})],
        )
        .await
        .unwrap();
        let stored = message_blocks(&pool, written.message_id.as_deref().unwrap()).await;
        assert_eq!(stored, json!([{"kind": "text", "text": "a\u{fffd}b\u{fffd}c"}]));
    })
    .await;
}

/// Case 13: conversation deleted under a running tool —
/// `RunLost`, no panic, nothing written.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_history_deleted_thread_is_run_lost() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "gone").await;
        let ctx = make_ctx(&pool, &fx, "user", BTreeSet::new());
        ctx.post_blocks(vec![json!({"kind": "text", "text": "before"})])
            .await
            .unwrap()
            .expect("first post lands");

        sqlx::query(r#"DELETE FROM thread_reads WHERE "threadId" = $1"#)
            .bind(&fx.thread).execute(&pool).await.unwrap();
        sqlx::query(r#"DELETE FROM messages WHERE "threadId" = $1"#)
            .bind(&fx.thread).execute(&pool).await.unwrap();
        sqlx::query(r#"DELETE FROM events WHERE "threadId" = $1"#)
            .bind(&fx.thread).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM external_effects WHERE \"runId\" = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM tasks WHERE id = $1")
            .bind(&fx.task).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM runs WHERE id = $1")
            .bind(&fx.run_id).execute(&pool).await.unwrap();
        sqlx::query("DELETE FROM threads WHERE id = $1")
            .bind(&fx.thread).execute(&pool).await.unwrap();

        let refused = ctx
            .post_blocks(vec![json!({"kind": "text", "text": "after"})])
            .await;
        assert!(
            matches!(refused, Err(ToolError::RunLost)),
            "expected RunLost, got {refused:?}"
        );
    })
    .await;
}
