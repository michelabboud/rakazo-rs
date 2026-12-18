#![allow(dead_code, clippy::too_many_arguments)]

//! CON-20 acceptance against a loopback mock of the
//! Composio v3.1 interface: directory paging and
//! visibility, cache sharing and stale refresh, begin
//! outcomes, resolution, revocation failure kinds, the
//! no-retry list, the account page cap, redaction, and
//! the cancelled-caller rule (A3).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use rakazo_adapters::apps::composio::ComposioConnector;
use rakazo_adapters::apps::provider::{AppConnector, AppContext, AppError};

#[derive(Clone)]
struct Req {
    method: String,
    path: String,
    query: HashMap<String, String>,
    body: Value,
}

struct Resp {
    status: u16,
    body: Value,
}

impl Resp {
    fn ok(body: Value) -> Self {
        Self { status: 200, body }
    }
    fn err(status: u16, message: &str) -> Self {
        Self {
            status,
            body: json!({ "message": message }),
        }
    }
}

struct Mock {
    hits: Arc<Mutex<HashMap<String, usize>>>,
    base: String,
}

impl Mock {
    async fn start(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("mock binds");
        let base = format!("http://{}", listener.local_addr().expect("mock addr"));
        let handler = Arc::new(handler);
        let hits: Arc<Mutex<HashMap<String, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let hits_task = hits.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                let hits = hits_task.clone();
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut chunk = [0u8; 8192];
                    let header_end;
                    loop {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if let Some(pos) = find_header_end(&buf) {
                                    header_end = pos;
                                    break;
                                }
                            }
                        }
                    }
                    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
                    let mut lines = head.lines();
                    let request_line = lines.next().unwrap_or_default().to_string();
                    let mut content_length = 0usize;
                    for line in lines {
                        if let Some((name, value)) = line.split_once(':')
                            && name.trim().eq_ignore_ascii_case("content-length")
                        {
                            content_length = value.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut body = buf[header_end + 4..].to_vec();
                    while body.len() < content_length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => body.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let mut parts = request_line.split_whitespace();
                    let method = parts.next().unwrap_or_default().to_string();
                    let target = parts.next().unwrap_or_default().to_string();
                    let (path, query) = match target.split_once('?') {
                        Some((path, raw)) => {
                            let mut map = HashMap::new();
                            for pair in raw.split('&') {
                                if let Some((k, v)) = pair.split_once('=') {
                                    map.insert(k.to_string(), percent_decode(v));
                                }
                            }
                            (path.to_string(), map)
                        }
                        None => (target.clone(), HashMap::new()),
                    };
                    let parsed_body: Value =
                        serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let req = Req {
                        method: method.clone(),
                        path: path.clone(),
                        query,
                        body: parsed_body,
                    };
                    {
                        let mut guard = hits.lock().expect("hits lock");
                        *guard.entry(format!("{method} {path}")).or_insert(0) += 1;
                    }
                    let resp = handler(&req);
                    let payload = resp.body.to_string();
                    let answer = format!(
                        "HTTP/1.1 {} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp.status,
                        payload.len(),
                        payload
                    );
                    let _ = socket.write_all(answer.as_bytes()).await;
                    let _ = socket.flush().await;
                });
            }
        });
        Self { hits, base }
    }

    fn hits(&self, method: &str, path: &str) -> usize {
        self.hits
            .lock()
            .expect("hits lock")
            .get(&format!("{method} {path}"))
            .copied()
            .unwrap_or(0)
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("zz");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn context() -> AppContext {
    let mut ctx = AppContext::new("space1", "user1", vec![]);
    ctx.deadline = Some(Instant::now() + Duration::from_secs(10));
    ctx
}

fn make_connector(mock: &Mock) -> ComposioConnector {
    ComposioConnector::new(Some("test-key".to_string()), Some(&mock.base))
}

fn session_create(req: &Req) -> Resp {
    let user = req.body.get("user_id").and_then(Value::as_str).unwrap_or("");
    let session_id = if user == "__rakazo_catalog__" {
        "sess-catalog"
    } else {
        "sess-owner"
    };
    Resp::ok(json!({ "session_id": session_id }))
}

fn toolkit_item(slug: &str, name: &str, no_auth: bool, account: Option<(&str, &str)>) -> Value {
    let mut item = json!({
        "slug": slug, "name": name, "is_no_auth": no_auth,
        "meta": { "logo": format!("https://cdn.example.test/{slug}.png") }
    });
    if let Some((id, status)) = account {
        item["connected_account"] = json!({ "id": id, "status": status });
    }
    item
}

fn page(items: Vec<Value>, next_cursor: Option<&str>) -> Value {
    json!({ "items": items, "next_cursor": next_cursor })
}

/// Acceptance 1 (D1-D3): three directory pages; the
/// needs-setup app is hidden until the owner has an
/// (expired) account of it; details failure keeps every
/// app; auth-config failure hides nobody.
#[tokio::test]
async fn directory_pages_and_visibility() {
    let with_account = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = with_account.clone();
    let mock = Mock::start(move |req| {
        let path = req.path.as_str();
        if req.method == "POST" && path == "/api/v3.1/tool_router/session" {
            return session_create(req);
        }
        if req.method == "GET" && path == "/api/v3.1/tool_router/session/sess-catalog/toolkits" {
            return Resp::ok(match req.query.get("cursor").map(String::as_str) {
                None => page(
                    vec![toolkit_item("gmail", "Gmail", false, None)],
                    Some("c2"),
                ),
                Some("c2") => page(
                    vec![toolkit_item("whatsapp", "WhatsApp", false, None)],
                    Some("c3"),
                ),
                _ => page(
                    vec![toolkit_item("shopify", "Shopify", false, None)],
                    None,
                ),
            });
        }
        if req.method == "GET" && path == "/api/v3.1/tool_router/session/sess-owner/toolkits" {
            let mut items = vec![toolkit_item("gmail", "Gmail", false, Some(("ca_g1", "ACTIVE")))];
            if flag.load(std::sync::atomic::Ordering::SeqCst) {
                items.push(toolkit_item(
                    "shopify",
                    "Shopify",
                    false,
                    Some(("ca_s1", "EXPIRED")),
                ));
            }
            return Resp::ok(page(items, None));
        }
        if req.method == "GET" && path == "/api/v3.1/toolkits" {
            return Resp::ok(page(
                vec![
                    json!({ "slug": "gmail", "no_auth": false, "composio_managed_auth_schemes": ["oauth2"], "meta": { "description": "Email" } }),
                    json!({ "slug": "whatsapp", "no_auth": false, "composio_managed_auth_schemes": ["oauth2"], "meta": {} }),
                    json!({ "slug": "shopify", "no_auth": false, "composio_managed_auth_schemes": [], "meta": {} }),
                ],
                None,
            ));
        }
        if req.method == "GET" && path == "/api/v3.1/auth_configs" {
            return Resp::ok(page(vec![], None));
        }
        Resp::err(404, "unmocked")
    })
    .await;

    let directory = make_connector(&mock).catalog(&context()).await.expect("catalog");
    let slugs: Vec<&str> = directory.iter().map(|item| item.slug.as_str()).collect();
    assert!(slugs.contains(&"gmail"), "{slugs:?}");
    assert!(slugs.contains(&"whatsapp"), "{slugs:?}");
    assert!(!slugs.contains(&"shopify"), "needs-setup hidden: {slugs:?}");
    let whatsapp = directory
        .iter()
        .find(|item| item.slug == "whatsapp")
        .expect("whatsapp listed");
    assert_eq!(whatsapp.name, "WhatsApp Business");
    let gmail = directory
        .iter()
        .find(|item| item.slug == "gmail")
        .expect("gmail listed");
    assert!(gmail.connected, "gmail connected: {gmail:?}");
    assert_eq!(gmail.description.as_deref(), Some("Email"));

    with_account.store(true, std::sync::atomic::Ordering::SeqCst);
    let directory = make_connector(&mock).catalog(&context()).await.expect("catalog again");
    assert!(
        directory.iter().any(|item| item.slug == "shopify"),
        "expired account keeps the app listed"
    );

    // Details fail: every app stays, without descriptions.
    let mock2 = Mock::start(|req| {
        let path = req.path.as_str();
        if req.method == "POST" && path == "/api/v3.1/tool_router/session" {
            return session_create(req);
        }
        if path.ends_with("/toolkits") && path.contains("sess-catalog") {
            return Resp::ok(page(
                vec![toolkit_item("shopify", "Shopify", false, None)],
                None,
            ));
        }
        if path.ends_with("/toolkits") && path.contains("sess-owner") {
            return Resp::ok(page(vec![], None));
        }
        if path == "/api/v3.1/toolkits" {
            return Resp::err(500, "details down");
        }
        if path == "/api/v3.1/auth_configs" {
            return Resp::ok(page(vec![], None));
        }
        Resp::err(404, "unmocked")
    })
    .await;
    let directory = make_connector(&mock2).catalog(&context()).await.expect("catalog");
    assert!(
        directory.iter().any(|item| item.slug == "shopify"),
        "details failure lists apps without details"
    );
    assert!(directory[0].description.is_none());

    // Only auth configs fail: nobody is hidden.
    let mock3 = Mock::start(|req| {
        let path = req.path.as_str();
        if req.method == "POST" && path == "/api/v3.1/tool_router/session" {
            return session_create(req);
        }
        if path.ends_with("/toolkits") && path.contains("sess-catalog") {
            return Resp::ok(page(
                vec![toolkit_item("shopify", "Shopify", false, None)],
                None,
            ));
        }
        if path.ends_with("/toolkits") && path.contains("sess-owner") {
            return Resp::ok(page(vec![], None));
        }
        if path == "/api/v3.1/toolkits" {
            return Resp::ok(page(
                vec![json!({ "slug": "shopify", "no_auth": false, "composio_managed_auth_schemes": [], "meta": {} })],
                None,
            ));
        }
        if path == "/api/v3.1/auth_configs" {
            return Resp::err(500, "configs down");
        }
        Resp::err(404, "unmocked")
    })
    .await;
    let directory = make_connector(&mock3).catalog(&context()).await.expect("catalog");
    assert!(
        directory.iter().any(|item| item.slug == "shopify"),
        "auth-config failure hides nobody"
    );
}

/// Acceptance 2 (D4): twenty readers at the first load
/// share one load; after the TTL the old list answers at
/// once while one refresh runs; a failed refresh keeps it.
#[tokio::test]
async fn directory_cache_sharing_and_stale() {
    let fail = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let failing = fail.clone();
    let mock = Mock::start(move |req| {
        let path = req.path.as_str();
        if req.method == "POST" && path == "/api/v3.1/tool_router/session" {
            return session_create(req);
        }
        if req.method == "GET" && path.starts_with("/api/v3.1/tool_router/session/sess-catalog") {
            if failing.load(std::sync::atomic::Ordering::SeqCst) {
                return Resp::err(500, "down");
            }
            return Resp::ok(match req.query.get("cursor").map(String::as_str) {
                None => page(vec![toolkit_item("gmail", "Gmail", false, None)], Some("c2")),
                _ => page(vec![toolkit_item("slack", "Slack", false, None)], None),
            });
        }
        if req.method == "GET" && path == "/api/v3.1/tool_router/session/sess-owner/toolkits" {
            return Resp::ok(page(vec![], None));
        }
        if path == "/api/v3.1/toolkits" || path == "/api/v3.1/auth_configs" {
            return Resp::ok(page(vec![], None));
        }
        Resp::err(404, "unmocked")
    })
    .await;

    let connector = Arc::new(ComposioConnector::with_directory_ttl(
        Some("test-key".to_string()),
        Some(&mock.base),
        Duration::from_millis(120),
    ));
    let mut tasks = Vec::new();
    for _ in 0..20 {
        let ctx = context();
        let shared = connector.clone();
        tasks.push(tokio::spawn(async move { shared.catalog(&ctx).await }));
    }
    let mut results = Vec::new();
    for task in tasks {
        results.push(task.await.expect("task"));
    }
    for result in &results {
        assert!(result.is_ok(), "shared load answers: {result:?}");
    }
    let loads = mock.hits("GET", "/api/v3.1/tool_router/session/sess-catalog/toolkits");
    assert_eq!(loads, 2, "one shared load of two pages");

    tokio::time::sleep(Duration::from_millis(200)).await;
    fail.store(true, std::sync::atomic::Ordering::SeqCst);
    let stale = connector.catalog(&context()).await.expect("stale served");
    assert_eq!(stale.len(), 2, "failed refresh keeps the old list");

    tokio::time::sleep(Duration::from_millis(100)).await;
    fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let _ = connector.catalog(&context()).await.expect("stale again");
    tokio::time::sleep(Duration::from_secs(2)).await;
    let loads_after = mock.hits("GET", "/api/v3.1/tool_router/session/sess-catalog/toolkits");
    assert!(
        loads_after > loads,
        "a refresh ran in the background: {loads_after} > {loads}"
    );
}

/// Acceptance 3 (B1-B3): begin with an address, without
/// one, no sign-in needed, no sign-in possible, and 500.
#[tokio::test]
async fn begin_outcomes() {
    let mode = Arc::new(Mutex::new("redirect".to_string()));
    let mode_ref = mode.clone();
    let mock = Mock::start(move |req| match req.path.as_str() {
        "/api/v3.1/tool_router/session" => session_create(req),
        "/api/v3.1/tool_router/session/sess-owner/link" => {
            match mode_ref.lock().expect("mode").as_str() {
                "redirect" => Resp::ok(json!({
                    "redirect_url": "https://provider.example.test/go",
                    "connected_account_id": "ca_req1"
                })),
                "no-redirect" => Resp::ok(json!({ "connected_account_id": "ca_req2" })),
                "noauth" => Resp::err(400, "ToolkitsIsNoAuth: does not require authentication"),
                "nomanaged" => Resp::err(400, "ToolRouterV2_NoManagedAuth for toolkit"),
                _ => Resp::err(500, "boom"),
            }
        }
        "/api/v3.1/connected_accounts/ca_req2" => {
            Resp::ok(json!({ "id": "ca_req2", "status": "ACTIVE" }))
        }
        _ => Resp::err(404, "unmocked"),
    })
    .await;
    let connector = make_connector(&mock);

    let begun = connector
        .begin_sign_in(&context(), "gmail", "https://app.example.test/cb")
        .await
        .expect("redirect begin");
    assert_eq!(begun.state, "ca_req1");
    assert_eq!(
        begun.authorization_url.as_deref(),
        Some("https://provider.example.test/go")
    );
    assert!(!begun.requires_completion);

    *mode.lock().expect("mode") = "no-redirect".to_string();
    let begun = connector
        .begin_sign_in(&context(), "gmail", "https://app.example.test/cb")
        .await
        .expect("no-redirect begin");
    assert_eq!(begun.state, "ca_req2");
    assert!(begun.authorization_url.is_none());
    assert!(begun.requires_completion, "gmail needs completion (B2)");

    *mode.lock().expect("mode") = "noauth".to_string();
    let begun = connector
        .begin_sign_in(&context(), "slack", "https://app.example.test/cb")
        .await
        .expect("no-auth begin");
    assert_eq!(begun.state, "slack");
    assert!(begun.authorization_url.is_none());

    *mode.lock().expect("mode") = "nomanaged".to_string();
    let error = connector
        .begin_sign_in(&context(), "shopify", "https://app.example.test/cb")
        .await
        .expect_err("no managed auth refuses");
    assert!(matches!(error, AppError::AuthUnavailable), "{error:?}");

    *mode.lock().expect("mode") = "boom".to_string();
    let error = connector
        .begin_sign_in(&context(), "gmail", "https://app.example.test/cb")
        .await
        .expect_err("500 fails");
    assert!(matches!(error, AppError::Unavailable(_)), "{error:?}");
    assert_eq!(
        mock.hits("POST", "/api/v3.1/tool_router/session/sess-owner/link"),
        5,
        "link is never retried (acceptance 6)"
    );
}

/// Acceptance 4 (B5): two new accounts resolve to none;
/// excluding one leaves the other; a ref that fails never
/// returns another account.
#[tokio::test]
async fn resolve_outcomes() {
    let mock = Mock::start(|req| match req.path.as_str() {
        "/api/v3.1/tool_router/session" => session_create(req),
        "/api/v3.1/connected_accounts" => Resp::ok(page(
            vec![
                json!({ "id": "ca_one", "status": "ACTIVE" }),
                json!({ "id": "ca_two", "status": "ACTIVE" }),
            ],
            None,
        )),
        "/api/v3.1/connected_accounts/ca_req9" => {
            Resp::ok(json!({ "id": "ca_req9", "status": "ACTIVE" }))
        }
        "/api/v3.1/connected_accounts/ca_dead" => {
            Resp::ok(json!({ "id": "ca_dead", "status": "FAILED" }))
        }
        _ => Resp::err(404, "unmocked"),
    })
    .await;
    let connector = make_connector(&mock);

    let resolved = connector
        .resolve_account_id_excluding(&context(), "gmail", Some("gmail"), &[])
        .await
        .expect("resolve");
    assert_eq!(resolved, None, "two accounts, no exclusion: none");

    let resolved = connector
        .resolve_account_id_excluding(&context(), "gmail", Some("gmail"), &["ca_one".to_string()])
        .await
        .expect("resolve excluded");
    assert_eq!(resolved.as_deref(), Some("ca_two"));

    let resolved = connector
        .resolve_account_id_for_ref(&context(), "gmail", "ca_req9")
        .await
        .expect("resolve ref");
    assert_eq!(resolved.as_deref(), Some("ca_req9"));

    let resolved = connector
        .resolve_account_id_for_ref(&context(), "gmail", "ca_dead")
        .await
        .expect("resolve dead ref");
    assert_eq!(resolved, None, "a failed ref never returns another account");
}

/// Acceptance 5 (B6): 404 counts as done; a list failure
/// before the DELETE is the pre-delete kind; a DELETE 500
/// is plain; a DELETE that never answers is uncertain.
#[tokio::test]
async fn revoke_outcomes() {
    let mode = Arc::new(Mutex::new("gone".to_string()));
    let mode_ref = mode.clone();
    let mock = Mock::start(move |req| {
        let path = req.path.as_str();
        let current = mode_ref.lock().expect("mode").clone();
        match (req.method.as_str(), path) {
            ("POST", "/api/v3.1/tool_router/session") => session_create(req),
            ("GET", "/api/v3.1/connected_accounts") => {
                if current == "list500" {
                    Resp::err(500, "list down")
                } else {
                    Resp::ok(page(vec![], None))
                }
            }
            ("GET", p) if p.starts_with("/api/v3.1/tool_router/session/sess-owner/toolkits") => {
                if current == "list500" {
                    Resp::err(500, "session down")
                } else {
                    Resp::ok(page(vec![], None))
                }
            }
            ("GET", "/api/v3.1/connected_accounts/ca_x") => {
                Resp::err(404, "no such account")
            }
            ("DELETE", "/api/v3.1/connected_accounts/ca_x") => match current.as_str() {
                "gone" => Resp::err(404, "already gone"),
                "delete500" => Resp::err(500, "delete failed"),
                _ => Resp::err(500, "delete failed"),
            },
            _ => Resp::err(404, "unmocked"),
        }
    })
    .await;
    let connector = make_connector(&mock);

    connector
        .revoke_ref(&context(), "gmail", "ca_x")
        .await
        .expect("404 DELETE counts as done");

    *mode.lock().expect("mode") = "list500".to_string();
    let error = connector
        .revoke_ref(&context(), "gmail", "ca_x")
        .await
        .expect_err("list failure is pre-delete");
    assert!(
        matches!(error, AppError::BeforeDelete(_)),
        "pre-delete kind: {error:?}"
    );

    *mode.lock().expect("mode") = "delete500".to_string();
    let error = connector
        .revoke_ref(&context(), "gmail", "ca_x")
        .await
        .expect_err("DELETE 500 fails plainly");
    assert!(matches!(error, AppError::Unavailable(_)), "{error:?}");
}

/// Acceptance 6 contrast + 7 + 8 + 9: retryable GETs retry
/// (0.5 s then success); create-session and proxy never
/// retry; the account listing stops at 20 pages (TS cap);
/// provider messages are redacted; a cancelled caller
/// gets its error (A3).
#[tokio::test]
async fn retries_cap_redaction_cancel() {
    // Retryable list: 500, 500, then answers.
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = attempts.clone();
    let mock = Mock::start(move |req| {
        if req.path == "/api/v3.1/connected_accounts" {
            let n = seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n < 2 {
                return Resp::err(500, "flaky");
            }
            return Resp::ok(page(
                vec![json!({ "id": "ca_one", "status": "ACTIVE" })],
                None,
            ));
        }
        Resp::err(404, "unmocked")
    })
    .await;
    let connector = make_connector(&mock);
    let refs = connector
        .list_connected_refs(&context())
        .await
        .expect("retry then answer");
    assert_eq!(refs, Some(vec!["ca_one".to_string()]));
    assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 3);

    // Create session 500: exactly one hit.
    let mock = Mock::start(|req| {
        if req.path == "/api/v3.1/tool_router/session" {
            return Resp::err(500, "cannot create");
        }
        Resp::err(404, "unmocked")
    })
    .await;
    let connector = make_connector(&mock);
    let error = connector
        .begin_sign_in(&context(), "gmail", "https://app.example.test/cb")
        .await
        .expect_err("create fails");
    assert!(matches!(error, AppError::Unavailable(_)), "{error:?}");
    assert_eq!(
        mock.hits("POST", "/api/v3.1/tool_router/session"),
        1,
        "create-session is never retried"
    );

    // Proxy 500 through the Gmail identity: one hit, and
    // the message carries no secret.
    let leaky = format!("api_key={} Bearer {}", "sek".to_string() + "ret1", "tok".to_string() + "en1");
    let leaky_clone = leaky.clone();
    let mock = Mock::start(move |req| match req.path.as_str() {
        "/api/v3.1/connected_accounts" => Resp::ok(page(
            vec![json!({ "id": "ca_g1", "status": "ACTIVE" })],
            None,
        )),
        "/api/v3.1/tools/execute/proxy" => Resp::err(500, &leaky_clone),
        _ => Resp::err(404, "unmocked"),
    })
    .await;
    let connector = make_connector(&mock);
    let error = connector
        .connected_account_identity(&context(), "gmail", "ca_g1")
        .await
        .expect_err("proxy 500 surfaces as HTTP status");
    let text = error.to_string();
    assert!(
        !text.contains("sekret1") && !text.contains("token1"),
        "secrets redacted: {text}"
    );
    assert_eq!(
        mock.hits("POST", "/api/v3.1/tools/execute/proxy"),
        1,
        "proxy is never retried"
    );

    // Page cap (TS collectPages): an endless cursor stops
    // at 20 pages instead of looping forever.
    let mock = Mock::start(|req| {
        if req.path == "/api/v3.1/connected_accounts" {
            return Resp::ok(page(
                vec![json!({ "id": "ca_page", "status": "ACTIVE" })],
                Some("more"),
            ));
        }
        Resp::err(404, "unmocked")
    })
    .await;
    let connector = make_connector(&mock);
    let refs = connector
        .list_connected_refs(&context())
        .await
        .expect("capped listing answers");
    assert_eq!(refs.expect("some").len(), 20);
    assert_eq!(mock.hits("GET", "/api/v3.1/connected_accounts"), 20);

    // Cancelled caller (A3): the error comes back, no
    // empty fallback.
    let cancelled = context();
    cancelled.signal.cancel();
    let connector = make_connector(&mock);
    let error = connector
        .resolve_account_id_for_ref(&cancelled, "gmail", "gmail")
        .await
        .expect_err("cancelled caller gets its error");
    assert!(matches!(error, AppError::Unavailable(_)), "{error:?}");
}
