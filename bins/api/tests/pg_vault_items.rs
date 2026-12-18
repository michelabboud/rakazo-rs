#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-16 acceptance over the PG vault mount: saving
//! every kind and listing previews (case 1, K2/K3,
//! I2/I3/I5), a store-sealed row written outside the
//! mount (case 2), space-vault switching (case 3,
//! W1/W2), label-only updates and the login key rules
//! (case 4, I6/P7), destination and command-variable
//! refusals (case 5, P4/P10), the 1,000-item cap
//! (case 6, P6), free names (case 7, I7), concurrent
//! creates (case 8), bot choices (case 9, B1-B4),
//! another person's vault (case 10), remove (case 11,
//! I9), switching own credentials off mid-save
//! (case 12, W2) and refused values staying out of
//! answers (case 13, D4).

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_vault_pg::{VaultPgState, router_with_guard};
use rakazo_contracts::bots_secrets::{
    CardSecretValue, ContactFields, LoginField, LoginSecretValue, encode_card_secret,
    encode_contact_secret, encode_login_secret,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::secrets::store::{PutOptions, SecretStore};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const OTP_KEY: &str = "GEZDGNBVGY3TQOJQGEZDGNBVGY3TQOJQ";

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
    org: String,
    space_a: String,
    space_b: String,
    bot_a1: String,
    bot_a2: String,
    bot_b1: String,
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
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        org: format!("org_{tag}_{run}"),
        space_a: format!("spa_{tag}_{run}"),
        space_b: format!("spb_{tag}_{run}"),
        bot_a1: format!("bot_a1_{tag}_{run}"),
        bot_a2: format!("bot_a2_{tag}_{run}"),
        bot_b1: format!("bot_b1_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    for (space, own) in [(&fx.space_a, false), (&fx.space_b, true)] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, $1, false)"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
        let _ = own;
    }
    for user in [&fx.user, &fx.other] {
        add_user(pool, user).await;
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("m_{user}"))
            .bind(&fx.org)
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
        for space in [&fx.space_a, &fx.space_b] {
            sqlx::query(
                r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
                   VALUES ($1, $2, $3, $4, 'member', now()) ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
            )
            .bind(format!("sm_{user}_{space}"))
            .bind(space)
            .bind(&fx.org)
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
        }
    }
    // The user's space B keeps its own credentials.
    sqlx::query(
        r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting) VALUES ($1, $2, 'credentials')"#,
    )
    .bind(&fx.space_b)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    for (bot, space, name, archived) in [
        (&fx.bot_a1, &fx.space_a, "Alpha", false),
        (&fx.bot_a2, &fx.space_a, "Beta", true),
        (&fx.bot_b1, &fx.space_b, "Gamma", false),
    ] {
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "archivedAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, '#888888', $5::timestamp, now(), now())"#,
        )
        .bind(bot)
        .bind(space)
        .bind(&fx.user)
        .bind(name)
        .bind(if archived { Some("2024-01-01T00:00:00Z") } else { None })
        .execute(pool)
        .await
        .unwrap();
    }
    fx
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn mount(pool: &PgPool, fx: &Fx) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, user, space) in [
        ("user-a", &fx.user, &fx.space_a),
        ("user-b", &fx.user, &fx.space_b),
        ("other-a", &fx.other, &fx.space_a),
    ] {
        tokens.insert(
            token.to_string(),
            ActorContext {
                actor: actor(user, space),
                session_id: Some(format!("session-{token}")),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    let state = VaultPgState::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(AUTH_SECRET.to_string())),
        None,
    );
    router_with_guard(state, guard)
}

async fn post(app: &axum::Router, token: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "json": body }).to_string()))
        .expect("request builds");
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn login_value(username: &str, password: &str, otp: Option<&str>) -> String {
    encode_login_secret(&LoginSecretValue {
        fields: vec![
            LoginField {
                label: "Username".to_string(),
                value: username.to_string(),
                hidden: false,
            },
            LoginField {
                label: "Password".to_string(),
                value: password.to_string(),
                hidden: true,
            },
        ],
        otp: otp.map(str::to_string),
    })
}

