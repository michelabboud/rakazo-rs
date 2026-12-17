//! ACC-13 gated PG acceptance over HTTP: paired computers
//! (pairing, listing, tie, revokes, refusals, sign-out and reset
//! endings). E2's replaced move has no endpoint yet and is covered
//! by the session_end lib tests; the Node token fixture is pinned
//! in the paired_devices unit tests.

use serde_json::{Value, json};
use sqlx::PgPool;
use std::sync::Arc;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-paired-devices-secret!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", "test-encryption-key-for-device-tests"),
];

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

async fn serve(url: &str, pool: &PgPool) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    // ACC-14: the connect route lives on the hub, so the harness
    // stands one up like a real process (flag-off still unmounts
    // the pair/list routes through their own gate).
    let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> = Arc::new(
        rakazo_db::device_connections::PgDeviceStore::new(pool.clone()),
    );
    let hub = rakazo_adapters::paired_computer::DeviceHub::new(
        store.clone(),
        format!("http://{addr}"),
        std::time::Duration::from_secs(3600),
    );
    let computers = Arc::new(rakazo_adapters::paired_computer::PairedComputers::new(
        store,
        Some(hub.clone()),
        "test-encryption-key-for-device-tests",
        reqwest::Client::new(),
    ));
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: Some(hub),
        paired_computers: Some(computers),
    };
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

