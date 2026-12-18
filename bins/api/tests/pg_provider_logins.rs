#![allow(dead_code, clippy::too_many_arguments)]

//! ORG-29 acceptance over a fake ECP1 provider server
//! (it verifies request signatures and signs answers):
//! sync creating logins (case 1, L3/L4/M6), invalid
//! catalog items left out (case 2), list freshness
//! (case 3, M1), server off and slow (case 4, L5/M1),
//! one read per connection (case 5, L1/L2), item
//! changes (case 6, M5), racing mirrors (case 7, M4),
//! lease lost mid-mirror (case 8, M9), a vault in
//! step (case 9, M3), origin removed (case 10),
//! two vaults (case 11), overwrite refusals (case 12,
//! V2), saveLogin texts (case 13, R4-R7), a full vault
//! (case 14, M7), an unreadable login (case 15, M7/R2)
//! and access (case 16).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::rpc_providers_pg::{ProvidersPgState, router_with_guard as providers_router};
use rakazo_api::rpc_vault_pg::{VaultPgState, router_with_guard as vault_router};
use rakazo_auth::provider_protocol::{
    PayloadScope, canonical_request, same_hex, seal_provider_payload, sign_provider_request,
    sign_provider_response,
};
use rakazo_contracts::ids::Actor;
use rakazo_db::secrets::store::{PutOptions, SecretStore};
use rakazo_db::vault::providers::store::{StoredCatalog, load_catalog, load_mirror_mark};

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";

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

/// The fake provider: verifies ECP1 signatures, seals
/// catalogs, counts requests, and can delay, fail or
/// drop answers per test.
struct FakeProvider {
    items: Arc<std::sync::Mutex<Vec<Value>>>,
    saves: bool,
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
    status_override: Arc<std::sync::Mutex<Option<u16>>>,
    drop_conn: Arc<std::sync::atomic::AtomicBool>,
    handshakes: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    user_id: String,
    master_key: Arc<std::sync::Mutex<Vec<u8>>>,
    port: u16,
    origin: String,
}

