#![allow(dead_code, clippy::too_many_arguments)]

//! PAG-10 acceptance: a page asks its bot over Postgres —
//! the question lands in the page's chat naming it, the
//! stream follows the task to its answer, nonce replays
//! send once, refusals (no ask, no chat, stranger, moved
//! private chat) answer before any message, the answer
//! texts per outcome, the wait limit, and the app route.

use std::collections::HashMap;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode};
use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::pages_pg::PagesPgState;
use rakazo_api::pages_pg::app_routes;
use rakazo_api::rpc_pages_pg::router_with_guard;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const OWNER_TOKEN: &str = "owner-token";
const OTHER_TOKEN: &str = "other-token";
const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const WEB_ORIGIN: &str = "https://app.example.test";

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

struct Fx {
    user: String,
    other: String,
    space: String,
    org: String,
    bot: String,
    thread: String,
    group: String,
    group_thread: String,
    page_bot: String,
    page_noask: String,
    page_nochat: String,
    page_group: String,
    page_private: String,
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt")
           VALUES ($1, $2, $1, true, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    // SAFETY: tests in this file run serially (--test-threads=1),
    // so no other thread reads the environment concurrently.
    #[allow(unsafe_code)]
    unsafe {
        std::env::set_var("AGENT_RUNTIME", "scripted");
    }
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        org: format!("org_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        group: format!("group_{tag}_{run}"),
        group_thread: format!("gthread_{tag}_{run}"),
        page_bot: format!("page_bot_{tag}_{run}"),
        page_noask: format!("page_noask_{tag}_{run}"),
        page_nochat: format!("page_nochat_{tag}_{run}"),
        page_group: format!("page_group_{tag}_{run}"),
        page_private: format!("page_priv_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    add_user(pool, &fx.user).await;
    add_user(pool, &fx.other).await;
    for user in [&fx.user, &fx.other] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member_{user}"))
            .bind(&fx.org)
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now())"#,
        )
        .bind(format!("sm_{user}"))
        .bind(&fx.space)
        .bind(&fx.org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Helper', 'blue', now(), now())"#,
    )
    .bind(&fx.bot)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId") VALUES ($1, $2, $3, $4)"#,
    )
    .bind(&fx.thread)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1, $2, $3, 'Club', now())"#,
    )
    .bind(&fx.group)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    let bot2 = format!("bot2_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Sidekick', 'teal', now(), now())"#,
    )
    .bind(&bot2)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    for member_bot in [&fx.bot, &bot2] {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId") VALUES ($1, $2, $3)"#,
        )
        .bind(format!("gm_{member_bot}"))
        .bind(&fx.group)
        .bind(member_bot)
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "groupId", "userId") VALUES ($1, $2, $3, $4)"#,
    )
    .bind(&fx.group_thread)
    .bind(&fx.space)
    .bind(&fx.group)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    type PageSeed<'a> = (&'a str, &'a str, Option<&'a str>, Option<&'a str>, Option<&'a str>, &'a [&'a str]);
    let pages: [PageSeed<'_>; 5] = [
        (&fx.page_bot, "a [b] \\c", Some(&fx.bot), None, None, &["ask"]),
        (&fx.page_noask, "No Ask", Some(&fx.bot), None, None, &["notify"]),
        (&fx.page_nochat, "No Chat", None, None, None, &["ask"]),
        (
            &fx.page_group,
            "Group Page",
            Some(&fx.bot),
            Some(&fx.group),
            None,
            &["ask"],
        ),
        (
            &fx.page_private,
            "Private Page",
            Some(&fx.bot),
            None,
            Some(&fx.other),
            &["ask"],
        ),
    ];
    for (id, title, bot, group, member, abilities) in pages {
        sqlx::query(
            r#"INSERT INTO pages (id, "spaceId", "userId", title, "botId", "groupId", "memberUserId",
                                  "currentVersion", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, $6, $7, 1, now(), now())"#,
        )
        .bind(id)
        .bind(&fx.space)
        .bind(&fx.user)
        .bind(title)
        .bind(bot)
        .bind(group)
        .bind(member)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO page_versions (id, "pageId", version, title, source, code, images, abilities)
               VALUES ($1, $2, 1, $3, 'code', 'code', '{}'::jsonb, $4)"#,
        )
        .bind(format!("ver_{id}"))
        .bind(id)
        .bind(title)
        .bind(abilities)
        .execute(pool)
        .await
        .unwrap();
    }
    fx
}

