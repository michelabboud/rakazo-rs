//! ACC-4 gated PG proof: apiKeys.create/list/revoke/settingsPage on
//! Postgres — the identity-confirmation gate (K1), the per-account
//! limit (K3), the preferences signals (K5), the settings page (K6)
//! and least-privilege list/revoke (K7, K8). A key minted through
//! `apiKeys.create` (session) authenticates against the public API
//! from the shared Postgres `api_keys` table — hash only at rest —
//! survives a router restart, and stops working on revoke.

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-api-keys-test-secret-32chars!!";

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: None,
        paired_computers: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env and run one at a time.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

/// SAFETY: gated tests own the process env and run one at a time.
unsafe fn clear_env(keys: &[&str]) {
    for key in keys {
        unsafe { std::env::remove_var(key) };
    }
}

const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
];

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

/// Sign up over HTTP; returns (session token, user id, cookie).
async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Keys"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    let token = body["token"].as_str().unwrap().to_owned();
    let user_id = body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    (token, user_id, cookie)
}

/// The user's newest session row (the stored token is not the
/// cookie token, so look up by user; sign-ins are kept apart by a
/// small sleep where two sessions exist).
async fn session_id_for_user(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT id FROM session WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("session row for user")
}

/// Record an identity confirmation through the auth store's own
/// verification write (the same call the confirm endpoint makes).
async fn confirm(pool: &PgPool, session_id: &str, user_id: &str, expires_at_ms: i64) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    rakazo_api::auth_store_pg::PgAuthStore::new(pool.clone())
        .put_verification(
            &rakazo_auth::identity_confirmation_key(session_id),
            user_id,
            expires_at_ms,
            now_ms,
        )
        .await
        .expect("record identity confirmation");
}

async fn confirm_now(pool: &PgPool, session_id: &str, user_id: &str) {
    let expires = chrono::Utc::now().timestamp_millis() + rakazo_auth::IDENTITY_CONFIRMATION_MS;
    confirm(pool, session_id, user_id, expires).await;
}

async fn create_key(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    name: &str,
) -> reqwest::Response {
    client
        .post(format!("{base}/rpc/apiKeys/create"))
        .header("cookie", cookie)
        .json(&json!({"json": {"name": name}}))
        .send()
        .await
        .unwrap()
}

async fn create_key_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    name: &str,
) -> (String, String) {
    let res = create_key(client, base, cookie, name).await;
    assert_eq!(res.status(), 200, "apiKeys.create over PG");
    let body = res.json::<Value>().await.unwrap()["json"].clone();
    (
        body["id"].as_str().unwrap().to_owned(),
        body["key"].as_str().unwrap().to_owned(),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_account_issued_key_authenticates_public_api() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| exercise(pool, url).await).await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env(&["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"]) };
}

