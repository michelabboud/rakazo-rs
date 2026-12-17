#![allow(dead_code, clippy::too_many_arguments)]

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_computer2::FakeSupervisor;
use rakazo_api::rpc_thread_runs_pg::{ThreadRunsPgState, router_with_guard};
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const HELPER_TRIGGER: &str = "helper";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn mount(
    pool: &PgPool,
    actors: Vec<(&str, Actor)>,
    supervisor: Arc<FakeSupervisor>,
) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, actor) in actors {
        let ctx = ActorContext {
            actor,
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        tokens.insert(token.to_owned(), ctx);
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(
        ThreadRunsPgState {
            pool: pool.clone(),
            supervisor,
        },
        guard,
    )
}

async fn post(
    app: &axum::Router,
    token: Option<&str>,
    space: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .header("x-rakazo-space-id", space);
    if let Some(token) = token {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body.to_string())).expect("builds"))
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn add_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_org(pool: &PgPool, tag: &str) -> String {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#)
        .bind(&org)
        .bind(format!("slug_{tag}_{run}"))
        .bind("Org")
        .execute(pool)
        .await
        .unwrap();
    org
}

async fn add_member_row(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT ("organizationId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("member_{org}_{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn add_space(pool: &PgPool, org: &str, tag: &str, by: &str) -> String {
    add_space_default(pool, org, tag, true, by).await
}

async fn add_space_default(
    pool: &PgPool,
    org: &str,
    tag: &str,
    is_default: bool,
    by: &str,
) -> String {
    let space = format!("space_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&space)
    .bind(org)
    .bind(format!("Space {tag}"))
    .bind(is_default)
    .bind(by)
    .execute(pool)
    .await
    .unwrap();
    space
}

async fn add_space_member(pool: &PgPool, space: &str, org: &str, user: &str, role: &str, off: i64) {
    sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
        .bind(format!("member_{org}_{user}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now() + ($6 || ' seconds')::interval)
           ON CONFLICT ("spaceId", "userId") DO UPDATE SET role = EXCLUDED.role"#,
    )
    .bind(format!("spacemember_{space}_{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(off.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn add_bot(pool: &PgPool, space: &str, owner: &str, name: &str, mode: &str) -> String {
    let bot = format!("bot_{name}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, '#101010', $5, now(), now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(mode)
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_thread(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: Option<&str>,
    group: Option<&str>,
) -> String {
    let thread = format!("thread_{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .bind(group)
    .execute(pool)
    .await
    .unwrap();
    thread
}

/// A background helper's own thread (helperBotId set,
/// exactly one of the thread-kind columns non-null).
async fn add_helper_thread(pool: &PgPool, space: &str, user: &str, bot: &str) -> String {
    let thread = format!("thread_{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "helperBotId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_task(pool: &PgPool, space: &str, user: &str, bot: &str, thread: &str) -> String {
    let task = format!("task_{}", nonce());
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&task)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    task
}

async fn add_run(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: &str,
    thread: &str,
    status: &str,
    trigger: &str,
    source: Option<&str>,
) -> String {
    let task = add_task(pool, space, user, bot, thread).await;
    let run = format!("run_{}", nonce());
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "sourceMessageId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, now(), now())"#,
    )
    .bind(&run)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(&task)
    .bind(user)
    .bind(status)
    .bind(trigger)
    .bind(source)
    .execute(pool)
    .await
    .unwrap();
    run
}

async fn add_message(
    pool: &PgPool,
    thread: &str,
    seq: i32,
    author: &str,
    run: Option<&str>,
) -> String {
    let msg = format!("msg_{}_{seq}_{}", nonce(), seq);
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "runId", "createdAt")
           VALUES ($1, $2, $3, 'user', '[{"kind":"text","text":"hi"}]'::jsonb, $4, $5, now())"#,
    )
    .bind(&msg)
    .bind(thread)
    .bind(seq)
    .bind(author)
    .bind(run)
    .execute(pool)
    .await
    .unwrap();
    msg
}

async fn add_steering(pool: &PgPool, message: &str, bot: &str, user: &str) {
    sqlx::query(
        r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId") VALUES ($1, $2, $3, $4)"#,
    )
    .bind(format!("steer_{}", nonce()))
    .bind(message)
    .bind(bot)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

async fn run_status(pool: &PgPool, run: &str) -> Option<String> {
    sqlx::query_scalar(r#"SELECT status FROM runs WHERE id = $1"#)
        .bind(run)
        .fetch_optional(pool)
        .await
        .unwrap()
}

async fn count(pool: &PgPool, sql: &str, bind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql.to_owned()))
        .bind(bind)
        .fetch_one(pool)
        .await
        .unwrap()
}

struct Base {
    org: String,
    owner: String,
    member: String,
    space: String,
    bot: String,
    thread: String,
}

async fn base(pool: &PgPool, tag: &str, mode: &str) -> Base {
    let run = nonce();
    let owner = format!("owner_{tag}_{run}");
    let member = format!("member_{tag}_{run}");
    add_user(pool, &owner, "Owner").await;
    add_user(pool, &member, "Member").await;
    let org = add_org(pool, tag).await;
    add_member_row(pool, &org, &owner, "owner").await;
    add_member_row(pool, &org, &member, "member").await;
    let space = add_space(pool, &org, tag, &owner).await;
    add_space_member(pool, &space, &org, &owner, "owner", -10).await;
    add_space_member(pool, &space, &org, &member, "member", 0).await;
    let bot = add_bot(pool, &space, &owner, "alpha", mode).await;
    let thread = add_thread(pool, &space, &owner, Some(&bot), None).await;
    Base {
        org,
        owner,
        member,
        space,
        bot,
        thread,
    }
}

/// Plan test 1: stop cancels queued, running and
/// waiting runs plus the helper; steering goes; no
/// stopped note is written (S1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_cancels_all() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "stopall", "shared").await;
        let msg = add_message(&pool, &b.thread, 1, &b.owner, None).await;
        let queued = add_run(&pool, &b.space, &b.owner, &b.bot, &b.thread, "queued", "user_message", Some(&msg)).await;
        let running = add_run(&pool, &b.space, &b.owner, &b.bot, &b.thread, "running", "user_message", Some(&msg)).await;
        let waiting = add_run(&pool, &b.space, &b.owner, &b.bot, &b.thread, "waiting_input", "user_message", Some(&msg)).await;
        let helper_thread = add_helper_thread(&pool, &b.space, &b.owner, &b.bot).await;
        let helper = add_run(&pool, &b.space, &b.owner, &b.bot, &helper_thread, "running", HELPER_TRIGGER, Some(&msg)).await;
        add_steering(&pool, &msg, &b.bot, &b.owner).await;

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["json"]["ok"], json!(true), "body: {body}");
        for run in [&queued, &running, &waiting, &helper] {
            assert_eq!(run_status(&pool, run).await.as_deref(), Some("cancelled"), "run {run}");
        }
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM steering_messages WHERE "botId" = $1"#, &b.bot).await,
            0
        );
        // No stopped note was written into the chat.
        let notes: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM messages WHERE "threadId" = $1 AND blocks::text LIKE '%Stopped. Anything already done stays done.%'"#,
        )
        .bind(&b.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(notes, 0);
    })
    .await;
}

/// Plan test 2: in a group, every active member bot's
/// waiting messages go too (S1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_group_clears_every_member() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "stopgrp", "shared").await;
        let bot_b = add_bot(&pool, &b.space, &b.member, "beta", "shared").await;
        let group = format!("group_{}", nonce());
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Group', now(), now())"#,
        )
        .bind(&group)
        .bind(&b.space)
        .bind(&b.owner)
        .execute(&pool)
        .await
        .unwrap();
        for bot in [&b.bot, &bot_b] {
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#,
            )
            .bind(format!("gm_{bot}"))
            .bind(&group)
            .bind(bot)
            .execute(&pool)
            .await
            .unwrap();
        }
        let gthread = add_thread(&pool, &b.space, &b.owner, None, Some(&group)).await;
        let msg = add_message(&pool, &gthread, 1, &b.owner, None).await;
        let run_a = add_run(&pool, &b.space, &b.owner, &b.bot, &gthread, "running", "user_message", Some(&msg)).await;
        let run_b = add_run(&pool, &b.space, &b.member, &bot_b, &gthread, "queued", "user_message", Some(&msg)).await;
        add_steering(&pool, &msg, &b.bot, &b.owner).await;
        add_steering(&pool, &msg, &bot_b, &b.member).await;

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "groupId": group }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(run_status(&pool, &run_a).await.as_deref(), Some("cancelled"));
        assert_eq!(run_status(&pool, &run_b).await.as_deref(), Some("cancelled"));
        assert_eq!(
            count(&pool, r#"SELECT count(*) FROM steering_messages WHERE "messageId" = $1"#, &msg).await,
            0
        );
    })
    .await;
}

