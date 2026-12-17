//! TS source: ~/projects/rakazo/apps/api/src/telemetry/monitoring.ts
//! (`monitoringRoutes`, `parseDsn`) and `env.ts` `browserMonitoringFromEnv`.
//!
//! Browser error reporting: the web image is shared by every
//! deployment, so the browser learns its DSN from the API at runtime.
//! Reports return through the tunnel: same origin, so ad blockers and
//! the collector's CORS policy do not drop them. Only envelopes
//! addressed to the configured project are forwarded, so the tunnel
//! is not an open relay to arbitrary collectors.
//!
//! The native mobile/desktop envelope route lives in
//! `native_monitoring` (ACC-20) and is merged by `router` below.

use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Router,
    body::Bytes,
    extract::Extension,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use rakazo_logging::sinks::{
    DsnTarget, monitoring_pseudonym_secret, monitoring_user_id, parse_dsn,
};
use serde_json::{Value, json};

/// TS `MONITORING_TUNNEL_PATH`.
pub const MONITORING_TUNNEL_PATH: &str = "/api/monitoring/tunnel";
/// TS `MAX_MONITORING_ENVELOPE_BYTES`: 1 MiB.
pub const MAX_MONITORING_ENVELOPE_BYTES: usize = 1024 * 1024;
const FORWARDED_RESPONSE_HEADERS: &[&str] = &["retry-after", "x-sentry-rate-limits"];

/// TS `AppEnv.browserMonitoring`: the DSN is public by design.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserMonitoringConfig {
    pub dsn: String,
    pub environment: Option<String>,
    pub release: Option<String>,
    pub pseudonym_secret: Option<String>,
}

fn present(get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// TS `browserMonitoringFromEnv` (`SENTRY_BROWSER_DSN` gate;
/// `SENTRY_RELEASE` wins over `GIT_SHA`, `"unknown"` SHA means none).
pub fn browser_monitoring_from_env(
    get: &dyn Fn(&str) -> Option<String>,
) -> Option<BrowserMonitoringConfig> {
    let dsn = present(get, "SENTRY_BROWSER_DSN")?;
    let release = present(get, "SENTRY_RELEASE")
        .or_else(|| present(get, "GIT_SHA").filter(|sha| sha != "unknown"));
    Some(BrowserMonitoringConfig {
        dsn,
        environment: present(get, "SENTRY_ENVIRONMENT"),
        release,
        pseudonym_secret: monitoring_pseudonym_secret(get),
    })
}

/// Upstream result from an envelope forwarder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// Envelope forwarding seam. Production posts to the collector over
/// HTTPS (TS `forwardEnvelope`); tests inject a recording stub so
/// validation is exercised without any network (drop-not-forward).
pub trait EnvelopeForwarder: Send + Sync {
    fn forward<'a>(
        &'a self,
        url: &'a str,
        envelope: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<ForwardResponse, String>> + Send + 'a>>;
}

/// Production forwarder: POST the envelope as
/// `application/x-sentry-envelope`, keep only the rate-limit headers.
#[derive(Debug, Default, Clone, Copy)]
pub struct ReqwestEnvelopeForwarder;

impl EnvelopeForwarder for ReqwestEnvelopeForwarder {
    fn forward<'a>(
        &'a self,
        url: &'a str,
        envelope: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<ForwardResponse, String>> + Send + 'a>> {
        Box::pin(async move {
            let response = reqwest::Client::builder()
                .timeout(COLLECTOR_TIMEOUT)
                .build()
                .unwrap_or_else(|_| reqwest::Client::new())
                .post(url)
                .header("content-type", "application/x-sentry-envelope")
                .body(envelope.to_vec())
                .send()
                .await
                .map_err(|e| format!("envelope forward failed: {e}"))?;
            let status = response.status().as_u16();
            let mut headers = Vec::new();
            for name in FORWARDED_RESPONSE_HEADERS {
                if let Some(value) = response.headers().get(*name) {
                    headers.push((name.to_string(), value.to_str().unwrap_or("").to_string()));
                }
            }
            Ok(ForwardResponse { status, headers })
        })
    }
}

/// The collector send limit (M3), also the reqwest backstop:
/// a wait over 10 s answers 502.
pub const COLLECTOR_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Drops envelopes without any network call (reported as upstream 502
/// by the tunnel handler, matching TS's catch-all forward failure).
#[derive(Debug, Default, Clone, Copy)]
pub struct DropEnvelopeForwarder;

impl EnvelopeForwarder for DropEnvelopeForwarder {
    fn forward<'a>(
        &'a self,
        _url: &'a str,
        _envelope: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<ForwardResponse, String>> + Send + 'a>> {
        Box::pin(async move { Err("envelope forwarding is not configured".to_string()) })
    }
}