fn card_value() -> String {
    encode_card_secret(&CardSecretValue {
        number: "4111 1111 1111 1111".to_string(),
        exp_month: 12,
        exp_year: 2030,
        cvc: Some("123".to_string()),
        name: Some("Ada Example".to_string()),
        billing: None,
    })
}

fn contact_value() -> String {
    encode_contact_secret(&ContactFields {
        name: Some("Ada Example".to_string()),
        line1: Some("1 Main Street".to_string()),
        city: Some("Springfield".to_string()),
        ..ContactFields::default()
    })
}

fn put_login(name: &str, origin: &str, username: &str, password: &str, otp: Option<&str>) -> Value {
    json!({
        "destination": { "name": name, "origin": origin, "auth": { "type": "login" } },
        "value": login_value(username, password, otp),
    })
}

fn listed_names(body: &Value) -> Vec<String> {
    body["json"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn find_item<'a>(body: &'a Value, name: &str) -> Option<&'a Value> {
    body["json"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["name"] == name))
}

/// Case 1: save one of each kind; the list shows
/// previews and titles, and no plain value is stored.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_kinds_and_previews() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "kinds").await;
        let app = mount(&pool, &fx);

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", put_login("home-login", "https://example.com/login", "alice", "pw-alice-1", Some(OTP_KEY))).await;
        assert_eq!(status, StatusCode::OK, "login put: {body}");
        assert_eq!(body["json"]["name"], "home-login");
        assert_eq!(body["json"]["preview"]["username"], "alice");
        assert_eq!(body["json"]["preview"]["otp"], true);
        assert_eq!(body["json"]["title"], "example.com");

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "visa-card", "origin": "", "auth": { "type": "card" } },
            "value": card_value(),
        })).await;
        assert_eq!(status, StatusCode::OK, "card put: {body}");
        assert_eq!(body["json"]["preview"]["card"]["last4"], "1111");
        assert_eq!(body["json"]["title"], "Visa ·· 1111");

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "ada-contact", "origin": "", "auth": { "type": "contact" } },
            "value": contact_value(),
        })).await;
        assert_eq!(status, StatusCode::OK, "contact put: {body}");
        assert_eq!(body["json"]["preview"]["contact"]["name"], "Ada Example");
        assert_eq!(body["json"]["title"], "Ada Example");

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "deploy-token", "origin": "", "auth": { "type": "command" } },
            "value": "exported-value-1",
        })).await;
        assert_eq!(status, StatusCode::OK, "command put: {body}");
        assert!(body["json"].get("preview").is_none(), "no preview: {body}");

        let bearer_value = format!("{}-{}", "token", "value-1");
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "api-key", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": bearer_value,
        })).await;
        assert_eq!(status, StatusCode::OK, "bearer put: {body}");

        let (status, body) = post(&app, "user-a", "/rpc/vault/list", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "list: {body}");
        let names = listed_names(&body);
        for expected in ["home-login", "visa-card", "ada-contact", "deploy-token", "api-key"] {
            assert!(names.iter().any(|name| name == expected), "missing {expected}: {names:?}");
        }
        let login = find_item(&body, "home-login").expect("login listed");
        assert_eq!(login["alsoOn"], json!([]));
        assert!(login.get("id").is_none(), "no id on the wire: {login}");

        // No plain value in the table.
        let stored: Vec<String> = sqlx::query_scalar("SELECT ciphertext FROM vault_credentials WHERE \"userId\" = $1")
            .bind(&fx.user)
            .fetch_all(&pool)
            .await
            .unwrap();
        for plain in ["pw-alice-1", "4111", "exported-value-1", "Ada Example"] {
            assert!(
                stored.iter().all(|cipher| !cipher.contains(plain)),
                "plain {plain} stored"
            );
        }
    })
    .await;
}