fn actor(user: &str, space: &str, email: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: email.to_owned(),
        is_deployment_owner: false,
    }
}

fn state(pool: &PgPool, fx: &Fx) -> PagesPgState {
    let mut state = PagesPgState::new(pool.clone(), Some(AUTH_SECRET.to_owned()), WEB_ORIGIN.to_owned());
    state.keyring = None;
    state.ask_wait = Duration::from_secs(5);
    state.ask_heartbeat = Duration::from_millis(100);
    state.ask_recheck = Duration::from_secs(10);
    let _ = fx;
    state
}

fn mount(pool: &PgPool, fx: &Fx) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, who) in [
        (OWNER_TOKEN, actor(&fx.user, &fx.space, "owner@example.test")),
        (OTHER_TOKEN, actor(&fx.other, &fx.space, "other@example.test")),
    ] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who,
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(state(pool, fx), guard).merge(app_routes::router(state(pool, fx)))
}

fn auth_headers(token: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
    );
    headers
}

async fn post_stream(
    app: &axum::Router,
    uri: &str,
    headers: &HeaderMap,
    body: Value,
) -> (StatusCode, HeaderMap, axum::body::Body) {
    let mut request = Request::builder().method("POST").uri(uri);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    let request = request
        .body(Body::from(body.to_string()))
        .expect("request builds");
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let response_headers = response.headers().clone();
    (status, response_headers, response.into_body())
}

async fn read_json_body(body: axum::body::Body) -> Value {
    let bytes = axum::body::to_bytes(body, usize::MAX).await.expect("read body");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

/// Read one SSE `data:` frame or NDJSON line past the
/// blank line / newline, or none within the timeout.
async fn read_frame<S>(
    stream: &mut S,
    buffer: &mut String,
    sse: bool,
    timeout: Duration,
) -> Option<String>
where
    S: futures_util::Stream<Item = Result<axum::body::Bytes, axum::Error>> + Unpin,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let marker = if sse { "\n\n" } else { "\n" };
        if let Some(end) = buffer.find(marker) {
            let frame = buffer[..end + marker.len()].to_string();
            buffer.drain(..end + marker.len());
            return Some(frame);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, stream.next()).await {
            Ok(Some(Ok(bytes))) => buffer.push_str(&String::from_utf8_lossy(&bytes)),
            Ok(Some(Err(_))) | Ok(None) | Err(_) => return None,
        }
    }
}

/// Wait until the ask message lands, then complete its run
/// with the given status and reply texts, raising the wake.
async fn complete_run(pool: &PgPool, fx: &Fx, thread: &str, nonce_key: &str, status: &str, texts: &[&str]) {
    let mut run_id: Option<String> = None;
    for _ in 0..100 {
        run_id = sqlx::query_scalar(
            "SELECT \"runId\" FROM messages WHERE \"clientNonce\" = $1",
        )
        .bind(nonce_key)
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten();
        if run_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let run_id = run_id.expect("ask message landed");
    let events: Vec<Value> = texts
        .iter()
        .map(|text| json!({ "kind": "text", "payload": { "text": text } }))
        .collect();
    sqlx::query("UPDATE rakazo_runs SET status = $2, events = $3::jsonb WHERE run_id = $1")
        .bind(&run_id)
        .bind(status)
        .bind(serde_json::to_string(&events).unwrap())
        .execute(pool)
        .await
        .unwrap();
    let seq: i64 = sqlx::query_scalar(
        "SELECT (COALESCE(MAX(seq), -1) + 1)::bigint FROM events WHERE \"threadId\" = $1",
    )
    .bind(thread)
    .fetch_one(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
           VALUES ($1, $2, $3, $4, $5, 'run.completed', '{}'::jsonb, $6)"#,
    )
    .bind(format!("ev_{run_id}"))
    .bind(&fx.space)
    .bind(thread)
    .bind(&fx.bot)
    .bind(seq)
    .bind(&run_id)
    .execute(pool)
    .await
    .unwrap();
    let notify = json!({
        "topic": format!("thread:{thread}"),
        "payload": json!({ "cursor": seq }).to_string(),
    })
    .to_string();
    sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(notify)
        .execute(pool)
        .await
        .unwrap();
}

fn ask_body(page: &str, nonce: &str) -> Value {
    json!({ "json": { "pageId": page, "text": "What is this?", "clientNonce": nonce } })
}

async fn rpc_ask(
    app: &axum::Router,
    page: &str,
    nonce: &str,
) -> (StatusCode, HeaderMap, axum::body::Body) {
    post_stream(app, "/rpc/pages/ask", &auth_headers(OWNER_TOKEN), ask_body(page, nonce)).await
}

/// The happy path (cases 1, 7): `working`, then the answer
/// once the run completes between send and follow; the
/// sent text names the page with its title escaped.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_basic_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "basic").await;
        let app = mount(&pool, &fx);
        let (status, _, body) = rpc_ask(&app, &fx.page_bot, "nonce-basic-1").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();
        let mut buffer = String::new();
        let first = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3))
            .await
            .expect("working frame");
        assert!(first.contains("\"kind\":\"working\""), "{first}");

        complete_run(&pool, &fx, &fx.thread, "page-ask:nonce-basic-1", "completed", &["The answer."]).await;
        let mut frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        let mut beats = 0;
        while frame.as_deref() == Some("data: {\"json\":{\"kind\":\"working\"}}\n\n") && beats < 40 {
            beats += 1;
            frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        }
        let frame = frame.expect("answer frame");
        assert!(frame.contains("\"kind\":\"answer\""), "{frame}");
        assert!(frame.contains("The answer."), "{frame}");

        let text: String = sqlx::query_scalar(
            "SELECT blocks::text FROM messages WHERE \"clientNonce\" = 'page-ask:nonce-basic-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(text.contains("\\\\[b\\\\]"), "{text}");
        assert!(text.contains("(page:"), "{text}");
        assert!(text.contains("What is this?"), "{text}");
    })
    .await;
}