struct Account {
    user_id: String,
    cookie: String,
    email: String,
}

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> Account {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(
            &json!({ "email": email, "password": "correct horse battery", "name": "Device User" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    Account {
        user_id: body["user"]["id"].as_str().unwrap().to_owned(),
        cookie: format!(
            "better-auth.session_token={}",
            body["token"].as_str().unwrap()
        ),
        email: email.to_string(),
    }
}

async fn sign_in(client: &reqwest::Client, base: &str, email: &str) -> String {
    let res = client
        .post(format!("{base}/api/auth/sign-in/email"))
        .json(&json!({ "email": email, "password": "correct horse battery" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-in over PG");
    let set_cookie = res
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("better-auth.session_token="))
        .expect("session cookie")
        .to_string();
    set_cookie.split(';').next().unwrap().to_string()
}

async fn session_id_of(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT id FROM "session" WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("session row")
}

async fn space_of(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("sign-up space")
}

async fn pair(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    name: &str,
    platform: &str,
    pairing_key: Option<&str>,
) -> reqwest::Response {
    let mut body = json!({ "name": name, "platform": platform });
    if let Some(key) = pairing_key {
        body["pairingKey"] = json!(key);
    }
    client
        .post(format!("{base}/api/devices/pair"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap()
}

async fn pair_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    name: &str,
    platform: &str,
    pairing_key: Option<&str>,
) -> Value {
    let res = pair(client, base, cookie, name, platform, pairing_key).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, 201, "pair over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()
}

async fn list_devices(client: &reqwest::Client, base: &str, cookie: &str) -> reqwest::Response {
    client
        .get(format!("{base}/api/devices"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
}

async fn device_row(
    pool: &PgPool,
    id: &str,
) -> (String, Option<String>, Option<String>, bool, Option<String>) {
    sqlx::query_as(
        r#"SELECT kind, "sessionId", platform, "revokedAt" IS NOT NULL, "revokedBy"
           FROM user_devices WHERE id = $1"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn event_count(pool: &PgPool, user_id: &str, kind: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM security_events WHERE "userId" = $1 AND type = $2"#)
        .bind(user_id)
        .bind(kind)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Test 1: pairing a computer records the session and kind;
/// a second pairing is a second device.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_pair_records_and_lists() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-pair-{run}@example.com")).await;
        let session_id = session_id_of(&pool, &account.user_id).await;

        let first = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        let device_id = first["deviceId"].as_str().unwrap().to_owned();
        assert_eq!(first["userId"], account.user_id);
        let token = first["token"].as_str().unwrap();
        assert_eq!(token.len(), 64);
        assert!(
            token
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        let row = device_row(&pool, &device_id).await;
        assert_eq!(row.0, "computer");
        assert_eq!(row.1.as_deref(), Some(session_id.as_str()));
        assert_eq!(row.2.as_deref(), Some("darwin"));
        assert!(!row.3);
        let stored_hash: String =
            sqlx::query_scalar(r#"SELECT "tokenHash" FROM user_devices WHERE id = $1"#)
                .bind(&device_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            stored_hash,
            rakazo_auth::sessions::hash_session_token(token)
        );
        assert_ne!(stored_hash, token, "the credential itself is never stored");

        let second = pair_ok(&client, &base, &account.cookie, "Box", "linux", None).await;
        assert_ne!(second["deviceId"], device_id);
        assert_eq!(
            event_count(&pool, &account.user_id, "device.paired").await,
            2
        );

        let listed = list_devices(&client, &base, &account.cookie).await;
        assert_eq!(listed.status(), 200);
        assert_eq!(
            listed
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body = listed.json::<Value>().await.unwrap();
        assert_eq!(body["devices"].as_array().unwrap().len(), 2);
        assert!(body["phones"].as_array().unwrap().is_empty());
    })
    .await;
}

/// Test 2 (HTTP half): the same pairing key under the same session
/// reuses the device and token, once. The derived token includes
/// the user id (TS), so another person pairing the same key gets
/// their own device; the same person under a second session is
/// the reachable key-taken case (401 computer, 409 code mobile).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_pairing_key_reuse_and_taken() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let owner = signup(&client, &base, &format!("dev-key-{run}@example.com")).await;
        let other = signup(&client, &base, &format!("dev-key-o-{run}@example.com")).await;
        let key = "ab".repeat(32);

        let first = pair_ok(&client, &base, &owner.cookie, "Mac", "darwin", Some(&key)).await;
        let again = pair_ok(&client, &base, &owner.cookie, "Mac", "darwin", Some(&key)).await;
        assert_eq!(again["deviceId"], first["deviceId"]);
        assert_eq!(again["token"], first["token"]);
        assert_eq!(event_count(&pool, &owner.user_id, "device.paired").await, 1);

        // Another person derives a different token from the key.
        let others = pair_ok(&client, &base, &other.cookie, "Mac", "darwin", Some(&key)).await;
        assert_ne!(others["deviceId"], first["deviceId"]);
        assert_ne!(others["token"], first["token"]);

        // The same person under a second session: key taken.
        let cookie2 = sign_in(&client, &base, &owner.email).await;
        let res = pair(&client, &base, &cookie2, "Mac", "darwin", Some(&key)).await;
        assert_eq!(res.status(), 401, "same key, second session (computer)");
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Unauthorized");

        // Mobile wording of the same theft.
        let mkey = "cd".repeat(32);
        pair_ok(
            &client,
            &base,
            &owner.cookie,
            "Phone",
            "android",
            Some(&mkey),
        )
        .await;
        let res = pair(&client, &base, &cookie2, "Phone", "android", Some(&mkey)).await;
        assert_eq!(res.status(), 409);
        let body = res.json::<Value>().await.unwrap();
        assert_eq!(body["error"], "Pair again");
        assert_eq!(body["code"], "PAIRING_KEY_TAKEN");
    })
    .await;
}

/// Test 3: ten computers and ten phones max; the eleventh of a
/// kind is refused with its remove message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_kind_limits() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-limit-{run}@example.com")).await;
        for i in 0..10 {
            pair_ok(
                &client,
                &base,
                &account.cookie,
                &format!("Mac {i}"),
                "darwin",
                None,
            )
            .await;
        }
        let res = pair(&client, &base, &account.cookie, "Mac 11", "darwin", None).await;
        assert_eq!(res.status(), 409);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Remove a computer before adding another"
        );
        // Phones have their own limit.
        for i in 0..10 {
            pair_ok(
                &client,
                &base,
                &account.cookie,
                &format!("Phone {i}"),
                "android",
                None,
            )
            .await;
        }
        let res = pair(&client, &base, &account.cookie, "Phone 11", "android", None).await;
        assert_eq!(res.status(), 409);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Remove a phone before adding another"
        );
    })
    .await;
}

/// Test 4: connected and bound come from the connection rows,
/// bound to the earliest-created fresh computer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_list_connected_and_bound() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-list-{run}@example.com")).await;
        let a = pair_ok(&client, &base, &account.cookie, "Alpha", "darwin", None).await;
        let b = pair_ok(&client, &base, &account.cookie, "Beta", "linux", None).await;
        let phone = pair_ok(&client, &base, &account.cookie, "Phone", "android", None).await;
        let a_id = a["deviceId"].as_str().unwrap();
        let b_id = b["deviceId"].as_str().unwrap();
        // Deterministic creation order: A older than B.
        sqlx::query(r#"UPDATE user_devices SET "createdAt" = now() - interval '2 minutes' WHERE id = $1"#)
            .bind(a_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE user_devices SET "createdAt" = now() - interval '1 minute' WHERE id = $1"#)
            .bind(b_id)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO user_device_connections ("deviceId", "connectionId", address, "connectedAt", "heartbeatAt")
               VALUES ($1, $2, '127.0.0.1', now(), now())"#,
        )
        .bind(a_id)
        .bind(format!("conn-a-{run}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO user_device_connections ("deviceId", "connectionId", address, "connectedAt", "heartbeatAt")
               VALUES ($1, $2, '127.0.0.1', now() - interval '2 minutes', now() - interval '80 seconds')"#,
        )
        .bind(b_id)
        .bind(format!("conn-b-{run}"))
        .execute(&pool)
        .await
        .unwrap();

        let listed = list_devices(&client, &base, &account.cookie).await.json::<Value>().await.unwrap();
        let devices = listed["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 2);
        assert_eq!(devices[0]["name"], "Beta", "newest first");
        assert_eq!(devices[0]["connected"], false, "stale heartbeat");
        assert_eq!(devices[0]["bound"], false);
        assert_eq!(devices[1]["name"], "Alpha");
        assert_eq!(devices[1]["connected"], true);
        assert_eq!(devices[1]["bound"], true, "the fresh one is bound");
        assert_eq!(listed["phones"].as_array().unwrap().len(), 1);
        assert_eq!(listed["phones"][0]["deviceId"], phone["deviceId"]);

        // A's heartbeat goes stale: nothing is bound or connected.
        sqlx::query(r#"UPDATE user_device_connections SET "heartbeatAt" = now() - interval '80 seconds' WHERE "deviceId" = $1"#)
            .bind(a_id)
            .execute(&pool)
            .await
            .unwrap();
        let listed = list_devices(&client, &base, &account.cookie).await.json::<Value>().await.unwrap();
        for device in listed["devices"].as_array().unwrap() {
            assert_eq!(device["connected"], false);
            assert_eq!(device["bound"], false);
        }

        // B heartbeats again: B becomes the bound computer.
        sqlx::query(r#"UPDATE user_device_connections SET "heartbeatAt" = now() WHERE "deviceId" = $1"#)
            .bind(b_id)
            .execute(&pool)
            .await
            .unwrap();
        let listed = list_devices(&client, &base, &account.cookie).await.json::<Value>().await.unwrap();
        let beta = &listed["devices"][0];
        assert_eq!(beta["connected"], true);
        assert_eq!(beta["bound"], true);
    })
    .await;
}

/// Test 5: a revoked device's key refuses with the remove message,
/// and its bearer no longer authenticates.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_revoked_key_refuses() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-rev-{run}@example.com")).await;
        let key = "ef".repeat(32);
        let paired = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", Some(&key)).await;
        let device_id = paired["deviceId"].as_str().unwrap().to_owned();
        let token = paired["token"].as_str().unwrap().to_owned();

        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204);
        assert_eq!(
            device_row(&pool, &device_id).await.4.as_deref(),
            Some("owner")
        );

        let res = pair(&client, &base, &account.cookie, "Mac", "darwin", Some(&key)).await;
        assert_eq!(res.status(), 409, "revoked key is refused");
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Remove a computer before adding another"
        );

        let res = client
            .delete(format!("{base}/api/devices/self"))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "revoked bearer");
        assert_eq!(
            event_count(&pool, &account.user_id, "device.revoked").await,
            1
        );
    })
    .await;
}

