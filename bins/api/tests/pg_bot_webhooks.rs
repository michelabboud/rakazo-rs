#![allow(dead_code, clippy::too_many_arguments, clippy::redundant_closure)]

//! MEM-21 gated PG acceptance: the bot webhook receivers
//! (plan cases 1–14). The rotation mid-read race (case 3†)
//! needs a decrypt hook the Rust secret open has no seam
//! for; the cache-key rotation case stands in for it.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::bot_webhooks::target::SecretCache;
use rakazo_api::bot_webhooks::{BotWebhooksState, router_with_state};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

type HmacSha256 = Hmac<Sha256>;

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

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
    unsafe {
        std::env::remove_var("ENCRYPTION_KEY");
        std::env::remove_var("ENCRYPTION_MASTER_KEYS");
    }
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

struct Fx {
    org: String,
    user: String,
    other: String,
    space: String,
    bot: String,
    thread: String,
    secret_id: String,
    secret: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        secret_id: format!("secret_{tag}_{run}"),
        secret: format!("whsec_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org).execute(pool).await.unwrap();
    for user in [&fx.user, &fx.other] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member_{user}")).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
        .bind(&fx.space).bind(&fx.org).execute(pool).await.unwrap();
    for user in [&fx.user, &fx.other] {
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, 'member', now())"#)
            .bind(format!("sm_{user}")).bind(&fx.space).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt") VALUES ($1, $2, $3, 'webhook', $4, now())"#)
        .bind(&fx.secret_id).bind(&fx.user).bind(&fx.space).bind(&fx.secret)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "webhookSecretId", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', $4, now(), now())"#)
        .bind(&fx.bot).bind(&fx.space).bind(&fx.user).bind(&fx.secret_id)
        .execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "nextMessageSeq", "nextEventSeq", "createdAt") VALUES ($1, $2, $3, $4, 1000, 1000, now())"#)
        .bind(&fx.thread).bind(&fx.space).bind(&fx.user).bind(&fx.bot)
        .execute(pool).await.unwrap();
    fx
}

#[allow(clippy::too_many_arguments)]
async fn add_routine(
    pool: &PgPool,
    fx: &Fx,
    user: &str,
    member_user_id: Option<&str>,
    name: &str,
    webhook: bool,
    github: bool,
    filters: Value,
    updated_seconds_ago: i64,
) -> String {
    let id = format!("routine_{}_{}", nonce(), name.replace(' ', "_"));
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", "memberUserId", name, prompt, crons, active, "inChat", "rememberItems", "webhookEnabled", "githubEnabled", "messageProvider", "emailSenders", "eventFilters", watch, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'do it', ARRAY[]::text[], true, true, false, $7, $8, 'none', ARRAY[]::text[], $9::jsonb, '{}'::jsonb, now() - ($10 || ' seconds')::interval, now() - ($10 || ' seconds')::interval)"#,
    )
    .bind(&id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(user)
    .bind(member_user_id)
    .bind(name)
    .bind(webhook)
    .bind(github)
    .bind(filters.to_string())
    .bind(updated_seconds_ago.to_string())
    .execute(pool)
    .await
    .unwrap();
    id
}

fn mount(pool: &PgPool) -> axum::Router {
    router_with_state(BotWebhooksState {
        pool: pool.clone(),
        ring: None,
        cache: std::sync::Arc::new(SecretCache::default()),
    })
}