impl FakeProvider {
    async fn start(user_id: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let provider = FakeProvider {
            items: Arc::new(std::sync::Mutex::new(Vec::new())),
            saves: false,
            delay_ms: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            status_override: Arc::new(std::sync::Mutex::new(None)),
            drop_conn: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            handshakes: Arc::new(AtomicUsize::new(0)),
            requests: Arc::new(AtomicUsize::new(0)),
            user_id: user_id.to_string(),
            master_key: Arc::new(std::sync::Mutex::new((1u8..=32).collect())),
            port,
            origin: format!("http://127.0.0.1:{port}"),
        };
        let me = provider.clone_parts();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                let me = me.clone_parts();
                tokio::spawn(async move {
                    me.handle(socket).await;
                });
            }
        });
        provider
    }

    fn clone_parts(&self) -> FakeProvider {
        FakeProvider {
            items: Arc::clone(&self.items),
            saves: self.saves,
            delay_ms: Arc::clone(&self.delay_ms),
            status_override: Arc::clone(&self.status_override),
            drop_conn: Arc::clone(&self.drop_conn),
            handshakes: Arc::clone(&self.handshakes),
            requests: Arc::clone(&self.requests),
            user_id: self.user_id.clone(),
            master_key: Arc::clone(&self.master_key),
            port: self.port,
            origin: self.origin.clone(),
        }
    }

    fn set_items(&self, items: Vec<Value>) {
        *self.items.lock().unwrap() = items;
    }

    fn count(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    async fn handle(&self, mut socket: tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(end) = find(&buf, b"\r\n\r\n") {
                        break end + 4;
                    }
                    if buf.len() > 65_536 {
                        return;
                    }
                }
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.lines();
        let request_line = lines.next().unwrap_or_default().to_string();
        let mut headers: HashMap<String, String> = HashMap::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_lowercase(), value.trim().to_string());
            }
        }
        let content_length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        let body = &buf[header_end..header_end + content_length];
        let parts: Vec<&str> = request_line.split_whitespace().collect();
        let (method, path) = (
            parts.first().unwrap_or(&"").to_string(),
            parts.get(1).unwrap_or(&"").to_string(),
        );
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.drop_conn.load(Ordering::SeqCst) {
            return; // close without answering
        }
        let delay = self.delay_ms.load(Ordering::SeqCst);
        if delay > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        }
        let nonce = headers.get("x-ecp-nonce").cloned().unwrap_or_default();
        let ts = headers.get("x-ecp-ts").cloned().unwrap_or_default();
        let sig = headers.get("x-ecp-sig").cloned().unwrap_or_default();
        let connection_id = headers
            .get("x-ecp-connection")
            .cloned()
            .unwrap_or_default();
        let master_key = self.master_key.lock().unwrap().clone();
        let master: &[u8] = &master_key;
        // The master key reaches the fake only through the
        // pairing the test performs (set_pairing below);
        // until then every signature fails like a real
        // unpaired provider would refuse.
        let expected = sign_provider_request(
            master,
            &canonical_request(&method, &path, &ts, &nonce, &String::from_utf8_lossy(body)),
        );
        if !same_hex(&expected, &sig) {
            let _ = socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\ncontent-length: 24\r\n\r\n{\"error\":\"unauthorized\"}")
                .await;
            return;
        }
        let status_override = *self.status_override.lock().unwrap();
        if let Some(status) = status_override {
            let payload = format!("{{\"error\":\"status{status}\"}}");
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n{}",
                payload.len(),
                payload
            );
            let _ = socket.write_all(response.as_bytes()).await;
            return;
        }
        self.handshakes.fetch_add(1, Ordering::SeqCst);
        let items = self.items.lock().unwrap().clone();
        let mut catalog = json!({ "items": items });
        if self.saves {
            catalog["saves"] = json!(true);
        }
        let scope = PayloadScope {
            kind: "catalog",
            connection_id: &connection_id,
            item_id: "",
            origin: "",
            nonce: &nonce,
        };
        let sealed = seal_provider_payload(master, &scope, &catalog.to_string(), &[9u8; 12])
            .expect("seal catalog");
        let answer = json!({
            "v": 1,
            "connectionId": connection_id,
            "userId": self.user_id,
            "nonce": nonce,
            "status": "ok",
            "payload": sealed,
        })
        .to_string();
        let signature = sign_provider_response(master, &nonce, 200, answer.as_bytes());
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nx-ecp-sig: {}\r\n\r\n{}",
            answer.len(),
            signature,
            answer
        );
        let _ = socket.write_all(response.as_bytes()).await;
    }

    /// After pairing, the fake holds the connection's
    /// master key (it read it from the pairing string
    /// the way the real provider would).
    fn set_master_key(&self, key: Vec<u8>) {
        *self.master_key.lock().unwrap() = key;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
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
    providers: axum::Router,
    vault: axum::Router,
}