/// Resolves the signed-in user's raw id for pseudonymization. The
/// production session resolver is owned by the auth wiring; the
/// default returns None (anonymous), and a resolver failure degrades
/// to anonymous exactly like TS's `.catch(() => undefined)`.
pub type SessionUserId = Arc<
    dyn Fn(
            &HeaderMap,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
pub struct MonitorState {
    pub config: Option<BrowserMonitoringConfig>,
    pub target: Option<DsnTarget>,
    pub forwarder: Arc<dyn EnvelopeForwarder>,
    pub session_user_id: SessionUserId,
}

impl MonitorState {
    /// Production state from the process environment, forwarding over reqwest.
    pub fn from_env() -> Self {
        Self::from_get(&|key| std::env::var(key).ok())
    }

    /// Production state with the signed-in user's pseudonym wired
    /// to the session lookup (M2): the cookie or bearer credential
    /// resolves against the auth store; any failure reads as
    /// signed out. A resolution also reports to the readiness
    /// state (H3): success, or failure when the store errors.
    pub fn from_env_with_auth(auth: crate::auth_routes::AuthStore) -> Self {
        let now_unix = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        };
        Self::from_env().with_session_user_id(move |headers: &HeaderMap| {
            let auth = auth.clone();
            let shape = crate::auth_guard::RequestAuthShape::from_headers(headers);
            let raw = shape
                .presented_credential()
                .and_then(|credential| credential.raw_token(auth.secret().as_deref()));
            Box::pin(async move {
                let raw = raw?;
                match auth.resolve_session_token(&raw, now_unix()).await {
                    Ok(Some((user, _))) => {
                        crate::health::readiness().note_success();
                        Some(user.id)
                    }
                    Ok(None) => None,
                    Err(_) => {
                        crate::health::readiness().note_failure();
                        None
                    }
                }
            })
        })
    }

    pub fn from_get(get: &dyn Fn(&str) -> Option<String>) -> Self {
        let config = browser_monitoring_from_env(get);
        let target = config.as_ref().and_then(|c| parse_dsn(&c.dsn));
        Self {
            config,
            target,
            forwarder: Arc::new(ReqwestEnvelopeForwarder),
            session_user_id: Arc::new(|_| Box::pin(async { None })),
        }
    }

    /// Test/dropped-forwarding state: valid config, stub forwarder injected.
    pub fn with_config(config: Option<BrowserMonitoringConfig>) -> Self {
        let target = config.as_ref().and_then(|c| parse_dsn(&c.dsn));
        Self {
            config,
            target,
            forwarder: Arc::new(DropEnvelopeForwarder),
            session_user_id: Arc::new(|_| Box::pin(async { None })),
        }
    }

    pub fn with_forwarder(mut self, forwarder: Arc<dyn EnvelopeForwarder>) -> Self {
        self.forwarder = forwarder;
        self
    }

    pub fn with_session_user_id(
        mut self,
        session_user_id: impl Fn(
            &HeaderMap,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<String>> + Send>,
        > + Send
        + Sync
        + 'static,
    ) -> Self {
        self.session_user_id = Arc::new(session_user_id);
        self
    }
}

/// Mount `/api/monitoring/config` and `/api/monitoring/tunnel`.
pub fn router(state: MonitorState) -> Router {
    Router::new()
        .route("/api/monitoring/config", get(get_config))
        .route(MONITORING_TUNNEL_PATH, post(post_tunnel))
        .merge(crate::native_monitoring::router(state.clone()))
        .layer(Extension(Arc::new(state)))
}

async fn get_config(
    Extension(state): Extension<Arc<MonitorState>>,
    headers: HeaderMap,
) -> Response {
    let mut response_headers = HeaderMap::new();
    response_headers.insert("cache-control", "no-store".parse().unwrap());
    let body = match (&state.config, &state.target) {
        (Some(config), Some(_)) => {
            let user_id = match &config.pseudonym_secret {
                Some(secret) => (state.session_user_id)(&headers)
                    .await
                    .map(|raw| monitoring_user_id(secret, &raw)),
                None => None,
            };
            json!({
                "dsn": config.dsn,
                "environment": config.environment,
                "release": config.release,
                "tunnel": MONITORING_TUNNEL_PATH,
                "userId": user_id,
            })
        }
        _ => json!({ "dsn": null }),
    };
    let mut response = axum::Json(body).into_response();
    response.headers_mut().extend(response_headers);
    response
}

/// TS `addressedTo`: the envelope header line's DSN must parse to the
/// configured project (envelope URL and public key both).
pub fn addressed_to(envelope: &[u8], target: &DsnTarget) -> bool {
    let first_line = match envelope.iter().position(|b| *b == b'\n') {
        Some(idx) => &envelope[..idx],
        None => envelope,
    };
    let Ok(Value::Object(header)) = serde_json::from_slice::<Value>(first_line) else {
        return false;
    };
    let Some(dsn) = header.get("dsn").and_then(Value::as_str) else {
        return false;
    };
    parse_dsn(dsn).is_some_and(|parsed| {
        parsed.envelope_url == target.envelope_url && parsed.public_key == target.public_key
    })
}

async fn post_tunnel(Extension(state): Extension<Arc<MonitorState>>, body: Bytes) -> Response {
    let Some(target) = &state.target else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if body.len() > MAX_MONITORING_ENVELOPE_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    if !addressed_to(&body, target) {
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({ "error": "Unknown DSN." })),
        )
            .into_response();
    }
    forward_envelope(&state, target, &body).await
}