/// Case 2: a row sealed by the secret store outside
/// the mount (as TS writes it) opens and previews.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_store_sealed_row() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "store").await;
        let app = mount(&pool, &fx);
        let store = SecretStore::with_key(AUTH_SECRET.to_string());
        let plain = login_value("bob", "pw-bob-2", None);
        let id = "0123456789abcdef01234567";
        let sealed = store
            .put(&pool, &plain, PutOptions { record_id: Some(id.to_string()), ephemeral: false })
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
               VALUES ($1, $2, NULL, 'ts-login', 'https://ts.example.com', '{"type":"login"}', $3, '', '', 'allow', '{}', now(), now())"#,
        )
        .bind(id)
        .bind(&fx.user)
        .bind(&sealed.reference)
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = post(&app, "user-a", "/rpc/vault/list", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "list: {body}");
        let item = find_item(&body, "ts-login").expect("ts row listed");
        assert_eq!(item["preview"]["username"], "bob");
    })
    .await;
}

/// Case 3: space vaults are separate; writing to a
/// space vault the person does not keep is refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_space_vaults() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "spaces").await;
        let app = mount(&pool, &fx);

        // Space A has no own credentials for this user.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "scope": "space",
            "destination": { "name": "a-item", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "space-a-value",
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {body}");
        assert_eq!(body["message"], "This Space uses the account vault");

        // Space B keeps its own.
        let (status, body) = post(&app, "user-b", "/rpc/vault/put", json!({
            "scope": "space",
            "destination": { "name": "b-item", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "space-b-value",
        })).await;
        assert_eq!(status, StatusCode::OK, "space B put: {body}");

        let (_status, body) = post(&app, "user-b", "/rpc/vault/list", json!({ "scope": "space" })).await;
        assert_eq!(listed_names(&body), vec!["b-item".to_string()], "space list: {body}");
        let (_status, body) = post(&app, "user-a", "/rpc/vault/list", json!({})).await;
        assert!(listed_names(&body).is_empty(), "account list empty: {body}");
    })
    .await;
}

/// Case 4: title-only updates; a login saved without
/// `otp` keeps its key, an empty `otp` removes it; an
/// unreadable saved login does not block a save.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_relabel_and_key() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "relabel").await;
        let app = mount(&pool, &fx);

        let (status, _) = post(&app, "user-a", "/rpc/vault/put", put_login("keep-login", "https://keep.example.com", "carol", "pw-carol-1", Some(OTP_KEY))).await;
        assert_eq!(status, StatusCode::OK);

        // Title only, no value.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "keep-login", "origin": "https://keep.example.com", "auth": { "type": "login" } },
            "title": "Carol's login",
        })).await;
        assert_eq!(status, StatusCode::OK, "relabel: {body}");
        assert_eq!(body["json"]["title"], "Carol's login");
        assert_eq!(body["json"]["preview"]["otp"], true);

        // New password, no otp in the given JSON: key kept.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", put_login("keep-login", "https://keep.example.com", "carol", "pw-carol-2", None)).await;
        assert_eq!(status, StatusCode::OK, "update: {body}");
        assert_eq!(body["json"]["preview"]["otp"], true, "key kept: {body}");

        // Empty otp removes the key.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", put_login("keep-login", "https://keep.example.com", "carol", "pw-carol-3", Some(""))).await;
        assert_eq!(status, StatusCode::OK, "remove key: {body}");
        assert!(body["json"]["preview"].get("otp").is_none(), "key gone: {body}");

        // Unknown name without a value: 404.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "nope", "origin": "", "auth": { "type": "bearer" } },
            "title": "Nope",
        })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unknown: {body}");
        assert_eq!(body["message"], "Credential not found");

        // Unreadable saved value (damaged ciphertext):
        // the save goes ahead with no key to keep.
        let (status, _) = post(&app, "user-a", "/rpc/vault/put", put_login("broken-login", "https://broken.example.com", "dan", "pw-dan-1", Some(OTP_KEY))).await;
        assert_eq!(status, StatusCode::OK);
        sqlx::query("UPDATE vault_credentials SET ciphertext = 'rkz1:damaged' WHERE name = 'broken-login'")
            .execute(&pool)
            .await
            .unwrap();
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", put_login("broken-login", "https://broken.example.com", "dan", "pw-dan-2", None)).await;
        assert_eq!(status, StatusCode::OK, "save over unreadable: {body}");
    })
    .await;
}