/// Plan test 3: a running run's computer work is torn
/// down through the supervisor and its lease expired;
/// stopping nothing matches answers ok and writes
/// nothing (S1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_lease_and_idle() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "stoplease", "shared").await;
        let msg = add_message(&pool, &b.thread, 1, &b.owner, None).await;
        let running = add_run(&pool, &b.space, &b.owner, &b.bot, &b.thread, "running", "user_message", Some(&msg)).await;
        let computer = format!("computer_{}", nonce());
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'standard', 'machine-1', 'team', $4, 'home-1', now(), now())"#,
        )
        .bind(&computer)
        .bind(&b.space)
        .bind(&b.owner)
        .bind(format!("team:{}:{}", b.space, b.owner))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computer_execution_leases (id, "computerId", "botId", "runId", fence, "expiresAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 3, now() + interval '1 hour', now(), now())"#,
        )
        .bind(format!("lease_{}", nonce()))
        .bind(&computer)
        .bind(&b.bot)
        .bind(&running)
        .execute(&pool)
        .await
        .unwrap();

        let fake = Arc::new(FakeSupervisor::new());
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            fake.clone(),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(run_status(&pool, &running).await.as_deref(), Some("cancelled"));
        let calls = fake.calls();
        assert!(
            calls.iter().any(|c| c.starts_with("cancel-run-work:") && c.contains(&computer)),
            "cancel_run_work missing: {calls:?}"
        );
        assert!(
            calls.iter().any(|c| c.starts_with("release-screen:") && c.contains(&computer)),
            "release_screen missing: {calls:?}"
        );
        let expired: bool = sqlx::query_scalar(
            r#"SELECT "expiresAt" <= now() FROM computer_execution_leases WHERE "runId" = $1"#,
        )
        .bind(&running)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(expired, "lease must be expired");

        // Idle stop: ok, and no new events.
        let events_before: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM events WHERE "threadId" = $1"#)
                .bind(&b.thread)
                .fetch_one(&pool)
                .await
                .unwrap();
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let events_after: i64 =
            sqlx::query_scalar(r#"SELECT count(*) FROM events WHERE "threadId" = $1"#)
                .bind(&b.thread)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(events_before, events_after);
    })
    .await;
}

