use axum::{
    Json,
    body::Body,
    http::{HeaderMap, StatusCode, header::RETRY_AFTER},
    response::IntoResponse,
};
use serde_json::{Value, json};

use super::http_middleware::DATABASE_RETRY_AFTER_SECONDS;
use super::*;

#[test]
fn store_kind_defaults_to_memory() {
    assert_eq!(store_kind(None), StoreKind::Memory);
    assert_eq!(store_kind(Some("")), StoreKind::Memory);
    assert_eq!(store_kind(Some("memory")), StoreKind::Memory);
    assert_eq!(store_kind(Some("bogus")), StoreKind::Memory);
    assert_eq!(store_kind(Some("postgres")), StoreKind::Postgres);
    assert_eq!(store_kind(Some(" postgres ")), StoreKind::Postgres);
}

#[test]
fn selected_pg_stores_none_without_pool_or_env() {
    // No pool: never resolves, whatever the env says.
    assert!(selected_pg_stores(&AppState::without_database()).is_none());
}

/// Smoke of the served binary's wiring: a session issued by
/// sign-up authorizes `bots.create`/`threads.send` through the
/// shared stores, and the send's `thread.message.created` event
/// is the subscribe stream's first replayed frame.
#[tokio::test]
async fn live_router_session_authorizes_bots_and_threads() {
    use futures_util::StreamExt;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(AppState::without_database()))
            .await
            .unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();

    // Unauthenticated guarded procedure stays a typed 401.
    let denied = client
        .post(format!("{base}/rpc/bots/create"))
        .json(&serde_json::json!({"json": {"name": "Nope"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);

    // Sign-up issues the session the guard resolves (no secret
    // configured: raw legacy presentation).
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": "live@example.com", "password": "correct-horse-1", "name": "Live"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200);
    let token = signup.json::<serde_json::Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    let cookie = format!("better-auth.session_token={token}");

    // bots.create + list under the session cookie.
    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"name": "LiveBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create must accept the session");
    let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
    assert_eq!(bot["name"], "LiveBot");
    let bot_id = bot["id"].as_str().unwrap().to_owned();

    let listed = client
        .post(format!("{base}/rpc/bots/list"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {}}))
        .send()
        .await
        .unwrap();
    let names: Vec<String> = listed.json::<serde_json::Value>().await.unwrap()["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, vec!["LiveBot".to_owned()]);

    // threads.send under the same session, then subscribe replays it.
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "text": "hello live"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "threads.send must accept the session");

    let mut stream = client
        .post(format!("{base}/rpc/threads/subscribe"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "cursor": -1}}))
        .send()
        .await
        .unwrap()
        .bytes_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("first subscribe frame arrives")
        .expect("stream item")
        .expect("first subscribe frame bytes");
    let text = String::from_utf8_lossy(&first);
    assert!(
        text.contains("thread.message.created") && text.contains("hello live"),
        "first frame replays the send event: {text}"
    );
}

async fn call_get(router: Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Value) {
    use tower::ServiceExt;
    let resp = router
        .oneshot(
            axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn wrap_preserves_data_and_validates_message() {
    use axum::routing::get;
    let router = Router::new()
        .route(
            "/rpc/bare",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    Json(json!({
                        "code": "FORBIDDEN",
                        "message": "voice.status input is invalid: missing field `botId`",
                        "status": 999,
                        "data": {"reason": "stale"},
                    })),
                )
            }),
        )
        .layer(middleware::from_fn(wrap_rpc_error_envelope));
    let (status, _headers, body) = call_get(router, "/rpc/bare").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Bare body wrapped, status aligned to HTTP, validation detail
    // replaced, `data` payload preserved (wave7 F1/F4/F5).
    assert_eq!(
        body,
        json!({"json": {"code": "FORBIDDEN", "message": "Input validation failed", "status": 403, "data": {"reason": "stale"}}})
    );
}