async fn mount(pool: &PgPool, fx: &Fx, setting: &str) -> Mounted {
    let mut tokens = HashMap::new();
    for (token, user, space, session) in [
        ("user-token", &fx.user, &fx.space_a, Some("session-user")),
        ("user-b-token", &fx.user, &fx.space_b, Some("session-user-b")),
        ("other-token", &fx.other, &fx.space_a, Some("session-other")),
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
    let guard = || SignedInGuard::new(ActorResolver::static_map(tokens.clone()));
    let auth = Arc::new(AuthStore::new_in_memory());
    for (session, user) in [
        ("session-user", &fx.user),
        ("session-user-b", &fx.user),
        ("session-other", &fx.other),
    ] {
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
    let store = || Arc::new(SecretStore::with_key(AUTH_SECRET.to_string()));
    let providers_state = ProvidersPgState::new(
        pool.clone(),
        store(),
        None,
        Arc::clone(&auth),
        setting.to_string(),
    );
    let vault_state = VaultPgState {
        pool: pool.clone(),
        store: store(),
        ring: None,
        transport: Arc::clone(&providers_state.transport),
        origins_setting: setting.to_string(),
    };
    Mounted {
        providers: providers_router(providers_state, Some(guard())),
        vault: vault_router(vault_state, guard()),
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

fn item(id: &str, title: &str, urls: &[&str]) -> Value {
    json!({
        "id": id,
        "title": title,
        "urls": urls,
        "fields": [
            { "label": "Username", "hidden": false },
            { "label": "Password", "hidden": true },
        ],
        "revision": 1,
    })
}

/// Connects and pairs, handing the master key to the fake.
async fn connect_and_pair(
    mounted: &Mounted,
    fake: &FakeProvider,
    token: &str,
    label: &str,
) -> String {
    let (status, body) = post(
        &mounted.providers,
        token,
        "/rpc/credentialProviders/connect",
        json!({ "label": label, "origin": fake.origin }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "connect: {body}");
    let id = body["json"]["id"].as_str().unwrap().to_string();
    let (status, body) = post(
        &mounted.providers,
        token,
        "/rpc/credentialProviders/createPairing",
        json!({ "connectionId": id }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "pairing: {body}");
    let pairing = body["json"]["pairing"].as_str().unwrap();
    let key_text = pairing.rsplit('.').next().unwrap();
    let key = rakazo_auth::provider_protocol::decode_base64url(key_text).unwrap();
    fake.set_master_key(key);
    id
}

async fn sync(mounted: &Mounted, token: &str, connection_id: &str) -> (StatusCode, Value) {
    post(
        &mounted.providers,
        token,
        "/rpc/credentialProviders/sync",
        json!({ "connectionId": connection_id }),
    )
    .await
}

async fn vault_list(mounted: &Mounted, token: &str, body: Value) -> (StatusCode, Value) {
    post(&mounted.vault, token, "/rpc/vault/list", body).await
}

fn vault_names(body: &Value) -> Vec<String> {
    body["json"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row["name"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn three_items() -> Vec<Value> {
    vec![
        item("item_mail", "Mail", &["https://mail.example.com/login"]),
        item("item_bank", "Bank", &["https://bank.example.com/auth", "https://bank.example.com/login"]),
        item("item_shop", "Shop", &["https://shop.example.com/signin"]),
    ]
}

/// Case 1: pair, sync three items to three logins;
/// a remount still shows them in the vault list.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_sync_creates_logins() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "sync").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, body) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK, "sync: {body}");
        assert_eq!(body["json"]["items"].as_array().map(|a| a.len()), Some(3));

        let (status, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "vault list: {body}");
        let mut names = vault_names(&body);
        names.sort();
        assert_eq!(names, vec!["bank".to_string(), "mail".to_string(), "shop".to_string()]);
        let mail = body["json"].as_array().unwrap().iter().find(|r| r["name"] == "mail").unwrap();
        assert_eq!(mail["origin"], "https://mail.example.com");
        let bank = body["json"].as_array().unwrap().iter().find(|r| r["name"] == "bank").unwrap();
        assert_eq!(bank["origin"], "https://bank.example.com", "first site: {bank}");

        // Restart: a fresh mount over the same pool.
        let remounted = mount(&pool, &fx, &fake.origin).await;
        let (status, body) = vault_list(&remounted, "user-token", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(vault_names(&body).len(), 3, "after restart: {body}");

        // The logins route lists them with their fields.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/logins", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "logins: {body}");
        assert_eq!(body["json"].as_array().map(|a| a.len()), Some(3));
        let first = &body["json"][0];
        assert_eq!(first["connectionId"], id);
        assert_eq!(first["fields"][0]["label"], "Username");
    })
    .await;
}

/// Case 2: an item whose field labels differ only in
/// case is left out; the rest counts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_bad_item_left_out() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "baditem").await;
        let fake = FakeProvider::start(&fx.user).await;
        let mut bad = item("item_bad", "Bad", &["https://bad.example.com"]);
        bad["fields"] = json!([
            { "label": "Username", "hidden": false },
            { "label": "username", "hidden": true },
        ]);
        fake.set_items(vec![
            item("item_good", "Good", &["https://good.example.com"]),
            bad,
        ]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, body) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK, "sync: {body}");
        assert_eq!(body["json"]["items"].as_array().map(|a| a.len()), Some(1));
        let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(vault_names(&body), vec!["good".to_string()]);
    })
    .await;
}

async fn rewrite_catalog_tried_at(pool: &PgPool, user: &str, connection_id: &str, tried_at: &str) {
    let store = SecretStore::with_key(AUTH_SECRET.to_string());
    let connection = rakazo_db::vault::providers::store::load_connection(pool, &store, user, connection_id)
        .await
        .unwrap()
        .expect("connection stored");
    let mut catalog: StoredCatalog = load_catalog(pool, &store, user, &connection)
        .await
        .unwrap()
        .expect("catalog stored");
    catalog.tried_at = tried_at.to_string();
    let text = serde_json::to_string(&catalog).unwrap();
    let row_id = format!("rewrite-{connection_id}");
    let sealed = store
        .put(pool, &text, PutOptions { record_id: Some(row_id.clone()), ephemeral: false })
        .await
        .unwrap();
    sqlx::query("DELETE FROM secrets WHERE \"userId\" = $1 AND kind = $2")
        .bind(user)
        .bind(format!("credential-provider-catalog:{connection_id}"))
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(
        r#"INSERT INTO secrets (id, "userId", "spaceId", kind, ciphertext)
           VALUES ($1, $2, NULL, $3, $4)"#,
    )
    .bind(&row_id)
    .bind(user)
    .bind(format!("credential-provider-catalog:{connection_id}"))
    .bind(&sealed.reference)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 3: a second read within ten minutes asks
/// nothing; after ten minutes it asks again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_freshness() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fresh").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fake.count(), 1, "one catalog request");

        let (status, _) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fake.count(), 1, "fresh list is not re-read");

        rewrite_catalog_tried_at(&pool, &fx.user, &id, "2020-01-01T00:00:00.000Z").await;
        let (status, _) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fake.count(), 2, "stale list is re-read");
    })
    .await;
}