/// Plan test 4: stopHelper ends only that message's
/// helpers; a message of another thread changes
/// nothing (S2).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_helper_scoped() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "stophelp", "shared").await;
        let msg_a = add_message(&pool, &b.thread, 1, &b.owner, None).await;
        let msg_b = add_message(&pool, &b.thread, 2, &b.owner, None).await;
        let helper_thread = add_helper_thread(&pool, &b.space, &b.owner, &b.bot).await;
        let helper_a = add_run(&pool, &b.space, &b.owner, &b.bot, &helper_thread, "running", HELPER_TRIGGER, Some(&msg_a)).await;
        let helper_b = add_run(&pool, &b.space, &b.owner, &b.bot, &helper_thread, "running", HELPER_TRIGGER, Some(&msg_b)).await;
        let other_thread = add_helper_thread(&pool, &b.space, &b.owner, &b.bot).await;
        let foreign_msg = add_message(&pool, &other_thread, 1, &b.owner, None).await;

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stopHelper",
            json!({ "botId": b.bot, "messageId": foreign_msg }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(run_status(&pool, &helper_a).await.as_deref(), Some("running"));
        assert_eq!(run_status(&pool, &helper_b).await.as_deref(), Some("running"));

        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stopHelper",
            json!({ "botId": b.bot, "messageId": msg_a }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(run_status(&pool, &helper_a).await.as_deref(), Some("cancelled"));
        assert_eq!(run_status(&pool, &helper_b).await.as_deref(), Some("running"));
    })
    .await;
}