/// Test 6: bearer formats are exact; a valid bearer ties (no-op
/// when already tied), revokes itself once, then refuses.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_bearer_formats_and_self() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-bearer-{run}@example.com")).await;

        // A token with a letter, so uppercasing changes it.
        let mut paired = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        while !paired["token"]
            .as_str()
            .unwrap()
            .bytes()
            .any(|b| (b'a'..=b'f').contains(&b))
        {
            paired = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        }
        let token = paired["token"].as_str().unwrap().to_owned();
        let tie = |auth: String| {
            let client = client.clone();
            let base = base.clone();
            let cookie = account.cookie.clone();
            async move {
                client
                    .post(format!("{base}/api/devices/self/session"))
                    .header("cookie", cookie)
                    .header("authorization", auth)
                    .send()
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            tie(format!("bearer {token}")).await.status(),
            401,
            "scheme case"
        );
        assert_eq!(
            tie("Bearer abc".to_string()).await.status(),
            401,
            "too short"
        );
        assert_eq!(
            tie(format!("Bearer {}", token.to_uppercase()))
                .await
                .status(),
            401,
            "uppercase hex"
        );
        assert_eq!(
            tie(format!("Bearer {token}x")).await.status(),
            401,
            "too long"
        );
        assert_eq!(
            tie(format!("Bearer {}", "0".repeat(64))).await.status(),
            401,
            "wrong token"
        );
        assert_eq!(
            tie(format!("Bearer {token}")).await.status(),
            204,
            "valid tie is a no-op here"
        );

        // Self-revoke by bearer, once.
        let res = client
            .delete(format!("{base}/api/devices/self"))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204);
        assert_eq!(
            device_row(&pool, paired["deviceId"].as_str().unwrap())
                .await
                .4
                .as_deref(),
            Some("device")
        );
        let res = client
            .delete(format!("{base}/api/devices/self"))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "again is refused");
    })
    .await;
}