async fn exercise(pool: PgPool, url: String) {
    let base = serve(&url, &pool).await;
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgapikeys-{run}@example.com");
    let (_token, user_id, cookie) = signup(&client, &base, &email).await;

    // Issue through the account router (session actor), after this
    // session's identity confirmation (K1).
    let session_id = session_id_for_user(&pool, &user_id).await;
    confirm_now(&pool, &session_id, &user_id).await;
    let created = client
        .post(format!("{base}/rpc/apiKeys/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"name": "CLI"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "apiKeys.create over PG");
    let created_body = created.json::<Value>().await.unwrap()["json"].clone();
    let plaintext = created_body["key"].as_str().unwrap().to_owned();
    let key_id = created_body["id"].as_str().unwrap().to_owned();
    assert!(plaintext.starts_with("rkz_"), "BA-form key: {plaintext}");
    assert_eq!(
        created_body["lastUsedAt"],
        Value::Null,
        "lastRequest null (K4)"
    );

    // Hash only at rest.
    let row = sqlx::query(r#"SELECT key, "referenceId" FROM api_keys WHERE id = $1"#)
        .bind(&key_id)
        .fetch_one(&pool)
        .await
        .expect("api_keys row persisted");
    let stored = row.get::<String, _>("key");
    assert_ne!(stored, plaintext, "plaintext never stored");
    assert_eq!(
        stored,
        rakazo_auth::hash_api_key(&plaintext),
        "TS hash form"
    );
    assert_eq!(row.get::<String, _>("referenceId"), user_id);

    // The issued key authenticates the public API.
    let authed = client
        .get(format!("{base}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(authed.status(), 200, "issued key opens the public API");
    let wrong = client
        .get(format!("{base}/api/v1/models"))
        .header("authorization", "Bearer [REDACTED]")
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401, "wrong key refused");

    // List shows the row without the secret.
    let listed = client
        .post(format!("{base}/rpc/apiKeys/list"))
        .header("cookie", &cookie)
        .json(&json!({"json": null}))
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200, "apiKeys.list over PG");
    let list_body = listed.json::<Value>().await.unwrap()["json"].clone();
    let entry = list_body
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["id"] == key_id)
        .expect("issued key listed");
    assert!(entry.get("key").is_none(), "list never carries the secret");

    // Restart: still authenticates from the table.
    let base2 = serve(&url, &pool).await;
    let after_restart = client
        .get(format!("{base2}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(after_restart.status(), 200, "key survives restart");

    // Revoke closes it everywhere.
    let revoked = client
        .post(format!("{base2}/rpc/apiKeys/revoke"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"id": key_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200, "apiKeys.revoke over PG");
    let closed = client
        .get(format!("{base2}/api/v1/models"))
        .header("authorization", format!("Bearer {plaintext}"))
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 401, "revoked key refused");
}

async fn api_key_count(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM api_keys WHERE "referenceId" = $1"#)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn security_event_count(pool: &PgPool, user_id: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM security_events WHERE "userId" = $1"#)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Wait for the next `rakazo_events` payload whose topic matches.
async fn next_topic(
    listener: &mut sqlx::postgres::PgListener,
    topic: &str,
    wait: std::time::Duration,
) -> Option<String> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, listener.recv()).await {
            Ok(Ok(notification)) => {
                let payload: Value = serde_json::from_str(notification.payload()).ok()?;
                if payload["topic"] == topic {
                    return Some(payload["payload"].as_str().unwrap_or_default().to_owned());
                }
            }
            _ => return None,
        }
    }
}

/// Acceptance 1 and 2 (K1): no confirmation, another session's
/// confirmation, an expired one, and another person's proof on the
/// same session id are all refused; accounts inserted directly get
/// no bypass.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_require_recent_confirmation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let email = format!("pgkeys-gate-{run}@example.com");
        let (_token, user_id, cookie) = signup(&client, &base, &email).await;
        let session_id = session_id_for_user(&pool, &user_id).await;
        let topic = format!("space-changes:preferences:{user_id}");

        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();

        // (1) No confirmation at all: 403 with the K1 code and
        // message, no row, no signal, no security event.
        let refused = create_key(&client, &base, &cookie, "CLI").await;
        assert_eq!(refused.status(), 403, "no confirmation refused");
        let body = refused.json::<Value>().await.unwrap();
        assert_eq!(body["json"]["code"], "IDENTITY_CONFIRMATION_REQUIRED", "K1 code");
        assert_eq!(body["json"]["message"], "Confirm it's you", "K1 message");
        assert_eq!(api_key_count(&pool, &user_id).await, 0, "no row");
        assert_eq!(security_event_count(&pool, &user_id).await, 0, "no event");
        assert_eq!(
            next_topic(&mut listener, &topic, std::time::Duration::from_millis(700)).await,
            None,
            "no signal for a refusal"
        );

        // (2) This session's confirmation lets the create through.
        confirm_now(&pool, &session_id, &user_id).await;
        assert_eq!(create_key(&client, &base, &cookie, "CLI").await.status(), 200);

        // A second session of the same person has no confirmation.
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let signin = client
            .post(format!("{base}/api/auth/sign-in/email"))
            .json(&json!({"email": email, "password": "correct horse battery"}))
            .send()
            .await
            .unwrap();
        assert_eq!(signin.status(), 200, "second sign-in");
        let token2 = signin.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let cookie2 = format!("better-auth.session_token={token2}");
        let session2 = session_id_for_user(&pool, &user_id).await;
        assert_ne!(session2, session_id);
        let refused2 = create_key(&client, &base, &cookie2, "CLI2").await;
        assert_eq!(refused2.status(), 403, "another session's confirmation is not this");
        assert_eq!(api_key_count(&pool, &user_id).await, 1, "still one key");

        // An expired confirmation for this session is refused too.
        let past = chrono::Utc::now().timestamp_millis() - 1_000;
        confirm(&pool, &session2, &user_id, past).await;
        assert_eq!(
            create_key(&client, &base, &cookie2, "CLI2").await.status(),
            403,
            "expired confirmation refused"
        );

        // Another person's proof stored on this session id: refused.
        let other = format!("user_other_{run}");
        confirm(&pool, &session2, &other, chrono::Utc::now().timestamp_millis() + 60_000).await;
        assert_eq!(
            create_key(&client, &base, &cookie2, "CLI2").await.status(),
            403,
            "another person's proof refused"
        );

        // (1b) An account inserted directly into the tables gets the
        // same gate: no confirmation, no key.
        let org = format!("org_direct_{run}");
        let space = format!("space_direct_{run}");
        let direct_user = format!("user_direct_{run}");
        sqlx::query(
            r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, 'Org', now())"#,
        )
        .bind(&org)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "user" (id, email, name, "updatedAt") VALUES ($1, $2, 'Direct', now())"#,
        )
        .bind(&direct_user)
        .bind(format!("direct-{run}@example.test"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, 'member', now())"#,
        )
        .bind(format!("member-{direct_user}"))
        .bind(&org)
        .bind(&direct_user)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(r#"INSERT INTO "spaces" (id, "organizationId", name) VALUES ($1, $2, 'Space')"#)
            .bind(&space)
            .bind(&org)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO "space_members" (id, "spaceId", "organizationId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, now())"#,
        )
        .bind(format!("sm-{direct_user}"))
        .bind(&space)
        .bind(&org)
        .bind(&direct_user)
        .execute(&pool)
        .await
        .unwrap();
        let direct_token = format!("direct-token-{run}");
        let direct_session = format!("session_direct_{run}");
        sqlx::query(
            r#"INSERT INTO session (id, token, "userId", "expiresAt", "updatedAt")
               VALUES ($1, $2, $3, now() + interval '1 day', now())"#,
        )
        .bind(&direct_session)
        .bind(rakazo_auth::hash_session_token(&direct_token))
        .bind(&direct_user)
        .execute(&pool)
        .await
        .unwrap();
        let direct_cookie = format!("better-auth.session_token={direct_token}");
        let refused3 = create_key(&client, &base, &direct_cookie, "CLI").await;
        assert_eq!(refused3.status(), 403, "directly inserted account is gated");
        assert_eq!(
            refused3.json::<Value>().await.unwrap()["json"]["code"],
            "IDENTITY_CONFIRMATION_REQUIRED"
        );
        confirm_now(&pool, &direct_session, &direct_user).await;
        assert_eq!(
            create_key(&client, &base, &direct_cookie, "CLI").await.status(),
            200,
            "directly inserted account passes with a confirmation"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env(&["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"]) };
}

