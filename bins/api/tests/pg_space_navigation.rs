#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-8 gated PG acceptance: spaces/list navigation
//! (memberships, flags, content, sections, channels,
//! firstBotDue, avatarFiles) and the bot avatar picture
//! route over Postgres (plan tests 1-9). The BTS router
//! is mounted with a static-map guard; the picture route
//! reads a real PG session; each test runs in its own
//! template database copy.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::auth_store_pg::PgAuthStore;
use rakazo_api::bot_avatar_files;
use rakazo_api::rpc_bts;
use rakazo_api::store_pg::PgStore;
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

async fn mount(pool: &PgPool, actors: Vec<(&str, Actor)>) -> (axum::Router, AuthStore) {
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
    let auth = AuthStore::new_in_memory()
        .with_pg_backend(Arc::new(PgAuthStore::new(pool.clone())));
    let app = rpc_bts::router_with_guard_pg(std::sync::Arc::new(PgStore::new(pool.clone())), guard)
        .merge(bot_avatar_files::mount(
            Some(pool.clone()),
            Arc::new(auth.clone()),
        ));
    (app, auth)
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

async fn get_raw(
    app: &axum::Router,
    path: &str,
    bearer: Option<&str>,
    if_none_match: Option<&str>,
) -> (StatusCode, Vec<u8>, axum::http::HeaderMap) {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    if let Some(tag) = if_none_match {
        builder = builder.header("if-none-match", tag);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::empty()).expect("request builds"))
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body")
        .to_vec();
    (status, bytes, headers)
}

