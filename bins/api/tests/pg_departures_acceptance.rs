#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-6 gated PG acceptance: leaving and removing
//! people (plan tests 1, 3-10, 12). The orgs PG router
//! is mounted with a static-map guard; each test runs
//! in its own template database copy.

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_orgs_pg::{OrgsPgState, router_with_guard};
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

fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> axum::Router {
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
        OrgsPgState::new(
            pool.clone(),
            "https://example.test".to_string(),
            rakazo_api::auth_routes::AuthMailQueue::from_process(),
            "test-secret".to_string(),
            false,
        ),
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
        .oneshot(
            builder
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
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn add_user(pool: &PgPool, user: &str, name: &str) {
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "emailVerified", timezone, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, true, 'UTC', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(user)
    .bind(name)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn add_space_in(
    pool: &PgPool,
    org: &str,
    tag: &str,
    name: &str,
    is_default: bool,
    created_by: &str,
) -> String {
    let space = format!("space_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&space)
    .bind(org)
    .bind(name)
    .bind(is_default)
    .bind(created_by)
    .execute(pool)
    .await
    .unwrap();
    space
}

async fn add_org(pool: &PgPool, tag: &str) -> String {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#,
    )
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

async fn add_space_member(
    pool: &PgPool,
    space: &str,
    org: &str,
    user: &str,
    role: &str,
    offset_secs: i64,
) {
    let member_id = format!("member_{org}_{user}");
    sqlx::query(r#"DELETE FROM space_members WHERE id = 'default-space-member:' || $1"#)
        .bind(&member_id)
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
    .bind(offset_secs.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn add_bot(pool: &PgPool, space: &str, owner: &str, name: &str) -> String {
    let bot = format!("bot_{name}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, '#101010', 'shared', now(), now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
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
    member_user: Option<&str>,
) -> String {
    let thread = format!("thread_{}", nonce());
    // Member threads carry memberBotId, not botId.
    let (bot_id, member_bot_id) = if member_user.is_some() {
        (None, bot)
    } else {
        (bot, None)
    };
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "groupId", "memberUserId", "memberBotId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(bot_id)
    .bind(group)
    .bind(member_user)
    .bind(member_bot_id)
    .execute(pool)
    .await
    .unwrap();
    thread
}

async fn add_message(
    pool: &PgPool,
    thread: &str,
    seq: i32,
    role: &str,
    bot: Option<&str>,
    author: Option<&str>,
    blocks: Value,
) {
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, now())"#,
    )
    .bind(format!("msg_{}_{seq}", nonce()))
    .bind(thread)
    .bind(seq)
    .bind(role)
    .bind(blocks.to_string())
    .bind(bot)
    .bind(author)
    .execute(pool)
    .await
    .unwrap();
}

async fn add_run(
    pool: &PgPool,
    space: &str,
    user: &str,
    bot: &str,
    thread: &str,
    status: &str,
) -> String {
    let task_id = format!("task_{}", nonce());
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'work', 'running', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    let run_id = format!("run_{}", nonce());
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, 'user_message', now(), now())"#,
    )
    .bind(&run_id)
    .bind(space)
    .bind(bot)
    .bind(thread)
    .bind(&task_id)
    .bind(user)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

async fn scalar(pool: &PgPool, sql: &str) -> Option<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql.to_owned()))
        .fetch_optional(pool)
        .await
        .unwrap()
        .flatten()
}

async fn space_role(pool: &PgPool, space: &str, user: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT role FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space)
    .bind(user)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

/// The refusal matrix (plan test 12): signed out,
/// non-owner caller, removing the owner, removing
/// oneself, an outsider target.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_space_remove_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let member = format!("member_{}", nonce());
        for user in [&owner, &member] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "refuse").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &member, "member").await;
        let space = add_space_in(&pool, &org, "refuse", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &member, "member", 1).await;
        let app = mount(
            &pool,
            vec![
                ("tok-owner", actor(&owner, &space)),
                ("tok-member", actor(&member, &space)),
            ],
        );
        let req_body = |user: &str| json!({"json": {"spaceId": space, "userId": user}});

        let (status, _) = post(&app, None, &space, "/rpc/spaces/members/remove", req_body(&member)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = post(&app, Some("tok-member"), &space, "/rpc/spaces/members/remove", req_body(&owner)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["message"], "Only the space owner can do that", "{body}");

        let (status, body) = post(&app, Some("tok-owner"), &space, "/rpc/spaces/members/remove", req_body(&owner)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["message"], "The space owner cannot be removed", "{body}");

        let (status, _) = post(&app, Some("tok-owner"), &space, "/rpc/spaces/members/remove", req_body("nobody")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body) = post(&app, Some("tok-owner"), &space, "/rpc/spaces/members/remove", req_body(&member)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true, "{body}");
        assert_eq!(space_role(&pool, &space, &member).await, None);
        let audit = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM audit_events WHERE action = 'space.member.removed' AND \"targetId\" = '{member}'"),
        )
        .await;
        assert_eq!(audit.as_deref(), Some("1"));
    })
    .await;
}

