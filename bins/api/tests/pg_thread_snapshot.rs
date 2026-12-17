#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-31 gated PG acceptance: threads/head, threads/get
//! (snapshot with live projection) and
//! threads/exportMarkdown over Postgres (plan tests
//! 1-10). The router is mounted with a static-map guard;
//! each test runs in its own template database copy.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_computer2::{ComputerSupervisor, FakeSupervisor};
use rakazo_api::rpc_thread_reads_pg::{ThreadReadsPgState, router_with_guard};
use rakazo_contracts::ids::Actor;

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
    supervisor: Arc<dyn ComputerSupervisor>,
    storage: LocalArtifactStorage,
    actors: Vec<(&str, Actor)>,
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
    let _ = (supervisor, storage);
    router_with_guard(ThreadReadsPgState::new(pool.clone()), guard)
}

async fn post(
    app: &axum::Router,
    token: &str,
    space: &str,
    path: &str,
    body: Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("x-rakazo-space-id", space)
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (
        status,
        serde_json::from_slice(&bytes).expect("body is JSON"),
    )
}

fn temp_storage(tag: &str) -> LocalArtifactStorage {
    let root: PathBuf = std::env::temp_dir().join(format!("rakazo-snap-{tag}-{}", nonce()));
    std::fs::create_dir_all(&root).unwrap();
    LocalArtifactStorage::new(root)
}

struct Fixture {
    space: String,
    org: String,
    user: String,
    other_user: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, 'User', $2, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn base(pool: &PgPool, tag: &str) -> Fixture {
    let run = nonce();
    let user = format!("user-{tag}-{run}");
    let other_user = format!("other-{tag}-{run}");
    add_user(pool, &user).await;
    add_user(pool, &other_user).await;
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
    for (index, member) in [&user, &other_user].iter().enumerate() {
        let member_id = format!("member-{org}-{member}");
        sqlx::query(
            r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'member', now())"#,
        )
        .bind(&member_id)
        .bind(&org)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
            .bind(&member_id)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now() + ($5 || ' seconds')::interval)"#,
        )
        .bind(format!("spacemember-{tag}-{index}-{run}"))
        .bind(&space)
        .bind(&org)
        .bind(member)
        .bind(index.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    Fixture {
        space,
        org,
        user,
        other_user,
    }
}

