#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-25 acceptance over the PG providers mount:
//! connect/status/restart with nothing plain stored
//! (case 4), a TS-written connection row (case 5),
//! the two-connection race (case 6), pairing keys and
//! catalog invalidation (case 7), pairing against a
//! disconnect (case 8), forgetting mirrored logins
//! (case 9), an origin removed from the setting
//! (case 10) and access (case 11).

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::rpc_providers_pg::{ProvidersPgState, router_with_guard};
use rakazo_contracts::bots_credentials::{
    ExternalLoginReference, ProviderField, encode_external_login_reference,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::secrets::store::{PutOptions, SecretStore};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const ORIGIN: &str = "https://provider.example.test";
const SETTING: &str = "https://provider.example.test,https://second.example.test";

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
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    for space in [&fx.space_a, &fx.space_b] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, $1, false)"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
    }
    for user in [&fx.user, &fx.other] {
        add_user(pool, user).await;
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(format!("m_{user}"))
            .bind(&fx.org)
            .bind(user)
            .execute(pool)
            .await
            .unwrap();
        for space in [&fx.space_a, &fx.space_b] {
            sqlx::query(
                r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
                   VALUES ($1, $2, $3, $4, 'owner', now()) ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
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
    // The user's space B keeps its own credentials, so
    // its vault differs from the account vault.
    sqlx::query(
        r#"INSERT INTO space_setting_overrides ("spaceId", "userId", setting) VALUES ($1, $2, 'credentials')"#,
    )
    .bind(&fx.space_b)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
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

struct Mounted {
    app: axum::Router,
    auth: Arc<AuthStore>,
}

async fn confirm(auth: &AuthStore, session: &str, user: &str) {
    let now = chrono::Utc::now().timestamp_millis();
    auth.create_verification(
        &rakazo_auth::identity_confirmation_key(session),
        user,
        now + 300_000,
        now,
    )
    .await
    .expect("confirmation proof");
}

async fn mount(pool: &PgPool, fx: &Fx, setting: &str) -> Mounted {
    let mut tokens = HashMap::new();
    for (token, user, space, session) in [
        ("user-token", &fx.user, &fx.space_a, Some("session-user")),
        ("user-b-token", &fx.user, &fx.space_b, Some("session-user-b")),
        ("other-token", &fx.other, &fx.space_a, Some("session-other")),
        ("apikey-token", &fx.user, &fx.space_a, None),
    ] {
        tokens.insert(
            token.to_string(),
            ActorContext {
                actor: actor(user, space),
                session_id: session.map(str::to_string),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    let auth = Arc::new(AuthStore::new_in_memory());
    confirm(&auth, "session-user", &fx.user).await;
    confirm(&auth, "session-user-b", &fx.user).await;
    let state = ProvidersPgState::new(
        pool.clone(),
        Arc::new(SecretStore::with_key(AUTH_SECRET.to_string())),
        None,
        Arc::clone(&auth),
        setting.to_string(),
    );
    Mounted {
        app: router_with_guard(state, Some(guard)),
        auth,
    }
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

async fn connect(
    app: &axum::Router,
    token: &str,
    label: &str,
    origin: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        "/rpc/credentialProviders/connect",
        json!({ "label": label, "origin": origin }),
    )
    .await
}

fn connection_ids(status_body: &Value) -> Vec<String> {
    status_body["json"]["connections"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["id"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Case 4: connect, restart (fresh mount), status;
/// no label or key in plain text.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_connect_and_status() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "connect").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Office vault", ORIGIN).await;
        assert_eq!(status, StatusCode::OK, "connect: {body}");
        assert_eq!(body["json"]["label"], "Office vault");
        assert_eq!(body["json"]["paired"], false);
        assert_eq!(body["json"]["allowed"], true);
        assert_eq!(body["json"]["items"], json!([]));
        let id = body["json"]["id"].as_str().expect("id").to_string();
        assert!(id.starts_with('c') && id.len() == 17, "id shape: {id}");

        // A fresh mount over the same pool still lists it.
        let remounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = post(&remounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "status: {body}");
        assert_eq!(body["json"]["available"], true);
        assert_eq!(connection_ids(&body), vec![id.clone()]);

        let stored: Vec<String> = sqlx::query_scalar("SELECT ciphertext FROM secrets WHERE \"userId\" = $1")
            .bind(&fx.user)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert!(
            stored.iter().all(|cipher| !cipher.contains("Office vault")),
            "label must not be plain: {stored:?}"
        );

        // An origin outside the setting is refused; the
        // trimmed canonical form is what counts.
        let (status, body) = connect(&mounted.app, "user-token", "Elsewhere", "https://elsewhere.example.com").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "foreign origin: {body}");
        assert_eq!(body["message"], "This provider isn't available here.");
        let (status, body) = connect(&mounted.app, "user-token", "Second", "https://second.example.test/").await;
        assert_eq!(status, StatusCode::OK, "trailing slash canonical: {body}");
    })
    .await;
}

/// Case 5: a connection row written by TS (sealed with
/// the test key) is listed and can be paired again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_ts_written_row() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "tsrow").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let store = SecretStore::with_key(AUTH_SECRET.to_string());
        let row_id = "0123456789abcdef01234567";
        let value = json!({
            "v": 1,
            "label": "TS vault",
            "origin": ORIGIN,
            "createdAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string();
        let sealed = store
            .put(&pool, &value, PutOptions { record_id: Some(row_id.to_string()), ephemeral: false })
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, NULL, 'credential-provider:cTS00000000000001', $3)"#,
        )
        .bind(row_id)
        .bind(&fx.user)
        .bind(&sealed.reference)
        .execute(&pool)
        .await
        .unwrap();

        let (_status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(connection_ids(&body), vec!["cTS00000000000001".to_string()], "listed: {body}");

        let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/createPairing", json!({ "connectionId": "cTS00000000000001" })).await;
        assert_eq!(status, StatusCode::OK, "pair again: {body}");
        assert!(body["json"]["pairing"].as_str().unwrap_or_default().starts_with("ecp1.cTS00000000000001."));
    })
    .await;
}

/// Case 6: two connects at the same time with one
/// free place: exactly one succeeds.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_connect_race() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        for round in 0..5 {
            let fx = seed(&pool, &format!("race{round}")).await;
            let mounted = mount(&pool, &fx, SETTING).await;
            let (status, _) = connect(&mounted.app, "user-token", "First", ORIGIN).await;
            assert_eq!(status, StatusCode::OK);
            let a = {
                let app = mounted.app.clone();
                tokio::spawn(async move { connect(&app, "user-token", "Race A", ORIGIN).await })
            };
            let b = {
                let app = mounted.app.clone();
                tokio::spawn(async move { connect(&app, "user-token", "Race B", ORIGIN).await })
            };
            let (a, b) = tokio::join!(a, b);
            let statuses = [a.expect("task").0, b.expect("task").0];
            let ok = statuses.iter().filter(|s| **s == StatusCode::OK).count();
            assert_eq!(ok, 1, "round {round}: one winner {statuses:?}");
            let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
            assert_eq!(connection_ids(&body).len(), 2, "round {round}: {body}");
            let _ = status;
        }
    })
    .await;
}