/// Test 8 (E1): sign-out revokes the devices tied to that session
/// only; signing out twice is fine.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_sign_out_revokes_only_its_session() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-out-{run}@example.com")).await;
        let cookie2 = sign_in(&client, &base, &account.email).await;

        let paired = pair_ok(&client, &base, &cookie2, "Mac", "darwin", None).await;
        let device_id = paired["deviceId"].as_str().unwrap().to_owned();
        let token = paired["token"].as_str().unwrap().to_owned();

        // Signing out the OTHER session leaves the device live.
        let res = client
            .post(format!("{base}/api/auth/sign-out"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert!(!device_row(&pool, &device_id).await.3, "still paired");

        // Signing out the paired session revokes it (by session).
        let res = client
            .post(format!("{base}/api/auth/sign-out"))
            .header("cookie", &cookie2)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let row = device_row(&pool, &device_id).await;
        assert!(row.3, "revoked with its session");
        assert_eq!(row.4.as_deref(), Some("session"));
        assert_eq!(
            event_count(&pool, &account.user_id, "device.revoked").await,
            1
        );

        // The bearer is dead, and a second sign-out is fine.
        let res = client
            .post(format!("{base}/api/devices/self/session"))
            .header("cookie", &cookie2)
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        let res = client
            .post(format!("{base}/api/auth/sign-out"))
            .header("cookie", &cookie2)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "twice is fine");
    })
    .await;
}