#[allow(clippy::too_many_arguments)]
async fn add_bot(
    pool: &PgPool,
    fx: &Fixture,
    tag: &str,
    name: &str,
    mode: &str,
    computer: Option<&str>,
    archived: bool,
) -> String {
    let bot = format!("bot-{tag}-{name}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "computerId", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'blue', $5, $6, $7::timestamp, now(), now())"#,
    )
    .bind(&bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(name)
    .bind(mode)
    .bind(computer)
    .bind(if archived {
        Some("2026-01-01 00:00:00")
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    bot
}

async fn add_thread(pool: &PgPool, fx: &Fixture, tag: &str, bot: &str) -> String {
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(bot)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_member_thread(
    pool: &PgPool,
    fx: &Fixture,
    tag: &str,
    bot: &str,
    member_user: &str,
) -> String {
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(bot)
    .bind(member_user)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_group(
    pool: &PgPool,
    fx: &Fixture,
    tag: &str,
    bots: &[String],
) -> (String, String) {
    let group = format!("group-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1, $2, $3, 'Team', now())"#,
    )
    .bind(&group)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    let thread = format!("thread-{tag}-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&group)
    .execute(pool)
    .await
    .unwrap();
    for (index, bot) in bots.iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
               VALUES ($1, $2, $3, now() + ($4 || ' seconds')::interval)"#,
        )
        .bind(format!("member-{group}-{index}"))
        .bind(&group)
        .bind(bot)
        .bind(index.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    (group, thread)
}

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
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "runId", "botId", "authorUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, now())"#,
    )
    .bind(&id)
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(run_id)
    .bind(bot)
    .bind(if role == "user" {
        Some(fx.user.as_str())
    } else {
        None
    })
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn add_event(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    bot: &str,
    seq: i32,
    ty: &str,
    payload: Value,
    run_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt")
           VALUES ('evt-' || gen_random_uuid(), $1, $2, $3, $4, $5, $6::jsonb, $7, now())"#,
    )
    .bind(&fx.space)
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

#[allow(clippy::too_many_arguments)]
async fn add_run(
    pool: &PgPool,
    fx: &Fixture,
    thread: &str,
    bot: &str,
    user: &str,
    status: &str,
    trigger: &str,
    source_message_id: Option<&str>,
    error: Option<&str>,
) -> String {
    let run_id = format!("run-{}", nonce());
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
             "modelProvider", "modelId", "thinkingLevel", "sourceMessageId", error, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'test', 'test-model', 'medium', $9, $10, now(), now())"#,
    )
    .bind(&run_id)
    .bind(&fx.space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(user)
    .bind(status)
    .bind(trigger)
    .bind(source_message_id)
    .bind(error)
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
    .bind(bot)
    .bind(thread)
    .bind(status)
    .bind(&task_id)
    .bind(&fx.space)
    .bind(user)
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

fn target_body(target: Value) -> Value {
    json!({"json": target})
}

fn mount_owner(pool: &PgPool, fx: &Fixture, tag: &str) -> axum::Router {
    let fake = Arc::new(FakeSupervisor::new());
    let supervisor: Arc<dyn ComputerSupervisor> = fake;
    mount(
        pool,
        supervisor,
        temp_storage(tag),
        vec![("tok-owner", actor(&fx.user, &fx.space))],
    )
}

/// Plan test 1 (B1, B6): a bot chat snapshot — thread,
/// cursor at the newest event seq, the newest page
/// ascending, no run, no computer without one linked;
/// head answers the same cursor.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_snapshot_and_head() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "bot").await;
        let bot = add_bot(&pool, &fx, "bot", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "bot", &bot).await;
        add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"hi"}]),
        )
        .await;
        add_message(
            &pool,
            &fx,
            &thread,
            2,
            "bot",
            Some(&bot),
            None,
            json!([{"kind":"text","text":"hello"}]),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            3,
            "thread.meta",
            json!({"unrelated": true}),
            None,
        )
        .await;

        let app = mount_owner(&pool, &fx, "bot");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let snap = &body["json"];
        assert_eq!(snap["threadId"], thread, "{snap}");
        assert_eq!(snap["botId"], bot, "{snap}");
        assert!(snap.get("groupId").is_none(), "{snap}");
        assert_eq!(snap["cursor"], 3, "{snap}");
        assert_eq!(snap["run"], Value::Null, "{snap}");
        assert_eq!(snap["activeRuns"].as_array().unwrap().len(), 0, "{snap}");
        // No linked computer: the default stopped status.
        assert_eq!(snap["computer"]["botId"], bot, "{snap}");
        assert_eq!(snap["computer"]["state"], "stopped", "{snap}");
        assert_eq!(snap["computer"]["mode"], "team", "{snap}");
        let messages = snap["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 2, "{snap}");
        assert_eq!(messages[0]["seq"], 1);
        assert_eq!(messages[1]["seq"], 2);
        assert_eq!(snap["olderCursor"], Value::Null, "{snap}");

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/head",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["threadId"], thread, "{body}");
        assert_eq!(body["json"]["cursor"], 3, "{body}");
    })
    .await;
}

/// Plan test 2 (B6): an empty chat answers cursor -1 and
/// no messages.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_empty_thread_cursor() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "empty").await;
        let bot = add_bot(&pool, &fx, "empty", "Quiet", "shared", None, false).await;
        let _thread = add_thread(&pool, &fx, "empty", &bot).await;

        let app = mount_owner(&pool, &fx, "empty");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["cursor"], -1, "{body}");
        assert_eq!(body["json"]["messages"].as_array().unwrap().len(), 0, "{body}");

        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/head",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["cursor"], -1, "{body}");
    })
    .await;
}

/// Plan test 3 (B2, V2): the live projection — progress
/// flushes to text at a sentence end with the tool step
/// after it, then new progress continues as progress.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_live_projection_progress() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "live").await;
        let bot = add_bot(&pool, &fx, "live", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "live", &bot).await;
        add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"hi"}]),
        )
        .await;
        let run = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "running",
            "user",
            None,
            None,
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            10,
            "thread.progress",
            json!({"text": "Working on it."}),
            Some(&run),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            11,
            "agent.tool.called",
            json!({"name": "web_search"}),
            Some(&run),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            12,
            "thread.progress",
            json!({"delta": " Still thinking"}),
            Some(&run),
        )
        .await;

        let app = mount_owner(&pool, &fx, "live");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let snap = &body["json"];
        assert_eq!(snap["run"]["id"], run, "{snap}");
        let messages = snap["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "{snap}");
        let live = &messages[1];
        assert!(live["id"].as_str().unwrap().starts_with("progress:"), "{live}");
        let blocks = live["blocks"].as_array().unwrap();
        assert_eq!(blocks.len(), 3, "{live}");
        assert_eq!(blocks[0]["kind"], "text", "{live}");
        assert_eq!(blocks[0]["text"], "Working on it.", "{live}");
        assert_eq!(blocks[1]["kind"], "steps", "{live}");
        assert_eq!(blocks[1]["steps"][0]["label"], "Web search", "{live}");
        assert_eq!(blocks[1]["steps"][0]["count"], 1, "{live}");
        assert_eq!(blocks[2]["kind"], "progress", "{live}");
        assert_eq!(blocks[2]["text"], " Still thinking", "{live}");
    })
    .await;
}