/// Forward one envelope upstream (M3): a wait over 10 s or a
/// failed send is 502; a non-2xx answer passes through. Both
/// failures log a warning.
pub(crate) async fn forward_envelope(
    state: &MonitorState,
    target: &DsnTarget,
    envelope: &[u8],
) -> Response {
    let url = format!("{}?sentry_key={}", target.envelope_url, target.public_key);
    let forwarded =
        tokio::time::timeout(COLLECTOR_TIMEOUT, state.forwarder.forward(&url, envelope)).await;
    let upstream = match forwarded {
        Ok(Ok(upstream)) => upstream,
        Ok(Err(error)) => {
            tracing::warn!(error = %error, "client error report forwarding failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
        Err(_) => {
            tracing::warn!("client error report forwarding failed");
            return StatusCode::BAD_GATEWAY.into_response();
        }
    };
    if !(200..300).contains(&upstream.status) {
        tracing::warn!(
            http_status = upstream.status,
            "client error report forwarding rejected"
        );
    }
    let status = StatusCode::from_u16(upstream.status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    for (name, value) in &upstream.headers {
        if FORWARDED_RESPONSE_HEADERS.contains(&name.as_str())
            && let (Ok(name), Ok(value)) = (
                name.parse::<axum::http::HeaderName>(),
                value.parse::<axum::http::HeaderValue>(),
            )
        {
            headers.insert(name, value);
        }
    }
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = status;
    response.headers_mut().extend(headers);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::sync::Mutex;
    use tower::ServiceExt as _;

    const DSN: &str = "https://publickey@errors.example.com/8";

    fn test_config() -> Option<BrowserMonitoringConfig> {
        Some(BrowserMonitoringConfig {
            dsn: DSN.to_string(),
            environment: Some("lg-acme".to_string()),
            release: Some("abc".to_string()),
            pseudonym_secret: None,
        })
    }

    fn envelope(dsn: &str) -> String {
        format!(
            "{}\n{{\"type\":\"event\"}}\n{{\"message\":\"boom\"}}\n",
            json!({"event_id": "1", "dsn": dsn})
        )
    }

    #[derive(Default)]
    struct RecordingForwarder {
        calls: Mutex<Vec<(String, Vec<u8>)>>,
        outcome: Mutex<Option<Result<ForwardResponse, String>>>,
    }

    impl RecordingForwarder {
        fn responding(status: u16, headers: Vec<(String, String)>) -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                outcome: Mutex::new(Some(Ok(ForwardResponse { status, headers }))),
            }
        }
        fn failing() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
                outcome: Mutex::new(Some(Err("connect refused".to_string()))),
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
        ) -> Pin<Box<dyn Future<Output = Result<ForwardResponse, String>> + Send + 'a>> {
            Box::pin(async move {
                self.calls
                    .lock()
                    .unwrap()
                    .push((url.to_string(), envelope.to_vec()));
                self.outcome.lock().unwrap().clone().unwrap()
            })
        }
    }

    async fn get(app: Router, path: &str) -> (StatusCode, HeaderMap, Value) {
        let response = app
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, headers, body)
    }

    async fn post_envelope(app: Router, body: String) -> (StatusCode, HeaderMap) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(MONITORING_TUNNEL_PATH)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        (response.status(), response.headers().clone())
    }

    #[test]
    fn browser_config_from_env_matches_ts() {
        let get = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> = pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            move |key: &str| map.get(key).cloned()
        };
        assert_eq!(browser_monitoring_from_env(&get(&[])), None);
        assert_eq!(
            browser_monitoring_from_env(&get(&[("SENTRY_BROWSER_DSN", " ")])),
            None
        );
        let cfg = browser_monitoring_from_env(&get(&[
            ("SENTRY_BROWSER_DSN", DSN),
            ("SENTRY_ENVIRONMENT", "lg-acme"),
            ("GIT_SHA", "abc"),
        ]))
        .unwrap();
        assert_eq!(cfg.dsn, DSN);
        assert_eq!(cfg.environment.as_deref(), Some("lg-acme"));
        assert_eq!(cfg.release.as_deref(), Some("abc"));
        let explicit = browser_monitoring_from_env(&get(&[
            ("SENTRY_BROWSER_DSN", DSN),
            ("SENTRY_RELEASE", "v1"),
            ("GIT_SHA", "abc"),
        ]))
        .unwrap();
        assert_eq!(explicit.release.as_deref(), Some("v1"));
        let unknown = browser_monitoring_from_env(&get(&[
            ("SENTRY_BROWSER_DSN", DSN),
            ("GIT_SHA", "unknown"),
        ]))
        .unwrap();
        assert_eq!(unknown.release, None);
    }

    #[tokio::test]
    async fn config_route_serves_browser_dsn_shape_or_null() {
        let enabled = router(MonitorState::with_config(test_config()));
        let (status, headers, body) = get(enabled, "/api/monitoring/config").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(
            body,
            json!({
                "dsn": DSN,
                "environment": "lg-acme",
                "release": "abc",
                "tunnel": "/api/monitoring/tunnel",
                "userId": null,
            })
        );
        let (_, _, body) = get(
            router(MonitorState::with_config(None)),
            "/api/monitoring/config",
        )
        .await;
        assert_eq!(body, json!({"dsn": null}));
        let invalid = router(MonitorState::with_config(Some(BrowserMonitoringConfig {
            dsn: "nope".to_string(),
            environment: None,
            release: None,
            pseudonym_secret: None,
        })));
        let (_, _, body) = get(invalid, "/api/monitoring/config").await;
        assert_eq!(body, json!({"dsn": null}));
    }

    #[tokio::test]
    async fn config_route_pseudonymizes_session_user_only_with_secret() {
        let secret = "test-pseudonym-secret";
        let mut cfg = test_config().unwrap();
        cfg.pseudonym_secret = Some(secret.to_string());
        let app = router(
            MonitorState::with_config(Some(cfg.clone())).with_session_user_id(
                |headers: &HeaderMap| {
                    let cookie = headers
                        .get("cookie")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    Box::pin(async move {
                        cookie
                            .filter(|v| v == "session=1")
                            .map(|_| "user-raw-1".to_string())
                    })
                },
            ),
        );
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/monitoring/config")
                    .header("cookie", "session=1")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["userId"], monitoring_user_id(secret, "user-raw-1"));
        assert!(!String::from_utf8_lossy(&bytes).contains("user-raw-1"));

        // Without a secret the session id is never exposed.
        let app = router(
            MonitorState::with_config(test_config())
                .with_session_user_id(|_| Box::pin(async { Some("user-raw-1".to_string()) })),
        );
        let (_, _, body) = get(app, "/api/monitoring/config").await;
        assert_eq!(body["userId"], Value::Null);
    }

    #[tokio::test]
    async fn tunnel_forwards_only_configured_project_envelopes() {
        let forwarder = Arc::new(RecordingForwarder::responding(
            429,
            vec![
                ("retry-after".to_string(), "60".to_string()),
                ("x-other".to_string(), "1".to_string()),
            ],
        ));
        let app =
            router(MonitorState::with_config(test_config()).with_forwarder(forwarder.clone()));
        let (status, headers) = post_envelope(app, envelope(DSN)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(headers["retry-after"], "60");
        assert!(headers.get("x-other").is_none());
        let calls = forwarder.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].0,
            "https://errors.example.com/api/8/envelope/?sentry_key=publickey"
        );
        assert_eq!(calls[0].1, envelope(DSN).into_bytes());
    }

    #[tokio::test]
    async fn tunnel_drops_unknown_bad_and_oversized_envelopes_without_forwarding() {
        let forwarder = Arc::new(RecordingForwarder::responding(200, vec![]));
        let app =
            router(MonitorState::with_config(test_config()).with_forwarder(forwarder.clone()));
        for body in [
            envelope("https://publickey@evil.example.com/8"),
            envelope("https://otherkey@errors.example.com/8"),
            envelope("https://publickey@errors.example.com/9"),
            "not json".to_string(),
        ] {
            let (status, _) = post_envelope(app.clone(), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN);
        }
        let oversized = "x".repeat(MAX_MONITORING_ENVELOPE_BYTES + 1);
        let (status, _) = post_envelope(app.clone(), oversized).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert!(forwarder.calls().is_empty(), "drop-not-forward");
    }

    #[tokio::test]
    async fn tunnel_hidden_when_disabled_and_502_on_upstream_failure() {
        let disabled = router(MonitorState::with_config(None));
        let (status, _) = post_envelope(disabled, envelope(DSN)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let failing = Arc::new(RecordingForwarder::failing());
        let app = router(MonitorState::with_config(test_config()).with_forwarder(failing));
        let (status, _) = post_envelope(app, envelope(DSN)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
    }
}