/// Present a PG session token the way a client with a
/// configured server secret does (signed bearer).
fn signed(token: &str) -> String {
    match std::env::var("BETTER_AUTH_SECRET") {
        Ok(secret) if !secret.is_empty() => rakazo_auth::sign_session_token(token, &secret),
        _ => token.to_owned(),
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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

/// One organization with one space; returns (org, space).
/// The space_members trigger may seed a default row; the
/// caller deletes it before adding explicit memberships.
async fn add_org_space(
    pool: &PgPool,
    tag: &str,
    name: &str,
    is_default: bool,
    created_by: &str,
) -> (String, String) {
    let run = nonce();
    let org = format!("org_{tag}_{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $2, $3, now())"#,
    )
    .bind(&org)
    .bind(format!("slug-{tag}-{run}"))
    .bind("Org")
    .execute(pool)
    .await
    .unwrap();
    let space = add_space_in(pool, &org, tag, name, is_default, created_by).await;
    (org, space)
}

/// A space inside an existing organization (memberships
/// must name the space's own organization).
async fn add_space_in(
    pool: &PgPool,
    org: &str,
    tag: &str,
    name: &str,
    is_default: bool,
    created_by: &str,
) -> String {
    let run = nonce();
    let space = format!("space_{tag}_{run}");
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

async fn add_member_row(pool: &PgPool, org: &str, user: &str, role: &str) -> String {
    let member_id = format!("member-{org}-{user}");
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())
           ON CONFLICT ("organizationId", "userId") DO NOTHING"#,
    )
    .bind(&member_id)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
    member_id
}

/// Explicit space membership at a createdAt offset (seconds
/// from now); removes the trigger's default-space row for
/// the member first so the written role sticks.
async fn add_space_member(
    pool: &PgPool,
    space: &str,
    org: &str,
    user: &str,
    role: &str,
    offset_secs: i64,
) {
    let member_id = format!("member-{org}-{user}");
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
    .bind(format!("spacemember-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(offset_secs.to_string())
    .execute(pool)
    .await
    .unwrap();
}

async fn add_bot(
    pool: &PgPool,
    space: &str,
    owner: &str,
    name: &str,
    color: &str,
    archived: bool,
) -> String {
    let bot = format!("bot_{name}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'shared', $6::timestamp, now(), now())"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(color)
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

async fn add_bot_thread(pool: &PgPool, space: &str, user: &str, bot: &str) -> String {
    let thread = format!("thread-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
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
    .bind(format!("msg-{}-{seq}", nonce()))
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

async fn add_group(pool: &PgPool, space: &str, user: &str, name: &str, bots: &[String]) -> (String, String) {
    let group = format!("group-{}", nonce());
    sqlx::query(
        r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&group)
    .bind(space)
    .bind(user)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    let thread = format!("thread-{}", nonce());
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(&thread)
    .bind(space)
    .bind(user)
    .bind(&group)
    .execute(pool)
    .await
    .unwrap();
    for (index, bot) in bots.iter().enumerate() {
        sqlx::query(
            r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
               VALUES ($1, $2, $3, now() + ($4 || ' seconds')::interval)"#,
        )
        .bind(format!("gmember-{group}-{index}"))
        .bind(&group)
        .bind(bot)
        .bind(index.to_string())
        .execute(pool)
        .await
        .unwrap();
    }
    (group, thread)
}

async fn add_section(pool: &PgPool, space: &str, user: &str, name: &str, position: i32) -> String {
    let section = format!("section-{}", nonce());
    sqlx::query(
        r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "updatedAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(&section)
    .bind(space)
    .bind(user)
    .bind(name)
    .bind(position)
    .execute(pool)
    .await
    .unwrap();
    section
}

fn keys_of(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .expect("object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

/// A person in a home organization (two spaces), a guest
/// space in a second organization, and a plain membership
/// in a third: only home + guest spaces list, in order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_memberships() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-nav-{}", nonce());
        add_user(&pool, &user).await;
        let (org1, home) = add_org_space(&pool, "home", "Home", true, &user).await;
        add_member_row(&pool, &org1, &user, "owner").await;
        add_space_member(&pool, &home, &org1, &user, "owner", 0).await;
        let second = add_space_in(&pool, &org1, "second", "Second", false, &user).await;
        add_space_member(&pool, &second, &org1, &user, "member", 10).await;
        let (org2, guest_space) = add_org_space(&pool, "guest", "GuestOrg", false, &user).await;
        add_member_row(&pool, &org2, &user, "guest").await;
        add_space_member(&pool, &guest_space, &org2, &user, "member", 20).await;
        let (org3, foreign) = add_org_space(&pool, "foreign", "Foreign", false, &user).await;
        add_member_row(&pool, &org3, &user, "member").await;
        add_space_member(&pool, &foreign, &org3, &user, "member", 30).await;

        let (app, _auth) = mount(&pool, vec![("tok", actor(&user, &home))]).await;
        let (status, body) = post(&app, "tok", &home, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let nav = &body["json"];
        let ids: Vec<&str> = nav["spaces"]
            .as_array()
            .expect("spaces array")
            .iter()
            .map(|space| space["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![home.as_str(), second.as_str(), guest_space.as_str()], "{nav}");
        assert_eq!(nav["current"]["id"], home, "{nav}");
    })
    .await;
}

/// The exact answer shape for one space: current keys,
/// entry keys, short bot fields, short group fields, a
/// section and a channel with preview and sender.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_exact_answer() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-exact-{}", nonce());
        let other = format!("other-exact-{}", nonce());
        add_user(&pool, &user).await;
        add_user(&pool, &other).await;
        let (org, space) = add_org_space(&pool, "exact", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_member_row(&pool, &org, &other, "member").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        add_space_member(&pool, &space, &org, &other, "member", 1).await;

        let private_bot = add_bot(&pool, &space, &user, "Priv", "#111111", false).await;
        let private_thread = add_bot_thread(&pool, &space, &user, &private_bot).await;
        add_message(
            &pool,
            &private_thread,
            1,
            "bot",
            Some(&private_bot),
            None,
            json!([{"kind":"text","text":"private preview"}]),
        )
        .await;
        let shared_bot = add_bot(&pool, &space, &other, "Shared", "#222222", false).await;
        add_bot_thread(&pool, &space, &user, &shared_bot).await;
        let (group_id, group_thread) = add_group(&pool, &space, &user, "Team", &[private_bot.clone(), shared_bot.clone()]).await;
        add_message(
            &pool,
            &group_thread,
            1,
            "bot",
            Some(&private_bot),
            None,
            json!([{"kind":"text","text":"group preview"}]),
        )
        .await;
        let section = add_section(&pool, &space, &user, "Work", 2).await;

        // A channel: live bot, thread with a message, a
        // bot sender message for automatedSenders.
        let channel_bot = add_bot(&pool, &space, &user, "ChanBot", "#333333", false).await;
        let channel_thread = format!("thread-{}", nonce());
        let conversation = format!("conversation-{}", nonce());
        sqlx::query(
            r#"INSERT INTO external_conversations (id, provider, "workspaceId", "externalKey", "conversationId", "displayName", "participantNames", "spaceId", "botId", "userId", "updatedAt")
               VALUES ($1, 'slack', 'ws1', 'key1', 'conv1', 'General', ARRAY['Ada','Ben'], $2, $3, $4, now())"#,
        )
        .bind(&conversation)
        .bind(&space)
        .bind(&channel_bot)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "externalConversationId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(&channel_thread)
        .bind(&space)
        .bind(&user)
        .bind(&conversation)
        .execute(&pool)
        .await
        .unwrap();
        add_message(
            &pool,
            &channel_thread,
            1,
            "user",
            None,
            Some(&user),
            json!([{"kind":"text","text":"channel preview"}]),
        )
        .await;
        sqlx::query(
            r#"INSERT INTO external_messages (id, "externalConversationId", "providerEventId", "senderId", "senderName", "senderIsBot", content, "createdAt", "updatedAt")
               VALUES ($1, $2, 'ev1', 'bot-sender-1', 'Relay', true, 'hi', now(), now())"#,
        )
        .bind(format!("extmsg-{}", nonce()))
        .bind(&conversation)
        .execute(&pool)
        .await
        .unwrap();

        let (app, _auth) = mount(&pool, vec![("tok", actor(&user, &space))]).await;
        let (status, body) = post(&app, "tok", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let nav = &body["json"];
        assert_eq!(
            keys_of(&nav["current"]),
            vec!["botSections", "bots", "externalConversations", "groups", "id", "name"],
            "{nav}"
        );
        assert_eq!(nav["current"]["name"], "Main", "{nav}");
        assert_eq!(nav["current"]["botSections"][0]["id"], section, "{nav}");
        assert_eq!(nav["current"]["botSections"][0]["name"], "Work", "{nav}");

        let entry = &nav["spaces"][0];
        assert_eq!(
            keys_of(entry),
            vec![
                "botCount", "botSections", "bots", "canDelete", "canRename", "externalConversations",
                "groups", "hasContent", "hasGuests", "id", "isDefault", "name", "shared",
            ],
            "{entry}"
        );
        // Short bot form: exactly the TS pick, title "".
        let short_bot = entry["bots"]
            .as_array()
            .expect("bots")
            .iter()
            .find(|bot| bot["id"] == private_bot)
            .expect("private bot listed");
        assert_eq!(
            keys_of(short_bot),
            vec![
                "avatarSet", "color", "conversationMode", "id", "name", "notifyOnFinish", "parentBotId",
                "pinned", "preview", "runErrorId", "sectionId", "snoozedUntil", "spaceId", "status",
                "threadStatus", "title", "unread", "updatedAt",
            ],
            "{short_bot}"
        );
        assert_eq!(short_bot["title"], "", "{short_bot}");
        assert_eq!(short_bot["preview"], "private preview", "{short_bot}");
        // Full bot form in current carries the Bot fields.
        let full_bot = nav["current"]["bots"]
            .as_array()
            .expect("current bots")
            .iter()
            .find(|bot| bot["id"] == private_bot)
            .expect("private bot in current");
        assert!(full_bot.get("instructions").is_some(), "{full_bot}");
        assert!(full_bot.get("threadId").is_some(), "{full_bot}");
        // Short group form: exactly the TS pick.
        let short_group = entry["groups"]
            .as_array()
            .expect("groups")
            .iter()
            .find(|group| group["id"].as_str() == Some(group_id.as_str()))
            .expect("group listed");
        assert_eq!(
            keys_of(short_group),
            vec![
                "id", "members", "name", "pinned", "preview", "sectionId", "snoozedUntil", "spaceId",
                "unread", "updatedAt",
            ],
            "{short_group}"
        );
        assert_eq!(short_group["members"].as_array().expect("members").len(), 2, "{short_group}");
        // Full group form in current adds threadId etc.
        let full_group = nav["current"]["groups"]
            .as_array()
            .expect("current groups")
            .iter()
            .find(|group| group["id"].as_str() == Some(group_id.as_str()))
            .expect("group in current");
        assert!(full_group.get("threadId").is_some(), "{full_group}");
        assert!(full_group.get("createdAt").is_some(), "{full_group}");
        // Channel.
        let channel = &entry["externalConversations"][0];
        assert_eq!(channel["id"], conversation, "{channel}");
        assert_eq!(channel["threadId"], channel_thread, "{channel}");
        assert_eq!(channel["preview"], "channel preview", "{channel}");
        assert_eq!(channel["unread"], false, "{channel}");
        assert_eq!(channel["automatedSenders"][0]["id"], "bot-sender-1", "{channel}");
        assert_eq!(channel["automatedSenders"][0]["name"], "Relay", "{channel}");
    })
    .await;
}

/// Flags (N6): owner vs member, default space, one-entry
/// list, deletion begun 1 minute and 6 minutes ago.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_flags() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-flags-{}", nonce());
        let member = format!("member-flags-{}", nonce());
        add_user(&pool, &user).await;
        add_user(&pool, &member).await;
        let (org, space) = add_org_space(&pool, "flags", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_member_row(&pool, &org, &member, "member").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        add_space_member(&pool, &space, &org, &member, "member", 1).await;
        let second = add_space_in(&pool, &org, "flags2", "Second", false, &user).await;
        add_space_member(&pool, &second, &org, &user, "owner", 2).await;
        add_space_member(&pool, &second, &org, &member, "member", 3).await;
        // A guest member makes hasGuests true on Main.
        let guest = format!("guest-flags-{}", nonce());
        add_user(&pool, &guest).await;
        add_member_row(&pool, &org, &guest, "guest").await;
        add_space_member(&pool, &space, &org, &guest, "member", 4).await;
        // Deletion begun 1 minute ago on Second.
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() - interval '1 minute' WHERE id = $1"#)
            .bind(&second)
            .execute(&pool)
            .await
            .unwrap();

        let (app, _auth) = mount(
            &pool,
            vec![
                ("tok-owner", actor(&user, &space)),
                ("tok-member", actor(&member, &space)),
            ],
        )
        .await;
        let (status, body) = post(&app, "tok-owner", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let nav = &body["json"];
        let main = &nav["spaces"][0];
        assert_eq!(main["id"], space, "{nav}");
        assert_eq!(main["isDefault"], true, "{main}");
        assert_eq!(main["canRename"], true, "{main}");
        assert_eq!(main["canDelete"], false, "{main}"); // default space
        assert_eq!(main["shared"], true, "{main}");
        assert_eq!(main["hasGuests"], true, "{main}");
        let second_entry = &nav["spaces"][1];
        assert_eq!(second_entry["id"], second, "{nav}");
        assert_eq!(second_entry["canRename"], false, "{second_entry}"); // deleting
        assert_eq!(second_entry["canDelete"], false, "{second_entry}"); // 1 minute < 5

        // Six minutes: the claim is stale, deletion allowed.
        sqlx::query(r#"UPDATE spaces SET "deletingAt" = now() - interval '6 minutes' WHERE id = $1"#)
            .bind(&second)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(&app, "tok-owner", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["spaces"][1]["canDelete"], true, "{body}");

        // A plain member can neither rename nor delete.
        let (status, body) = post(&app, "tok-member", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let member_nav = &body["json"];
        assert_eq!(member_nav["spaces"][0]["isDefault"], false, "{member_nav}");
        assert_eq!(member_nav["spaces"][0]["canRename"], false, "{member_nav}");
        assert_eq!(member_nav["spaces"][0]["canDelete"], false, "{member_nav}");
        assert_eq!(member_nav["spaces"][0]["hasGuests"], true, "{member_nav}");
    })
    .await;
}

/// Content (N6): archived bot only, archived group only,
/// deleted bot only, nothing; botCount counts archived.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_content() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-content-{}", nonce());
        add_user(&pool, &user).await;
        let (org, space) = add_org_space(&pool, "content", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;

        let (app, _auth) = mount(&pool, vec![("tok", actor(&user, &space))]).await;
        async fn first_entry(app: &axum::Router, space: &str) -> Value {
            let (status, body) =
                post(app, "tok", space, "/rpc/spaces/list", json!({"json": null})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["json"]["spaces"][0].clone()
        }

        // Nothing.
        let entry = first_entry(&app, &space).await;
        assert_eq!(entry["hasContent"], false, "{entry}");
        assert_eq!(entry["botCount"], 0, "{entry}");

        // Only an archived bot.
        let bot = add_bot(&pool, &space, &user, "Gone", "#444444", true).await;
        let entry = first_entry(&app, &space).await;
        assert_eq!(entry["hasContent"], true, "{entry}");
        assert_eq!(entry["botCount"], 1, "{entry}");
        assert_eq!(entry["bots"].as_array().expect("bots").len(), 0, "{entry}");

        // Only an archived group (fresh space via second
        // membership in the same org).
        let second = add_space_in(&pool, &org, "content2", "Second", false, &user).await;
        add_space_member(&pool, &second, &org, &user, "member", 5).await;
        let bot_a = add_bot(&pool, &second, &user, "Alpha", "#101010", false).await;
        let bot_b = add_bot(&pool, &second, &user, "Beta", "#202020", false).await;
        let (group, _thread) = add_group(&pool, &second, &user, "Old", &[bot_a, bot_b]).await;
        sqlx::query(r#"UPDATE chat_groups SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&group)
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(&app, "tok", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let second_entry = &body["json"]["spaces"][1];
        assert_eq!(second_entry["id"], second, "{body}");
        assert_eq!(second_entry["hasContent"], true, "{second_entry}");

        // Only a deleted bot (third space).
        let third = add_space_in(&pool, &org, "content3", "Third", false, &user).await;
        add_space_member(&pool, &third, &org, &user, "member", 6).await;
        sqlx::query(
            r#"INSERT INTO bot_deletions (id, "spaceId", name, "deletedByUserId", "memoriesPreserved")
               VALUES ($1, $2, 'Old', $3, false)"#,
        )
        .bind(format!("deletion-{}", nonce()))
        .bind(&third)
        .bind(&user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(&app, "tok", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let third_entry = &body["json"]["spaces"][2];
        assert_eq!(third_entry["id"], third, "{body}");
        assert_eq!(third_entry["hasContent"], true, "{third_entry}");
        let _ = bot;
    })
    .await;
}

/// First bot due (N8): new person true; own bot elsewhere
/// false; invited space with bots listed false; handed-over
/// creator space does not count.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_first_bot() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-first-{}", nonce());
        add_user(&pool, &user).await;
        let (org, space) = add_org_space(&pool, "first", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        let (app, _auth) = mount(&pool, vec![("tok", actor(&user, &space))]).await;

        async fn due(app: &axum::Router, space: &str) -> bool {
            let (status, body) =
                post(app, "tok", space, "/rpc/spaces/list", json!({"json": null})).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["json"]["firstBotDue"].as_bool().expect("firstBotDue bool")
        }
        assert!(due(&app, &space).await);

        // A bot in a space the person created and still
        // belongs to (not listed: another organization).
        let (_org2, own_other) = add_org_space(&pool, "first2", "OwnOther", false, &user).await;
        add_member_row(&pool, &_org2, &user, "owner").await;
        add_space_member(&pool, &own_other, &_org2, &user, "owner", 1).await;
        let bot = add_bot(&pool, &own_other, &user, "Mine", "#555555", false).await;
        add_bot_thread(&pool, &own_other, &user, &bot).await;
        assert!(!due(&app, &space).await);

        // Handed over: no longer a member, so it stops
        // counting and the person is new again. The listed
        // spaces are still empty.
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&own_other)
            .bind(&user)
            .execute(&pool)
            .await
            .unwrap();
        assert!(due(&app, &space).await);

        // Invited to a space with bots, that space listed:
        // content in sight, not due.
        let inviter = format!("inviter-first-{}", nonce());
        add_user(&pool, &inviter).await;
        let (org3, invited) = add_org_space(&pool, "first3", "Invited", false, &inviter).await;
        add_member_row(&pool, &org3, &user, "guest").await;
        add_space_member(&pool, &invited, &org3, &user, "member", 2).await;
        let bot = add_bot(&pool, &invited, &inviter, "Theirs", "#666666", false).await;
        add_bot_thread(&pool, &invited, &user, &bot).await;
        assert!(!due(&app, &space).await);
    })
    .await;
}

const PICTURE: &str = "data:image/png;base64,iVBORw0KGgo=";
const PICTURE_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n";

fn picture_version(color: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(color.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect::<String>()[..32].to_owned()
}

/// avatarFiles (N9/N10): picture colors become file URLs
/// everywhere in the roster except paused spaces; color
/// names stay; the fetched address serves the same bytes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_avatar_files() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-ava-{}", nonce());
        add_user(&pool, &user).await;
        let (org, space) = add_org_space(&pool, "ava", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        let pic_bot = add_bot(&pool, &space, &user, "Pic", PICTURE, false).await;
        add_bot_thread(&pool, &space, &user, &pic_bot).await;
        let color_bot = add_bot(&pool, &space, &user, "Plain", "#abcdef", false).await;
        add_bot_thread(&pool, &space, &user, &color_bot).await;
        let (group, _gt) = add_group(&pool, &space, &user, "Team", &[pic_bot.clone(), color_bot.clone()]).await;

        let paused = add_space_in(&pool, &org, "ava2", "Paused", false, &user).await;
        add_space_member(&pool, &paused, &org, &user, "member", 1).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&paused)
            .execute(&pool)
            .await
            .unwrap();
        let paused_bot = add_bot(&pool, &paused, &user, "Held", PICTURE, false).await;
        add_bot_thread(&pool, &paused, &user, &paused_bot).await;

        let (app, auth) = mount(&pool, vec![("tok", actor(&user, &space))]).await;
        let (status, body) = post(
            &app,
            "tok",
            &space,
            "/rpc/spaces/list",
            json!({"json": {"avatarFiles": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let nav = &body["json"];
        let version = picture_version(PICTURE);
        let expected = format!("/api/v1/bot-avatars/{space}/{pic_bot}/{version}");
        let current_bot = nav["current"]["bots"]
            .as_array()
            .expect("current bots")
            .iter()
            .find(|bot| bot["id"] == pic_bot)
            .expect("pic bot current");
        assert_eq!(current_bot["color"], expected, "{current_bot}");
        let plain = nav["current"]["bots"]
            .as_array()
            .expect("current bots")
            .iter()
            .find(|bot| bot["id"] == color_bot)
            .expect("plain bot current");
        assert_eq!(plain["color"], "#abcdef", "{plain}");
        let member = nav["current"]["groups"][0]["members"]
            .as_array()
            .expect("members")
            .iter()
            .find(|m| m["botId"] == pic_bot)
            .expect("pic member");
        assert_eq!(member["color"], expected, "{member}");
        // Paused space keeps the stored text.
        let paused_entry = nav["spaces"]
            .as_array()
            .expect("spaces")
            .iter()
            .find(|s| s["id"] == paused)
            .expect("paused entry");
        assert_eq!(paused_entry["bots"][0]["color"], PICTURE, "{paused_entry}");
        let _ = group;

        // Fetch the address with a real session.
        let (token, _session) = auth
            .create_session_for_user(&user, now_unix())
            .await
            .expect("session creates");
        let (status, bytes, headers) = get_raw(&app, &expected, Some(&signed(&token)), None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, PICTURE_BYTES);
        assert_eq!(
            headers.get("content-type").and_then(|v| v.to_str().ok()),
            Some("image/png")
        );
        assert_eq!(
            headers.get("etag").and_then(|v| v.to_str().ok()),
            Some(format!("\"{version}\"").as_str())
        );
        assert_eq!(
            headers.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("private, no-cache")
        );
    })
    .await;
}

/// The picture route matrix (P1-P4): signed out, member
/// of another space, former member, paused space, wrong
/// version after a change, matching validators.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_avatar_route_matrix() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-pic-{}", nonce());
        let outsider = format!("outsider-pic-{}", nonce());
        add_user(&pool, &user).await;
        add_user(&pool, &outsider).await;
        let (org, space) = add_org_space(&pool, "pic", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        let pic_bot = add_bot(&pool, &space, &user, "Pic", PICTURE, false).await;
        add_bot_thread(&pool, &space, &user, &pic_bot).await;

        let (app, auth) = mount(&pool, vec![("tok", actor(&user, &space))]).await;
        let (token, _) = auth
            .create_session_for_user(&user, now_unix())
            .await
            .expect("session creates");
        let version = picture_version(PICTURE);
        let url = format!("/api/v1/bot-avatars/{space}/{pic_bot}/{version}");

        // Signed out: 401, no body, no-store, challenge.
        let (status, bytes, headers) = get_raw(&app, &url, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(bytes.is_empty(), "{bytes:?}");
        assert_eq!(headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));
        let challenge = headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        assert!(challenge.starts_with("Bearer "), "{challenge}");
        assert!(challenge.contains("\"rakazo\""), "{challenge}");

        // A signed-in non-member of this space: 404.
        let (out_token, _) = auth
            .create_session_for_user(&outsider, now_unix())
            .await
            .expect("outsider session creates");
        let (status, bytes, headers) = get_raw(&app, &url, Some(&signed(&out_token)), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(bytes.is_empty(), "{bytes:?}");
        assert_eq!(headers.get("cache-control").and_then(|v| v.to_str().ok()), Some("no-store"));

        // Matching validators: strong, weak, list, star.
        for tag in [
            format!("\"{version}\""),
            format!("W/\"{version}\""),
            format!("\"other\", \"{version}\""),
            "*".to_owned(),
        ] {
            let (status, bytes, _headers) = get_raw(&app, &url, Some(&signed(&token)), Some(&tag)).await;
            assert_eq!(status, StatusCode::NOT_MODIFIED, "{tag}");
            assert!(bytes.is_empty(), "{tag}: {bytes:?}");
        }
        // A different tag serves the picture.
        let (status, bytes, _h) = get_raw(&app, &url, Some(&signed(&token)), Some("\"nope\"")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, PICTURE_BYTES);

        // Wrong version after the picture changed.
        sqlx::query("UPDATE bots SET color = '#000000' WHERE id = $1")
            .bind(&pic_bot)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _b, _h) = get_raw(&app, &url, Some(&signed(&token)), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Former member: membership removed, picture back.
        sqlx::query("UPDATE bots SET color = $2 WHERE id = $1")
            .bind(&pic_bot)
            .bind(PICTURE)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(&space)
            .bind(&user)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _b, _h) = get_raw(&app, &url, Some(&signed(&token)), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Paused space: route closed even for a member.
        add_space_member(&pool, &space, &org, &user, "owner", 9).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&space)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _b, _h) = get_raw(&app, &url, Some(&signed(&token)), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    })
    .await;
}

/// Breadth (plan test 8 functional half): ten spaces with
/// five groups each all list with their groups.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_breadth() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-breadth-{}", nonce());
        add_user(&pool, &user).await;
        let (org, home) = add_org_space(&pool, "breadth", "Home", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_space_member(&pool, &home, &org, &user, "owner", 0).await;
        for index in 0..9 {
            let space = add_space_in(&pool, &org, &format!("breadth{index}"), "S", false, &user).await;
            add_space_member(&pool, &space, &org, &user, "member", 1 + index).await;
            let mut members = Vec::new();
            for j in 0..2 {
                let bot = add_bot(&pool, &space, &user, &format!("C{j}"), "#202020", false).await;
                add_bot_thread(&pool, &space, &user, &bot).await;
                members.push(bot);
            }
            for g in 0..5 {
                add_group(&pool, &space, &user, &format!("G{g}"), &members).await;
            }
        }
        let (app, _auth) = mount(&pool, vec![("tok", actor(&user, &home))]).await;
        let (status, body) = post(&app, "tok", &home, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let spaces = body["json"]["spaces"].as_array().expect("spaces");
        assert_eq!(spaces.len(), 10, "{body}");
        for entry in spaces.iter().skip(1) {
            assert_eq!(entry["groups"].as_array().expect("groups").len(), 5, "{entry}");
        }
    })
    .await;
}

/// Per-member preview and unread (N12): two members of
/// one space see their own read state of a shared bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_navigation_member_preview_unread() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let user = format!("user-pv-{}", nonce());
        let other = format!("other-pv-{}", nonce());
        add_user(&pool, &user).await;
        add_user(&pool, &other).await;
        let (org, space) = add_org_space(&pool, "pv", "Main", true, &user).await;
        add_member_row(&pool, &org, &user, "owner").await;
        add_member_row(&pool, &org, &other, "member").await;
        add_space_member(&pool, &space, &org, &user, "owner", 0).await;
        add_space_member(&pool, &space, &org, &other, "member", 1).await;
        let bot = add_bot(&pool, &space, &user, "Shared", "#777777", false).await;
        let thread = add_bot_thread(&pool, &space, &user, &bot).await;
        add_message(
            &pool,
            &thread,
            1,
            "bot",
            Some(&bot),
            None,
            json!([{"kind":"text","text":"shared hello"}]),
        )
        .await;
        // The user has read it; the other member has not.
        sqlx::query(
            r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "lastReadSeq")
               VALUES ($1, $2, $3, false, 1)"#,
        )
        .bind(&thread)
        .bind(&user)
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "lastReadSeq")
               VALUES ($1, $2, $3, true, -1)"#,
        )
        .bind(&thread)
        .bind(&other)
        .bind(&space)
        .execute(&pool)
        .await
        .unwrap();

        let (app, _auth) = mount(
            &pool,
            vec![
                ("tok-user", actor(&user, &space)),
                ("tok-other", actor(&other, &space)),
            ],
        )
        .await;
        let find_bot = |body: &Value| {
            body["json"]["spaces"][0]["bots"]
                .as_array()
                .expect("bots")
                .iter()
                .find(|b| b["id"] == bot)
                .expect("shared bot listed")
                .clone()
        };
        let (status, body) = post(&app, "tok-user", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mine = find_bot(&body);
        assert_eq!(mine["preview"], "shared hello", "{mine}");
        assert_eq!(mine["unread"], false, "{mine}");
        let (status, body) = post(&app, "tok-other", &space, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let theirs = find_bot(&body);
        assert_eq!(theirs["preview"], "shared hello", "{theirs}");
        assert_eq!(theirs["unread"], true, "{theirs}");
    })
    .await;
}