/// Acceptance 3 (K3): at the limit the next create is a 409, and
/// two racing creates for the last free place pass exactly once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_limit() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    unsafe { std::env::set_var("MAX_API_KEYS_PER_ACCOUNT", "2") };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (_token, user_id, cookie) =
            signup(&client, &base, &format!("pgkeys-limit-{run}@example.com")).await;
        confirm_now(&pool, &session_id_for_user(&pool, &user_id).await, &user_id).await;
        create_key_ok(&client, &base, &cookie, "one").await;
        create_key_ok(&client, &base, &cookie, "two").await;
        let third = create_key(&client, &base, &cookie, "three").await;
        assert_eq!(third.status(), 409, "third key at limit 2 refused");
        let body = third.json::<Value>().await.unwrap();
        assert_eq!(body["json"]["code"], "CONFLICT");
        assert_eq!(
            body["json"]["message"],
            "Delete a key before adding another"
        );

        // One place left, two creates at the same moment: exactly
        // one passes (the user row lock serializes the count).
        let (_token2, user2, cookie2) =
            signup(&client, &base, &format!("pgkeys-race-{run}@example.com")).await;
        confirm_now(&pool, &session_id_for_user(&pool, &user2).await, &user2).await;
        create_key_ok(&client, &base, &cookie2, "one").await;
        let (first, second) = tokio::join!(
            create_key(&client, &base, &cookie2, "race-a"),
            create_key(&client, &base, &cookie2, "race-b"),
        );
        let statuses = [first.status(), second.status()];
        assert_eq!(
            statuses.iter().filter(|s| **s == 200).count(),
            1,
            "exactly one racing create passes: {statuses:?}"
        );
        assert_eq!(statuses.iter().filter(|s| **s == 409).count(), 1);
        assert_eq!(api_key_count(&pool, &user2).await, 2);
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe {
        clear_env(&[
            "RAKAZO_STORE",
            "NODE_ENV",
            "BETTER_AUTH_SECRET",
            "MAX_API_KEYS_PER_ACCOUNT",
        ])
    };
}