/// One failed reply on a fresh base: the sender's user
/// message, the failed run (trigger `user`), and its
/// newest `run.failed` event with the given payload.
async fn failed_reply(
    pool: &PgPool,
    b: &Base,
    status: &str,
    payload: Value,
) -> (String, String) {
    let failed = add_run(pool, &b.space, &b.owner, &b.bot, &b.thread, status, "user", None).await;
    let msg = add_message(pool, &b.thread, 1, &b.owner, Some(&failed)).await;
    sqlx::query(r#"UPDATE runs SET "sourceMessageId" = $2 WHERE id = $1"#)
        .bind(&failed)
        .bind(&msg)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           VALUES ($1, $2, $3, $4, 1, 'run.failed', $5::jsonb, $6)"#,
    )
    .bind(format!("evt_{}", nonce()))
    .bind(&b.space)
    .bind(&b.thread)
    .bind(&b.bot)
    .bind(payload.to_string())
    .bind(&failed)
    .execute(pool)
    .await
    .unwrap();
    (failed, msg)
}

/// Plan test 5 (success half): the retry makes one run
/// from the failed run's prompt, repoints the source
/// message, writes the meta event and wakes the run;
/// repeats and ten at once answer the same run (Y2-Y7).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retry_success_and_idempotent() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "retryok", "shared").await;
        let (failed, msg) = failed_reply(&pool, &b, "failed", json!({ "retryable": true })).await;
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/retry",
            json!({ "botId": b.bot, "runId": failed }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        let new_run = body["json"]["runId"].as_str().expect("runId").to_owned();
        let row = sqlx::query(
            r#"SELECT "retryOfRunId", "sourceMessageId", trigger, status FROM runs WHERE id = $1"#,
        )
        .bind(&new_run)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row.try_get::<String, _>("retryOfRunId").unwrap(), failed);
        assert_eq!(row.try_get::<String, _>("sourceMessageId").unwrap(), msg);
        assert_eq!(row.try_get::<String, _>("trigger").unwrap(), "user");
        assert_eq!(row.try_get::<String, _>("status").unwrap(), "queued");
        let pointed: Option<String> =
            sqlx::query_scalar(r#"SELECT "runId" FROM messages WHERE id = $1"#)
                .bind(&msg)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(pointed.as_deref(), Some(new_run.as_str()));
        let meta: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM events WHERE "threadId" = $1 AND type = 'thread.meta' AND payload @> '{"retryQueued":true}'::jsonb"#,
        )
        .bind(&b.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(meta, 1);
        let jobs: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM rakazo_jobs WHERE key = $1 AND task = 'run.continue'"#,
        )
        .bind(format!("run:{new_run}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(jobs, 1);

        // A repeat answers the same run.
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/retry",
            json!({ "botId": b.bot, "runId": failed }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "body: {body}");
        assert_eq!(body["json"]["runId"], json!(new_run));

        // Ten at once still make one run. Fresh failed reply.
        let b2 = base(&pool, "retryrace", "shared").await;
        let (failed2, _msg2) = failed_reply(&pool, &b2, "failed", json!({ "retryable": true })).await;
        let app2 = mount(
            &pool,
            vec![("tok-owner", actor(&b2.owner, &b2.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let mut handles = Vec::new();
        for _ in 0..10 {
            let app = app2.clone();
            let space = b2.space.clone();
            let bot = b2.bot.clone();
            let run = failed2.clone();
            handles.push(tokio::spawn(async move {
                post(
                    &app,
                    Some("tok-owner"),
                    &space,
                    "/rpc/threads/retry",
                    json!({ "botId": bot, "runId": run }),
                )
                .await
            }));
        }
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await.expect("retry task"));
        }
        let ids: std::collections::HashSet<String> = results
            .iter()
            .filter(|(status, _)| *status == StatusCode::OK)
            .map(|(_, body)| body["json"]["runId"].as_str().unwrap_or_default().to_owned())
            .collect();
        assert_eq!(ids.len(), 1, "results: {results:?}");
        let made: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM runs WHERE "retryOfRunId" = $1"#,
        )
        .bind(&failed2)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(made, 1);
    })
    .await;
}

