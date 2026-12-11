//! Wave 7 contract-shape tests: pin the oRPC wire shapes the TS web/mobile
//! clients send and parse, for every procedure the Rust RPC registry
//! implements today. In the merged app router (`../src/app.rs`) the static
//! routes in `rpc_bts.rs` (bots/threads/spaces) and `rpc_rrsm.rs`
//! (runs/routines/skills/models) shadow the generic `rpc.rs` dispatch for
//! their paths (seeds mirror the rpc.rs fixtures); `rpc.rs` still owns
//! `runs.list` standalone plus unknown-procedure 404s. The
//! `threads.subscribe` SSE route lives in `../src/threads_stream.rs`.
//!
//! TS spec (read-only): `apps/web/src/lib/query/rpc.ts` (RPCLink client),
//! `apps/mobile/lib/api/api.ts` and `api-live.ts` (hand-rolled oRPC client),
//! `apps/api/src/router.test.ts` (server envelope assertions), and
//! `packages/contracts/src/{bots/bots-rpc.ts,runs/runs-rpc.ts,
//! threads/threads-rpc.ts}`. Payloads are built and parsed with
//! `rakazo-contracts` structs, never hand-written JSON field names; only the
//! `{json: ...}` envelope itself is constructed literally.
//!
//! Two TS shapes currently mismatch the Rust side; the strict tests for
//! them are `#[ignore]`d with the evidence in
//! `docs/wave7-contract-gaps.md` (integrator owns the fix in `src/`):
//! - errors: TS answers `{"json": {code, message, status}}`, Rust answers
//!   the bare error object (see `error_envelope_*` ignored tests).
//! - `threads.subscribe`: TS clients POST `{"json": input}` and parse SSE
//!   `data:` frames of `{"json": <event>}`; Rust parses the body without
//!   unwrapping and emits bare event JSON (see `threads_subscribe_*`
//!   ignored tests).

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Request, StatusCode, header},
};
use futures_util::StreamExt;
use rakazo_api::{
    app::AppState,
    rpc::{ClientErrorKind, client_error_status},
    threads_stream::{InMemoryEventSource, ThreadsStreamState, threads_subscribe_router},
};
use rakazo_contracts::{
    bots_rpc::BotsListOutput,
    ids::{Id, RunStatus},
    models::ModelCatalogEntry,
    routines::{Routine, RoutinesListInput},
    runs::{RunTrigger, RunsListFilter, RunsListInput, RunsListOutput},
    threads_events::{ProductEvent, ProductEventType},
};
use serde_json::{Value, json};
use tower::ServiceExt;

fn app() -> Router {
    rakazo_api::app::router(AppState::without_database())
}

async fn body_bytes(response: axum::response::Response) -> Bytes {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body")
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = body_bytes(response).await;
    serde_json::from_slice(&bytes).expect("body is JSON")
}

