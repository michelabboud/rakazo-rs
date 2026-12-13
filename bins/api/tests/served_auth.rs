use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN, RETRY_AFTER, SET_COOKIE},
    },
    response::Response,
};
use rakazo_api::{
    app::{AppState, live_router, router_with_bts, session_actor_resolver_with_pg},
    auth_guard::{ActorContext, ActorResolver, AuthGuardError, SPACE_ID_HEADER, SignedInGuard},
    auth_routes::AuthStore,
    auth_store_pg::PgAuthStore,
    store::InMemoryStore,
    store_pg::PgStore,
};
use rakazo_contracts::ids::{Actor, Id};
use serde_json::{Value, json};
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: impl Into<Body>,
) -> Response {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header(CONTENT_TYPE, "application/json");
    if let Some(cookie) = cookie {
        request = request.header(COOKIE, cookie);
    }
    app.clone()
        .oneshot(request.body(body.into()).unwrap())
        .await
        .unwrap()
}

async fn read_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
    serde_json::from_slice(&bytes).expect("JSON response")
}

async fn sign_up(app: &Router, email: &str) -> (String, String) {
    let response = request(
        app,
        "POST",
        "/api/auth/sign-up/email",
        None,
        json!({"email": email, "password": "test-account-password", "name": "Guard Test"})
            .to_string(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK, "sign-up");
    let cookie = response.headers()[SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let payload = read_json(response).await;
    let user_id = payload["user"]["id"].as_str().expect("sign-up user id");
    (cookie, user_id.to_owned())
}

#[tokio::test]
async fn served_modules_accept_a_session_before_validation() {
    let app = live_router(AppState::without_database());
    let (cookie, user_id) = sign_up(&app, "guard-modules@example.com").await;

    // Malformed requests exercise each module without invoking writes or providers.
    for procedure in [
        "me",                 // account
        "artifacts/get",      // artifacts2
        "spendingLimit/get",  // billing2
        "bots/get",           // bts
        "bots/archive",       // bots2
        "computer/status",    // computer2
        "boards/rename",      // registry fill
        "mail/threads",       // mail2
        "mcp/servers/list",   // mcp2
        "meetings/list",      // meetings2
        "memory/list",        // memory2
        "messaging/status",   // messaging2
        "scratchpad/list",    // misc2
        "models/backups",     // models2
        "organizations/list", // orgs
        "pages/list",         // pages2
        "approvalRules/list", // routines2
        "routines/list",      // rrsm
        "skills/start",       // skills2
        "threads/get",        // threads2
        "threads/subscribe",  // threads stream
        "vault/list",         // vault2
        "voice/catalog",      // voice2
    ] {
        let path = format!("/rpc/{procedure}");
        let response = request(&app, "POST", &path, Some(&cookie), "{").await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");

        let denied = app
            .clone()
            .oneshot(
                Request::post(&path)
                    .header(COOKIE, &cookie)
                    .header(ORIGIN, "https://untrusted.example.test")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from("{"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{path}");
    }

    let response = app
        .clone()
        .oneshot(
            Request::post("/rpc/me")
                .header(COOKIE, &cookie)
                .header(SPACE_ID_HEADER, format!("space_{user_id}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["json"]["userId"], user_id);

    let response = request(
        &app,
        "POST",
        "/rpc/pages/list",
        Some(&cookie),
        r#"{"json":{}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["json"]["items"], json!([]));

    let response = request(
        &app,
        "POST",
        "/rpc/deployment/get",
        Some(&cookie),
        Body::empty(),
    )
    .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let response = request(
        &app,
        "POST",
        "/rpc/unknown/missing",
        Some(&cookie),
        r#"{"json":{}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn served_guard_refuses_an_invalid_session_without_polling_the_body() {
    let app = live_router(AppState::without_database());
    let polled = Arc::new(AtomicBool::new(false));
    let tracker = polled.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        tracker.store(true, Ordering::Relaxed);
        Ok::<_, Infallible>("{")
    }));
    let response = request(
        &app,
        "POST",
        "/rpc/unknown/missing",
        Some("better-auth.session_token=unissued-test-session"),
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(read_json(response).await["json"]["code"], "UNAUTHORIZED");
    assert!(
        !polled.load(Ordering::Relaxed),
        "authentication polled the RPC body"
    );
}

#[tokio::test]
async fn cookie_origin_is_checked_before_the_session_and_body() {
    let store = Arc::new(InMemoryStore::new());
    let guard = SignedInGuard::new(ActorResolver::from_fn(|_| async {
        panic!("cross-site request reached session lookup")
    }));
    let app = router_with_bts(AppState::without_database(), store, Some(guard));
    let polled = Arc::new(AtomicBool::new(false));
    let tracker = polled.clone();
    let body = Body::from_stream(futures_util::stream::once(async move {
        tracker.store(true, Ordering::Relaxed);
        Ok::<_, Infallible>("{")
    }));
    let response = app
        .oneshot(
            Request::post("/rpc/bots/create")
                .header(COOKIE, "unrelated=1")
                .header(ORIGIN, "https://untrusted.example.test")
                .header(CONTENT_TYPE, "application/json")
                .body(body)
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        read_json(response).await,
        json!({"error": "Request origin is not allowed."})
    );
    assert!(!polled.load(Ordering::Relaxed));
}

#[tokio::test]
async fn served_cookie_requests_match_the_rpc_origin_policy() {
    let app = live_router(AppState::without_database());
    let (cookie, _) = sign_up(&app, "guard-origin@example.com").await;
    let token = cookie.split_once('=').unwrap().1;
    for (origin, bearer, expected) in [
        (None, false, StatusCode::OK),
        (Some(""), false, StatusCode::OK),
        (Some("rakazo://"), false, StatusCode::OK),
        (Some("rakazo://"), true, StatusCode::OK),
        (Some("https://untrusted.example.test"), true, StatusCode::OK),
        (
            Some("https://untrusted.example.test"),
            false,
            StatusCode::FORBIDDEN,
        ),
        (Some("null"), false, StatusCode::FORBIDDEN),
    ] {
        let mut request = Request::post("/rpc/me").header(COOKIE, &cookie);
        if let Some(origin) = origin {
            request = request.header(ORIGIN, origin);
        }
        if bearer {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            expected,
            "origin {origin:?}, bearer {bearer}"
        );
    }

    let request = Request::post("/rpc/me")
        .header(ORIGIN, "https://untrusted.example.test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.clone().oneshot(request).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );

    for authorization in ["Basic fixture", "Bearer "] {
        let request = Request::post("/rpc/me")
            .header(ORIGIN, "https://untrusted.example.test")
            .header(COOKIE, &cookie)
            .header(AUTHORIZATION, authorization)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(request).await.unwrap().status(),
            StatusCode::FORBIDDEN
        );
    }

    let request = Request::post("/rpc/health")
        .header(ORIGIN, "https://untrusted.example.test")
        .header(COOKIE, &cookie)
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn served_session_storage_outage_returns_retryable_error() {
    let store = Arc::new(InMemoryStore::new());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/guard_outage_test")
        .unwrap();
    pool.close().await;
    let pg_auth = Arc::new(PgAuthStore::new(pool.clone()));
    let auth = AuthStore::new_in_memory().with_pg_backend(pg_auth.clone());
    let resolver = session_actor_resolver_with_pg(
        auth,
        store.clone(),
        Some((Arc::new(PgStore::new(pool)), pg_auth)),
    );
    let app = router_with_bts(
        AppState::without_database(),
        store,
        Some(SignedInGuard::new(resolver)),
    );
    let log = CapturedLog::default();
    let response = request(
        &app,
        "POST",
        "/rpc/me",
        Some("better-auth.session_token=guard-test-private-value"),
        "{",
    )
    .with_subscriber(log.subscriber())
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "5");
    let error = read_json(response).await;
    assert_eq!(error["json"]["code"], "SERVICE_UNAVAILABLE");
    assert_eq!(error["json"]["status"], 503);
    let captured = log.text();
    assert!(captured.contains("storage_unavailable"));
    assert!(captured.contains("session"));
    assert!(!captured.contains("guard-test-private-value"));
    assert!(!captured.contains("guard_outage_test"));
}

#[tokio::test]
async fn served_membership_storage_outage_returns_retryable_error() {
    let store = Arc::new(InMemoryStore::new());
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/membership_outage_test")
        .unwrap();
    pool.close().await;
    let auth = AuthStore::new_in_memory();
    let auth_app = Router::new().nest(
        "/api/auth",
        rakazo_api::auth_routes::auth_router(auth.clone()),
    );
    let (cookie, _) = sign_up(&auth_app, "guard-membership-outage@example.com").await;
    let resolver = session_actor_resolver_with_pg(
        auth,
        store.clone(),
        Some((
            Arc::new(PgStore::new(pool.clone())),
            Arc::new(PgAuthStore::new(pool)),
        )),
    );
    let app = router_with_bts(
        AppState::without_database(),
        store,
        Some(SignedInGuard::new(resolver)),
    );
    let log = CapturedLog::default();
    let response = request(&app, "POST", "/rpc/me", Some(&cookie), "{")
        .with_subscriber(log.subscriber())
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()[RETRY_AFTER], "5");
    assert_eq!(
        read_json(response).await["json"]["code"],
        "SERVICE_UNAVAILABLE"
    );
    assert!(log.text().contains("space_membership"));
    assert!(!log.text().contains(&cookie));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn postgres_reachable_session_query_error_stays_internal() {
    let database_url: sqlx::postgres::PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for this test")
        .parse()
        .unwrap_or_else(|_| panic!("valid TEST_DATABASE_URL is required for this test"));
    // This connection can answer a health query without resolving application tables.
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(database_url.options([("search_path", "pg_catalog")]))
        .await
        .unwrap_or_else(|_| panic!("could not connect to test database"));
    let store = Arc::new(InMemoryStore::new());
    let auth = AuthStore::new_in_memory().with_pg_backend(Arc::new(PgAuthStore::new(pool.clone())));
    let resolver = session_actor_resolver_with_pg(auth, store.clone(), None);
    let app = router_with_bts(
        AppState::without_database(),
        store,
        Some(SignedInGuard::new(resolver)),
    );
    let cookie = format!(
        "better-auth.session_token=guard-pg-fixture-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    );
    let response = request(&app, "POST", "/rpc/me", Some(&cookie), "{").await;
    pool.close().await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key(RETRY_AFTER));
    assert_eq!(read_json(response).await["json"]["code"], "INTERNAL");
}

#[tokio::test]
async fn served_internal_guard_error_stays_a_500() {
    let app = router_with_bts(
        AppState::without_database(),
        Arc::new(InMemoryStore::new()),
        Some(SignedInGuard::new(ActorResolver::from_fn(|_| async {
            Err(AuthGuardError::Internal)
        }))),
    );
    let response = request(&app, "POST", "/rpc/me", None, "{").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key(RETRY_AFTER));
    let error = read_json(response).await;
    assert_eq!(error["json"]["code"], "INTERNAL");
    assert_eq!(error["json"]["status"], 500);
}

#[tokio::test]
async fn served_validation_logs_only_the_matched_procedure() {
    let app = live_router(AppState::without_database());
    let (cookie, _) = sign_up(&app, "guard-validation@example.com").await;
    let log = CapturedLog::default();
    let response = request(
        &app,
        "POST",
        "/rpc/bots/create?caller-private-query",
        Some(&cookie),
        r#"{"json":{"name":"caller-private-value","description":{"caller-private-field":true}}}"#,
    )
    .with_subscriber(log.subscriber())
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read_json(response).await["json"]["message"],
        "Input validation failed"
    );
    let captured = log.text();
    assert!(
        captured
            .lines()
            .any(|line| line.contains("validation failed") && line.contains("bots/create"))
    );
    assert!(!captured.contains("caller-private"));

    let log = CapturedLog::default();
    let response = request(
        &app,
        "POST",
        "/rpc/caller-private-domain/caller-private-procedure",
        Some(&cookie),
        "{",
    )
    .with_subscriber(log.subscriber())
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        read_json(response).await["json"]["message"],
        "Input validation failed"
    );
    let captured = log.text();
    assert!(captured.lines().any(|line| line.contains("validation failed") && line.contains("{domain}/{procedure}")));
    assert!(!captured.contains("caller-private"));

    let log = CapturedLog::default();
    let response = request(&app, "POST", "/rpc/me", Some(&cookie), Body::empty())
        .with_subscriber(log.subscriber())
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!log.text().contains("validation failed"));
}

#[derive(Clone, Default)]
struct CapturedLog(Arc<Mutex<Vec<u8>>>);

impl CapturedLog {
    fn subscriber(&self) -> impl tracing::Subscriber + use<> {
        let buffer = self.clone();
        tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || buffer.clone())
            .finish()
    }

    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for CapturedLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn served_guard_allows_switching_out_of_a_paused_space() {
    let guard = SignedInGuard::new(ActorResolver::static_map(HashMap::from([(
        "paused-space-test-session".to_owned(),
        ActorContext {
            actor: Actor {
                user_id: Id::new("paused-test-user").unwrap(),
                space_id: Id::new("paused-test-space").unwrap(),
                email: "paused-test@example.com".to_owned(),
                is_deployment_owner: false,
            },
            session_id: None,
            space_paused: Some(true),
            user_labs: Vec::new(),
            browser_session_cookie: None,
            native_session_id: None,
        },
    )])));
    let app = router_with_bts(
        AppState::without_database(),
        Arc::new(InMemoryStore::new()),
        Some(guard),
    );
    let cookie = Some("better-auth.session_token=paused-space-test-session");
    let denied = request(&app, "POST", "/rpc/memory/list", cookie, "{").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(read_json(denied).await["json"]["code"], "SPACE_PAUSED");
    let navigation = request(&app, "POST", "/rpc/spaces/list", cookie, Body::empty()).await;
    assert_eq!(navigation.status(), StatusCode::OK);
}

#[tokio::test]
async fn served_router_preserves_sessionless_endpoints() {
    let app = live_router(AppState::without_database());
    for (method, path, expected) in [
        ("GET", "/health", StatusCode::OK),
        ("GET", "/ready", StatusCode::SERVICE_UNAVAILABLE),
        ("POST", "/rpc/health", StatusCode::OK),
        ("GET", "/api/auth/capabilities", StatusCode::OK),
        ("GET", "/api/auth/callback/google", StatusCode::FOUND),
        ("GET", "/api/v1/openapi.json", StatusCode::OK),
        ("GET", "/api/monitoring/config", StatusCode::OK),
    ] {
        let response = request(&app, method, path, None, Body::empty()).await;
        assert_eq!(response.status(), expected, "{path}");
    }

    let response = request(&app, "GET", "/api/v1/models", None, Body::empty()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let error = read_json(response).await;
    assert!(error["error"].is_object(), "public API key error");

    let tunnel = request(&app, "POST", "/api/monitoring/tunnel", None, "{}").await;
    assert!(matches!(
        tunnel.status(),
        StatusCode::NOT_FOUND | StatusCode::FORBIDDEN
    ));
}

#[tokio::test]
async fn served_subscribe_scopes_the_stream_to_the_session_space() {
    let app = live_router(AppState::without_database());
    let (owner, _) = sign_up(&app, "stream-owner@example.com").await;
    let (other, _) = sign_up(&app, "stream-other@example.com").await;
    let created = request(
        &app,
        "POST",
        "/rpc/bots/create",
        Some(&owner),
        r#"{"json":{"name":"Stream Test"}}"#,
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    let bot = read_json(created).await;
    let input = json!({"json": {"botId": bot["json"]["id"]}}).to_string();
    let stream_path = "/rpc/threads/subscribe";
    let query_path = format!(
        "{stream_path}?botId={}",
        bot["json"]["id"].as_str().unwrap()
    );

    for (method, path, body) in [
        ("GET", query_path.as_str(), ""),
        ("POST", stream_path, input.as_str()),
    ] {
        let denied = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(COOKIE, &owner)
                    .header(ORIGIN, "https://untrusted.example.test")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{method}");
        assert_eq!(
            read_json(denied).await,
            json!({"error": "Request origin is not allowed."})
        );
    }

    let stream = app
        .clone()
        .oneshot(
            Request::get(&query_path)
                .header(COOKIE, &owner)
                .header("sec-fetch-site", "same-site")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(stream.headers()[CONTENT_TYPE], "text/event-stream");

    let denied = request(
        &app,
        "POST",
        "/rpc/threads/subscribe",
        Some(&other),
        input.clone(),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    let stream = request(&app, "POST", "/rpc/threads/subscribe", Some(&owner), input).await;
    assert_eq!(stream.status(), StatusCode::OK);
    assert_eq!(stream.headers()[CONTENT_TYPE], "text/event-stream");
}