/// Case 4: server off — the vault list answers, the
/// items stay, triedAt moved. Slow server — the list
/// answers after the wait, and the login lands later.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_slow_and_down() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "slow").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![item("item_one", "One", &["https://one.example.com"])]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        // Down: drop answers. triedAt must move (a failed read is noted).
        fake.drop_conn.store(true, Ordering::SeqCst);
        rewrite_catalog_tried_at(&pool, &fx.user, &id, "2020-01-01T00:00:00.000Z").await;
        let started = std::time::Instant::now();
        let (status, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "list answers while down: {body}");
        assert!(started.elapsed() < std::time::Duration::from_secs(25), "answered in time: {:?}", started.elapsed());
        assert_eq!(vault_names(&body), vec!["one".to_string()], "items stay");

        // Slow: 4 s answer, the list waits at most 3 s, then the new login lands.
        fake.drop_conn.store(false, Ordering::SeqCst);
        fake.set_items(vec![
            item("item_one", "One", &["https://one.example.com"]),
            item("item_two", "Two", &["https://two.example.com"]),
        ]);
        fake.delay_ms.store(4000, Ordering::SeqCst);
        rewrite_catalog_tried_at(&pool, &fx.user, &id, "2020-01-01T00:00:00.000Z").await;
        let started = std::time::Instant::now();
        let (status, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        let elapsed = started.elapsed();
        assert!(elapsed >= std::time::Duration::from_millis(2500), "waited ~3s: {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(12), "did not wait for slow answer: {elapsed:?}");
        assert_eq!(vault_names(&body), vec!["one".to_string()], "not yet mirrored");

        fake.delay_ms.store(0, Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
            if vault_names(&body).contains(&"two".to_string()) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "late mirror lands");
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
    .await;
}

/// Case 5: ten reads at once in one process, five
/// from a second mount: one provider request.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_one_read() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "oneread").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        fake.delay_ms.store(1500, Ordering::SeqCst);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        fake.delay_ms.store(1500, Ordering::SeqCst);

        let mut tasks = Vec::new();
        for _ in 0..10 {
            let app = mounted.providers.clone();
            let id = id.clone();
            tasks.push(tokio::spawn(async move {
                post(&app, "user-token", "/rpc/credentialProviders/sync", json!({ "connectionId": id })).await
            }));
        }
        let second = mount(&pool, &fx, &fake.origin).await;
        let mut second_tasks = Vec::new();
        for _ in 0..5 {
            let app = second.providers.clone();
            let id = id.clone();
            second_tasks.push(tokio::spawn(async move {
                post(&app, "user-token", "/rpc/credentialProviders/sync", json!({ "connectionId": id })).await
            }));
        }
        for task in tasks.into_iter().chain(second_tasks) {
            let (status, body) = task.await.expect("sync task");
            assert_eq!(status, StatusCode::OK, "sync: {body}");
        }
        assert_eq!(fake.count(), 1, "one provider request, saw {}", fake.count());
        let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(vault_names(&body).len(), 3);
    })
    .await;
}

