//! TS source: ~/projects/rakazo/docs/performance.md ("Opening an uncached
//! chat or a chat in another Space has a 200 ms budget", web-chat
//! scorecard; see also docs/02-workflows.md E7 perf gates)
//!
//! In-process perf budgets for the two cheapest Rust handlers: `GET
//! /health` (constant body, `health.rs`) and `POST /rpc/bots/list`
//! (fixture fallback in `rpc_bts.rs` without an actor). Each handler is
//! driven through the real Axum router via `oneshot` and timed with
//! `std::time::Instant`.
//!
//! The TS budget is 200 ms. The asserted bound here is 2 s — ten times
//! the TS budget — because CI runners are shared and a debug-profile
//! test binary can stall well past 200 ms without any handler being
//! slow; 2 s still catches a handler that blocks, waits on a lock held
//! by another request, or (for `/health`) accidentally grows a database
//! probe. Elapsed times are printed so regressions stay visible in logs
//! even below the bound. One warmup call per endpoint runs untimed so
//! lazy router/store initialization is not charged to the budget.

use std::time::{Duration, Instant};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use rakazo_api::app::AppState;
use serde_json::{Value, json};
use tower::ServiceExt;

/// CI-safe bound: 10x the TS 200 ms budget (docs/performance.md).
const CI_SAFE_BUDGET: Duration = Duration::from_secs(2);
/// Timed samples per endpoint; every sample must stay within budget.
const SAMPLES: usize = 3;

fn app() -> axum::Router {
    rakazo_api::app::router(AppState::without_database())
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("body is JSON")
}

async fn get_health(router: &axum::Router) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn post_bots_list(router: &axum::Router) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/bots/list")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "json": null }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn assert_within_budget(endpoint: &str, elapsed: Duration) {
    eprintln!("{endpoint} replied in {} ms", elapsed.as_millis());
    assert!(
        elapsed < CI_SAFE_BUDGET,
        "{endpoint} took {elapsed:?}, over the CI-safe budget {CI_SAFE_BUDGET:?} \
         (TS budget is 200 ms; see docs/performance.md)"
    );
    // The handler should also meet the TS budget on an unloaded machine;
    // log-only here so a loaded runner warns instead of flaking.
    if elapsed >= Duration::from_millis(200) {
        eprintln!(
            "warning: {endpoint} over the TS 200 ms budget ({elapsed:?}) but within CI-safe bound"
        );
    }
}

#[tokio::test]
async fn health_replies_within_budget() {
    let router = app();
    // Warmup (untimed): absorb lazy initialization.
    let warmup = get_health(&router).await;
    assert_eq!(warmup.status(), StatusCode::OK);

    for _ in 0..SAMPLES {
        let start = Instant::now();
        let response = get_health(&router).await;
        let elapsed = start.elapsed();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(json_body(response).await, json!({ "ok": true }));
        assert_within_budget("GET /health", elapsed);
    }
}

#[tokio::test]
async fn bots_list_replies_within_budget() {
    let router = app();
    // Warmup (untimed): absorb lazy initialization.
    let warmup = post_bots_list(&router).await;
    assert_eq!(warmup.status(), StatusCode::OK);

    for _ in 0..SAMPLES {
        let start = Instant::now();
        let response = post_bots_list(&router).await;
        let elapsed = start.elapsed();
        assert_eq!(response.status(), StatusCode::OK);
        let body = json_body(response).await;
        let bots = body["json"].as_array().expect("bots array");
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0]["name"], "Chief");
        assert_within_budget("POST /rpc/bots/list", elapsed);
    }
}