async fn pairing(
    app: &axum::Router,
    token: &str,
    connection_id: &str,
) -> (StatusCode, Value) {
    post(
        app,
        token,
        "/rpc/credentialProviders/createPairing",
        json!({ "connectionId": connection_id }),
    )
    .await
}

/// Case 7: pairing needs confirmation, has four parts,
/// a second pairing replaces the key and a catalog
/// read under the old key no longer counts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_pairing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "pairing").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Pair me", ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let id = body["json"]["id"].as_str().unwrap().to_string();

        // Without a confirmed session: refused.
        let (status, body) = pairing(&mounted.app, "other-token", &id).await;
        assert_ne!(status, StatusCode::OK, "no confirmation, wrong owner: {body}");
        let (status, body) = pairing(&mounted.app, "apikey-token", &id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "api key cannot pair: {body}");
        assert_eq!(body["code"], "IDENTITY_CONFIRMATION_REQUIRED");

        let (status, body) = pairing(&mounted.app, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK, "pairing: {body}");
        let text1 = body["json"]["pairing"].as_str().unwrap().to_string();
        let parts: Vec<&str> = text1.split('.').collect();
        assert_eq!(parts.len(), 4, "four parts: {text1}");
        assert_eq!(parts[0], "ecp1");
        assert_eq!(parts[1], id);
        assert_eq!(parts[2], fx.user);
        let key1 = parts[3].to_string();

        // A catalog read under key1 counts.
        let store = SecretStore::with_key(AUTH_SECRET.to_string());
        let key_id = {
            use sha2::{Digest, Sha256};
            let digest: [u8; 32] = Sha256::digest(key1.as_bytes()).into();
            rakazo_auth::provider_protocol::encode_base64url(&digest)
        };
        let catalog = json!({
            "keyId": key_id,
            "syncedAt": "2026-01-02T03:04:05.000Z",
            "triedAt": "2026-01-02T03:04:05.000Z",
            "items": [],
        })
        .to_string();
        let row_id = "catalog-row-000000000001";
        let sealed = store
            .put(&pool, &catalog, PutOptions { record_id: Some(row_id.to_string()), ephemeral: false })
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
               VALUES ($1, $2, NULL, $3, $4)"#,
        )
        .bind(row_id)
        .bind(&fx.user)
        .bind(format!("credential-provider-catalog:{id}"))
        .bind(&sealed.reference)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["connections"][0]["paired"], true);
        assert_eq!(body["json"]["connections"][0]["syncedAt"], "2026-01-02T03:04:05.000Z");

        // A second pairing makes a new key; the old
        // catalog no longer counts.
        let (status, body) = pairing(&mounted.app, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK, "re-pair: {body}");
        let text2 = body["json"]["pairing"].as_str().unwrap();
        assert_ne!(text2, text1, "new key");
        let (_status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(body["json"]["connections"][0]["syncedAt"], Value::Null, "stale catalog dropped: {body}");
    })
    .await;
}