/// Plan tests 5 (refusal half) and Y5: another member,
/// a newer message, a busy bot, a non-retryable
/// failure and a completed run all answer the same 409.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retry_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        async fn expect_stale<'a, F>(
            pool: &'a PgPool,
            b: &'a Base,
            token_actor: (&'static str, Actor),
            tag: &str,
            mutate: F,
        ) where
            F: FnOnce(
                &'a PgPool,
                &'a Base,
                String,
                String,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>,
        {
            let (failed, msg) =
                failed_reply(pool, b, "failed", json!({ "retryable": true })).await;
            mutate(pool, b, failed.clone(), msg).await;
            let token = token_actor.0;
            let app = mount(pool, vec![token_actor], Arc::new(FakeSupervisor::new()));
            let (status, body) = post(
                &app,
                Some(token),
                &b.space,
                "/rpc/threads/retry",
                json!({ "botId": b.bot, "runId": failed }),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{tag} body: {body}");
            assert_eq!(
                body["message"], "This reply can no longer be retried.",
                "{tag} body: {body}"
            );
        }

        // Another member tries.
        let b = base(&pool, "retryother", "shared").await;
        expect_stale(
            &pool,
            &b,
            ("tok-member", actor(&b.member, &b.space)),
            "other-member",
            |_, _, _, _| Box::pin(async {}),
        )
        .await;
        // A newer user message supersedes.
        let b = base(&pool, "retrynewer", "shared").await;
        expect_stale(
            &pool,
            &b,
            ("tok-owner", actor(&b.owner, &b.space)),
            "newer-message",
            |pool, b, _failed, _msg| {
                Box::pin(async move {
                    add_message(pool, &b.thread, 2, &b.owner, None).await;
                })
            },
        )
        .await;
        // The bot is busy in the thread.
        let b = base(&pool, "retrybusy", "shared").await;
        expect_stale(
            &pool,
            &b,
            ("tok-owner", actor(&b.owner, &b.space)),
            "busy-bot",
            |pool, b, _failed, msg| {
                Box::pin(async move {
                    add_run(pool, &b.space, &b.owner, &b.bot, &b.thread, "running", "user", Some(&msg)).await;
                })
            },
        )
        .await;
        // The failure event carries no retryable flag.
        let b = base(&pool, "retrynotflag", "shared").await;
        let (failed, _msg) = failed_reply(&pool, &b, "failed", json!({})).await;
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/retry",
            json!({ "botId": b.bot, "runId": failed }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        // A completed run is not retryable.
        let b = base(&pool, "retrydone", "shared").await;
        let (failed, _msg) = failed_reply(&pool, &b, "completed", json!({ "retryable": true })).await;
        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/retry",
            json!({ "botId": b.bot, "runId": failed }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
    })
    .await;
}

/// Plan test 6: retrying in a group whose bot was
/// removed from it answers 409 (Y2/Y5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retry_group_bot_removed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let b = base(&pool, "retrygrp", "shared").await;
        let bot_b = add_bot(&pool, &b.space, &b.member, "beta", "shared").await;
        let group = format!("group_{}", nonce());
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'Group', now(), now())"#,
        )
        .bind(&group)
        .bind(&b.space)
        .bind(&b.owner)
        .execute(&pool)
        .await
        .unwrap();
        for bot in [&b.bot, &bot_b] {
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#,
            )
            .bind(format!("gm_{bot}"))
            .bind(&group)
            .bind(bot)
            .execute(&pool)
            .await
            .unwrap();
        }
        let gthread = add_thread(&pool, &b.space, &b.owner, None, Some(&group)).await;
        let failed = add_run(&pool, &b.space, &b.owner, &b.bot, &gthread, "failed", "user", None).await;
        let msg = add_message(&pool, &gthread, 1, &b.owner, Some(&failed)).await;
        sqlx::query(r#"UPDATE runs SET "sourceMessageId" = $2 WHERE id = $1"#)
            .bind(&failed)
            .bind(&msg)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
               VALUES ($1, $2, $3, $4, 1, 'run.failed', '{"retryable":true}', $5)"#,
        )
        .bind(format!("evt_{}", nonce()))
        .bind(&b.space)
        .bind(&gthread)
        .bind(&b.bot)
        .bind(&failed)
        .execute(&pool)
        .await
        .unwrap();
        // The failed run's bot leaves the group, and a
        // third bot keeps it above the minimum.
        let bot_c = add_bot(&pool, &b.space, &b.member, "gamma", "shared").await;
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#,
        )
        .bind(format!("gm_{bot_c}"))
        .bind(&group)
        .bind(&bot_c)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(r#"DELETE FROM chat_group_members WHERE "botId" = $1"#,)
            .bind(&b.bot)
            .execute(&pool)
            .await
            .unwrap();

        let app = mount(
            &pool,
            vec![("tok-owner", actor(&b.owner, &b.space))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/retry",
            json!({ "groupId": group, "runId": failed }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "body: {body}");
        assert_eq!(body["message"], "This reply can no longer be retried.");
    })
    .await;
}