/// Organization removal handover (plan test 1): a guest
/// co-owner does not keep the space; the oldest full
/// member becomes owner. And when the remover is the
/// only full member left, they take the space and it is
/// renamed after the departing person.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_removal_handover() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let caller = format!("caller_{}", nonce());
        let departing = format!("departing_{}", nonce());
        let guest_co = format!("guestco_{}", nonce());
        let oldest = format!("oldest_{}", nonce());
        add_user(&pool, &caller, "Caller").await;
        add_user(&pool, &departing, "Departing Person With A Rather Long Name For Renaming").await;
        add_user(&pool, &guest_co, "Guest Co").await;
        add_user(&pool, &oldest, "Oldest").await;
        let org = add_org(&pool, "handover").await;
        add_member_row(&pool, &org, &caller, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        add_member_row(&pool, &org, &guest_co, "guest").await;
        add_member_row(&pool, &org, &oldest, "member").await;
        let space = add_space_in(&pool, &org, "handover", "Main", true, &departing).await;
        add_space_member(&pool, &space, &org, &departing, "owner", 0).await;
        add_space_member(&pool, &space, &org, &guest_co, "owner", 1).await;
        add_space_member(&pool, &space, &org, &oldest, "member", 2).await;
        add_space_member(&pool, &space, &org, &caller, "member", 3).await;

        let app = mount(&pool, vec![("tok", actor(&caller, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/organizations/members/remove",
            json!({"json": {"organizationId": org, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(space_role(&pool, &space, &departing).await, None);
        assert_eq!(space_role(&pool, &space, &oldest).await.as_deref(), Some("owner"));
        assert_eq!(space_role(&pool, &space, &guest_co).await.as_deref(), Some("owner"));
        // The departing person is fully forgotten here.
        let member_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM member WHERE \"userId\" = '{departing}'"),
        )
        .await;
        assert_eq!(member_left.as_deref(), Some("0"));
        let audit = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM audit_events WHERE action = 'organization.member.removed' AND \"targetId\" = '{departing}'"),
        )
        .await;
        assert_eq!(audit.as_deref(), Some("1"));

        // Second space: only a guest remains besides the
        // departing owner; the remover (fallback) takes
        // the space and it is renamed after the departed.
        let departing2 = format!("departing2_{}", nonce());
        add_user(&pool, &departing2, "Second Leaver Of Spaces").await;
        add_member_row(&pool, &org, &departing2, "member").await;
        let space2 = add_space_in(&pool, &org, "handover2", "Old Name", false, &departing2).await;
        add_space_member(&pool, &space2, &org, &departing2, "owner", 10).await;
        add_space_member(&pool, &space2, &org, &guest_co, "member", 11).await;
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/organizations/members/remove",
            json!({"json": {"organizationId": org, "userId": departing2}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(space_role(&pool, &space2, &caller).await.as_deref(), Some("owner"));
        let name = scalar(&pool, &format!("SELECT name FROM spaces WHERE id = '{space2}'")).await;
        assert_eq!(name.as_deref(), Some("Second Leaver Of Spaces"));
    })
    .await;
}

/// Cancellation and continuations (plan test 3): the
/// departing person's running run ends with a
/// `run.cancelled` event and its progress events go;
/// their steering is deleted; a colleague's queued
/// follow-up becomes a run with its wake job.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_departure_cancels_and_continues() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let departing = format!("departing_{}", nonce());
        let colleague = format!("colleague_{}", nonce());
        for user in [&owner, &departing, &colleague] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "cancel").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        add_member_row(&pool, &org, &colleague, "member").await;
        let space = add_space_in(&pool, &org, "cancel", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &departing, "member", 1).await;
        add_space_member(&pool, &space, &org, &colleague, "member", 2).await;

        let bot = add_bot(&pool, &space, &departing, "Workhorse").await;
        let thread = add_thread(&pool, &space, &departing, Some(&bot), None, None).await;
        let run_id = add_run(&pool, &space, &departing, &bot, &thread, "running").await;
        sqlx::query(
            r#"INSERT INTO events (id, "spaceId", "threadId", seq, type, payload, "runId", "botId", "createdAt")
               VALUES ($1, $2, $3, 1, 'thread.progress', '{}'::jsonb, $4, $5, now())"#,
        )
        .bind(format!("event_{}", nonce()))
        .bind(&space)
        .bind(&thread)
        .bind(&run_id)
        .bind(&bot)
        .execute(&pool)
        .await
        .unwrap();
        // The colleague's queued follow-up and the
        // departing person's own.
        let colleague_msg = format!("msg_{}", nonce());
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
               VALUES ($1, $2, 2, 'user', '[{"kind":"text","text":"after you"}]'::jsonb, $3, now())"#,
        )
        .bind(&colleague_msg)
        .bind(&thread)
        .bind(&colleague)
        .execute(&pool)
        .await
        .unwrap();
        let departing_msg = format!("msg_{}", nonce());
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
               VALUES ($1, $2, 3, 'user', '[{"kind":"text","text":"mine too"}]'::jsonb, $3, now())"#,
        )
        .bind(&departing_msg)
        .bind(&thread)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();
        for (user, msg) in [(&colleague, &colleague_msg), (&departing, &departing_msg)] {
            sqlx::query(
                r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "createdAt")
                   VALUES ($1, $2, $3, $4, now())"#,
            )
            .bind(format!("steering_{}", nonce()))
            .bind(msg)
            .bind(&bot)
            .bind(user)
            .execute(&pool)
            .await
            .unwrap();
        }

        let app = mount(&pool, vec![("tok", actor(&owner, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/remove",
            json!({"json": {"spaceId": space, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let run_status = scalar(&pool, &format!("SELECT status FROM runs WHERE id = '{run_id}'")).await;
        assert_eq!(run_status.as_deref(), Some("cancelled"));
        let cancelled_event = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM events WHERE type = 'run.cancelled' AND \"runId\" = '{run_id}'"),
        )
        .await;
        assert_eq!(cancelled_event.as_deref(), Some("1"));
        let progress_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM events WHERE type = 'thread.progress' AND \"runId\" = '{run_id}'"),
        )
        .await;
        assert_eq!(progress_left.as_deref(), Some("0"));
        let departing_steering = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM steering_messages WHERE \"userId\" = '{departing}'"),
        )
        .await;
        assert_eq!(departing_steering.as_deref(), Some("0"));
        // The colleague's follow-up now runs under a run
        // queued by the departure.
        let claimed = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM steering_messages WHERE \"userId\" = '{colleague}' AND \"runId\" IS NOT NULL"),
        )
        .await;
        assert_eq!(claimed.as_deref(), Some("1"));
        let continuation = scalar(
            &pool,
            &format!("SELECT t.prompt FROM runs r JOIN tasks t ON t.id = r.\"taskId\" WHERE r.\"userId\" = '{colleague}' AND r.status = 'queued'"),
        )
        .await;
        assert_eq!(
            continuation.as_deref(),
            Some("Respond to the user's steering context."),
            "{continuation:?}"
        );
        let wake = scalar(
            &pool,
            "SELECT count(*)::text FROM rakazo_jobs WHERE task = 'run.continue'",
        )
        .await;
        assert_eq!(wake.as_deref(), Some("1"));
    })
    .await;
}