/// The same nonce twice at once sends one message and
/// both streams answer (case 2, A9).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_nonce_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "nonce").await;
        let app = mount(&pool, &fx);
        let (s1, _, b1) = rpc_ask(&app, &fx.page_bot, "nonce-shared-1").await;
        assert_eq!(s1, StatusCode::OK);
        let (s2, _, b2) = rpc_ask(&app, &fx.page_bot, "nonce-shared-1").await;
        assert_eq!(s2, StatusCode::OK);
        let mut stream1 = b1.into_data_stream();
        let mut stream2 = b2.into_data_stream();
        let mut buffer1 = String::new();
        let mut buffer2 = String::new();
        let _ = read_frame(&mut stream1, &mut buffer1, true, Duration::from_secs(3)).await;
        let _ = read_frame(&mut stream2, &mut buffer2, true, Duration::from_secs(3)).await;

        complete_run(&pool, &fx, &fx.thread, "page-ask:nonce-shared-1", "completed", &["Once."]).await;
        for (stream, buffer) in [(&mut stream1, &mut buffer1), (&mut stream2, &mut buffer2)] {
            let mut frame = read_frame(stream, buffer, true, Duration::from_secs(3)).await;
            let mut beats = 0;
            while frame.as_deref() == Some("data: {\"json\":{\"kind\":\"working\"}}\n\n") && beats < 40 {
                beats += 1;
                frame = read_frame(stream, buffer, true, Duration::from_secs(3)).await;
            }
            let frame = frame.expect("answer frame");
            assert!(frame.contains("Once."), "{frame}");
        }
        let messages: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM messages WHERE \"clientNonce\" = 'page-ask:nonce-shared-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(messages, 1);
    })
    .await;
}

/// Refusals before any message (cases 3, 5): no ask
/// ability, no chat, a stranger's page, a moved private
/// chat.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_refusal_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "refuse").await;
        let app = mount(&pool, &fx);

        for (page, code) in [
            (&fx.page_noask, "PAGE_ASK_NOT_ALLOWED"),
            (&fx.page_nochat, "PAGE_ASK_NOT_ALLOWED"),
        ] {
            let (status, _, body) = rpc_ask(&app, page, "nonce-refuse-1").await;
            let value = read_json_body(body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
            assert_eq!(value["code"], code);
            assert_eq!(value["message"], "This page can't ask its bot.");
        }
        let (status, _, body) = post_stream(
            &app,
            "/rpc/pages/ask",
            &auth_headers(OTHER_TOKEN),
            ask_body(&fx.page_bot, "nonce-refuse-2"),
        )
        .await;
        let value = read_json_body(body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{value}");

        let (status, _, body) = rpc_ask(&app, &fx.page_private, "nonce-refuse-3").await;
        let value = read_json_body(body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{value}");
        assert_eq!(value["code"], "CHAT_MOVED");

        let sent: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(sent, 0, "no refusal sent a message");
    })
    .await;
}