/// Acceptance 8 (K3): a bad `MAX_API_KEYS_PER_ACCOUNT` refuses the
/// router build (the server start), like the TS env parse.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_bad_limit_refuses_start() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        for bad in ["0", "abc"] {
            // SAFETY: this test owns its process environment.
            unsafe { std::env::set_var("MAX_API_KEYS_PER_ACCOUNT", bad) };
            let state = rakazo_api::app::AppState {
                database_url: Some(url.clone()),
                pool: Some(pool.clone()),
                device_hub: None,
                paired_computers: None,
            };
            let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                rakazo_api::app::live_router(state)
            }));
            assert!(
                built.is_err(),
                "MAX_API_KEYS_PER_ACCOUNT={bad} refuses the start"
            );
        }
        // SAFETY: this test owns its process environment.
        unsafe { std::env::remove_var("MAX_API_KEYS_PER_ACCOUNT") };
        let state = rakazo_api::app::AppState {
            database_url: Some(url.clone()),
            pool: Some(pool.clone()),
            device_hub: None,
            paired_computers: None,
        };
        let built = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rakazo_api::app::live_router(state)
        }));
        assert!(built.is_ok(), "unset limit builds with the default");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe {
        clear_env(&[
            "RAKAZO_STORE",
            "NODE_ENV",
            "BETTER_AUTH_SECRET",
            "MAX_API_KEYS_PER_ACCOUNT",
        ])
    };
}

/// Acceptance 4, 5, 7 (K5, K7): revoking another person's key is a
/// 404 and the key keeps working; own revoke works once, then 404s;
/// a listener sees exactly one preferences signal for the create
/// and one for the revoke, none for the refusals.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_revoke_and_signals() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (_token_a, user_a, cookie_a) =
            signup(&client, &base, &format!("pgkeys-rev-a-{run}@example.com")).await;
        confirm_now(&pool, &session_id_for_user(&pool, &user_a).await, &user_a).await;
        let (_token_b, user_b, cookie_b) =
            signup(&client, &base, &format!("pgkeys-rev-b-{run}@example.com")).await;
        confirm_now(&pool, &session_id_for_user(&pool, &user_b).await, &user_b).await;

        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();
        let topic_a = format!("space-changes:preferences:{user_a}");
        let wait = std::time::Duration::from_secs(3);

        // Create: exactly one preferences signal for A.
        let (key_a, _plain_a) = create_key_ok(&client, &base, &cookie_a, "mine").await;
        assert_eq!(
            next_topic(&mut listener, &topic_a, wait).await.as_deref(),
            Some("preferences"),
            "create signals preferences once"
        );

        // B's key exists; A revoking it is a 404 with no signal, and
        // the key still authenticates.
        let (_key_b, plain_b) = create_key_ok(&client, &base, &cookie_b, "theirs").await;
        let not_mine = client
            .post(format!("{base}/rpc/apiKeys/revoke"))
            .header("cookie", &cookie_a)
            .json(&json!({"json": {"id": _key_b}}))
            .send()
            .await
            .unwrap();
        assert_eq!(not_mine.status(), 404, "revoke of another's key");
        let still = client
            .get(format!("{base}/api/v1/models"))
            .header("authorization", format!("Bearer {plain_b}"))
            .send()
            .await
            .unwrap();
        assert_eq!(still.status(), 200, "the other key still works");
        assert_eq!(
            next_topic(
                &mut listener,
                &topic_a,
                std::time::Duration::from_millis(700)
            )
            .await,
            None,
            "no signal for the refused revoke"
        );

        // Own revoke: 200, one signal, then the key is dead and a
        // second revoke is the same 404.
        let revoked = client
            .post(format!("{base}/rpc/apiKeys/revoke"))
            .header("cookie", &cookie_a)
            .json(&json!({"json": {"id": key_a}}))
            .send()
            .await
            .unwrap();
        assert_eq!(revoked.status(), 200, "own revoke");
        assert_eq!(
            next_topic(&mut listener, &topic_a, wait).await.as_deref(),
            Some("preferences"),
            "revoke signals preferences once"
        );
        let again = client
            .post(format!("{base}/rpc/apiKeys/revoke"))
            .header("cookie", &cookie_a)
            .json(&json!({"json": {"id": key_a}}))
            .send()
            .await
            .unwrap();
        assert_eq!(again.status(), 404, "second revoke is the same 404");
        assert_eq!(
            next_topic(
                &mut listener,
                &topic_a,
                std::time::Duration::from_millis(700)
            )
            .await,
            None,
            "no signal for the second revoke"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env(&["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"]) };
}