/// Sections and reassignment (plan tests 4 and 5):
/// same-named sections merge with their bots and
/// groups; the rest move after the owner's last;
/// bots, private-chat threads and groups change hands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_departure_sections_and_reassign() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let departing = format!("departing_{}", nonce());
        for user in [&owner, &departing] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "sections").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        let space = add_space_in(&pool, &org, "sections", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &departing, "member", 1).await;

        let kept_section = format!("section_{}", nonce());
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "updatedAt")
               VALUES ($1, $2, $3, 'Work', 5, now())"#,
        )
        .bind(&kept_section)
        .bind(&space)
        .bind(&owner)
        .execute(&pool)
        .await
        .unwrap();
        let moving_named = format!("section_{}", nonce());
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "updatedAt")
               VALUES ($1, $2, $3, 'Work', 0, now())"#,
        )
        .bind(&moving_named)
        .bind(&space)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();
        let moving_other = format!("section_{}", nonce());
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "updatedAt")
               VALUES ($1, $2, $3, 'Play', 1, now())"#,
        )
        .bind(&moving_other)
        .bind(&space)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();

        let bot = add_bot(&pool, &space, &departing, "Grouped").await;
        sqlx::query(r#"UPDATE bots SET "sectionId" = $2 WHERE id = $1"#)
            .bind(&bot)
            .bind(&moving_named)
            .execute(&pool)
            .await
            .unwrap();
        let group = format!("group_{}", nonce());
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "sectionId", "updatedAt")
               VALUES ($1, $2, $3, 'Team', $4, now())"#,
        )
        .bind(&group)
        .bind(&space)
        .bind(&departing)
        .bind(&moving_named)
        .execute(&pool)
        .await
        .unwrap();
        let private_thread = add_thread(&pool, &space, &departing, Some(&bot), None, None).await;
        let member_thread =
            add_thread(&pool, &space, &departing, Some(&bot), None, Some(&owner)).await;

        let app = mount(&pool, vec![("tok", actor(&owner, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/remove",
            json!({"json": {"spaceId": space, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let bot_section = scalar(&pool, &format!("SELECT \"sectionId\" FROM bots WHERE id = '{bot}'")).await;
        assert_eq!(bot_section.as_deref(), Some(kept_section.as_str()));
        let bot_owner = scalar(&pool, &format!("SELECT \"userId\" FROM bots WHERE id = '{bot}'")).await;
        assert_eq!(bot_owner.as_deref(), Some(owner.as_str()));
        let group_section = scalar(&pool, &format!("SELECT \"sectionId\" FROM chat_groups WHERE id = '{group}'")).await;
        assert_eq!(group_section.as_deref(), Some(kept_section.as_str()));
        let merged_gone = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM bot_sections WHERE id = '{moving_named}'"),
        )
        .await;
        assert_eq!(merged_gone.as_deref(), Some("0"));
        let moved_position = scalar(
            &pool,
            &format!("SELECT position::text FROM bot_sections WHERE id = '{moving_other}'"),
        )
        .await;
        assert_eq!(moved_position.as_deref(), Some("6"));
        let private_owner = scalar(&pool, &format!("SELECT \"userId\" FROM threads WHERE id = '{private_thread}'")).await;
        assert_eq!(private_owner.as_deref(), Some(owner.as_str()));
        let member_owner = scalar(&pool, &format!("SELECT \"userId\" FROM threads WHERE id = '{member_thread}'")).await;
        assert_eq!(member_owner.as_deref(), Some(departing.as_str()));
    })
    .await;
}

async fn add_computer(
    pool: &PgPool,
    space: &str,
    user: &str,
    scope: &str,
    scope_key: &str,
    member_bot: Option<&str>,
) -> String {
    let computer = format!("computer_{}", nonce());
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, "providerRef", scope, "scopeKey", "homeKey", "memberBotId", "updatedAt")
           VALUES ($1, $2, $3, 'docker', 'ref-x', $4, $5, $6, $7, now())"#,
    )
    .bind(&computer)
    .bind(space)
    .bind(user)
    .bind(scope)
    .bind(scope_key)
    .bind(format!("home_{computer}"))
    .bind(member_bot.map(str::to_owned))
    .execute(pool)
    .await
    .unwrap();
    computer
}

/// Computers (plan test 6): a member computer retires
/// with a cleanup job, the team computer transfers,
/// and a held screen's lease ends and its row goes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_departure_computers() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let departing = format!("departing_{}", nonce());
        for user in [&owner, &departing] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "computers").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        let space = add_space_in(&pool, &org, "computers", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &departing, "member", 1).await;

        let member_bot = add_bot(&pool, &space, &departing, "MemberBot").await;
        let member_scope = format!("member:{departing}");
        let member_computer =
            add_computer(&pool, &space, &departing, "member", &member_scope, Some(&member_bot)).await;
        let team_key = format!("team:{space}:{departing}");
        let team_computer = add_computer(&pool, &space, &departing, "team", &team_key, None).await;
        let held = add_computer(&pool, &space, &owner, "team", "team-held", None).await;
        sqlx::query(
            r#"UPDATE computers SET "controlHolder" = 'user', "controlLeaseId" = 'lease-1',
                "controlUserId" = $2, "controlLeaseExpiresAt" = now() + interval '1 hour'
              WHERE id = $1"#,
        )
        .bind(&held)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();

        let app = mount(&pool, vec![("tok", actor(&owner, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/remove",
            json!({"json": {"spaceId": space, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Retired then deleted by the after-effect; its
        // backup job was cancelled with the deletion.
        let member_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM computers WHERE id = '{member_computer}'"),
        )
        .await;
        assert_eq!(member_left.as_deref(), Some("0"));
        // The team computer changed hands under a fresh key.
        let team_owner = scalar(&pool, &format!("SELECT \"userId\" FROM computers WHERE id = '{team_computer}'")).await;
        assert_eq!(team_owner.as_deref(), Some(owner.as_str()));
        let team_scope = scalar(&pool, &format!("SELECT \"scopeKey\" FROM computers WHERE id = '{team_computer}'")).await;
        assert_eq!(team_scope.as_deref(), Some(format!("transferred:{team_computer}").as_str()));
        // The held computer's row is gone in the after-effect.
        let held_left = scalar(&pool, &format!("SELECT count(*)::text FROM computers WHERE id = '{held}'")).await;
        assert_eq!(held_left.as_deref(), Some("0"));
    })
    .await;
}

/// Routines (plan test 7): private-chat routines stop
/// and stay the departed person's; the rest pass to
/// the owner paused with watch state cleared.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_departure_routines() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let departing = format!("departing_{}", nonce());
        for user in [&owner, &departing] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "routines").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        let space = add_space_in(&pool, &org, "routines", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &departing, "member", 1).await;
        let bot = add_bot(&pool, &space, &departing, "Scheduler").await;
        let thread = add_thread(&pool, &space, &departing, Some(&bot), None, None).await;

        let add_routine = |member: Option<&str>, in_chat: bool| {
            let id = format!("routine_{}", nonce());
            let pool = pool.clone();
            let space = space.clone();
            let bot = bot.clone();
            let thread = thread.clone();
            let departing = departing.clone();
            let member = member.map(str::to_owned);
            async move {
                sqlx::query(
                    r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "threadId", name, prompt, crons, timezone, active, "inChat", "memberUserId", "nextRunAt", "watchState", "accountFailures", "resumeOnRestore", "updatedAt")
                       VALUES ($1, $2, $3, $4, $5, 'R', 'do', ARRAY['0 9 * * *']::text[], 'UTC', true, $6, $7, now() + interval '1 day', '{"k":1}'::jsonb, 3, true, now())"#,
                )
                .bind(&id)
                .bind(&space)
                .bind(&bot)
                .bind(&departing)
                .bind(&thread)
                .bind(in_chat)
                .bind(&member)
                .execute(&pool)
                .await
                .unwrap();
                id
            }
        };
        let private_routine = add_routine(Some(departing.as_str()), false).await;
        let shared_routine = add_routine(None, true).await;

        let app = mount(&pool, vec![("tok", actor(&owner, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/remove",
            json!({"json": {"spaceId": space, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        async fn routine_row(pool: &PgPool, id: &str) -> sqlx::postgres::PgRow {
            sqlx::query(
                r#"SELECT "userId", active, "nextRunAt", "watchState", "accountFailures", "resumeOnRestore", "memberUserId" FROM routines WHERE id = $1"#,
            )
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
        }
        let private = routine_row(&pool, &private_routine).await;
        assert_eq!(private.get::<String, _>("userId").as_str(), departing.as_str());
        assert!(!private.get::<bool, _>("active"));
        let shared = routine_row(&pool, &shared_routine).await;
        assert_eq!(shared.get::<String, _>("userId").as_str(), owner.as_str());
        assert!(!shared.get::<bool, _>("active"));
        assert!(shared.get::<Option<serde_json::Value>, _>("watchState").is_none());
        assert_eq!(shared.get::<i32, _>("accountFailures"), 0);
        assert!(!shared.get::<bool, _>("resumeOnRestore"));
    })
    .await;
}

/// The delete traps (plan test 8): bot links to the
/// departing person's servers go while a shared server
/// rehomes to the fallback space; the person's own
/// credentials are gone outright.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_departure_deletes_and_rehome() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let departing = format!("departing_{}", nonce());
        for user in [&owner, &departing] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "deletes").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &departing, "member").await;
        let home = add_space_in(&pool, &org, "deletes_home", "Home", true, &owner).await;
        let space = add_space_in(&pool, &org, "deletes", "Main", false, &owner).await;
        add_space_member(&pool, &home, &org, &departing, "member", 0).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 1).await;
        add_space_member(&pool, &space, &org, &departing, "member", 2).await;

        let add_server = |slug: &str, server_space: &str| {
            let id = format!("server_{slug}_{}", nonce());
            let pool = pool.clone();
            let user = departing.clone();
            let slug = slug.to_owned();
            let server_space = server_space.to_owned();
            async move {
                sqlx::query(
                    r#"INSERT INTO mcp_servers (id, slug, name, transport, "userId", "spaceId", "organizationId", "allSpaces", "updatedAt")
                       VALUES ($1, $2, $2, 'http', $3, $4, NULL, false, now())"#,
                )
                .bind(&id)
                .bind(&slug)
                .bind(&user)
                .bind(&server_space)
                .execute(&pool)
                .await
                .unwrap();
                id
            }
        };
        // A shared server homed here, available at home.
        let shared_server = add_server("shared-tool", &space).await;
        sqlx::query(
            r#"INSERT INTO mcp_server_spaces ("serverId", "spaceId", "userId") VALUES ($1, $2, $3)"#,
        )
        .bind(&shared_server)
        .bind(&home)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();
        // A server whose slug the fallback already holds
        // for the same person: not rehomed, then deleted.
        let blocked_server = add_server("taken-tool", &space).await;
        sqlx::query(
            r#"INSERT INTO mcp_server_spaces ("serverId", "spaceId", "userId") VALUES ($1, $2, $3)"#,
        )
        .bind(&blocked_server)
        .bind(&home)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();
        add_server("taken-tool", &home).await;
        // A capability install homed here.
        let install = format!("install_{}", nonce());
        sqlx::query(
            r#"INSERT INTO capability_installs (id, kind, name, source, "userId", "spaceId", "organizationId", "allSpaces")
               VALUES ($1, 'plugin', 'Plug', 'catalog', $2, $3, NULL, false)"#,
        )
        .bind(&install)
        .bind(&departing)
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO capability_install_spaces ("installId", "spaceId", "userId") VALUES ($1, $2, $3)"#,
        )
        .bind(&install)
        .bind(&home)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();

        // The trap: rows linking others' bots to the
        // departing person's servers, and their secret.
        let owner_bot = add_bot(&pool, &space, &owner, "Linked").await;
        sqlx::query(
            r#"INSERT INTO bot_mcp_servers (id, "spaceId", "botId", "serverId", "userId", "updatedAt")
               VALUES ($1, $2, $3, $4, $5, now())"#,
        )
        .bind(format!("botserver_{}", nonce()))
        .bind(&space)
        .bind(&owner_bot)
        .bind(&shared_server)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO bot_secrets (id, "spaceId", "botId", "userId", name, origin, auth, ciphertext, "updatedAt")
               VALUES ($1, $2, $3, $4, 'TOKEN', 'user', '{}'::jsonb, 'x', now())"#,
        )
        .bind(format!("botsecret_{}", nonce()))
        .bind(&space)
        .bind(&owner_bot)
        .bind(&departing)
        .execute(&pool)
        .await
        .unwrap();

        let app = mount(&pool, vec![("tok", actor(&owner, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/remove",
            json!({"json": {"spaceId": space, "userId": departing}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let shared_home = scalar(&pool, &format!("SELECT \"spaceId\" FROM mcp_servers WHERE id = '{shared_server}'")).await;
        assert_eq!(shared_home.as_deref(), Some(home.as_str()));
        let blocked_left = scalar(&pool, &format!("SELECT count(*)::text FROM mcp_servers WHERE id = '{blocked_server}'")).await;
        assert_eq!(blocked_left.as_deref(), Some("0"));
        let install_home = scalar(&pool, &format!("SELECT \"spaceId\" FROM capability_installs WHERE id = '{install}'")).await;
        assert_eq!(install_home.as_deref(), Some(home.as_str()));
        let links_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM bot_mcp_servers WHERE \"serverId\" = '{shared_server}'"),
        )
        .await;
        assert_eq!(links_left.as_deref(), Some("0"));
        let secrets_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM bot_secrets WHERE \"userId\" = '{departing}'"),
        )
        .await;
        assert_eq!(secrets_left.as_deref(), Some("0"));
    })
    .await;
}