/// Case 6: an item removed (auto login goes, a
/// renamed one stays), a new field (fields follow),
/// a changed first site (auto login moves).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_item_changes() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "changes").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![
            item("item_keep", "Keep", &["https://keep.example.com"]),
            item("item_gone", "Gone", &["https://gone.example.com"]),
            item("item_move", "Move", &["https://old.example.com", "https://new.example.com"]),
        ]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        // The person renames "gone": it becomes theirs.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "name": "gone", "title": "My gone login" })).await;
        assert_eq!(status, StatusCode::OK, "rename: {body}");

        let mut keep_v2 = item("item_keep", "Keep", &["https://keep.example.com"]);
        keep_v2["fields"] = json!([
            { "label": "Email", "hidden": false },
            { "label": "Password", "hidden": true },
        ]);
        fake.set_items(vec![
            keep_v2,
            item("item_move", "Move", &["https://new.example.com"]),
        ]);
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        let (_, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/logins", json!(null)).await;
        let logins = body["json"].as_array().unwrap().clone();
        let by_name: std::collections::HashMap<&str, &Value> =
            logins.iter().map(|l| (l["name"].as_str().unwrap(), l)).collect();
        // Renamed login stays (its item is gone, but it is theirs now).
        assert!(by_name.contains_key("gone"), "renamed stays: {by_name:?}");
        // Keep followed the new fields.
        assert_eq!(by_name["keep"]["fields"][0]["label"], "Email");
        // Move is at its new first site.
        assert_eq!(by_name["move"]["site"], "https://new.example.com");
    })
    .await;
}

/// Case 7: two mirrors of one vault at once, twenty
/// rounds: one login per item each time.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_racing_mirrors() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "mirrorrace").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        for round in 0..20 {
            sqlx::query("DELETE FROM vault_credentials WHERE \"userId\" = $1")
                .bind(&fx.user)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("DELETE FROM secrets WHERE \"userId\" = $1 AND kind LIKE 'credential-provider-mirror:%'")
                .bind(&fx.user)
                .execute(&pool)
                .await
                .unwrap();
            let a = {
                let m = mount(&pool, &fx, &fake.origin).await;
                let id = id.clone();
                tokio::spawn(async move { sync(&m, "user-token", &id).await })
            };
            let b = {
                let m = mount(&pool, &fx, &fake.origin).await;
                let id = id.clone();
                tokio::spawn(async move { sync(&m, "user-token", &id).await })
            };
            let _ = a.await;
            let _ = b.await;
            let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
            let mut names = vault_names(&body);
            names.sort();
            assert_eq!(
                names,
                vec!["bank".to_string(), "mail".to_string(), "shop".to_string()],
                "round {round}"
            );
        }
    })
    .await;
}

