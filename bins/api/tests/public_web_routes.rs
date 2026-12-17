//! ACC-20 acceptance: readiness shapes, the internal-health
//! network rule, native envelope sanitizing through the route,
//! the forward timeout, CSP report reduction and budgets, app
//! association files, and the dev mail listing. Probe sharing
//! (one probe for fifty callers) is unit-tested in health.rs.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use rakazo_adapters::mailer::{EmailProvider, EmulatorEmail, TransactionalEmail};
use rakazo_api::app::AppState;
use rakazo_api::app_association::AppAssociation;
use rakazo_api::csp_report::{parse_reports, router as csp_router};
use rakazo_api::dev_emails;
use rakazo_api::health::router as health_router;
use rakazo_api::monitoring::{
    BrowserMonitoringConfig, EnvelopeForwarder, ForwardResponse, MonitorState,
};

const DSN: &str = "https://publickey@o0.ingest.sentry.io/42";

type RecordedCalls = Vec<(String, Vec<u8>)>;

#[derive(Clone, Default)]
struct RecordingForwarder {
    calls: Arc<Mutex<RecordedCalls>>,
    delay: Duration,
}

impl RecordingForwarder {
    fn responding(delay: Duration) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            delay,
        }
    }

    fn calls(&self) -> Vec<(String, Vec<u8>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl EnvelopeForwarder for RecordingForwarder {
    fn forward<'a>(
        &'a self,
        url: &'a str,
        envelope: &'a [u8],
    ) -> Pin<Box<dyn std::future::Future<Output = Result<ForwardResponse, String>> + Send + 'a>>
    {
        let delay = self.delay;
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((url.to_string(), envelope.to_vec()));
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            Ok(ForwardResponse {
                status: 200,
                headers: Vec::new(),
            })
        })
    }
}

fn test_config() -> BrowserMonitoringConfig {
    BrowserMonitoringConfig {
        dsn: DSN.to_string(),
        environment: Some("test".to_string()),
        release: None,
        pseudonym_secret: None,
    }
}

async fn get(app: Router, path: &str) -> (StatusCode, Value) {
    let response = app
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get_with_peer(
    app: Router,
    path: &str,
    peer: Option<&str>,
    forwarded: bool,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().uri(path);
    if forwarded {
        builder = builder.header("x-forwarded-for", "203.0.113.1");
    }
    let mut request = builder.body(Body::empty()).unwrap();
    if let Some(peer) = peer {
        let addr: std::net::SocketAddr = peer.parse().unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo::<std::net::SocketAddr>(addr));
    }
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn health_app(state: AppState) -> Router {
    health_router().with_state(state)
}

/// Test 2 (H5): with no database configured, the earlier
/// degraded shape stands.
#[tokio::test]
async fn ready_without_pool_keeps_shape() {
    let (status, body) = get(health_app(AppState::without_database()), "/ready").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body,
        json!({ "ok": false, "degraded": true, "database": "unreachable" })
    );
    let (status, body) = get(health_app(AppState::without_database()), "/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "ok": true }));
}

/// Test 3 (H6-H8): the internal-health network rule.
#[tokio::test]
async fn internal_health_network_rules() {
    let app = || health_app(AppState::without_database());
    let (status, _) =
        get_with_peer(app(), "/internal/health", Some("203.0.113.5:443"), false).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "public peer");
    let (status, body) =
        get_with_peer(app(), "/internal/health", Some("172.17.0.1:443"), false).await;
    assert_eq!(status, StatusCode::OK, "private peer");
    assert_eq!(body["ok"], true);
    assert!(
        body.get("secrets").is_some(),
        "secrets part present: {body}"
    );
    assert!(body.get("telemetry").is_some());
    if let Ok(key) = std::env::var("ENCRYPTION_KEY") {
        assert!(
            !key.is_empty() && !body.to_string().contains(&key),
            "no env value leaks"
        );
    }
    let (status, _) = get_with_peer(app(), "/internal/health", Some("172.17.0.1:443"), true).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "forwarded request refused");
    let (status, _) = get_with_peer(app(), "/internal/health", None, false).await;
    assert_eq!(status, StatusCode::OK, "no peer (in-process) allowed");
    let (status, _) = get_with_peer(
        app(),
        "/internal/health",
        Some("[::ffff:172.17.0.1]:443"),
        false,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "v4-mapped private peer");
    for peer in [
        "169.254.169.254:80",
        "100.100.100.200:80",
        "[fd00:ec2::254]:80",
        "[fe80::1]:80",
        "8.8.8.8:443",
    ] {
        let (status, _) = get_with_peer(app(), "/internal/health", Some(peer), false).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{peer} refused");
    }
    for peer in [
        "100.64.1.1:443",
        "[::1]:443",
        "10.0.0.5:443",
        "192.168.1.1:443",
    ] {
        let (status, _) = get_with_peer(app(), "/internal/health", Some(peer), false).await;
        assert_eq!(status, StatusCode::OK, "{peer} allowed");
    }
}