/// Plan test 4 (V3): subagent chips — a completed payload
/// reads completed, a running one on a live parent stays
/// running, and one whose run is no longer running
/// settles failed with result "stopped" (TS-corrected
/// sketch: the settle pass does not complete chips).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_live_subagents_settle() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "subs").await;
        let bot = add_bot(&pool, &fx, "subs", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "subs", &bot).await;
        add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"hi"}]),
        )
        .await;
        let parent = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "running",
            "user",
            None,
            None,
        )
        .await;
        let leased = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "leased",
            "user",
            None,
            None,
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            20,
            "thread.subagent",
            json!({"agentId": "a-done", "name": "Scout", "task": "look", "status": "completed", "result": "found"}),
            Some(&parent),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            21,
            "thread.subagent",
            json!({"agentId": "a-live", "name": "Runner", "task": "look", "status": "running", "progress": "half"}),
            Some(&parent),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            22,
            "thread.subagent",
            json!({"agentId": "a-stale", "name": "Old", "task": "look", "status": "running"}),
            Some(&leased),
        )
        .await;

        let app = mount_owner(&pool, &fx, "subs");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let snap = &body["json"];
        let by_agent = |agent: &str| {
            snap["messages"]
                .as_array()
                .unwrap()
                .iter()
                .find(|m| m["id"] == format!("subagent:{agent}"))
                .unwrap_or_else(|| panic!("chip {agent} in {snap}"))["blocks"][0]
                .clone()
        };
        assert_eq!(by_agent("a-done")["status"], "completed", "{snap}");
        assert_eq!(by_agent("a-live")["status"], "running", "{snap}");
        let stale = by_agent("a-stale");
        assert_eq!(stale["status"], "failed", "{snap}");
        assert_eq!(stale["result"], "stopped", "{snap}");
    })
    .await;
}

/// Plan test 5 (B3): a waiting run's stored question wins
/// over an older failure; without it the failed run's
/// clamped error answers. (The distilled-question helper
/// the plan cites no longer exists in TS; the waiting
/// run's error passes through verbatim.)
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_failed_ask_priority() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "ask").await;
        let bot = add_bot(&pool, &fx, "ask", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "ask", &bot).await;
        let failed = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "failed",
            "user",
            None,
            Some("Boom happened."),
        )
        .await;
        let waiting = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "waiting_input",
            "user",
            None,
            Some("Which file?"),
        )
        .await;

        let app = mount_owner(&pool, &fx, "ask");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["id"], waiting, "{body}");
        assert_eq!(body["json"]["run"]["error"], "Which file?", "{body}");

        // Without the waiting run, the failure surfaces.
        sqlx::query(r#"DELETE FROM runs WHERE id = $1"#)
            .bind(&waiting)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["id"], failed, "{body}");
        assert_eq!(body["json"]["run"]["error"], "Boom happened.", "{body}");
    })
    .await;
}