/// Case 5: another site under a taken name, and two
/// command names for one variable, are refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_destination_refusals() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dest").await;
        let app = mount(&pool, &fx);

        let (status, _) = post(&app, "user-a", "/rpc/vault/put", put_login("site-login", "https://one.example.com", "erin", "pw-erin-1", None)).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", put_login("site-login", "https://two.example.com", "erin", "pw-erin-1", None)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "other site: {body}");
        assert_eq!(body["message"], "Remove the existing credential before changing its destination");

        let (status, _) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "a-b", "origin": "", "auth": { "type": "command" } },
            "value": "first-value",
        })).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "a_b", "origin": "", "auth": { "type": "command" } },
            "value": "second-value",
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "conflict: {body}");
        assert!(
            body["message"].as_str().unwrap_or_default().contains("already exported as $A_B"),
            "conflict text: {body}"
        );
    })
    .await;
}

/// Case 6: the 1,001st item is refused; a replacement
/// at 1,000 is allowed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_limit() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "limit").await;
        let app = mount(&pool, &fx);
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
               SELECT 'bulk-' || g, $1, NULL, 'bulk-' || g, 'https://api.example.com', '{"type":"bearer"}', 'sealed-' || g, '', '', 'allow', '{}', now(), now()
               FROM generate_series(1, 1000) AS g"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "one-more", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "over-limit-value",
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "over limit: {body}");
        assert_eq!(body["message"], "Credential limit reached");

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "bulk-1", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "replacement-value",
        })).await;
        assert_eq!(status, StatusCode::OK, "replace at limit: {body}");
    })
    .await;
}

/// Case 7: free names from titles.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_free_names() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "names").await;
        let app = mount(&pool, &fx);

        async fn unnamed(app: &axum::Router, title: &str) -> String {
            let (status, body) = post(app, "user-a", "/rpc/vault/put", json!({
                "destination": { "name": null, "origin": "https://api.example.com", "auth": { "type": "bearer" } },
                "value": "named-value",
                "title": title,
            })).await;
            assert_eq!(status, StatusCode::OK, "put {title}: {body}");
            body["json"]["name"].as_str().unwrap_or_default().to_string()
        }

        assert_eq!(unnamed(&app, "Home").await, "home");
        assert_eq!(unnamed(&app, "Home").await, "home-2");
        assert_eq!(unnamed(&app, "Überweisung 24").await, "u-berweisung-24");
        assert_eq!(unnamed(&app, "2 Wege").await, "wege");
        assert_eq!(unnamed(&app, "🔑🔑").await, "bearer");
        let long = "a".repeat(100);
        assert_eq!(unnamed(&app, &long).await, "a".repeat(56));
    })
    .await;
}

/// Case 8: two creates of one title at the same time
/// land on different names.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_concurrent_creates() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "conc").await;
        let app = mount(&pool, &fx);
        for round in 0..5 {
            let body = json!({
                "destination": { "name": null, "origin": "https://api.example.com", "auth": { "type": "bearer" } },
                "value": format!("race-value-{round}"),
                "title": format!("Race {round}"),
            });
            let first = {
                let app = app.clone();
                let body = body.clone();
                tokio::spawn(async move { post(&app, "user-a", "/rpc/vault/put", body).await })
            };
            let second = {
                let app = app.clone();
                tokio::spawn(async move { post(&app, "user-a", "/rpc/vault/put", body).await })
            };
            let (a, b) = tokio::join!(first, second);
            let (a, b) = (a.expect("task"), b.expect("task"));
            assert_eq!(a.0, StatusCode::OK, "first: {}", a.1);
            assert_eq!(b.0, StatusCode::OK, "second: {}", b.1);
            let name_a = a.1["json"]["name"].as_str().unwrap_or_default().to_string();
            let name_b = b.1["json"]["name"].as_str().unwrap_or_default().to_string();
            assert_ne!(name_a, name_b, "round {round}: {name_a} {name_b}");
        }
    })
    .await;
}

