//! Live tests for the onboarding handlers (moved out of
//! `rpc_onboarding_pg` for the file-size ratchet); the catalog-fed
//! paths (tests 6, 8, 9, 10) run here with fake catalogs.

use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_contracts::ids::{Actor, Id};
use rakazo_contracts::integrations::ConnectionCatalogItem;
use rakazo_db::security_events::Caller;

use crate::auth_guard::ActorContext;
use crate::pg_test_schema::with_schema;
use crate::rpc::RpcError;
use crate::rpc_account_pg::{AccountPg, Call};
use crate::rpc_onboarding_pg::AppCatalogs;

use crate::auth_routes::AuthStore;

/// Catalogs with canned entries; `slow` never answers `all`.
#[derive(Clone)]
struct FakeCatalogs {
    entries: Vec<ConnectionCatalogItem>,
    slow: bool,
}

impl FakeCatalogs {
    fn item(slug: &str, name: &str, connected: bool) -> ConnectionCatalogItem {
        ConnectionCatalogItem {
            connector_id: "managed-x".to_owned(),
            slug: slug.to_owned(),
            name: name.to_owned(),
            description: Some(format!("{name} description")),
            logo: None,
            connected,
            no_auth: false,
            chat_app: None,
        }
    }
}

impl AppCatalogs for FakeCatalogs {
    fn all<'a>(
        &'a self,
        _actor: &'a Actor,
        _bot_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Vec<ConnectionCatalogItem>> + Send + 'a>> {
        let entries = self.entries.clone();
        let slow = self.slow;
        Box::pin(async move {
            if slow {
                tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
            }
            entries
        })
    }

    fn one<'a>(
        &'a self,
        _actor: &'a Actor,
        _bot_id: &'a str,
        _connector_id: &'a str,
        _provider: &'a str,
    ) -> Pin<
        Box<
            dyn std::future::Future<
                    Output = std::result::Result<Vec<ConnectionCatalogItem>, String>,
                > + Send
                + 'a,
        >,
    > {
        let entries = self.entries.clone();
        Box::pin(async move { Ok(entries) })
    }

    fn managed(&self, connector_id: &str) -> bool {
        connector_id == "managed-x"
    }

    fn default_connector(&self) -> &str {
        "managed-x"
    }
}

fn test_pg(pool: PgPool, catalogs: FakeCatalogs) -> AccountPg {
    let mut pg = AccountPg::new(pool, AuthStore::new_in_memory());
    pg.keys = None;
    pg.catalogs = Arc::new(catalogs);
    pg
}

fn context(user: &str, space: &str) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: Id::new(user.to_owned()).unwrap(),
            space_id: Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: None,
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

async fn call(
    pg: &AccountPg,
    ctx: &ActorContext,
    name: &str,
    input: Value,
) -> std::result::Result<Value, RpcError> {
    let caller = Caller {
        ip: None,
        user_agent: None,
    };
    let call = Call {
        context: ctx,
        caller: &caller,
        input: &input,
    };
    crate::rpc_account_pg::dispatch(pg, name, &call)
        .await
        .expect("onboarding procedure")
}