async fn call(
    app: &axum::Router,
    uri: &str,
    headers: Vec<(&str, String)>,
    body: Vec<u8>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("POST").uri(uri);
    for (name, value) in headers {
        builder = builder.header(name, value);
    }
    let response = app
        .clone()
        .oneshot(builder.body(Body::from(body)).expect("request builds"))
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

fn bearer(fx: &Fx) -> Vec<(&'static str, String)> {
    vec![("authorization", format!("Bearer {}", fx.secret))]
}

fn hmac_hex(secret: &str, data: &[u8]) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("any key size");
    mac.update(data);
    let digest = mac.finalize().into_bytes();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn svix_headers(fx: &Fx, body: &[u8], id: &str, timestamp: i64) -> Vec<(&'static str, String)> {
    let mut mac = HmacSha256::new_from_slice(fx.secret.as_bytes()).expect("any key size");
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    let signature = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
    vec![
        ("webhook-id", id.to_owned()),
        ("webhook-timestamp", timestamp.to_string()),
        ("webhook-signature", format!("v1,{signature}")),
    ]
}

async fn routine_run_count(pool: &PgPool, thread: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT count(*) FROM runs WHERE "threadId" = $1 AND trigger = 'webhook'"#,
    )
    .bind(thread)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn message_count(pool: &PgPool, thread: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM messages WHERE "threadId" = $1"#)
        .bind(thread)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Case 1: every no-target and bad-proof refusal is the same
/// 401 with the same body.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn uniform_401_for_every_refusal() {
    with_database(|pool| async move {
        let fx = seed(&pool, "uni").await;
        let app = mount(&pool);
        let body = br#"{"hello":"world"}"#.to_vec();
        let now = chrono::Utc::now().timestamp();
        let cases: Vec<(String, Vec<(&'static str, String)>)> = vec![
            (format!("/webhooks/bots/missing-{}", nonce()), bearer(&fx)),
            (format!("/webhooks/github/missing-{}", nonce()), bearer(&fx)),
            (format!("/webhooks/bots/{}", fx.bot), vec![]),
            (
                format!("/webhooks/bots/{}", fx.bot),
                vec![("authorization", "Bearer wrong".to_owned())],
            ),
            (
                format!("/webhooks/bots/{}", fx.bot),
                svix_headers(&fx, &body, "msg_1", now - 301),
            ),
            (
                format!("/webhooks/bots/{}", fx.bot),
                svix_headers(&fx, &body, "msg_1", now + 301),
            ),
        ];
        for (uri, headers) in cases {
            let (status, value) = call(&app, &uri, headers, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri} {value}");
            assert_eq!(value, json!({"error": "Unauthorized"}), "{uri}");
        }
        // Archived bot and a bot with no secret read the same.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), body.clone()).await;
        assert_eq!((status, value.clone()), (StatusCode::UNAUTHORIZED, json!({"error": "Unauthorized"})));
        sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL, "webhookSecretId" = NULL WHERE id = $1"#)
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Deactivated creator reads the same.
        sqlx::query(r#"UPDATE bots SET "webhookSecretId" = $2 WHERE id = $1"#)
            .bind(&fx.bot)
            .bind(&fx.secret_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE id = $1"#)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), body).await;
        assert_eq!((status, value), (StatusCode::UNAUTHORIZED, json!({"error": "Unauthorized"})));
    })
    .await;
}

/// Case 2: the 64 KiB bound counts actual bytes, before any
/// bot work; exactly 64 KiB passes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn body_limit_counts_actual_bytes() {
    with_database(|pool| async move {
        let fx = seed(&pool, "lim").await;
        let app = mount(&pool);
        let exact = vec![b'a'; 64 * 1024];
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), exact).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value, json!({"ok": true, "ignored": true}));
        let over = vec![b'a'; 64 * 1024 + 1];
        let (status, _) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), over.clone()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let (status, _) = call(&app, "/webhooks/bots/no-such-bot", bearer(&fx), over.clone()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let mut headers = bearer(&fx);
        headers.push(("content-length", "10".to_owned()));
        let (status, _) = call(&app, &format!("/webhooks/bots/{}", fx.bot), headers, over).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    })
    .await;
}