/// Case 8: pairing while another request disconnects:
/// 404 and no row comes back.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_pairing_vs_disconnect() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "racepair").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Doomed", ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let id = body["json"]["id"].as_str().unwrap().to_string();

        // Hold the connection kind lock the way S3 takes it.
        let mut tx: Transaction<'_, Postgres> = pool.begin().await.unwrap();
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(format!("credential-provider:{id}{}", fx.user))
            .execute(&mut *tx)
            .await
            .unwrap();
        let task = {
            let app = mounted.app.clone();
            let id = id.clone();
            tokio::spawn(async move { pairing(&app, "user-token", &id).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        // Disconnect lands while the pairing waits.
        let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/disconnect", json!({ "connectionId": id })).await;
        assert_eq!(status, StatusCode::OK, "disconnect: {body}");
        tx.commit().await.unwrap();

        let (status, body) = task.await.expect("pairing task");
        assert_eq!(status, StatusCode::NOT_FOUND, "pairing 404: {body}");
        assert_eq!(body["message"], "Provider not found");
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM secrets WHERE \"userId\" = $1 AND kind = $2",
        )
        .bind(&fx.user)
        .bind(format!("credential-provider:{id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "no row comes back");
    })
    .await;
}

fn auto_reference(connection: &str, auto: bool) -> String {
    encode_external_login_reference(&ExternalLoginReference {
        v: 1,
        connection: connection.to_string(),
        item: "item_1".to_string(),
        fields: vec![ProviderField {
            label: "Username".to_string(),
            hidden: false,
        }],
        code: None,
        auto: auto.then_some(true),
    })
}

async fn insert_login(
    pool: &PgPool,
    fx: &Fx,
    store: &SecretStore,
    id: &str,
    name: &str,
    space_id: Option<&str>,
    reference: &str,
) {
    let sealed = store
        .put(
            pool,
            reference,
            PutOptions {
                record_id: Some(id.to_string()),
                ephemeral: false,
            },
        )
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'https://site.example.com', '{"type":"login"}', $5, '', '', 'allow', '{}', now(), now())"#,
    )
    .bind(id)
    .bind(&fx.user)
    .bind(space_id)
    .bind(name)
    .bind(&sealed.reference)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 9: disconnect removes auto logins in the