/// Test 9 (T1): an untied computer ties to the cookie session
/// once; a second tie changes nothing. Foreign bearer + session
/// is 403; no cookie is 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_tie_once() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-tie-{run}@example.com")).await;
        let other = signup(&client, &base, &format!("dev-tie-o-{run}@example.com")).await;
        let session_id = session_id_of(&pool, &account.user_id).await;

        let bare_token = "cd".repeat(32);
        let hash = rakazo_auth::sessions::hash_session_token(&bare_token);
        let device_id = format!("device-seed-{run}");
        sqlx::query(
            r#"INSERT INTO user_devices (id, "userId", name, platform, "tokenHash", "sessionId", kind)
               VALUES ($1, $2, 'Seeded', 'linux', $3, NULL, 'computer')"#,
        )
        .bind(&device_id)
        .bind(&account.user_id)
        .bind(&hash)
        .execute(&pool)
        .await
        .unwrap();

        // No cookie: 401. Another person's cookie: 403.
        let res = client
            .post(format!("{base}/api/devices/self/session"))
            .header("authorization", format!("Bearer {bare_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        let res = client
            .post(format!("{base}/api/devices/self/session"))
            .header("cookie", &other.cookie)
            .header("authorization", format!("Bearer {bare_token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);

        async fn tie(
            client: &reqwest::Client,
            base: &str,
            cookie: &str,
            bare_token: &str,
        ) -> reqwest::Response {
            client
                .post(format!("{base}/api/devices/self/session"))
                .header("cookie", cookie)
                .header("authorization", format!("Bearer {bare_token}"))
                .send()
                .await
                .unwrap()
        }
        assert_eq!(tie(&client, &base, &account.cookie, &bare_token).await.status(), 204);
        assert_eq!(device_row(&pool, &device_id).await.1.as_deref(), Some(session_id.as_str()));
        assert_eq!(event_count(&pool, &account.user_id, "device.tied").await, 1);

        assert_eq!(tie(&client, &base, &account.cookie, &bare_token).await.status(), 204, "second tie is a no-op");
        assert_eq!(event_count(&pool, &account.user_id, "device.tied").await, 1);
        assert_eq!(device_row(&pool, &device_id).await.1.as_deref(), Some(session_id.as_str()));
    })
    .await;
}

async fn seed_page_app(pool: &PgPool, id: &str, user_id: &str, session_id: &str, space: &str) {
    let org = format!("org-{space}");
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt") VALUES ($1, 'O', $2, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(&org)
    .bind(format!("slug-{space}"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdByUserId")
           VALUES ($1, $2, 'S', $3) ON CONFLICT DO NOTHING"#,
    )
    .bind(space)
    .bind(&org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO pages (id, "spaceId", "userId", title) VALUES ($1, $2, $3, 'P')
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("page-{id}"))
    .bind(space)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO page_apps (id, "pageId", "userId", "spaceId", "sessionId", "tokenHash")
           VALUES ($1, $2, $3, $4, $5, $6)"#,
    )
    .bind(id)
    .bind(format!("page-{id}"))
    .bind(user_id)
    .bind(space)
    .bind(session_id)
    .bind(format!("phash-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

/// Test 10 (E6 reset): a password reset ends every session, the
/// page apps, and both paired devices.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_password_reset_ends_everything() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-reset-{run}@example.com")).await;
        let session_id = session_id_of(&pool, &account.user_id).await;
        let space = space_of(&pool, &account.user_id).await;
        let computer = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        let phone = pair_ok(&client, &base, &account.cookie, "Phone", "android", None).await;
        seed_page_app(&pool, &format!("app-reset-{run}"), &account.user_id, &session_id, &space).await;

        let token = format!("reset-token-{run}");
        let identifier = rakazo_auth::sessions::reset_password_identifier(&token);
        for (index, (ident, value)) in [
            (identifier.clone(), account.user_id.clone()),
            (format!("reset-address:{identifier}"), account.email.clone()),
        ]
        .iter()
        .enumerate()
        {
            sqlx::query(
                r#"INSERT INTO "verification" (id, identifier, value, "expiresAt", "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, now() + interval '1 hour', now(), now())"#,
            )
            .bind(format!("ver-reset-{run}-{index}"))
            .bind(ident)
            .bind(value)
            .execute(&pool)
            .await
            .unwrap();
        }

        let res = client
            .post(format!("{base}/api/auth/reset-password"))
            .json(&json!({ "token": token, "newPassword": "brand new battery horse" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "reset over PG");

        let sessions: i64 =
            sqlx::query_scalar(r#"SELECT COUNT(*) FROM "session" WHERE "userId" = $1"#)
                .bind(&account.user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(sessions, 0);
        for paired in [&computer, &phone] {
            let row = device_row(&pool, paired["deviceId"].as_str().unwrap()).await;
            assert!(row.3, "device revoked by reset");
            assert_eq!(row.4.as_deref(), Some("session"));
        }
        let apps: i64 =
            sqlx::query_scalar(r#"SELECT COUNT(*) FROM page_apps WHERE "userId" = $1"#)
                .bind(&account.user_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(apps, 0, "page apps ended");
        assert_eq!(event_count(&pool, &account.user_id, "device.revoked").await, 2);
    })
    .await;
}

/// Test 11: the refusal ladder — no session, bearer only, evil
/// origin, wrong content type, oversized body, bad shape.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_refusals() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-ref-{run}@example.com")).await;
        let body = json!({ "name": "Mac", "platform": "darwin" });

        // No session at all.
        let res = client
            .post(format!("{base}/api/devices/pair"))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Unauthorized");

        // Bearer only (a device credential is not a session).
        let paired = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        let res = client
            .post(format!("{base}/api/devices/pair"))
            .header("authorization", format!("Bearer {}", paired["token"]))
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401, "bearer alone does not pair");

        // Untrusted Origin, even above the content-type check.
        let res = client
            .post(format!("{base}/api/devices/pair"))
            .header("cookie", &account.cookie)
            .header("origin", "https://evil.example")
            .header("content-type", "text/plain")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Forbidden");

        // Wrong content type.
        let res = client
            .post(format!("{base}/api/devices/pair"))
            .header("cookie", &account.cookie)
            .header("content-type", "text/plain")
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 415);
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Expected JSON");

        // Oversized body.
        let big = json!({ "name": "x".repeat(5000), "platform": "darwin" });
        let res = client
            .post(format!("{base}/api/devices/pair"))
            .header("cookie", &account.cookie)
            .json(&big)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 413);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Request too large"
        );

        // Bad shapes.
        for bad in [
            json!({ "name": "", "platform": "darwin" }),
            json!({ "name": "x".repeat(129), "platform": "darwin" }),
            json!({ "name": "Mac", "platform": "plan9" }),
            json!({ "name": "Mac", "platform": "darwin", "pairingKey": "short" }),
            json!({ "name": 7, "platform": "darwin" }),
        ] {
            let res = client
                .post(format!("{base}/api/devices/pair"))
                .header("cookie", &account.cookie)
                .json(&bad)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 400, "bad shape {bad}");
            assert_eq!(
                res.json::<Value>().await.unwrap()["error"],
                "Invalid device"
            );
        }
    })
    .await;
}