/// Case 3 (cache form): a rotated secret is visible at once —
/// the old key refuses, the new key passes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn rotated_secret_is_visible_at_once() {
    with_database(|pool| async move {
        let fx = seed(&pool, "rot").await;
        let app = mount(&pool);
        let body = br#"{}"#.to_vec();
        let (status, _) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), body.clone()).await;
        assert_eq!(status, StatusCode::OK);
        let new_secret_id = format!("secret_new_{}", nonce());
        let new_secret = format!("whsec_new_{}", nonce());
        sqlx::query(r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext, "createdAt") VALUES ($1, $2, $3, 'webhook', $4, now())"#)
            .bind(&new_secret_id).bind(&fx.user).bind(&fx.space).bind(&new_secret)
            .execute(&pool).await.unwrap();
        sqlx::query(r#"UPDATE bots SET "webhookSecretId" = $2 WHERE id = $1"#)
            .bind(&fx.bot).bind(&new_secret_id).execute(&pool).await.unwrap();
        let (status, _) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&fx), body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let new_fx = Fx {
            secret: new_secret,
            ..Fx {
                org: fx.org.clone(),
                user: fx.user.clone(),
                other: fx.other.clone(),
                space: fx.space.clone(),
                bot: fx.bot.clone(),
                thread: fx.thread.clone(),
                secret_id: fx.secret_id.clone(),
                secret: fx.secret.clone(),
            }
        };
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), bearer(&new_fx), body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
    })
    .await;
}

/// Case 4: the signed window and competing signatures.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn signed_window_and_competing_signatures() {
    with_database(|pool| async move {
        let fx = seed(&pool, "sig").await;
        let app = mount(&pool);
        let body = br#"{"a":1}"#.to_vec();
        let now = chrono::Utc::now().timestamp();
        // 299 s old passes; the list may carry junk and losers.
        let mut mac = HmacSha256::new_from_slice(fx.secret.as_bytes()).expect("key");
        mac.update(format!("msg_9.{}.", now - 299).as_bytes());
        mac.update(&body);
        let good = base64::engine::general_purpose::STANDARD.encode(mac.finalize().into_bytes());
        let headers = vec![
            ("webhook-id", "msg_9".to_owned()),
            ("webhook-timestamp", (now - 299).to_string()),
            ("webhook-signature", format!("v0,junk v1,{good} v1,AAAA")),
        ];
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), headers, body.clone()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        // A non-UTF8 body verifies over its raw bytes.
        let raw: Vec<u8> = [vec![0xff, 0xfe], body.clone()].concat();
        let headers = svix_headers(&fx, &raw, "msg_raw", now);
        let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), headers, raw).await;
        assert_eq!(status, StatusCode::OK, "{value}");
    })
    .await;
}

/// Case 5: another member's routine, and a member routine
/// aimed at someone else, never start from this bot's webhook.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn other_members_routines_never_start() {
    with_database(|pool| async move {
        let fx = seed(&pool, "oth").await;
        add_routine(&pool, &fx, &fx.user, None, "Placeholder", false, false, json!({}), 99).await;
        let fx2_routine = add_routine(&pool, &fx, &fx.other, None, "Theirs", true, false, json!({}), 10).await;
        let _ = fx2_routine;
        add_routine(&pool, &fx, &fx.user, Some(&fx.other), "For other", true, false, json!({}), 5).await;
        let app = mount(&pool);
        let (status, value) = call(
            &app,
            &format!("/webhooks/bots/{}", fx.bot),
            bearer(&fx),
            br#"{"x":1}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value, json!({"ok": true, "ignored": true}));
        assert_eq!(message_count(&pool, &fx.thread).await, 0);
    })
    .await;
}