/// Plan test 7: private chat of another member, former
/// member, other space and signed out (Access).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_stop_retry_access() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // Private bot of the member: the owner may not
        // stop its chat; the member may.
        let b = base(&pool, "access", "private").await;
        // base() made the bot the owner's; re-own it to
        // the member with a member thread.
        let private_bot = add_bot(&pool, &b.space, &b.member, "priv", "private").await;
        let private_thread = {
            let thread = format!("thread_{}", nonce());
            sqlx::query(
                r#"INSERT INTO threads (id, "spaceId", "userId", "memberUserId", "memberBotId", "createdAt")
                   VALUES ($1, $2, $3, $3, $4, now())"#,
            )
            .bind(&thread)
            .bind(&b.space)
            .bind(&b.member)
            .bind(&private_bot)
            .execute(&pool)
            .await
            .unwrap();
            thread
        };
        let _ = b.thread;
        let app = mount(
            &pool,
            vec![
                ("tok-owner", actor(&b.owner, &b.space)),
                ("tok-member", actor(&b.member, &b.space)),
            ],
            Arc::new(FakeSupervisor::new()),
        );
        // The member's private chat has a running run.
        // The owner's stop resolves their own member
        // chat (TS getBot ensures it) and leaves the
        // member's run untouched; the member's stop
        // cancels it.
        let member_msg = add_message(&pool, &private_thread, 1, &b.member, None).await;
        let member_run =
            add_run(&pool, &b.space, &b.member, &private_bot, &private_thread, "running", "user_message", Some(&member_msg)).await;
        let (status, body) = post(
            &app,
            Some("tok-owner"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": private_bot }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "owner on private: {body}");
        assert_eq!(
            run_status(&pool, &member_run).await.as_deref(),
            Some("running"),
            "another member's private run must stand"
        );
        let (status, body) = post(
            &app,
            Some("tok-member"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": private_bot }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "member own private: {body}");
        assert_eq!(run_status(&pool, &member_run).await.as_deref(), Some("cancelled"));

        // Former member: membership row gone.
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&b.space)
            .bind(&b.member)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            Some("tok-member"),
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "former member: {body}");

        // Other space: the actor acts from a second
        // space; the bot is not there.
        let space2 = add_space_default(&pool, &b.org, "access2", false, &b.owner).await;
        add_space_member(&pool, &space2, &b.org, &b.owner, "owner", 0).await;
        let app2 = mount(
            &pool,
            vec![("tok-owner2", actor(&b.owner, &space2))],
            Arc::new(FakeSupervisor::new()),
        );
        let (status, body) = post(
            &app2,
            Some("tok-owner2"),
            &space2,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "other space: {body}");

        // Signed out.
        let (status, body) = post(
            &app,
            None,
            &b.space,
            "/rpc/threads/stop",
            json!({ "botId": b.bot }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out: {body}");
    })
    .await;
}