/// Test 12: owner revoke — foreign and unknown ids are 404,
/// the owner's own device revokes once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_owner_revoke() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-own-{run}@example.com")).await;
        let other = signup(&client, &base, &format!("dev-own-o-{run}@example.com")).await;
        let paired = pair_ok(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        let device_id = paired["deviceId"].as_str().unwrap().to_owned();

        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &other.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Not found");
        assert!(!device_row(&pool, &device_id).await.3);

        let res = client
            .delete(format!("{base}/api/devices/nope-{run}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404);

        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204);
        assert_eq!(
            device_row(&pool, &device_id).await.4.as_deref(),
            Some("owner")
        );

        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 404, "again is not found");
    })
    .await;
}

/// Test 13: connect always answers the upgrade refusal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_connect_refuses() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-conn-{run}@example.com")).await;
        for cookie in [None, Some(account.cookie.as_str())] {
            let mut req = client.get(format!("{base}/api/devices/connect"));
            if let Some(cookie) = cookie {
                req = req.header("cookie", cookie);
            }
            let res = req.send().await.unwrap();
            assert_eq!(res.status(), 426);
            assert_eq!(
                res.json::<Value>().await.unwrap()["error"],
                "Upgrade required"
            );
        }
    })
    .await;
}

/// Test 14: with USER_DEVICES_ENABLED=false nothing is mounted.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_flag_off_unmounted() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        std::env::set_var("USER_DEVICES_ENABLED", "false");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-off-{run}@example.com")).await;
        let res = pair(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        assert_eq!(res.status(), 404, "flag off: pair is not mounted");
        let res = list_devices(&client, &base, &account.cookie).await;
        assert_eq!(res.status(), 404, "flag off: list is not mounted");
    })
    .await;
    // SAFETY: restore the process env for later tests in this process.
    unsafe { std::env::remove_var("USER_DEVICES_ENABLED") };
}

/// Test 15: device headers carry no-store on pair and list.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_paired_no_store_headers() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("dev-hdr-{run}@example.com")).await;
        let res = pair(&client, &base, &account.cookie, "Mac", "darwin", None).await;
        assert_eq!(
            res.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(res.status(), 201);
        let res = client
            .get(format!("{base}/api/devices/connect"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
    })
    .await;
}