/// One org/space/user (`user1` in `space1`, owner).
async fn seed_chat(pool: &PgPool) {
    sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ('org1', 'org1', 'Org', now())"#)
            .execute(pool)
            .await
            .unwrap();
    sqlx::query(r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ('user1', 'User One', 'user1@example.test', now())"#)
            .execute(pool)
            .await
            .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId") VALUES ('space1', 'org1', 'Space', true, 'user1')"#)
            .execute(pool)
            .await
            .unwrap();
    // The member insert's trigger creates the default-space membership.
    sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ('member1', 'org1', 'user1', 'owner', now())"#)
            .execute(pool)
            .await
            .unwrap();
}

async fn seed_bot(pool: &PgPool, id: &str, thread: &str, thread_seq: i32) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
               VALUES ($1, 'space1', 'user1', $1, 'blue', now())"#,
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt", "nextMessageSeq", "nextEventSeq")
               VALUES ($1, 'space1', $2, 'user1', now(), $3, $3)"#,
        )
        .bind(thread)
        .bind(id)
        .bind(thread_seq)
        .execute(pool)
        .await
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_message(
    pool: &PgPool,
    id: &str,
    thread: &str,
    seq: i32,
    role: &str,
    blocks: &Value,
    bot: Option<&str>,
    run: Option<&str>,
    author: Option<&str>,
) {
    sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "runId", "authorUserId", "createdAt")
               VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, now() + ($3::int * interval '1 second'))"#,
        )
        .bind(id)
        .bind(thread)
        .bind(seq)
        .bind(role)
        .bind(blocks.to_string())
        .bind(bot)
        .bind(run)
        .bind(author)
        .execute(pool)
        .await
        .unwrap();
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    pool: &PgPool,
    id: &str,
    bot: &str,
    thread: &str,
    trigger: &str,
    status: &str,
    source: Option<&str>,
    nonce: Option<&str>,
) {
    sqlx::query(
            r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
               VALUES ($1, 'space1', $2, $3, 'user1', 'seed prompt', 'queued', now(), now())"#,
        )
        .bind(format!("task-{id}"))
        .bind(bot)
        .bind(thread)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                                 "sourceMessageId", "clientNonce", "createdAt", "updatedAt")
               VALUES ($1, 'space1', $2, $3, $4, 'user1', $5, $6, $7, $8, now(), now())"#,
        )
        .bind(id)
        .bind(bot)
        .bind(thread)
        .bind(format!("task-{id}"))
        .bind(status)
        .bind(trigger)
        .bind(source)
        .bind(nonce)
        .execute(pool)
        .await
        .unwrap();
}