/// account and space vaults, keeps a saved login,
/// and sends one vault signal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_disconnect_forgets() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "forget").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Forget me", ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let id = body["json"]["id"].as_str().unwrap().to_string();

        let store = SecretStore::with_key(AUTH_SECRET.to_string());
        insert_login(&pool, &fx, &store, "auto-account-000000001", "auto-account", None, &auto_reference(&id, true)).await;
        insert_login(&pool, &fx, &store, "auto-space-0000000001", "auto-space", Some(&fx.space_b), &auto_reference(&id, true)).await;
        insert_login(&pool, &fx, &store, "manual-account-0000001", "manual-account", None, &auto_reference(&id, false)).await;

        // The test pool lives in its own database; listen there.
        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();
        // Probe: a manual notify on this listener path arrives.
        let probe = format!("probe-{}", nonce());
        sqlx::query("SELECT pg_notify('rakazo_events', $1)")
            .bind(&probe)
            .execute(&pool)
            .await
            .unwrap();
        let probe_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let notice = tokio::time::timeout_at(probe_deadline, listener.recv())
                .await
                .expect("probe arrives")
                .expect("notice ok");
            if notice.payload() == probe {
                break;
            }
        }

        let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/disconnect", json!({ "connectionId": id })).await;
        assert_eq!(status, StatusCode::OK, "disconnect: {body}");
        assert_eq!(body["json"]["ok"], true);

        let remaining: Vec<String> = sqlx::query_scalar("SELECT name FROM vault_credentials WHERE \"userId\" = $1 ORDER BY name")
            .bind(&fx.user)
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(remaining, vec!["manual-account".to_string()], "auto logins gone, manual kept");

        // One vault signal for the person (other lanes
        // share this server, so wait for ours).
        let want = format!("vault:{}", fx.user);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let notice = tokio::time::timeout_at(deadline, listener.recv())
                .await
                .expect("signal arrives")
                .expect("notice ok");
            if notice.payload().contains(&want) {
                break;
            }
        }
    })
    .await;
}

/// Case 10: origin removed from the setting: not
/// allowed, pairing refused, disconnect works.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_origin_removed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "removed").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Soon unlisted", ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let id = body["json"]["id"].as_str().unwrap().to_string();

        let remounted = mount(&pool, &fx, "https://other.example.com").await;
        let (status, body) = post(&remounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "status: {body}");
        assert_eq!(body["json"]["available"], true);
        assert_eq!(body["json"]["connections"][0]["allowed"], false);

        let (status, body) = pairing(&remounted.app, "user-token", &id).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "pairing refused: {body}");
        assert_eq!(body["message"], "This provider isn't available here.");

        let (status, body) = post(&remounted.app, "user-token", "/rpc/credentialProviders/disconnect", json!({ "connectionId": id })).await;
        assert_eq!(status, StatusCode::OK, "disconnect still works: {body}");
    })
    .await;
}

/// Case 11: another person (even an organization
/// owner), an API key and a signed-out caller see
/// and change nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_access() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "access").await;
        let mounted = mount(&pool, &fx, SETTING).await;
        let (status, body) = connect(&mounted.app, "user-token", "Private", ORIGIN).await;
        assert_eq!(status, StatusCode::OK);
        let id = body["json"]["id"].as_str().unwrap().to_string();

        let (status, body) = post(&mounted.app, "other-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(connection_ids(&body).is_empty(), "other sees nothing: {body}");
        let (status, body) = post(&mounted.app, "other-token", "/rpc/credentialProviders/disconnect", json!({ "connectionId": id })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "other cannot disconnect: {body}");
        let (status, body) = pairing(&mounted.app, "other-token", &id).await;
        assert_ne!(status, StatusCode::OK, "other cannot pair: {body}");

        // Signed out / unknown token: the guard refuses.
        let (status, _) = post(&mounted.app, "no-such-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // The connection is untouched.
        let (status, body) = post(&mounted.app, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(connection_ids(&body), vec![id]);
    })
    .await;
}