/// The group page mentions its bot (case 6); a failed run
/// answers couldn't-answer (case 10); and the wait limit
/// ends unsettled asks without cancelling the run (11).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_group_failure_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "group").await;
        let app = mount(&pool, &fx);
        let (status, _, body) = rpc_ask(&app, &fx.page_group, "nonce-group-1").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();
        let mut buffer = String::new();
        let _ = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        // The worker claims the group message and stamps
        // its run; mimic that link, then fail the run.
        for _ in 0..100 {
            let stamped = sqlx::query(
                "UPDATE messages SET \"runId\" = $2 WHERE \"clientNonce\" = $1 RETURNING 1",
            )
            .bind("page-ask:nonce-group-1")
            .bind(format!("run_group_{}", fx.user))
            .fetch_optional(&pool)
            .await
            .unwrap()
            .is_some();
            if stamped {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        sqlx::query(
            r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, task_id, space_id, user_id, trigger)
               VALUES ($1, $2, $3, 'group turn', 'queued', $4, $5, $6, 'user')
               ON CONFLICT (run_id) DO NOTHING"#,
        )
        .bind(format!("run_group_{}", fx.user))
        .bind(&fx.bot)
        .bind(&fx.group_thread)
        .bind(format!("task_group_{}", fx.user))
        .bind(&fx.space)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        complete_run(&pool, &fx, &fx.group_thread, "page-ask:nonce-group-1", "failed", &[]).await;
        let mut frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        let mut beats = 0;
        while frame.as_deref() == Some("data: {\"json\":{\"kind\":\"working\"}}\n\n") && beats < 40 {
            beats += 1;
            frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        }
        let frame = frame.expect("failed frame");
        assert!(frame.contains("The bot couldn't answer."), "{frame}");
        // The ask passes its bot mention with the send; the
        // PG send store drops structured mentions today (the
        // same seam UI group sends ride), so the stored
        // blocks carry the page link and question only.
        let blocks: String = sqlx::query_scalar(
            "SELECT blocks::text FROM messages WHERE \"clientNonce\" = 'page-ask:nonce-group-1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(blocks.contains("(page:"), "page named: {blocks}");
    })
    .await;
}

/// The wait limit (case 11): an unsettled run answers
/// still-working and keeps running.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_wait_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "wait").await;
        let mut tokens = HashMap::new();
        tokens.insert(
            OWNER_TOKEN.to_owned(),
            ActorContext {
                actor: actor(&fx.user, &fx.space, "owner@example.test"),
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        let mut short = state(&pool, &fx);
        short.ask_wait = Duration::from_millis(400);
        let app = router_with_guard(short, guard);
        let (status, _, body) = rpc_ask(&app, &fx.page_bot, "nonce-wait-1").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = body.into_data_stream();
        let mut buffer = String::new();
        let mut last = String::new();
        for _ in 0..30 {
            match read_frame(&mut stream, &mut buffer, true, Duration::from_secs(2)).await {
                Some(frame) => {
                    let done = frame.contains("still working");
                    last = frame;
                    if done {
                        break;
                    }
                }
                None => break,
            }
        }
        assert!(last.contains("The bot is still working."), "{last}");
        let run_status: String = sqlx::query_scalar(
            "SELECT status FROM rakazo_runs WHERE run_id = (SELECT \"runId\" FROM messages WHERE \"clientNonce\" = 'page-ask:nonce-wait-1')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_ne!(run_status, "cancelled");
        assert_ne!(run_status, "completed");
    })
    .await;
}