async fn blocks_of(pool: &PgPool, id: &str) -> Value {
    sqlx::query_scalar(r#"SELECT blocks FROM messages WHERE id = $1"#)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn texts_of(pool: &PgPool, thread: &str) -> Vec<String> {
    let ids: Vec<String> =
        sqlx::query_scalar(r#"SELECT id FROM messages WHERE "threadId" = $1 ORDER BY seq ASC"#)
            .bind(thread)
            .fetch_all(pool)
            .await
            .unwrap();
    let mut out = Vec::new();
    for id in ids {
        let blocks = blocks_of(pool, &id).await;
        for entry in blocks.as_array().cloned().unwrap_or_default() {
            if let Some(text) = entry.get("text").and_then(Value::as_str) {
                out.push(text.to_owned());
            }
        }
    }
    out
}

fn card(provider: &str, name: &str, org: Option<&str>) -> Value {
    let mut card = json!({
        "kind": "app_connect", "connectorId": "managed-x", "provider": provider,
        "name": name, "description": "d", "logo": null, "status": "pending"
    });
    if let Some(org) = org {
        card["organizationConnectionId"] = json!(org);
    }
    card
}

/// Test 6: choose with three fake apps posts the messages in
/// order with literal texts; one app says "one"; a catalog that
/// never answers falls back to C5 inside the injected budget.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn choose_with_fake_apps() {
    with_schema(async |pool| {
            seed_chat(&pool).await;
            seed_bot(&pool, "bot1", "thread1", 0).await;
            let ctx = context("user1", "space1");
            let pg = test_pg(
                pool.clone(),
                FakeCatalogs {
                    entries: vec![
                        FakeCatalogs::item("slack", "Slack", false),
                        FakeCatalogs::item("gmail", "Gmail", false),
                        FakeCatalogs::item("googlecalendar", "Google Calendar", false),
                    ],
                    slow: false,
                },
            );
            call(&pg, &ctx, "onboarding/promptFocus", json!({ "botId": "bot1" }))
                .await
                .unwrap();
            call(
                &pg,
                &ctx,
                "onboarding/choose",
                json!({ "botId": "bot1", "optionId": "day" }),
            )
            .await
            .unwrap();
            let texts = texts_of(&pool, "thread1").await;
            assert_eq!(
                texts,
                vec![
                    "Got it. Slack, calendar, and email. I’ll see what’s already connected so I don’t make you set something up twice.",
                    "Slack, Gmail, and Google Calendar are a good place to start. Connect them here and I’ll use what you already have.",
                    "Hit those three and I’ll start pulling the picture.",
                ]
            );
            let card_msg: Value = sqlx::query_scalar(
                r#"SELECT blocks FROM messages WHERE "threadId" = 'thread1' ORDER BY seq ASC LIMIT 1 OFFSET 3"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(card_msg.to_string().contains("app_connect"), "card message was: {card_msg}");
            let providers: Vec<&str> = card_msg
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["provider"].as_str().unwrap())
                .collect();
            assert_eq!(providers, vec!["slack", "gmail", "googlecalendar"]);
            let events: Vec<String> = sqlx::query_scalar(
                r#"SELECT type FROM events WHERE "threadId" = 'thread1' ORDER BY seq ASC"#,
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(
                events,
                vec![
                    "thread.message.created",
                    "thread.message.updated",
                    "thread.message.created",
                    "thread.message.created",
                    "thread.message.created",
                    "thread.message.created",
                ]
            );
            // A second choose answers nothing new.
            call(
                &pg,
                &ctx,
                "onboarding/choose",
                json!({ "botId": "bot1", "optionId": "day" }),
            )
            .await
            .unwrap();
            let count: i64 =
                sqlx::query_scalar(r#"SELECT COUNT(*) FROM messages WHERE "threadId" = 'thread1'"#)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(count, 5);
        })
        .await;

    // One app: "Hit those one".
    with_schema(async |pool| {
        seed_chat(&pool).await;
        seed_bot(&pool, "bot1", "thread1", 0).await;
        let ctx = context("user1", "space1");
        let pg = test_pg(
            pool.clone(),
            FakeCatalogs {
                entries: vec![FakeCatalogs::item("slack", "Slack", false)],
                slow: false,
            },
        );
        call(
            &pg,
            &ctx,
            "onboarding/promptFocus",
            json!({ "botId": "bot1" }),
        )
        .await
        .unwrap();
        call(
            &pg,
            &ctx,
            "onboarding/choose",
            json!({ "botId": "bot1", "optionId": "day" }),
        )
        .await
        .unwrap();
        let texts = texts_of(&pool, "thread1").await;
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("Slack are a good place")),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t == "Hit those one and I’ll start pulling the picture."),
            "{texts:?}"
        );
    })
    .await;

    // A catalog that never answers: C5 after the injected budget.
    with_schema(async |pool| {
        seed_chat(&pool).await;
        seed_bot(&pool, "bot1", "thread1", 0).await;
        let ctx = context("user1", "space1");
        let mut pg = test_pg(
            pool.clone(),
            FakeCatalogs {
                entries: vec![],
                slow: true,
            },
        );
        pg.catalog_timeout = std::time::Duration::from_millis(50);
        call(
            &pg,
            &ctx,
            "onboarding/promptFocus",
            json!({ "botId": "bot1" }),
        )
        .await
        .unwrap();
        let started = std::time::Instant::now();
        call(
            &pg,
            &ctx,
            "onboarding/choose",
            json!({ "botId": "bot1", "optionId": "day" }),
        )
        .await
        .unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "gives up fast"
        );
        let texts = texts_of(&pool, "thread1").await;
        assert!(
            texts
                .iter()
                .any(|t| t == "What would you like to work on first?"),
            "C5 after the timeout: {texts:?}"
        );
    })
    .await;
}