/// Case 8: the lease is lost mid-mirror: the mark is
/// not stored. Staged by holding the vault user lock
/// so the first write waits; the lease is expired
/// while it waits, so later write checks fail.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_lease_lost() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "leaselost").await;
        let fake = FakeProvider::start(&fx.user).await;
        let five = |rev: i64| -> Vec<Value> {
            (0..5)
                .map(|i| {
                    let mut it = item(&format!("item_{i}"), &format!("Item {i}"), &[&format!("https://s{i}.example.com")]);
                    it["revision"] = json!(rev);
                    it["fields"] = json!([{ "label": format!("Field{rev}"), "hidden": false }]);
                    it
                })
                .collect()
        };
        fake.set_items(five(1));
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);
        let mark_before = load_mirror_mark(&pool, &SecretStore::with_key(AUTH_SECRET.to_string()), &fx.user, None)
            .await
            .unwrap();

        fake.set_items(five(2));
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2 FOR UPDATE"#)
            .bind(&fx.space_a)
            .bind(&fx.user)
            .execute(&mut *tx)
            .await
            .unwrap();
        let task = {
            let m = mount(&pool, &fx, &fake.origin).await;
            let id = id.clone();
            tokio::spawn(async move { sync(&m, "user-token", &id).await })
        };
        // Wait until the mirror holds its lease (loads are
        // slow), then expire it while the first write waits
        // on this transaction's membership lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        loop {
            let held: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM leases WHERE key LIKE 'credential-provider-mirror:%'",
            )
            .fetch_one(&pool)
            .await
            .unwrap_or(0);
            if held > 0 {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "mirror lease taken");
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        sqlx::query("UPDATE leases SET \"expiresAt\" = now() - interval '1 second' WHERE key LIKE 'credential-provider-mirror:%'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let _ = task.await;
        let mark_after = load_mirror_mark(&pool, &SecretStore::with_key(AUTH_SECRET.to_string()), &fx.user, None)
            .await
            .unwrap();
        assert_eq!(mark_before, mark_after, "mark not stored after lease loss");
    })
    .await;
}

/// Case 9: a vault in step is not rewritten: login
/// rows keep their updatedAt across reads.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_in_step() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "instep").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);
        let before: Vec<chrono::NaiveDateTime> =
            sqlx::query_scalar("SELECT \"updatedAt\" FROM vault_credentials WHERE \"userId\" = $1 ORDER BY name")
                .bind(&fx.user)
                .fetch_all(&pool)
                .await
                .unwrap();
        let (_, _) = vault_list(&mounted, "user-token", json!(null)).await;
        let (_, _) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/logins", json!(null)).await;
        let after: Vec<chrono::NaiveDateTime> =
            sqlx::query_scalar("SELECT \"updatedAt\" FROM vault_credentials WHERE \"userId\" = $1 ORDER BY name")
                .bind(&fx.user)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(before, after, "no login rewritten");
        assert_eq!(fake.count(), 1, "no re-read while fresh");
    })
    .await;
}

/// Case 10: origin removed — logins stay; connection
/// removed — auto logins go.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_origin_removed() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "originout").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        let unlisted = mount(&pool, &fx, "https://other.example.com").await;
        let (_, body) = vault_list(&unlisted, "user-token", json!(null)).await;
        assert_eq!(vault_names(&body).len(), 3, "logins stay: {body}");
        let (status, body) = post(&unlisted.providers, "user-token", "/rpc/credentialProviders/disconnect", json!({ "connectionId": id })).await;
        assert_eq!(status, StatusCode::OK, "disconnect: {body}");
        let (_, body) = vault_list(&unlisted, "user-token", json!(null)).await;
        assert!(vault_names(&body).is_empty(), "auto logins go: {body}");
    })
    .await;
}