#[tokio::test]
async fn wrap_synthesizes_not_found_and_retry_after() {
    use axum::routing::get;
    let router = Router::new()
        .route(
            "/rpc/down",
            get(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(
                        json!({"code": "SERVICE_UNAVAILABLE", "message": "db down", "status": 503}),
                    ),
                )
            }),
        )
        .layer(middleware::from_fn(wrap_rpc_error_envelope));
    let (status, headers, body) = call_get(router.clone(), "/rpc/down").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["json"]["code"], "SERVICE_UNAVAILABLE");
    assert_eq!(
        headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok()),
        Some(DATABASE_RETRY_AFTER_SECONDS)
    );

    let (status, _headers, body) = call_get(router, "/rpc/nope/deep/path").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        json!({"json": {"code": "NOT_FOUND", "message": "Procedure nope/deep/path not found", "status": 404}})
    );
}

#[test]
fn parse_store_kind_rejects_unknown_values() {
    assert_eq!(parse_store_kind(None), Ok(StoreKind::Memory));
    assert_eq!(parse_store_kind(Some("")), Ok(StoreKind::Memory));
    assert_eq!(parse_store_kind(Some("Memory")), Ok(StoreKind::Memory));
    assert_eq!(parse_store_kind(Some("POSTGRES")), Ok(StoreKind::Postgres));
    assert!(parse_store_kind(Some("sqlite")).is_err());
}

#[tokio::test]
async fn live_pool_bounds_the_wait_for_a_connection() {
    let state = AppState::new(Some("postgresql://localhost/app_pool_test".to_owned()));
    let pool = state.pool.unwrap();
    let timeout = pool.options().get_acquire_timeout();
    pool.close().await;
    assert_eq!(timeout, DATABASE_ACQUIRE_TIMEOUT);
}

async fn subscribe_target_response(pool: PgPool) -> (StatusCode, HeaderMap, Value) {
    let mut state = threads_stream::ThreadsStreamState::new(std::sync::Arc::new(
        threads_stream::InMemoryEventSource::new(),
    ));
    state.resolve_thread = store_thread_resolver(
        std::sync::Arc::new(crate::store::InMemoryStore::new()),
        Some(std::sync::Arc::new(crate::store_pg::PgStore::new(pool))),
    );
    let actor = crate::auth_guard::ActorContext {
        actor: rakazo_contracts::ids::Actor {
            user_id: rakazo_contracts::ids::Id::new("viewer").unwrap(),
            space_id: rakazo_contracts::ids::Id::new("space").unwrap(),
            email: "viewer@example.test".into(),
            is_deployment_owner: false,
        },
        session_id: None,
        space_paused: None,
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    let router = threads_stream::threads_subscribe_router(state)
        .layer(axum::Extension(actor))
        .layer(middleware::from_fn(wrap_rpc_error_envelope));
    call_get(router, "/rpc/threads/subscribe?threadId=thread-test").await
}

#[tokio::test]
async fn subscribe_target_storage_outage_is_retryable() {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgresql://localhost/subscribe_outage_test")
        .unwrap();
    pool.close().await;
    let (status, headers, body) = subscribe_target_response(pool).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(headers[RETRY_AFTER], "5");
    assert_eq!(body["json"]["code"], "SERVICE_UNAVAILABLE");
    assert_eq!(body["json"]["status"], 503);
}

#[test]
fn subscribe_target_decode_error_is_internal() {
    let error = sqlx::Error::ColumnNotFound("fixture".to_owned());
    let response = subscribe_target_lookup_failure(error).into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!response.headers().contains_key(RETRY_AFTER));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn subscribe_target_permanent_query_error_is_internal() {
    let options: sqlx::postgres::PgConnectOptions = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL is required for this test")
        .parse()
        .unwrap_or_else(|_| panic!("valid TEST_DATABASE_URL is required for this test"));
    let search_path = crate::store_pg::unique_id("subscribe_test");
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_with(options.options([("search_path", search_path)]))
        .await
        .unwrap_or_else(|_| panic!("could not connect to test database"));
    let (status, headers, body) = subscribe_target_response(pool.clone()).await;
    pool.close().await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!headers.contains_key(RETRY_AFTER));
    assert_eq!(
        body,
        json!({"json": {"code": "INTERNAL_SERVER_ERROR", "message": "Internal Server Error", "status": 500}})
    );
}