/// Plan test 6 (B4): a group snapshot — the latest failed
/// terminal answers as run even with a sibling active,
/// whose bot has left the member list; member statuses
/// come from the active runs.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_group_snapshot() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "group").await;
        let b1 = add_bot(&pool, &fx, "group", "B1", "shared", None, false).await;
        let b2 = add_bot(&pool, &fx, "group", "B2", "shared", None, false).await;
        let b3 = add_bot(&pool, &fx, "group", "B3", "shared", None, false).await;
        let (group, thread) = add_group(&pool, &fx, "group", &[b1.clone(), b2.clone(), b3.clone()])
            .await;

        let failed = add_run(
            &pool,
            &fx,
            &thread,
            &b1,
            &fx.user,
            "failed",
            "user",
            None,
            Some("Group boom."),
        )
        .await;
        let active = add_run(
            &pool,
            &fx,
            &thread,
            &b3,
            &fx.user,
            "running",
            "user",
            None,
            None,
        )
        .await;
        // b3 leaves the member list by archiving.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&b3)
            .execute(&pool)
            .await
            .unwrap();

        let app = mount_owner(&pool, &fx, "group");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"groupId": group})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let snap = &body["json"];
        assert_eq!(snap["groupId"], group, "{snap}");
        assert_eq!(snap["groupName"], "Team", "{snap}");
        assert_eq!(snap["run"]["id"], failed, "{snap}");
        assert_eq!(snap["run"]["error"], "Group boom.", "{snap}");
        let active_runs = snap["activeRuns"].as_array().unwrap();
        assert_eq!(active_runs.len(), 1, "{snap}");
        assert_eq!(active_runs[0]["id"], active, "{snap}");
        assert_eq!(active_runs[0]["botId"], b3, "{snap}");
        let member_ids: Vec<&str> = snap["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["botId"].as_str().unwrap())
            .collect();
        assert_eq!(member_ids, vec![b1.as_str(), b2.as_str()], "{snap}");
        let b1_status = snap["members"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["botId"] == b1)
            .unwrap()["status"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(b1_status, "idle", "{snap}");
    })
    .await;
}

/// Plan test 7 (B3 retryable): the newest run.failed
/// event's retryable flag governs; a busy bot or another
/// viewer loses the marker.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_retryable_marker() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "retry").await;
        let bot = add_bot(&pool, &fx, "retry", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "retry", &bot).await;
        let source = add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"hi"}]),
        )
        .await;
        let failed = add_run(
            &pool,
            &fx,
            &thread,
            &bot,
            &fx.user,
            "failed",
            "user",
            Some(&source),
            Some("boom"),
        )
        .await;
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            5,
            "run.failed",
            json!({"error": "boom", "retryable": true}),
            Some(&failed),
        )
        .await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("retry"),
            vec![
                ("tok-owner", actor(&fx.user, &fx.space)),
                ("tok-other", actor(&fx.other_user, &fx.space)),
            ],
        );
        let get = |app: &axum::Router, token: &'static str| {
            let app = app.clone();
            let bot = bot.clone();
            let space = fx.space.clone();
            async move {
                post(
                    &app,
                    token,
                    &space,
                    "/rpc/threads/get",
                    target_body(json!({"botId": bot})),
                )
                .await
            }
        };

        let (status, body) = get(&app, "tok-owner").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["id"], failed, "{body}");
        assert_eq!(body["json"]["run"]["retryable"], true, "{body}");

        // A newer non-retryable failure event governs.
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            6,
            "run.failed",
            json!({"error": "boom", "retryable": false}),
            Some(&failed),
        )
        .await;
        let (status, body) = get(&app, "tok-owner").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["retryable"], Value::Null, "{body}");

        // The flag flips back on, but another viewer never sees it.
        add_event(
            &pool,
            &fx,
            &thread,
            &bot,
            7,
            "run.failed",
            json!({"error": "boom", "retryable": true}),
            Some(&failed),
        )
        .await;
        let (status, body) = get(&app, "tok-other").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["retryable"], Value::Null, "{body}");
        let (status, body) = get(&app, "tok-owner").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["run"]["retryable"], true, "{body}");
    })
    .await;
}

/// Plan test 8 (M2): the fail clamp — short verbatim, 300
/// verbatim, 5000 cut to 300 units plus the ellipsis.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_fail_text_clamp() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "clamp").await;
        let bot = add_bot(&pool, &fx, "clamp", "Ada", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "clamp", &bot).await;
        let app = mount_owner(&pool, &fx, "clamp");

        for text in ["short".to_owned(), "x".repeat(300), "y".repeat(5000)] {
            let text = &text;
            let run = add_run(
                &pool,
                &fx,
                &thread,
                &bot,
                &fx.user,
                "failed",
                "user",
                None,
                Some(text),
            )
            .await;
            let (status, body) = post(
                &app,
                "tok-owner",
                &fx.space,
                "/rpc/threads/get",
                target_body(json!({"botId": bot})),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["json"]["run"]["id"], run, "{body}");
            let shown: &str = body["json"]["run"]["error"].as_str().unwrap();
            if text.len() == 5000 {
                assert_eq!(shown.encode_utf16().count(), 301, "{body}");
                assert!(shown.ends_with('…'), "{body}");
            } else {
                assert_eq!(shown, *text, "{body}");
            }
        }
    })
    .await;
}