/// Case 9: bot choices in one space, across spaces,
/// and the bots list (B1-B4, I10).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_bots() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "bots").await;
        let app = mount(&pool, &fx);

        // The bots list: both space A bots, archived
        // included, none from the own-vault space B.
        let (status, body) = post(&app, "user-a", "/rpc/vault/bots", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "bots: {body}");
        let bot_ids: Vec<String> = body["json"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["id"].as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        assert!(bot_ids.contains(&fx.bot_a1), "alpha listed: {body}");
        assert!(bot_ids.contains(&fx.bot_a2), "archived listed: {body}");
        assert!(!bot_ids.contains(&fx.bot_b1), "space B bot not listed: {body}");
        let alpha = body["json"].as_array().and_then(|rows| rows.iter().find(|row| row["id"] == fx.bot_a1)).expect("alpha row");
        assert_eq!(alpha["archived"], false);
        assert_eq!(alpha["spaceName"], fx.space_a);

        // Limit to one bot in this space.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "shared-key", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "shared-value",
            "botIds": [&fx.bot_a1],
        })).await;
        assert_eq!(status, StatusCode::OK, "limit put: {body}");
        assert_eq!(body["json"]["allBots"], false);
        assert_eq!(body["json"]["botIds"], json!([fx.bot_a1]));

        // A bot from another space is refused, nothing changes.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "shared-key", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "shared-value",
            "botIds": [&fx.bot_b1],
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "foreign bot: {body}");
        assert_eq!(body["message"], "Choose from your bots in this Space");
        let (_status, body) = post(&app, "user-a", "/rpc/vault/list", json!(null)).await;
        let item = find_item(&body, "shared-key").expect("item still there");
        assert_eq!(item["botIds"], json!([fx.bot_a1]), "unchanged: {body}");

        // allBots true in space B's own vault does not
        // touch the account item; everySpace writes the
        // choice into every account-vault space. Space B
        // uses its own vault here, so only space A is
        // listed and unlimited there means every bot.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "everySpace": true,
            "destination": { "name": "shared-key", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "shared-value",
            "botIds": [&fx.bot_a1],
        })).await;
        assert_eq!(status, StatusCode::OK, "everySpace put: {body}");
        let (status, body) = post(&app, "user-a", "/rpc/vault/list", json!({ "everySpace": true })).await;
        assert_eq!(status, StatusCode::OK, "everySpace list: {body}");
        let item = find_item(&body, "shared-key").expect("item listed");
        assert_eq!(item["allBots"], false, "everySpace allBots: {body}");
        assert_eq!(item["botIds"], json!([fx.bot_a1]), "everySpace botIds: {body}");

        // Back to every bot.
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "shared-key", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "title": "Shared",
            "allBots": true,
        })).await;
        assert_eq!(status, StatusCode::OK, "unlimit: {body}");
        assert_eq!(body["json"]["allBots"], true);
        assert_eq!(body["json"]["botIds"], json!([]));
    })
    .await;
}

/// Case 10: another person sees and changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_other_person() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "other").await;
        let app = mount(&pool, &fx);

        let (status, _) = post(&app, "user-a", "/rpc/vault/put", put_login("mine", "https://mine.example.com", "fred", "pw-fred-1", None)).await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = post(&app, "other-a", "/rpc/vault/list", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(listed_names(&body).is_empty(), "other sees nothing: {body}");

        // Same name in the other vault is a different item.
        let (status, body) = post(&app, "other-a", "/rpc/vault/put", put_login("mine", "https://mine.example.com", "gina", "pw-gina-1", None)).await;
        assert_eq!(status, StatusCode::OK, "other put: {body}");
        assert_eq!(body["json"]["preview"]["username"], "gina");

        let (_status, body) = post(&app, "user-a", "/rpc/vault/list", json!(null)).await;
        let item = find_item(&body, "mine").expect("own item");
        assert_eq!(item["preview"]["username"], "fred", "unchanged: {body}");

        // Removing as the other person removes only theirs.
        let (status, body) = post(&app, "other-a", "/rpc/vault/remove", json!({ "name": "mine" })).await;
        assert_eq!(status, StatusCode::OK, "other remove: {body}");
        assert_eq!(body["json"]["removed"], true);
        let (_status, body) = post(&app, "user-a", "/rpc/vault/list", json!(null)).await;
        assert!(find_item(&body, "mine").is_some(), "own item survives: {body}");
    })
    .await;
}