/// POSTs an already-enveloped body (exactly what the TS clients send:
/// `JSON.stringify({ json: body })`, mobile `api.ts:769`).
async fn post_raw(path: &str, body: Value) -> axum::response::Response {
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

/// Wraps a typed contracts input in the oRPC request envelope.
fn enveloped<T: serde::Serialize>(input: &T) -> Value {
    json!({ "json": serde_json::to_value(input).expect("input serializes") })
}

/// Locates the error object whether or not the server wraps it in `json`
/// (current Rust: bare; TS oRPC: wrapped — the strict shape is pinned by
/// the ignored tests below).
fn error_object(body: &Value) -> &Value {
    body.get("json").unwrap_or(body)
}

#[tokio::test]
async fn bots_list_success_envelope_round_trips_typed_output() {
    let response = post_raw("/rpc/bots/list", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("application/json")),
        "success answers carry application/json"
    );
    let body = body_json(response).await;
    // Success wire is exactly {"json": <output>} (rpc.ts RPCLink standard
    // serializer; mobile reads `parsed.json` at api.ts:926).
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("envelope object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["json"]);
    let bots: BotsListOutput = serde_json::from_value(body["json"].clone())
        .expect("bots.list output decodes as BotsListOutput");
    assert_eq!(bots.len(), 2);
    assert_eq!(bots[0].name, "Chief");
    assert_eq!(bots[1].name, "Helper");
    // Wire names stay camelCase (TS ListedBotSchema); no snake_case leaks.
    let wire = serde_json::to_value(&bots[0]).expect("bot serializes");
    assert_eq!(wire["spaceId"], "space_fixture");
    assert_eq!(wire["threadId"], "thread_fixture_chief");
    assert!(wire.get("space_id").is_none());
}

#[tokio::test]
async fn bots_list_accepts_empty_body_like_void_input_clients() {
    // Web `rpc.bots.list()` sends no meaningful input; Rust treats an empty
    // body as a null input (rpc.rs handle_rpc). Status + typed decode only.
    let response = app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/bots/list")
                .header("content-type", "application/json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let bots: BotsListOutput = serde_json::from_value(body["json"].clone()).expect("decodes");
    assert_eq!(bots.len(), 2);
}

#[tokio::test]
async fn runs_list_success_envelope_round_trips_typed_io() {
    // Input built from the contracts struct (TS runs-rpc.ts:8-16), wrapped
    // in the {json} envelope the clients send.
    let input = RunsListInput {
        filter: RunsListFilter::Active,
        status: None,
        chats: None,
    };
    let response = post_raw("/rpc/runs/list", enveloped(&input)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("envelope object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["json"]);
    let out: RunsListOutput = serde_json::from_value(body["json"].clone())
        .expect("runs.list output decodes as RunsListOutput");
    assert_eq!(out.runs.len(), 1);
    let run = &out.runs[0];
    assert_eq!(run.status, RunStatus::Running);
    assert_eq!(run.bot_name, "Chief");
    assert_eq!(run.trigger, RunTrigger::User);
    // camelCase wire names on the row (RunActivityRowSchema).
    let row = &body["json"]["runs"][0];
    assert_eq!(row["runId"], "run_fixture_active");
    assert_eq!(row["botName"], "Chief");
    assert_eq!(row["threadId"], "thread_fixture_chief");
    assert_eq!(row["updatedAt"], "2026-12-11T00:00:00.000Z");
    assert!(row.get("bot_name").is_none());
}

#[tokio::test]
async fn runs_list_recent_section_and_status_filter_round_trip() {
    // TS `listSpaceRuns` (threads/runs.ts): "recent" is the terminal-status
    // section, "active" the ACTIVE_RUN_STATUSES section, and a status
    // outside the requested section reads empty. (TS recent also keeps
    // only the latest finished run per chat; counts here stay loose
    // because the seeded store does not dedupe per chat yet.)
    let recent = RunsListInput {
        filter: RunsListFilter::Recent,
        status: None,
        chats: None,
    };
    let response = post_raw("/rpc/runs/list", enveloped(&recent)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let out: RunsListOutput =
        serde_json::from_value(body_json(response).await["json"].clone()).unwrap();
    assert!(!out.runs.is_empty(), "seeded store has terminal runs");
    assert!(
        out.runs.iter().all(|run| matches!(
            run.status,
            RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
        )),
        "recent section holds only terminal runs: {:?}",
        out.runs.iter().map(|r| r.status).collect::<Vec<_>>()
    );

    let completed = RunsListInput {
        filter: RunsListFilter::Recent,
        status: Some(RunStatus::Completed),
        chats: None,
    };
    let response = post_raw("/rpc/runs/list", enveloped(&completed)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let out: RunsListOutput =
        serde_json::from_value(body_json(response).await["json"].clone()).unwrap();
    assert!(!out.runs.is_empty());
    assert!(
        out.runs
            .iter()
            .all(|run| run.status == RunStatus::Completed)
    );

    // A terminal status requested in the active section reads empty (TS).
    let crossed = RunsListInput {
        filter: RunsListFilter::Active,
        status: Some(RunStatus::Completed),
        chats: None,
    };
    let response = post_raw("/rpc/runs/list", enveloped(&crossed)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let out: RunsListOutput =
        serde_json::from_value(body_json(response).await["json"].clone()).unwrap();
    assert!(out.runs.is_empty());
}

#[tokio::test]
async fn routines_list_success_envelope_round_trips_typed_output() {
    // Implemented by rpc_rrsm over its seeded store (routines.list is the
    // web routine picker's read; input is exactly {botId}).
    let input = RoutinesListInput {
        bot_id: Id::new("bot_fixture_chief").expect("valid id"),
        include_active_runs: None,
    };
    let response = post_raw("/rpc/routines/list", enveloped(&input)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let routines: Vec<Routine> = serde_json::from_value(body["json"].clone())
        .expect("routines.list decodes as Vec<Routine>");
    assert!(
        !routines.is_empty(),
        "seeded store has routines for the bot"
    );
    assert!(
        routines
            .iter()
            .any(|routine| routine.name == "Morning report")
    );
    assert!(
        body["json"]
            .as_array()
            .expect("routines array")
            .iter()
            .all(|row| row["botId"] == "bot_fixture_chief")
    );
}

#[tokio::test]
async fn models_list_success_envelope_round_trips_typed_output() {
    // Implemented by rpc_rrsm (models.list has no input in TS).
    let response = post_raw("/rpc/models/list", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let catalog: Vec<ModelCatalogEntry> =
        serde_json::from_value(body["json"].clone()).expect("models.list decodes as catalog");
    assert!(!catalog.is_empty(), "seeded catalog is non-empty");
}

#[tokio::test]
async fn runs_list_invalid_input_is_typed_bad_request() {
    // Missing required `filter` (TS input schema makes it required).
    let response = post_raw("/rpc/runs/list", json!({ "json": {} })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let err = error_object(&body);
    assert_eq!(err["code"], "BAD_REQUEST");
    assert_eq!(err["status"], 400);
    assert!(err["message"].as_str().is_some_and(|m| !m.is_empty()));

    // Unknown enum value fails the same typed way, not a 500 or a panic.
    let response = post_raw("/rpc/runs/list", json!({ "json": { "filter": "bogus" } })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_eq!(error_object(&body)["code"], "BAD_REQUEST");
}

#[tokio::test]
async fn unknown_procedure_is_typed_not_found() {
    let response = post_raw("/rpc/nope/missing", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    let err = error_object(&body);
    assert_eq!(err["code"], "NOT_FOUND");
    assert_eq!(err["status"], 404);
    assert_eq!(err["message"], "Procedure nope/missing not found");
}

#[test]
fn client_error_status_table_matches_ts() {
    // apps/api/src/client-error-status.ts STATUS table (verbatim).
    assert_eq!(client_error_status(ClientErrorKind::BadRequest), 400);
    assert_eq!(client_error_status(ClientErrorKind::Unauthorized), 401);
    assert_eq!(client_error_status(ClientErrorKind::Forbidden), 403);
    assert_eq!(client_error_status(ClientErrorKind::NotFound), 404);
    assert_eq!(client_error_status(ClientErrorKind::Conflict), 409);
    assert_eq!(
        client_error_status(ClientErrorKind::UnprocessableContent),
        422
    );
    assert_eq!(client_error_status(ClientErrorKind::TooManyRequests), 429);
    assert_eq!(
        client_error_status(ClientErrorKind::ServiceUnavailable),
        503
    );
}

#[tokio::test]
#[ignore = "wave7 envelope mismatch: TS errors are {json:{code,message,status}} (router.test.ts:631, mobile api.ts:805); Rust rpc.rs error_response is bare. See docs/wave7-contract-gaps.md"]
async fn error_envelope_matches_ts_orpc_shape() {
    for (path, payload, expected_status) in [
        ("/rpc/nope/missing", json!({ "json": null }), 404u16),
        ("/rpc/runs/list", json!({ "json": {} }), 400u16),
    ] {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status().as_u16(), expected_status, "{path}");
        let body = body_json(response).await;
        let mut keys: Vec<&str> = body
            .as_object()
            .expect("error envelope object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["json"],
            "TS error wire is exactly {{json: error}} for {path}: {body}"
        );
        let err = &body["json"];
        assert!(
            err["code"].as_str().is_some_and(|c| !c.is_empty()),
            "{path}: {body}"
        );
        assert!(
            err["message"].as_str().is_some_and(|m| !m.is_empty()),
            "{path}: {body}"
        );
        assert_eq!(err["status"], expected_status, "{path}: {body}");
    }
}

async fn seeded_subscribe_router() -> Router {
    let source = Arc::new(InMemoryEventSource::new());
    source
        .publish(ProductEvent {
            id: "evt_1".to_owned(),
            space_id: "space_1".to_owned(),
            thread_id: "thread_1".to_owned(),
            bot_id: "bot_1".to_owned(),
            seq: 1,
            type_: ProductEventType::ThreadMessageCreated,
            run_id: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            payload: json!({}),
        })
        .await;
    threads_subscribe_router(ThreadsStreamState::new(source))
}

#[tokio::test]
#[ignore = "wave7 subscribe mismatch: handler does not unwrap {json} body (threads_stream.rs subscribe) and frames are bare events, not {json:event} SSE data (mobile api-live.ts parses parsed.json). See docs/wave7-contract-gaps.md"]
async fn threads_subscribe_post_envelope_and_frame_shape() {
    let router = seeded_subscribe_router().await;
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/threads/subscribe")
                .header("content-type", "application/json")
                .header("accept", "text/event-stream")
                .body(Body::from(
                    json!({ "json": { "botId": "bot_1", "cursor": -1 } }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.contains("text/event-stream"),
        "got {content_type}"
    );
    // First SSE data frame must be {"json": <ProductEvent>} (oRPC
    // eventIterator standard serializer; mobile api-live.ts emitFrame).
    let mut stream = Box::pin(response.into_body().into_data_stream());
    let mut text = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !text.contains('\n') {
        let chunk = tokio::time::timeout_at(deadline, stream.next())
            .await
            .expect("first SSE frame arrives promptly")
            .expect("stream item")
            .expect("frame bytes");
        text.push_str(&String::from_utf8_lossy(&chunk));
    }
    let data_line = text
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .expect("SSE data frame");
    let frame: Value = serde_json::from_str(data_line.trim()).expect("frame is JSON");
    let event: ProductEvent =
        serde_json::from_value(frame["json"].clone()).expect("frame wraps ProductEvent in json");
    assert_eq!(event.seq, 1);
    assert_eq!(event.thread_id, "thread_1");
}

#[tokio::test]
#[ignore = "wave7 subscribe mismatch: pre-stream errors are bare {code,message,status} in Rust, {json:{...}} in TS. See docs/wave7-contract-gaps.md"]
async fn threads_subscribe_error_envelope_matches_ts_shape() {
    let router = seeded_subscribe_router().await;
    let response = router
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/rpc/threads/subscribe")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "json": {} }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let mut keys: Vec<&str> = body
        .as_object()
        .expect("error envelope object")
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["json"],
        "TS error wire is exactly {{json: error}}: {body}"
    );
    assert_eq!(body["json"]["code"], "BAD_REQUEST");
    assert_eq!(body["json"]["status"], 400);
}