/// Plan test 9 (X1-X6): the export — sender lines, times,
/// kept and omitted blocks, the filename slug, and the
/// too-long refusal at 20001 messages.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_markdown() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "export").await;
        let bot = add_bot(&pool, &fx, "export", "Ada Lovelace!", "shared", None, false).await;
        let thread = add_thread(&pool, &fx, "export", &bot).await;
        add_message(
            &pool,
            &fx,
            &thread,
            1,
            "user",
            None,
            None,
            json!([{"kind":"text","text":"**Hello** bot"}]),
        )
        .await;
        add_message(
            &pool,
            &fx,
            &thread,
            2,
            "bot",
            Some(&bot),
            None,
            json!([
                {"kind":"text","text":"Hi there"},
                {"kind":"file","artifactId":"a1","mimeType":"text/plain","name":"notes.txt","size":3},
                {"kind":"progress","text":"thinking aloud"}
            ]),
        )
        .await;
        add_message(
            &pool,
            &fx,
            &thread,
            3,
            "bot",
            Some(&bot),
            None,
            json!([{"kind":"delivery","text":"only prompt"}]),
        )
        .await;
        add_message(
            &pool,
            &fx,
            &thread,
            4,
            "bot",
            Some(&bot),
            None,
            json!([{
                "kind":"ask","text":"Pick one?","status":"answered","answer":"b",
                "actions":[
                    {"id":"a","label":"Alpha"},
                    {"id":"b","label":"Beta"}
                ]
            }]),
        )
        .await;

        let app = mount_owner(&pool, &fx, "export");
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/exportMarkdown",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let file = &body["json"];
        assert_eq!(file["fileName"], "ada-lovelace-chat.md", "{file}");
        let md = file["markdown"].as_str().unwrap();
        assert!(md.starts_with("# Ada Lovelace!\n"), "{md}");
        assert!(md.contains("**Hello** bot"), "{md}");
        assert!(md.contains("Hi there"), "{md}");
        assert!(md.contains("- notes.txt"), "{md}");
        assert!(!md.contains("thinking aloud"), "{md}");
        assert!(!md.contains("only prompt"), "{md}");
        assert!(md.contains("Pick one?"), "{md}");
        assert!(md.contains("- [x] B. Beta"), "{md}");
        assert!(md.contains("- [ ] A. Alpha"), "{md}");

        // Over the message cap: the 422 refusal, before reading.
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "createdAt")
               SELECT 'bulk2-' || g, $1, 100 + g, 'bot', '[]'::jsonb, now() FROM generate_series(1, 19997) g"#,
        )
        .bind(&thread)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/exportMarkdown",
            target_body(json!({"botId": bot})),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(body.to_string().contains("too long to export"), "{body}");
    })
    .await;
}

/// Plan test 10 (Access): outsider 404 and signed-out 401
/// on all three; an archived bot still opens by get/head
/// through the archived-inclusive resolution (head takes
/// the same target resolution without the flag: 404).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_snapshot_access() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = base(&pool, "access").await;
        let bot = add_bot(&pool, &fx, "access", "Ada", "shared", None, false).await;
        let archived = add_bot(&pool, &fx, "access", "Gone", "shared", None, true).await;
        let _thread = add_thread(&pool, &fx, "access", &bot).await;
        let _athread = add_thread(&pool, &fx, "access", &archived).await;

        let fake = Arc::new(FakeSupervisor::new());
        let supervisor: Arc<dyn ComputerSupervisor> = fake;
        let app = mount(
            &pool,
            supervisor,
            temp_storage("access"),
            vec![
                ("tok-owner", actor(&fx.user, &fx.space)),
                (
                    "tok-outsider",
                    actor(&fx.other_user, "space-elsewhere"),
                ),
            ],
        );
        for path in [
            "/rpc/threads/get",
            "/rpc/threads/head",
            "/rpc/threads/exportMarkdown",
        ] {
            let (status, _body) = post(
                &app,
                "tok-outsider",
                "space-elsewhere",
                path,
                target_body(json!({"botId": bot})),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
            let (status, _body) = post(
                &app,
                "bogus-token",
                &fx.space,
                path,
                target_body(json!({"botId": bot})),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }

        // Archived bot: get opens (includeArchived), head 404s.
        let (status, body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/get",
            target_body(json!({"botId": archived})),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _body) = post(
            &app,
            "tok-owner",
            &fx.space,
            "/rpc/threads/head",
            target_body(json!({"botId": archived})),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}