/// Case 11: remove deletes the item with its limits
/// and choices; an unknown name removes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_remove() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "remove").await;
        let app = mount(&pool, &fx);

        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "gone-soon", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
            "value": "gone-value",
            "botIds": [&fx.bot_a1],
        })).await;
        assert_eq!(status, StatusCode::OK, "put: {body}");
        let id: String = sqlx::query_scalar("SELECT id FROM vault_credentials WHERE name = 'gone-soon'")
            .fetch_one(&pool)
            .await
            .unwrap();

        let (status, body) = post(&app, "user-a", "/rpc/vault/remove", json!({ "name": "gone-soon" })).await;
        assert_eq!(status, StatusCode::OK, "remove: {body}");
        assert_eq!(body["json"], json!({ "ok": true, "removed": true }));

        let limits: i64 = sqlx::query_scalar("SELECT count(*) FROM vault_credential_limits WHERE \"credentialId\" = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        let choices: i64 = sqlx::query_scalar("SELECT count(*) FROM vault_credential_bots WHERE \"credentialId\" = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!((limits, choices), (0, 0), "choices gone with the item");

        let (status, body) = post(&app, "user-a", "/rpc/vault/remove", json!({ "name": "gone-soon" })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["removed"], false);

        // An unreadable item can still be removed.
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
               VALUES ('dead-item-id', $1, NULL, 'dead-item', '', '{"type":"login"}', 'rkz1:gone', '', '', 'allow', '{}', now(), now())"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(&app, "user-a", "/rpc/vault/remove", json!({ "name": "dead-item" })).await;
        assert_eq!(status, StatusCode::OK, "remove unreadable: {body}");
        assert_eq!(body["json"]["removed"], true);
    })
    .await;
}

/// Case 12: own credentials switched off while a save
/// waits for the vault lock: the save is refused and
/// no row remains.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_switch_off_mid_save() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "switch").await;
        let app = mount(&pool, &fx);
        // Space A gets its own credentials for this user.
        sqlx::query(r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting) VALUES ($1, $2, 'credentials')"#)
            .bind(&fx.space_a)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();

        let mut tx = pool.begin().await.unwrap();
        sqlx::query(r#"SELECT id FROM "user" WHERE id = $1 FOR UPDATE"#)
            .bind(&fx.user)
            .execute(&mut *tx)
            .await
            .unwrap();

        let task = {
            let app = app.clone();
            tokio::spawn(async move {
                post(&app, "user-a", "/rpc/vault/put", json!({
                    "scope": "space",
                    "destination": { "name": "mid-switch", "origin": "https://api.example.com", "auth": { "type": "bearer" } },
                    "value": "mid-switch-value",
                })).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        sqlx::query(r#"DELETE FROM space_setting_overrides WHERE "spaceId" = $1 AND "userId" = $2 AND setting = 'credentials'"#)
            .bind(&fx.space_a)
            .bind(&fx.user)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let (status, body) = task.await.expect("put task");
        assert!(
            status == StatusCode::BAD_REQUEST || status == StatusCode::CONFLICT,
            "refused 400/409: {status} {body}"
        );
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vault_credentials WHERE name = 'mid-switch'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "no row remains");
    })
    .await;
}

/// Case 13: a refused value appears in no answer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_vault_items_refused_value_hidden() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hidden").await;
        let app = mount(&pool, &fx);
        let secret_value = format!("{}-{}", "refused", "value-9");
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "bad-card", "origin": "", "auth": { "type": "card" } },
            "value": secret_value,
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {body}");
        assert!(
            !body.to_string().contains("refused-value-9"),
            "value must not be echoed: {body}"
        );
        let (status, body) = post(&app, "user-a", "/rpc/vault/put", json!({
            "destination": { "name": "hx", "origin": "http://user:pass@127.0.0.1:9/x", "auth": { "type": "login" } },
            "value": login_value("hank", "pw-hank-1", None),
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "userinfo refused: {body}");
        assert!(
            !body.to_string().contains("pw-hank-1"),
            "password must not be echoed: {body}"
        );
    })
    .await;
}