/// Case 11: account and space vaults each keep their
/// own mark and their own logins.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_two_vaults() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "twovaults").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![item("item_one", "One", &["https://one.example.com"])]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;

        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(vault_names(&body), vec!["one".to_string()], "account vault");

        let (status, _) = sync(&mounted, "user-b-token", &id).await;
        assert_eq!(status, StatusCode::OK);
        let (_, body) = vault_list(&mounted, "user-b-token", json!({ "scope": "space" })).await;
        assert_eq!(vault_names(&body), vec!["one".to_string()], "space vault");

        let kinds: Vec<String> = sqlx::query_scalar(
            "SELECT kind FROM secrets WHERE \"userId\" = $1 AND kind LIKE 'credential-provider-mirror:%' ORDER BY kind",
        )
        .bind(&fx.user)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(kinds.len(), 2, "two marks: {kinds:?}");
        assert!(kinds.iter().any(|k| k.ends_with("mirror:")));
        assert!(kinds.iter().any(|k| k.ends_with(&fx.space_b)));
    })
    .await;
}

/// Case 12: a typed put over a provider login and a
/// saveLogin over a typed login are both refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_overwrite_refused() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "overwrite").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![item("item_one", "One", &["https://one.example.com"])]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        let typed = json!({
            "fields": [
                { "label": "Username", "value": "ivy", "hidden": false },
                { "label": "Password", "value": "pw-ivy-1", "hidden": true },
            ],
        })
        .to_string();
        let (status, body) = post(&mounted.vault, "user-token", "/rpc/vault/put", json!({
            "destination": { "name": "one", "origin": "https://one.example.com", "auth": { "type": "login" } },
            "value": typed,
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "typed over provider: {body}");
        assert_eq!(body["message"], "This login fills from a credential provider. Change it in its settings.");

        // A typed login under another name; saveLogin over it refused.
        let (status, _) = post(&mounted.vault, "user-token", "/rpc/vault/put", json!({
            "destination": { "name": "typed-one", "origin": "https://typed.example.com", "auth": { "type": "login" } },
            "value": typed,
        })).await;
        assert_eq!(status, StatusCode::OK);
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "name": "typed-one", "title": "Nope" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "not a provider login: {body}");
        assert_eq!(body["message"], "Provider login not found");
        let _ = id;
    })
    .await;
}

/// Case 13: saveLogin texts R4-R7.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_save_login() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "savelogin").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![item("item_one", "One", &["https://one.example.com", "https://alt.example.com"])]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        // Missing picks.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "note": "x" })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "missing: {body}");
        assert_eq!(body["message"], "Pick a provider item and its site.");
        // Unknown name.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "name": "nope", "title": "X" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "unknown: {body}");
        assert_eq!(body["message"], "Provider login not found");
        // Site not among the item's.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({
            "connectionId": id, "itemId": "item_one", "site": "https://elsewhere.example.com",
        })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "foreign site: {body}");
        assert_eq!(body["message"], "Pick one of the item's HTTPS sites.");

        // A new one at the item's second site, with a note.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({
            "connectionId": id, "itemId": "item_one", "site": "https://alt.example.com/login", "note": "second site",
        })).await;
        assert_eq!(status, StatusCode::OK, "create: {body}");
        assert_eq!(body["json"]["site"], "https://alt.example.com");
        assert_eq!(body["json"]["note"], "second site");
        assert_eq!(body["json"]["title"], "alt.example.com");
        let created = body["json"]["name"].as_str().unwrap().to_string();

        // A sync between read and save gives 409: stage by
        // changing the row under the save's read via SQL
        // ciphertext swap is complex; instead verify the
        // unchanged path by saving twice in a row (second
        // save reads fresh and succeeds), and simulate the
        // race by direct ciphertext change between two
        // saveLogin calls with an intervening sync that
        // updates fields.
        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "name": created.clone(), "note": "updated" })).await;
        assert_eq!(status, StatusCode::OK, "update: {body}");
        assert_eq!(body["json"]["note"], "updated");

        // A sync between read and save gives 409: hold the
        // membership lock the save's transaction takes, change
        // the row's ciphertext meanwhile, then let it land.
        let mut tx = pool.begin().await.unwrap();
        sqlx::query(
            r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2 FOR UPDATE"#,
        )
        .bind(&fx.space_a)
        .bind(&fx.user)
        .execute(&mut *tx)
        .await
        .unwrap();
        let task = {
            let app = mounted.providers.clone();
            let name = created.clone();
            tokio::spawn(async move {
                post(&app, "user-token", "/rpc/credentialProviders/saveLogin", json!({ "name": name, "note": "raced" })).await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        sqlx::query("UPDATE vault_credentials SET ciphertext = 'rkz1:changed-under-save' WHERE name = $1")
            .bind(&created)
            .execute(&pool)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        let (status, body) = task.await.expect("save task");
        assert_eq!(status, StatusCode::CONFLICT, "raced save: {body}");
        assert_eq!(body["message"], "The login was not saved.");
    })
    .await;
}