/// Leaving the last space (plan test 9): 404, but the
/// departure stands and the audit row exists.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_leave_last_space_404() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let owner = format!("owner_{}", nonce());
        let leaver = format!("leaver_{}", nonce());
        for user in [&owner, &leaver] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "leave").await;
        add_member_row(&pool, &org, &owner, "owner").await;
        add_member_row(&pool, &org, &leaver, "member").await;
        let space = add_space_in(&pool, &org, "leave", "Main", true, &owner).await;
        add_space_member(&pool, &space, &org, &owner, "owner", 0).await;
        add_space_member(&pool, &space, &org, &leaver, "member", 1).await;

        let app = mount(&pool, vec![("tok", actor(&leaver, &space))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &space,
            "/rpc/spaces/members/leave",
            json!({"json": {"spaceId": space}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "Resource not found", "{body}");
        assert_eq!(space_role(&pool, &space, &leaver).await, None);
        let audit = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM audit_events WHERE action = 'space.member.left' AND \"actorId\" = '{leaver}'"),
        )
        .await;
        assert_eq!(audit.as_deref(), Some("1"));
    })
    .await;
}

/// Organization removal forgets a guest (plan test 10):
/// memberships in two spaces of the organization go,
/// the member row is forgotten, the audit row stands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_removal_forgets_guest() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let caller = format!("caller_{}", nonce());
        let guest = format!("guest_{}", nonce());
        for user in [&caller, &guest] {
            add_user(&pool, user, "Person").await;
        }
        let org = add_org(&pool, "forget").await;
        add_member_row(&pool, &org, &caller, "owner").await;
        add_member_row(&pool, &org, &guest, "guest").await;
        let first = add_space_in(&pool, &org, "forget1", "One", true, &caller).await;
        let second = add_space_in(&pool, &org, "forget2", "Two", false, &caller).await;
        add_space_member(&pool, &first, &org, &caller, "owner", 0).await;
        add_space_member(&pool, &second, &org, &caller, "owner", 1).await;
        add_space_member(&pool, &first, &org, &guest, "member", 2).await;
        add_space_member(&pool, &second, &org, &guest, "member", 3).await;

        let app = mount(&pool, vec![("tok", actor(&caller, &first))]);
        let (status, body) = post(
            &app,
            Some("tok"),
            &first,
            "/rpc/organizations/members/remove",
            json!({"json": {"organizationId": org, "userId": guest}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(space_role(&pool, &first, &guest).await, None);
        assert_eq!(space_role(&pool, &second, &guest).await, None);
        let member_left = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM member WHERE \"userId\" = '{guest}'"),
        )
        .await;
        assert_eq!(member_left.as_deref(), Some("0"));
        let audit = scalar(
            &pool,
            &format!("SELECT count(*)::text FROM audit_events WHERE action = 'organization.member.removed' AND \"targetId\" = '{guest}'"),
        )
        .await;
        assert_eq!(audit.as_deref(), Some("1"));
    })
    .await;
}