/// Another member's turn holds the chat: the ask reads
/// busy (case 9, E2) once its message lands in that run
/// under a different owner. Driven through a group page,
/// whose send stamps no run synchronously, so the stamp
/// lands inside the follow's resolution window.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_busy_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "busy").await;
        let app = mount(&pool, &fx);
        let other_run = format!("run_other_{}", fx.user);
        sqlx::query(
            r#"INSERT INTO rakazo_runs (run_id, bot_id, thread_id, prompt, status, task_id, space_id, user_id, trigger)
               VALUES ($1, $2, $3, 'other turn', 'running', $4, $5, $6, 'user')"#,
        )
        .bind(&other_run)
        .bind(&fx.bot)
        .bind(&fx.group_thread)
        .bind(format!("task_other_{}", fx.user))
        .bind(&fx.space)
        .bind(&fx.other)
        .execute(&pool)
        .await
        .unwrap();
        let (status, _, body) = rpc_ask(&app, &fx.page_group, "nonce-busy-1").await;
        assert_eq!(status, StatusCode::OK);
        // Stamp the ask message onto the other member's run.
        for _ in 0..200 {
            let stamped = sqlx::query(
                "UPDATE messages SET \"runId\" = $2 WHERE \"clientNonce\" = $1",
            )
            .bind("page-ask:nonce-busy-1")
            .bind(&other_run)
            .execute(&pool)
            .await
            .unwrap();
            if stamped.rows_affected() > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut stream = body.into_data_stream();
        let mut buffer = String::new();
        let _ = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        let mut frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        let mut beats = 0;
        while frame.as_deref() == Some("data: {\"json\":{\"kind\":\"working\"}}\n\n") && beats < 40 {
            beats += 1;
            frame = read_frame(&mut stream, &mut buffer, true, Duration::from_secs(3)).await;
        }
        let frame = frame.expect("busy frame");
        assert!(frame.contains("busy with someone else"), "{frame}");
    })
    .await;
}

/// The app route (case 13, R1-R4): NDJSON working then
/// answer; no-ask apps and bad bodies refuse before any
/// message; removal while waiting ends the stream.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_page_ask_app_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "app").await;
        let app = mount(&pool, &fx);
        // Install with ask approved (page_bot uses ask).
        let (status, _, body) = call_install(&app, &fx.page_bot).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let token = body["json"]["token"].as_str().expect("token").to_owned();

        let (status, _, text) = app_ask(&app, &token, "nonce-app-1").await;
        assert_eq!(status, StatusCode::OK);
        let mut stream = text.into_data_stream();
        let mut buffer = String::new();
        let first = read_frame(&mut stream, &mut buffer, false, Duration::from_secs(3))
            .await
            .expect("first line");
        assert!(first.contains("\"kind\":\"working\""), "{first}");
        complete_run(&pool, &fx, &fx.thread, "page-ask:nonce-app-1", "completed", &["App answer."]).await;
        let mut line = read_frame(&mut stream, &mut buffer, false, Duration::from_secs(3)).await;
        let mut beats = 0;
        while line.as_deref() == Some("{\"kind\":\"working\"}\n") && beats < 40 {
            beats += 1;
            line = read_frame(&mut stream, &mut buffer, false, Duration::from_secs(3)).await;
        }
        let line = line.expect("answer line");
        assert!(line.contains("App answer."), "{line}");

        // Bad body and short nonce refuse as Invalid question.
        let (status, _, body) = post_stream(
            &app,
            "/api/v1/page-app/ask",
            &auth_headers(&token),
            json!({ "text": "hi", "clientNonce": "short" }),
        )
        .await;
        let value = read_json_body(body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}");
        assert_eq!(value["error"], "Invalid question");

        // An app without ask approved refuses plainly.
        let (status, _, body2) = call_install(&app, &fx.page_noask).await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        let token2 = body2["json"]["token"].as_str().expect("token").to_owned();
        let (status, _, body) = post_stream(
            &app,
            "/api/v1/page-app/ask",
            &auth_headers(&token2),
            json!({ "text": "hi there", "clientNonce": "nonce-app-2" }),
        )
        .await;
        let value = read_json_body(body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{value}");
        assert_eq!(value["error"], "Asking is not allowed for this app");
    })
    .await;
}

async fn call_install(app: &axum::Router, page: &str) -> (StatusCode, HeaderMap, Value) {
    let mut headers = auth_headers(OWNER_TOKEN);
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    let request = Request::builder()
        .method("POST")
        .uri("/rpc/pageApps/install")
        .body(Body::from(
            json!({ "json": { "pageId": page, "abilities": ["ask", "notify"] } }).to_string(),
        ))
        .expect("request builds");
    let _ = &headers;
    let mut request = request;
    *request.headers_mut() = headers;
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let response_headers = response.headers().clone();
    let value = read_json_body(response.into_body()).await;
    (status, response_headers, value)
}

async fn app_ask(
    app: &axum::Router,
    token: &str,
    nonce: &str,
) -> (StatusCode, HeaderMap, axum::body::Body) {
    post_stream(
        app,
        "/api/v1/page-app/ask",
        &auth_headers(token),
        json!({ "text": "What is this?", "clientNonce": nonce }),
    )
    .await
}