/// Case 14: a vault with 999 items and three new ones:
/// one is added, the others skipped, no error.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_full_vault() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "full").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
               SELECT 'bulk-' || g, $1, NULL, 'bulk-' || g, 'https://api.example.com', '{"type":"bearer"}', 'sealed-' || g, '', '', 'allow', '{}', now(), now()
               FROM generate_series(1, 999) AS g"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK, "sync over full vault: {body}");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM vault_credentials WHERE \"userId\" = $1")
            .bind(&fx.user)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1000, "exactly one added");
    })
    .await;
}

/// Case 15: a login that cannot be opened stops the
/// mirror (no additions, no mark); logins skips it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_unreadable_login() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "unreadable").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(vec![item("item_one", "One", &["https://one.example.com"])]);
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        sqlx::query(
            r#"INSERT INTO vault_credentials (id, "userId", "spaceId", name, origin, auth, ciphertext, title, note, policy, "alsoOn", "createdAt", "updatedAt")
               VALUES ('dead-login-00000000001', $1, NULL, 'dead-login', 'https://dead.example.com', '{"type":"login"}', 'rkz1:damaged', '', '', 'allow', '{}', now(), now())"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = sync(&mounted, "user-token", &id).await;
        assert_ne!(status, StatusCode::OK, "mirror stops: {body}");
        let (_, body) = vault_list(&mounted, "user-token", json!(null)).await;
        assert_eq!(vault_names(&body), vec!["dead-login".to_string()], "nothing added");
        let mark = load_mirror_mark(&pool, &SecretStore::with_key(AUTH_SECRET.to_string()), &fx.user, None)
            .await
            .unwrap();
        assert_eq!(mark, None, "no mark stored");

        let (status, body) = post(&mounted.providers, "user-token", "/rpc/credentialProviders/logins", json!(null)).await;
        assert_eq!(status, StatusCode::OK, "logins skips unreadable: {body}");
        assert_eq!(body["json"].as_array().map(|a| a.len()), Some(0));
    })
    .await;
}

/// Case 16: another member sees and changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_provider_access() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "access29").await;
        let fake = FakeProvider::start(&fx.user).await;
        fake.set_items(three_items());
        let mounted = mount(&pool, &fx, &fake.origin).await;
        let id = connect_and_pair(&mounted, &fake, "user-token", "Vault").await;
        let (status, _) = sync(&mounted, "user-token", &id).await;
        assert_eq!(status, StatusCode::OK);

        let (status, body) = post(&mounted.providers, "other-token", "/rpc/credentialProviders/status", json!(null)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["connections"].as_array().map(|a| a.len()), Some(0));
        let (status, body) = sync(&mounted, "other-token", &id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "other sync: {body}");
        let (_, body) = vault_list(&mounted, "other-token", json!(null)).await;
        assert!(vault_names(&body).is_empty(), "other vault empty: {body}");
        let (status, body) = post(&mounted.providers, "other-token", "/rpc/credentialProviders/saveLogin", json!({ "name": "mail", "title": "X" })).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "other saveLogin: {body}");
    })
    .await;
}