/// Test 8 (A7-A10): a card of this chat with a finished run flips
/// to connected and starts one follow-up run with the nonce; a
/// second call changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn app_connected_follow_up_and_idempotent() {
    with_schema(async |pool| {
            seed_chat(&pool).await;
            seed_bot(&pool, "bot1", "thread1", 2).await;
            seed_message(&pool, "msg-user", "thread1", 0, "user", &json!([{ "kind": "text", "text": "hi" }]), None, None, Some("user1")).await;
            seed_run(&pool, "run1", "bot1", "thread1", "user", "completed", Some("msg-user"), Some("nonce-user")).await;
            seed_message(&pool, "msg-card", "thread1", 1, "bot", &json!([card("slack", "Slack", None)]), Some("bot1"), Some("run1"), None).await;
            let ctx = context("user1", "space1");
            let pg = test_pg(
                pool.clone(),
                FakeCatalogs {
                    entries: vec![FakeCatalogs::item("slack", "Slack", true)],
                    slow: false,
                },
            );
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x", "messageId": "msg-card" }),
            )
            .await
            .unwrap();
            let blocks = blocks_of(&pool, "msg-card").await;
            assert_eq!(blocks[0]["status"], "connected");
            let follow: Vec<(String, String, Option<String>, Option<String>)> = sqlx::query_as(
                r#"SELECT r.trigger, r.status, r."clientNonce", r."sourceMessageId" FROM runs r WHERE r.trigger = 'follow_up'"#,
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(follow.len(), 1);
            assert_eq!(follow[0].1, "queued");
            assert_eq!(follow[0].2.as_deref(), Some("app-connected:msg-card"));
            assert_eq!(follow[0].3.as_deref(), Some("msg-user"));
            let prompt: String = sqlx::query_scalar(
                r#"SELECT t.prompt FROM tasks t JOIN runs r ON r."taskId" = t.id WHERE r.trigger = 'follow_up'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                prompt,
                "The user just connected \"Slack\" from the chat card. Continue any unfinished work that was waiting for this app. If none remains, briefly confirm the connection."
            );
            let mirror: i64 = sqlx::query_scalar(
                r#"SELECT COUNT(*) FROM rakazo_runs WHERE trigger = 'follow_up'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(mirror, 1);

            // A second call: nothing new.
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x", "messageId": "msg-card" }),
            )
            .await
            .unwrap();
            let follow_after: i64 =
                sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE trigger = 'follow_up'"#)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(follow_after, 1);
            let updates: i64 = sqlx::query_scalar(
                r#"SELECT COUNT(*) FROM events WHERE type = 'thread.message.updated'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(updates, 1, "no second event");
        })
        .await;
}

/// Test 9 (A5): two cards in one message, connected at the same
/// moment, both end connected.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn app_connected_two_cards_concurrently() {
    with_schema(async |pool| {
            seed_chat(&pool).await;
            seed_bot(&pool, "bot1", "thread1", 1).await;
            seed_message(
                &pool,
                "msg-card",
                "thread1",
                0,
                "bot",
                &json!([card("slack", "Slack", None), card("notion", "Notion", None)]),
                Some("bot1"),
                None,
                None,
            )
            .await;
            let ctx = context("user1", "space1");
            let pg = test_pg(
                pool.clone(),
                FakeCatalogs {
                    entries: vec![
                        FakeCatalogs::item("slack", "Slack", true),
                        FakeCatalogs::item("notion", "Notion", true),
                    ],
                    slow: false,
                },
            );
            let (one, two) = tokio::join!(
                call(&pg, &ctx, "onboarding/appConnected", json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x", "messageId": "msg-card" })),
                call(&pg, &ctx, "onboarding/appConnected", json!({ "botId": "bot1", "provider": "notion", "connectorId": "managed-x", "messageId": "msg-card" })),
            );
            one.unwrap();
            two.unwrap();
            let blocks = blocks_of(&pool, "msg-card").await;
            assert_eq!(blocks[0]["status"], "connected", "slack card");
            assert_eq!(blocks[1]["status"], "connected", "notion card");
        })
        .await;
}

