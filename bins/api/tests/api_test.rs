//! TS sources: http/health.test.ts (health/ready shapes) and the oRPC
//! envelope in http/rpc-route.ts. Drives the real Axum router via oneshot.

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use rakazo_api::{app::AppState, env::AppEnv, health::DATABASE_CHECK_TIMEOUT_MS, rpc};
use serde_json::{Value, json};
use tower::ServiceExt;

fn app() -> axum::Router {
    rakazo_api::app::router(AppState::without_database())
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("body is JSON")
}

async fn get(path: &str) -> axum::response::Response {
    app()
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn post_rpc(path: &str, body: Value) -> axum::response::Response {
    app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn health_is_constant_ok() {
    let response = get("/health").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(json_body(response).await, json!({ "ok": true }));
}

#[tokio::test]
async fn ready_without_database_is_degraded() {
    let response = get("/ready").await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(response).await,
        json!({ "ok": false, "degraded": true, "database": "unreachable" })
    );
}

#[tokio::test]
async fn rpc_bots_list_envelope() {
    let response = post_rpc("/rpc/bots/list", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let bots = body["json"].as_array().expect("bots array");
    assert_eq!(bots.len(), 2);
    assert_eq!(bots[0]["name"], "Chief");
    assert_eq!(bots[0]["spaceId"], "space_fixture");
}

#[tokio::test]
async fn rpc_runs_list_envelope_and_filter() {
    let response = post_rpc("/rpc/runs/list", json!({ "json": { "filter": "active" } })).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let runs = body["json"]["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["status"], "running");
    assert_eq!(runs[0]["botName"], "Chief");
}

#[tokio::test]
async fn rpc_unknown_procedure_is_typed_404() {
    let response = post_rpc("/rpc/nope/missing", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = json_body(response).await;
    // TS oRPC error wire: {"json": {code, message, status}} (wave7 F1).
    assert_eq!(body["json"]["code"], "NOT_FOUND");
    assert_eq!(body["json"]["status"], 404);
}

#[tokio::test]
async fn rpc_runs_list_without_filter_is_bad_request() {
    let response = post_rpc("/rpc/runs/list", json!({ "json": {} })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["json"]["code"], "BAD_REQUEST");
}

#[test]
fn env_defaults_and_probe_timeout_match_ts() {
    assert_eq!(
        AppEnv::default().socket_addr().to_string(),
        "127.0.0.1:3100"
    );
    assert_eq!(DATABASE_CHECK_TIMEOUT_MS, 1500);
    assert_eq!(
        rpc::client_error_status(rpc::ClientErrorKind::NotFound),
        404
    );
}