/// Acceptance 6 (K6): `settingsPage` resolves the page path against
/// the configured web origin.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_settings_page() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    unsafe { std::env::set_var("WEB_ORIGIN", "https://example.test") };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (_token, _user, cookie) =
            signup(&client, &base, &format!("pgkeys-page-{run}@example.com")).await;
        let res = client
            .post(format!("{base}/rpc/apiKeys/settingsPage"))
            .header("cookie", &cookie)
            .json(&json!({"json": null}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "settingsPage over PG");
        let body = res.json::<Value>().await.unwrap()["json"].clone();
        assert_eq!(
            body["url"], "https://example.test/account/api-keys",
            "K6 url"
        );
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe {
        clear_env(&[
            "RAKAZO_STORE",
            "NODE_ENV",
            "BETTER_AUTH_SECRET",
            "WEB_ORIGIN",
        ])
    };
}

/// Acceptance 7 (K8, K4): after three creates the list is newest
/// first and carries neither a plain key nor its stored hash.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_list_order_and_secrecy() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (_token, user_id, cookie) =
            signup(&client, &base, &format!("pgkeys-list-{run}@example.com")).await;
        confirm_now(&pool, &session_id_for_user(&pool, &user_id).await, &user_id).await;
        let mut ids = Vec::new();
        let mut plains = Vec::new();
        for name in ["one", "two", "three"] {
            let (id, plain) = create_key_ok(&client, &base, &cookie, name).await;
            ids.push(id);
            plains.push(plain);
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let listed = client
            .post(format!("{base}/rpc/apiKeys/list"))
            .header("cookie", &cookie)
            .json(&json!({"json": null}))
            .send()
            .await
            .unwrap();
        assert_eq!(listed.status(), 200, "apiKeys.list over PG");
        let text = listed.text().await.unwrap();
        for plain in &plains {
            assert!(!text.contains(plain), "list never carries a plain key");
        }
        let hashes: Vec<String> =
            sqlx::query_scalar(r#"SELECT key FROM api_keys WHERE "referenceId" = $1"#)
                .bind(&user_id)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(hashes.len(), 3);
        for hash in &hashes {
            assert!(!text.contains(hash), "list never carries a stored hash");
        }
        let body: Value = serde_json::from_str::<Value>(&text).unwrap()["json"].clone();
        let listed_ids: Vec<&str> = body
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| entry["id"].as_str().unwrap())
            .collect();
        ids.reverse();
        assert_eq!(listed_ids, ids, "newest first");
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env(&["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"]) };
}

/// Acceptance 9: signed out, all four procedures answer 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_api_keys_signed_out() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        for (procedure, input) in [
            ("create", json!({"json": {"name": "CLI"}})),
            ("list", json!({"json": null})),
            ("revoke", json!({"json": {"id": "key_x"}})),
            ("settingsPage", json!({"json": null})),
        ] {
            let res = client
                .post(format!("{base}/rpc/apiKeys/{procedure}"))
                .json(&input)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 401, "signed out {procedure}");
        }
    })
    .await;
    // SAFETY: this test owns its process environment.
    unsafe { clear_env(&["RAKAZO_STORE", "NODE_ENV", "BETTER_AUTH_SECRET"]) };
}
