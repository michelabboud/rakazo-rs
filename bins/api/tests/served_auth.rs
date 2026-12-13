use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{
        Request, StatusCode,
        header::{CONTENT_TYPE, COOKIE, SET_COOKIE},
    },
    response::Response,
};
use rakazo_api::{
    app::{AppState, live_router, router_with_bts},
    auth_guard::{ActorContext, ActorResolver, SPACE_ID_HEADER, SignedInGuard},
    store::InMemoryStore,
};
use rakazo_contracts::ids::{Actor, Id};
use serde_json::{Value, json};
use tower::ServiceExt;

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