/// Test 10 (A2/A7/A9): a shared-connection card and an own card in
/// the same chat flip only on their own call; a group chat's other
/// bot's card flips through a confirmed request with its own
/// follow-up; a cancelled run flips its card but starts none.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn app_connected_shared_group_and_cancelled() {
    with_schema(async |pool| {
            seed_chat(&pool).await;
            seed_bot(&pool, "bot1", "thread1", 3).await;
            // The shared connection row (org-owned, connected).
            sqlx::query(
                r#"INSERT INTO connections (id, "organizationId", provider, "displayName", status, "connectorId", "createdAt", "updatedAt")
                   VALUES ('conn-org', 'org1', 'Slack', 'Slack shared', 'connected', 'managed-x', now(), now())"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            seed_message(&pool, "msg-shared", "thread1", 0, "bot", &json!([card("slack", "Slack", Some("conn-org"))]), Some("bot1"), None, None).await;
            seed_message(&pool, "msg-own", "thread1", 1, "bot", &json!([card("slack", "Slack", None)]), Some("bot1"), None, None).await;
            seed_run(&pool, "run-cx", "bot1", "thread1", "user", "cancelled", None, Some("nonce-cx")).await;
            seed_message(&pool, "msg-cx", "thread1", 2, "bot", &json!([card("gmail", "Gmail", None)]), Some("bot1"), Some("run-cx"), None).await;

            let ctx = context("user1", "space1");
            let pg = test_pg(
                pool.clone(),
                FakeCatalogs {
                    entries: vec![
                        FakeCatalogs::item("slack", "Slack", true),
                        FakeCatalogs::item("gmail", "Gmail", true),
                    ],
                    slow: false,
                },
            );
            // Shared call: only the shared card flips.
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x", "organizationConnectionId": "conn-org" }),
            )
            .await
            .unwrap();
            assert_eq!(blocks_of(&pool, "msg-shared").await[0]["status"], "connected");
            assert_eq!(
                blocks_of(&pool, "msg-own").await[0]["status"],
                "pending",
                "the own card waits for its own call"
            );
            // Own call (no org id): only the own card flips.
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x" }),
            )
            .await
            .unwrap();
            assert_eq!(blocks_of(&pool, "msg-own").await[0]["status"], "connected");

            // Cancelled origin: card flips, no follow-up run.
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "gmail", "connectorId": "managed-x", "messageId": "msg-cx" }),
            )
            .await
            .unwrap();
            assert_eq!(blocks_of(&pool, "msg-cx").await[0]["status"], "connected");
            let follow: i64 =
                sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "clientNonce" = 'app-connected:msg-cx'"#)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(follow, 0, "cancelled runs start no follow-up");

            // Group chat with two bots: bot2's card flips through
            // bot1's confirmed request, with bot2's own follow-up.
            sqlx::query(
                r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
                   VALUES ('bot2', 'space1', 'user1', 'bot2', 'blue', now())"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt")
                   VALUES ('group1', 'space1', 'user1', 'Group', now(), now())"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
                   VALUES ('gm1', 'group1', 'bot1', now()), ('gm2', 'group1', 'bot2', now() + interval '1 second')"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt")
                   VALUES ('thread2-own', 'space1', 'bot2', 'user1', now())"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO threads (id, "spaceId", "groupId", "userId", "createdAt", "nextMessageSeq", "nextEventSeq")
                   VALUES ('thread2', 'space1', 'group1', 'user1', now(), 2, 0)"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            seed_message(&pool, "msg-guser", "thread2", 0, "user", &json!([{ "kind": "text", "text": "hi" }]), None, None, Some("user1")).await;
            seed_run(&pool, "run-g2", "bot2", "thread2", "user", "completed", Some("msg-guser"), Some("nonce-g2")).await;
            seed_message(&pool, "msg-g2", "thread2", 1, "bot", &json!([card("slack", "Slack", None)]), Some("bot2"), Some("run-g2"), None).await;

            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot1", "provider": "slack", "connectorId": "managed-x", "threadId": "thread2", "messageId": "msg-g2" }),
            )
            .await
            .unwrap();
            // No confirmed request from bot1 (the message is bot2's),
            // so bot2's card is not written without one (A8).
            assert_eq!(
                blocks_of(&pool, "msg-g2").await[0]["status"],
                "pending",
                "another bot's card needs its own confirmed request"
            );
            call(
                &pg,
                &ctx,
                "onboarding/appConnected",
                json!({ "botId": "bot2", "provider": "slack", "connectorId": "managed-x", "threadId": "thread2", "messageId": "msg-g2" }),
            )
            .await
            .unwrap();
            assert_eq!(blocks_of(&pool, "msg-g2").await[0]["status"], "connected");
            let follow: Vec<(String,)> = sqlx::query_as(
                r#"SELECT "botId" FROM runs WHERE "clientNonce" = 'app-connected:msg-g2'"#,
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(follow, vec![("bot2".to_owned(),)], "bot2's own follow-up");
        })
        .await;
}