fn native_envelope(events: &[Value]) -> Vec<u8> {
    let mut out = String::from("{\"sdk\":{\"name\":\"sentry.cocoa\"}}\n");
    out.push_str("{\"type\":\"session\",\"length\":7}\n{\"x\":1}\n");
    for event in events {
        let text = event.to_string();
        out.push_str(&format!(
            "{{\"type\":\"event\",\"length\":{}}}\n{text}\n",
            text.len()
        ));
    }
    out.into_bytes()
}

async fn post_native(
    app: Router,
    surface: &str,
    encoding: Option<&str>,
    body: Vec<u8>,
) -> StatusCode {
    let mut builder = Request::builder()
        .method("POST")
        .uri(format!("/api/monitoring/native/{surface}/api/0/envelope/"));
    if let Some(encoding) = encoding {
        builder = builder.header("content-encoding", encoding);
    }
    let response = app
        .oneshot(builder.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    response.status()
}

/// Test 4 (N1-N7): a native envelope is sanitized to the allow
/// list and forwarded; bad shapes are refused whole.
#[tokio::test]
async fn native_envelope_sanitized_and_forwarded() {
    let pseudo = "a".repeat(64);
    let event = json!({
        "level": "fatal",
        "event_id": "evt1",
        "message": "crash token=abc123456789 now",
        "platform": "javascript",
        "environment": "attacker-chosen",
        "extra": { "secret": "x" },
        "request": { "headers": { "cookie": "s=1" }, "url": "https://ex.com/?t=z" },
        "server_name": "phone1",
        "user": { "id": pseudo, "email": "a@b.c", "ip_address": "1.2.3.4" },
        "tags": { "screen": "chat", "mobile.platform": "ios", "evil": "x" },
        "exception": { "values": [{ "type": "Crash", "value": "boom",
            "stacktrace": { "frames": [{ "function": "f", "lineno": 3, "abs_path": "file:///x?y=1", "vars": { "a": 1 } }] },
            "mechanism": { "type": "mach", "handled": false, "extra": 1 } }] },
    });
    let forwarder = Arc::new(RecordingForwarder::responding(Duration::ZERO));
    let app = rakazo_api::monitoring::router(
        MonitorState::with_config(Some(test_config())).with_forwarder(forwarder.clone()),
    );
    let status = post_native(app.clone(), "mobile", None, native_envelope(&[event])).await;
    assert_eq!(status, StatusCode::OK);
    let calls = forwarder.calls();
    assert_eq!(calls.len(), 1);
    let sent = String::from_utf8_lossy(&calls[0].1).to_string();
    let mut lines = sent.lines();
    assert_eq!(
        lines.next(),
        Some(format!("{{\"dsn\":\"{DSN}\"}}").as_str())
    );
    let header: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let event_line = lines.next().unwrap();
    assert_eq!(
        header["length"].as_u64().unwrap() as usize,
        event_line.len()
    );
    let forwarded: Value = serde_json::from_str(event_line).unwrap();
    assert_eq!(
        forwarded["environment"], "test",
        "configured environment wins"
    );
    assert_eq!(forwarded["level"], "fatal");
    assert!(forwarded.get("extra").is_none() && forwarded.get("request").is_none());
    assert!(forwarded.get("server_name").is_none());
    assert_eq!(forwarded["user"]["id"], pseudo, "current user attributed");
    assert!(forwarded["user"].get("email").is_none());
    assert_eq!(forwarded["tags"]["screen"], "chat");
    assert_eq!(forwarded["tags"]["mobile.platform"], "ios");
    assert!(forwarded["tags"].get("evil").is_none());
    assert!(
        !forwarded["message"]
            .as_str()
            .unwrap()
            .contains("abc123456789")
    );
    let frame = &forwarded["exception"]["values"][0]["stacktrace"]["frames"][0];
    assert_eq!(frame["function"], "f");
    assert!(frame.get("vars").is_none());
    assert_eq!(
        forwarded["exception"]["values"][0]["mechanism"]["handled"],
        false
    );
    assert!(sent.contains("\"type\":\"event\""));
    assert!(!sent.contains("\"session\""), "sessions are not forwarded");

    // Unknown surface, gzip, malformed payload, no events: refused whole.
    assert_eq!(
        post_native(app.clone(), "web", None, native_envelope(&[])).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        post_native(
            app.clone(),
            "mobile",
            Some("gzip"),
            native_envelope(&[json!({"message":"m"})])
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    let mut broken = native_envelope(&[json!({"message":"m"})]);
    broken.extend_from_slice(b"{\"type\":\"event\"}\nnot json\n");
    assert_eq!(
        post_native(app.clone(), "mobile", None, broken).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        post_native(app.clone(), "mobile", None, native_envelope(&[])).await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(forwarder.calls().len(), 1, "refusals forward nothing");
}

/// Test 5 (M3): a collector that hangs answers 502 after the
/// 10 s limit.
#[tokio::test]
async fn native_forward_timeout_is_502() {
    let forwarder = Arc::new(RecordingForwarder::responding(Duration::from_secs(60)));
    let app = rakazo_api::monitoring::router(
        MonitorState::with_config(Some(test_config())).with_forwarder(forwarder),
    );
    let status = post_native(
        app,
        "mobile",
        None,
        native_envelope(&[json!({ "message": "m" })]),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
}

/// Test 6 (C1-C5): report reduction, budgets, refusals.
#[tokio::test]
async fn csp_reports_reduced_and_budgeted() {
    let legacy = |blocked: &str| {
        json!({ "csp-report": {
            "document-uri": "https://ex.com/p?q=secret",
            "violated-directive": "script-src 'self'",
            "blocked-uri": blocked,
            "disposition": "report",
        } })
        .to_string()
    };
    let app = csp_router();
    async fn post(app: Router, ctype: &str, body: String) -> StatusCode {
        app.oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/csp-report")
                .header("content-type", ctype)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
        .status()
    }
    assert_eq!(
        post(
            app.clone(),
            "application/csp-report",
            legacy("https://ex.com:443/a?b=1")
        )
        .await,
        StatusCode::NO_CONTENT
    );
    // Reporting-API batch shape.
    let batch = json!([{ "type": "csp-violation", "body": {
        "effectiveDirective": "img-src",
        "blockedURL": "data:",
        "documentURL": "https://ex.com/p?q=1",
        "disposition": "enforce",
    } }])
    .to_string();
    assert_eq!(
        post(app.clone(), "application/reports+json", batch).await,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        post(app.clone(), "text/plain", legacy("inline")).await,
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        post(app.clone(), "application/json", "not json".to_string()).await,
        StatusCode::BAD_REQUEST
    );
    let oversized = format!(
        "{{\"csp-report\":{{\"document-uri\":\"{}\"}}}}",
        "a".repeat(70_000)
    );
    assert_eq!(
        post(app.clone(), "application/json", oversized).await,
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // The 31st counted request in the window is refused.
    let mut status = StatusCode::NO_CONTENT;
    for _ in 0..30 {
        status = post(app.clone(), "application/csp-report", legacy("inline")).await;
    }
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);

    // The reduction itself (C2-C4).
    let parsed: Value = serde_json::from_str(&legacy("https://ex.com:443/a?b=1")).unwrap();
    let violations = parse_reports(&parsed);
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].directive, "script-src");
    assert_eq!(violations[0].blocked, "https://ex.com");
    assert_eq!(violations[0].page, "/p");
    assert_eq!(violations[0].disposition, "report");
    let keyword: Value = serde_json::from_str(&legacy("inline")).unwrap();
    assert_eq!(parse_reports(&keyword)[0].blocked, "inline");
    let malformed = json!({ "csp-report": { "document-uri": "x" } });
    assert!(
        parse_reports(&malformed).is_empty(),
        "missing directive drops the entry"
    );
}

/// Test 7 (F1-F2): association files answer exactly what is
/// configured, and nothing when unconfigured.
#[tokio::test]
async fn app_association_files() {
    let configured = rakazo_api::app_association::router(AppAssociation {
        apple_app_ids: vec!["TEAMID.com.example".to_string()],
        android_cert_fingerprints: vec![
            "AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99".to_string(),
        ],
    });
    let (status, body) = get(
        configured.clone(),
        "/.well-known/apple-app-site-association",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({ "webcredentials": { "apps": ["TEAMID.com.example"] } })
    );
    let (status, body) = get(configured, "/.well-known/assetlinks.json").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[0]["target"]["package_name"], "com.rakazo.app");
    assert_eq!(
        body[0]["relation"][0],
        "delegate_permission/common.get_login_creds"
    );

    let empty = rakazo_api::app_association::router(AppAssociation::default());
    for path in [
        "/.well-known/apple-app-site-association",
        "/.well-known/assetlinks.json",
    ] {
        let (status, _) = get(empty.clone(), path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

/// Test 8 (D1): the dev listing serves captured mail; the
/// from-env mount is absent outside development.
#[tokio::test]
async fn dev_emails_listing() {
    let emulator = Arc::new(EmulatorEmail::new());
    emulator
        .send(TransactionalEmail::new("a@b.c", "Hi", "body"))
        .await
        .unwrap();
    let app = dev_emails::router(emulator);
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/dev/emails")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers().get("cache-control").unwrap(), "no-store");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let sent: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(sent.as_array().unwrap().len(), 1);
    assert_eq!(sent[0]["subject"], "Hi");

    let (status, _) = get(dev_emails::mounted_from_env(), "/api/dev/emails").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "not mounted outside development"
    );
}

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Test 1 (H1-H2 over HTTP): against a working database,
/// `/ready` answers ok and stays ok.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ready_against_working_database() {
    let _url = test_url();
    // SAFETY: gated tests own the process env.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", "test-encryption-key");
    }
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy(&_url)
        .unwrap();
    let app = health_app(AppState::new(Some(_url)));
    let _ = pool;
    for _ in 0..3 {
        let (status, body) = get(app.clone(), "/ready").await;
        assert_eq!(status, StatusCode::OK, "body {body}");
        assert_eq!(body["ok"], true);
    }
}