/// Case 6: GitHub takes signatures only, lowercase hex only,
/// and a form-signed delivery verifies over the form bytes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn github_proofs_are_signature_only() {
    with_database(|pool| async move {
        let fx = seed(&pool, "ghp").await;
        add_routine(&pool, &fx, &fx.user, None, "GH watch", false, true, json!({}), 5).await;
        let app = mount(&pool);
        let uri = format!("/webhooks/github/{}", fx.bot);
        let payload = json!({"action": "opened", "number": 7});
        let body = serde_json::to_string(&payload).unwrap().into_bytes();
        let (status, _) = call(&app, &uri, bearer(&fx), body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let digest = hmac_hex(&fx.secret, &body);
        let headers = vec![
            ("x-github-event", "pull_request".to_owned()),
            ("x-hub-signature-256", format!("sha256={}", digest.to_uppercase())),
        ];
        let (status, _) = call(&app, &uri, headers, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let form_body = format!("payload={}", percent_encode(&serde_json::to_string(&payload).unwrap()));
        let digest = hmac_hex(&fx.secret, form_body.as_bytes());
        let headers = vec![
            ("x-github-event", "pull_request".to_owned()),
            ("x-hub-signature-256", format!("sha256={digest}")),
            ("content-type", "application/x-www-form-urlencoded".to_owned()),
        ];
        let (status, value) = call(&app, &uri, headers, form_body.into_bytes()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
    })
    .await;
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Case 7: the GitHub prompt carries machine metadata only —
/// no title, body, or login text from the event.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn github_prompt_excludes_event_text() {
    with_database(|pool| async move {
        let fx = seed(&pool, "ghx").await;
        add_routine(&pool, &fx, &fx.user, None, "GH watch", false, true, json!({}), 5).await;
        let app = mount(&pool);
        let payload = json!({
            "action": "opened",
            "number": 42,
            "repository": {"id": 1234, "full_name": "octo/repo"},
            "pull_request": {
                "id": 99,
                "number": 42,
                "title": "SECRET TITLE TEXT",
                "body": "SECRET BODY TEXT",
                "head": {"sha": "0123456789abcdef0123456789abcdef01234567", "ref": "feat-x"},
            },
            "sender": {"login": "SECRET LOGIN"},
        });
        let body = serde_json::to_string(&payload).unwrap().into_bytes();
        let digest = hmac_hex(&fx.secret, &body);
        let headers = vec![
            ("x-github-event", "pull_request".to_owned()),
            ("x-hub-signature-256", format!("sha256={digest}")),
        ];
        let (status, value) = call(&app, &format!("/webhooks/github/{}", fx.bot), headers, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'user' ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        let text = blocks.as_array().unwrap()[1]["text"].as_str().unwrap();
        assert!(text.contains("\"repositoryId\": 1234"), "{text}");
        assert!(text.contains("\"pullRequestId\": 99"), "{text}");
        assert!(text.contains("\"number\": 42"), "{text}");
        assert!(!text.contains("SECRET TITLE"), "{text}");
        assert!(!text.contains("SECRET BODY"), "{text}");
        assert!(!text.contains("SECRET LOGIN"), "{text}");
    })
    .await;
}

/// Case 8: a signed delivery deduplicates on its signed id
/// even when each attempt carries a different idempotency key.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn signed_id_deduplicates_across_idempotency_keys() {
    with_database(|pool| async move {
        let fx = seed(&pool, "ded").await;
        add_routine(&pool, &fx, &fx.user, None, "Watcher", true, false, json!({}), 5).await;
        let app = mount(&pool);
        let body = br#"{"ping":true}"#.to_vec();
        let now = chrono::Utc::now().timestamp();
        for key in ["key-a", "key-b"] {
            let mut headers = svix_headers(&fx, &body, "msg_once", now);
            headers.push(("idempotency-key", key.to_owned()));
            let (status, value) = call(&app, &format!("/webhooks/bots/{}", fx.bot), headers, body.clone()).await;
            assert_eq!(status, StatusCode::OK, "{value}");
            assert_eq!(value["ok"], true, "{value}");
        }
        assert_eq!(message_count(&pool, &fx.thread).await, 1);
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
    })
    .await;
}

/// Case 9: calls with a payload id deduplicate; calls without
/// one always deliver (the second waits unclaimed).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn payload_id_deduplicates_and_absence_delivers_twice() {
    with_database(|pool| async move {
        let fx = seed(&pool, "pay").await;
        add_routine(&pool, &fx, &fx.user, None, "Watcher", true, false, json!({}), 5).await;
        let app = mount(&pool);
        let uri = format!("/webhooks/bots/{}", fx.bot);
        let with_id = br#"{"id":"evt-9","x":1}"#.to_vec();
        for _ in 0..2 {
            let (status, value) = call(&app, &uri, bearer(&fx), with_id.clone()).await;
            assert_eq!(status, StatusCode::OK, "{value}");
        }
        assert_eq!(message_count(&pool, &fx.thread).await, 1);
        let without = br#"{"x":2}"#.to_vec();
        for _ in 0..2 {
            let (status, value) = call(&app, &uri, bearer(&fx), without.clone()).await;
            assert_eq!(status, StatusCode::OK, "{value}");
        }
        assert_eq!(message_count(&pool, &fx.thread).await, 3);
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
        let waiting: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM steering_messages WHERE "originTrigger" = 'webhook' AND "claimedAt" IS NULL"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(waiting, 2);
    })
    .await;
}

/// Case 10: at most five routines start, newest first; a
/// non-matching routine placed last does not crowd the cap.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn five_routines_cap_newest_first() {
    with_database(|pool| async move {
        let fx = seed(&pool, "cap").await;
        for index in 1..=6 {
            add_routine(
                &pool, &fx, &fx.user, None,
                &format!("Routine R{index}"),
                true, false,
                json!({"webhook": {"contains": ["go"]}}),
                index * 10,
            )
            .await;
        }
        add_routine(
            &pool, &fx, &fx.user, None, "Routine OLD",
            true, false,
            json!({"webhook": {"contains": ["never"]}}),
            100,
        )
        .await;
        let app = mount(&pool);
        let (status, value) = call(
            &app,
            &format!("/webhooks/bots/{}", fx.bot),
            bearer(&fx),
            br#"{"note":"go now"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
        let blocks: Value = sqlx::query_scalar(
            r#"SELECT blocks FROM messages WHERE "threadId" = $1 AND role = 'user' ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&fx.thread)
        .fetch_one(&pool)
        .await
        .unwrap();
        let text = blocks.as_array().unwrap()[1]["text"].as_str().unwrap();
        assert_eq!(text.matches("Run routine").count(), 5, "{text}");
        assert!(text.contains("Routine R1"), "{text}");
        assert!(text.contains("Routine R5"), "{text}");
        assert!(!text.contains("Routine R6"), "{text}");
        assert!(text.find("Routine R1").unwrap() < text.find("Routine R2").unwrap());
    })
    .await;
}

/// Case 11: a paused space ignores the delivery and writes
/// nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_ignores_delivery() {
    with_database(|pool| async move {
        let fx = seed(&pool, "pau").await;
        add_routine(&pool, &fx, &fx.user, None, "Watcher", true, false, json!({}), 5).await;
        sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        let app = mount(&pool);
        let (status, value) = call(
            &app,
            &format!("/webhooks/bots/{}", fx.bot),
            bearer(&fx),
            br#"{"x":1}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value, json!({"ok": true, "ignored": true}));
        assert_eq!(message_count(&pool, &fx.thread).await, 0);
    })
    .await;
}

/// Case 12: a private bot's delivery lands in the creator's
/// member thread.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_bot_delivers_to_member_thread() {
    with_database(|pool| async move {
        let fx = seed(&pool, "prv").await;
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'private' WHERE id = $1"#)
            .bind(&fx.bot)
            .execute(&pool)
            .await
            .unwrap();
        add_routine(&pool, &fx, &fx.user, None, "Watcher", true, false, json!({}), 5).await;
        let app = mount(&pool);
        let (status, value) = call(
            &app,
            &format!("/webhooks/bots/{}", fx.bot),
            bearer(&fx),
            br#"{"x":1}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true, "{value}");
        let member_thread: String = sqlx::query_scalar(
            r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2 ORDER BY "createdAt" DESC LIMIT 1"#,
        )
        .bind(&fx.bot)
        .bind(&fx.user)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(message_count(&pool, &member_thread).await, 1);
        let run_thread: String = sqlx::query_scalar(
            r#"SELECT "threadId" FROM runs WHERE trigger = 'webhook' ORDER BY "createdAt" DESC LIMIT 1"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(run_thread, member_thread);
    })
    .await;
}

/// Case 13: an unreachable secret store answers 503 without
/// caching the failure; the next request retries and passes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn secret_store_unavailable_is_503_and_retried() {
    with_database(|pool| async move {
        let fx = seed(&pool, "unv").await;
        sqlx::query(r#"UPDATE secrets SET ciphertext = 'infisical:kb/ref' WHERE id = $1"#)
            .bind(&fx.secret_id)
            .execute(&pool)
            .await
            .unwrap();
        let app = mount(&pool);
        let uri = format!("/webhooks/bots/{}", fx.bot);
        let (status, value) = call(&app, &uri, bearer(&fx), br#"{}"#.to_vec()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{value}");
        assert_eq!(value, json!({"error": "Service unavailable"}));
        sqlx::query(r#"UPDATE secrets SET ciphertext = $2 WHERE id = $1"#)
            .bind(&fx.secret_id)
            .bind(&fx.secret)
            .execute(&pool)
            .await
            .unwrap();
        let (status, value) = call(&app, &uri, bearer(&fx), br#"{}"#.to_vec()).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value, json!({"ok": true, "ignored": true}));
    })
    .await;
}

/// Case 14: conditions read nested JSON, form keys, and the
/// GitHub pull-request number.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn conditions_read_nested_form_and_github_fields() {
    with_database(|pool| async move {
        let fx = seed(&pool, "cnd").await;
        add_routine(
            &pool, &fx, &fx.user, None, "Paid only",
            true, false,
            json!({"webhook": {"where": {"data.object.status": ["paid"]}}}),
            5,
        )
        .await;
        let app = mount(&pool);
        let uri = format!("/webhooks/bots/{}", fx.bot);
        let (status, value) = call(
            &app, &uri, bearer(&fx),
            br#"{"data":{"object":{"status":"PAID-waiting"}}}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
        let (_status, value) = call(
            &app, &uri, bearer(&fx),
            br#"{"data":{"object":{"status":"free"}}}"#.to_vec(),
        )
        .await;
        assert_eq!(value, json!({"ok": true, "ignored": true}), "{value}");
        assert_eq!(routine_run_count(&pool, &fx.thread).await, 1);
        // Form key condition (the same routine, a form post).
        let mut headers = bearer(&fx);
        headers.push(("content-type", "application/x-www-form-urlencoded".to_owned()));
        let (status, value) = call(
            &app, &uri, headers,
            b"data.object.status=paid".to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true, "{value}");
        // GitHub pull_request number, whole-field matched.
        let fx2 = seed(&pool, "cnd2").await;
        add_routine(
            &pool, &fx2, &fx2.user, None, "PR 42",
            false, true,
            json!({"git": {"where": {"pull_request": ["42"]}}}),
            5,
        )
        .await;
        let app2 = mount(&pool);
        let uri2 = format!("/webhooks/github/{}", fx2.bot);
        let send_pr = |number: i64| {
            let payload = json!({"action": "opened", "pull_request": {"number": number}});
            let body = serde_json::to_string(&payload).unwrap().into_bytes();
            let digest = hmac_hex(&fx2.secret, &body);
            let headers = vec![
                ("x-github-event", "pull_request".to_owned()),
                ("x-hub-signature-256", format!("sha256={digest}")),
            ];
            (body, headers)
        };
        let (body, headers) = send_pr(43);
        let (_status, value) = call(&app2, &uri2, headers, body).await;
        assert_eq!(value, json!({"ok": true, "ignored": true}), "{value}");
        let (body, headers) = send_pr(42);
        let (status, value) = call(&app2, &uri2, headers, body).await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert_eq!(value["ok"], true, "{value}");
        assert_eq!(routine_run_count(&pool, &fx2.thread).await, 1);
    })
    .await;
}

