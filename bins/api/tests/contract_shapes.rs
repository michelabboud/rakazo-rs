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
//! Error-envelope mismatches from `docs/wave7-contract-gaps.md` F1/F4/F5
//! are fixed at the two centers this file exercises: `rpc.rs`
//! `error_response` answers `{"json": {code, message, status}}` with the
//! generic validation message, and the `app.rs`
//! `wrap_rpc_error_envelope` middleware wraps every domain module's bare
//! error body the same way (preserving `data`), so the merged router's
//! wire shape matches TS for every procedure below.
//! One mismatch remains in `threads_stream.rs` (not covered by the app
//! middleware): `threads.subscribe` emits bare events instead of
//! `{"json": <event>}` SSE frames (F3; the F2 request unwrap landed with
//! the live-wiring work) — its strict frame test stays `#[ignore]`d.

use std::sync::Arc;

use axum::{
    Router,
    body::{Body, Bytes},
    http::{Request, StatusCode, header},
};
use futures_util::StreamExt;
use rakazo_api::{
    app::AppState,
    rpc::{
        ClientErrorKind, RpcError, VALIDATION_FAILED_MESSAGE, client_error_status, error_response,
        error_response_with_data,
    },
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

fn sorted_keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .expect("object value")
        .keys()
        .cloned()
        .collect();
    keys.sort_unstable();
    keys
}

/// Asserts the exact success envelope `{"json": <output>}` and returns
/// the output (mobile `parsed.json`, web RPCLink standard serializer).
fn assert_success_envelope(body: &Value) -> &Value {
    assert_eq!(sorted_keys(body), ["json"], "success envelope: {body}");
    &body["json"]
}

/// Asserts the exact TS error envelope `{"json": {code, message, status}}`
/// (plus `data` only when present): top-level keys exactly `["json"]`.
fn assert_error_envelope<'a>(body: &'a Value, http_status: u16, code: &str) -> &'a Value {
    assert_eq!(sorted_keys(body), ["json"], "error envelope: {body}");
    let err = &body["json"];
    assert_eq!(err["code"], code, "error code: {body}");
    assert_eq!(err["status"], http_status, "error status field: {body}");
    assert!(
        err["message"].as_str().is_some_and(|m| !m.is_empty()),
        "error message present: {body}"
    );
    let keys = sorted_keys(err);
    assert!(
        keys == ["code", "message", "status"] || keys == ["code", "data", "message", "status"],
        "error object keys exact: {keys:?} in {body}"
    );
    err
}

/// POSTs a raw (already serialized) body — for malformed-JSON cases.
async fn post_raw_str(path: &str, raw: &str) -> axum::response::Response {
    app()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(raw.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap()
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
    // Strict TS shape: wrapped envelope, generic validation message (F5).
    let response = post_raw("/rpc/runs/list", json!({ "json": {} })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 400, "BAD_REQUEST");
    assert_eq!(err["message"], VALIDATION_FAILED_MESSAGE);

    // Unknown enum value fails the same typed way, not a 500 or a panic.
    let response = post_raw("/rpc/runs/list", json!({ "json": { "filter": "bogus" } })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 400, "BAD_REQUEST");
    assert_eq!(err["message"], VALIDATION_FAILED_MESSAGE);
}

#[tokio::test]
async fn unknown_procedure_is_typed_not_found() {
    let response = post_raw("/rpc/nope/missing", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 404, "NOT_FOUND");
    assert_eq!(err["message"], "Procedure nope/missing not found");
    // 3+-segment unknown paths (no static router owns them) answer the
    // same typed envelope via the app.rs synthesizer, not axum's empty 404.
    let response = post_raw("/rpc/nope/deep/path", json!({ "json": null })).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 404, "NOT_FOUND");
    assert_eq!(err["message"], "Procedure nope/deep/path not found");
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
async fn error_envelope_matches_ts_orpc_shape() {
    // F1 fixed: rpc.rs wraps its own errors; app.rs wrap middleware wraps
    // every domain module's bare error on the merged router.
    for (path, payload, expected_status, code) in [
        (
            "/rpc/nope/missing",
            json!({ "json": null }),
            404u16,
            "NOT_FOUND",
        ),
        (
            "/rpc/runs/list",
            json!({ "json": {} }),
            400u16,
            "BAD_REQUEST",
        ),
    ] {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status().as_u16(), expected_status, "{path}");
        let body = body_json(response).await;
        assert_error_envelope(&body, expected_status, code);
    }
}

#[tokio::test]
#[allow(clippy::type_complexity)]
async fn success_envelope_exact_keys_across_domains() {
    // 20 representative procedures (bots/runs/routines/models/billing/
    // pages/voice/mcp/computer/skills/artifacts/mail/account/memory/
    // capabilities/search/links/accessGrants): exact envelope keys, plus
    // exact output-object keys or exact first-item keys for arrays.
    // Key lists follow the TS output schemas (camelCase wire names).
    let cases: Vec<(&str, Value, Option<Vec<&str>>, Option<Vec<&str>>)> = vec![
        (
            "/rpc/bots/list",
            json!({ "json": null }),
            None,
            Some(vec![
                "archivedAt",
                "autoSpeak",
                "color",
                "computerMode",
                "conversationMode",
                "createdAt",
                "description",
                "disabledBuiltinTools",
                "fleetManagement",
                "id",
                "instructions",
                "memoryScope",
                "modelId",
                "modelProvider",
                "name",
                "notifyOnFinish",
                "parentBotId",
                "pinned",
                "preview",
                "replyMode",
                "runErrorId",
                "sectionId",
                "spaceId",
                "spawnKey",
                "status",
                "teamChatAmbientEnabled",
                "teamChatRules",
                "thinkingLevel",
                "threadId",
                "title",
                "unread",
                "updatedAt",
                "voiceId",
                "webhookConfigured",
            ]),
        ),
        (
            "/rpc/runs/list",
            json!({ "json": {"filter": "active"} }),
            Some(vec!["runs"]),
            None,
        ),
        (
            "/rpc/routines/list",
            json!({ "json": {"botId": "bot_fixture_chief"} }),
            None,
            Some(vec![
                "active",
                "botId",
                "createdAt",
                "crons",
                "emailSenders",
                "endsAt",
                "eventFilters",
                "githubEnabled",
                "id",
                "inChat",
                "lastRunAt",
                "messageProvider",
                "modelId",
                "modelProvider",
                "name",
                "nextRunAt",
                "notify",
                "prompt",
                "thinkingLevel",
                "timezone",
                "watch",
                "watchState",
                "webhookEnabled",
            ]),
        ),
        (
            "/rpc/models/list",
            json!({ "json": null }),
            None,
            Some(vec![
                "billing",
                "contextWindow",
                "id",
                "images",
                "label",
                "provider",
                "providerName",
                "reasoning",
                "recommended",
            ]),
        ),
        (
            "/rpc/models/credentials",
            json!({ "json": null }),
            None,
            Some(vec![
                "hasKey",
                "id",
                "isDefault",
                "label",
                "modelId",
                "provider",
            ]),
        ),
        (
            "/rpc/billing/status",
            json!({ "json": {} }),
            Some(vec![
                "access",
                "balanceUsd",
                "byokAnnualPriceCents",
                "byokFreeUntil",
                "byokInterval",
                "byokPriceCents",
                "byokTier",
                "byokTiers",
                "canChangeByokPlan",
                "canChangeMonthlyCredits",
                "canEndTrial",
                "canManage",
                "canRenewByokTrial",
                "cancelAtPeriodEnd",
                "computerHoursLeft",
                "computerHoursResetAt",
                "creditPurchasesEnabled",
                "currentPeriodEndsAt",
                "funding",
                "hasCustomer",
                "monthlyAmountCents",
                "price",
                "referral",
                "seats",
                "state",
                "trialAvailable",
                "trialDays",
                "trialEndsAt",
            ]),
            None,
        ),
        (
            "/rpc/pages/list",
            json!({ "json": {} }),
            Some(vec!["items", "nextCursor"]),
            None,
        ),
        (
            "/rpc/voice/catalog",
            json!({ "json": null }),
            None,
            Some(vec![
                "description",
                "id",
                "name",
                "speechModel",
                "transcribe",
            ]),
        ),
        (
            "/rpc/mcp/servers/list",
            json!({ "json": {} }),
            None,
            Some(vec![
                "allBots",
                "command",
                "createdAt",
                "description",
                "enabled",
                "endpoint",
                "envKeys",
                "fileKeys",
                "hasArgs",
                "hasSecret",
                "headerKeys",
                "health",
                "id",
                "manageable",
                "name",
                "oauthClientId",
                "oauthStatus",
                "revision",
                "slug",
                "spaceId",
                "transport",
                "updatedAt",
                "verbatimResults",
            ]),
        ),
        (
            "/rpc/computer/status",
            json!({ "json": {"botId": "bot_fixture_chief"} }),
            Some(vec![
                "botId",
                "busyBotName",
                "canUpdate",
                "computerId",
                "controlBotId",
                "controlHolder",
                "diskFullPercent",
                "homeRevision",
                "kind",
                "mode",
                "screenAvailable",
                "screenHeight",
                "screenWidth",
                "shared",
                "state",
                "takeoverRequested",
                "terminalAvailable",
            ]),
            None,
        ),
        (
            "/rpc/agentSkills/list",
            json!({ "json": null }),
            None,
            Some(vec![
                "availability",
                "description",
                "id",
                "name",
                "readOnly",
                "source",
            ]),
        ),
        (
            "/rpc/artifacts/listSpace",
            json!({ "json": {"spaceId": "space_fixture"} }),
            Some(vec!["items", "nextCursor"]),
            None,
        ),
        (
            "/rpc/mail/mailboxes",
            json!({ "json": null }),
            None,
            Some(vec![
                "address",
                "botColor",
                "botId",
                "displayName",
                "id",
                "provider",
                "unreadCount",
            ]),
        ),
        (
            "/rpc/health",
            json!({ "json": null }),
            Some(vec!["ok", "version"]),
            None,
        ),
        (
            "/rpc/links/favicon",
            json!({ "json": {"origin": "https://example.com"} }),
            Some(vec!["icon"]),
            None,
        ),
        (
            "/rpc/memory/budget",
            json!({ "json": {"botId": "bot_fixture_chief"} }),
            Some(vec!["documents", "limitBytes", "omitted", "usedBytes"]),
            None,
        ),
        (
            "/rpc/capabilities/list",
            json!({ "json": null }),
            None,
            Some(vec![
                "config",
                "createdAt",
                "digest",
                "id",
                "kind",
                "name",
                "secretConfigured",
                "source",
                "version",
            ]),
        ),
        (
            "/rpc/search/query",
            json!({ "json": {"q": "x"} }),
            Some(vec!["hits"]),
            None,
        ),
        (
            "/rpc/accessGrants/list",
            json!({ "json": null }),
            None,
            None,
        ),
    ];
    assert!(cases.len() >= 15);
    for (path, payload, inner_keys, item_keys) in cases {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let body = body_json(response).await;
        let output = assert_success_envelope(&body);
        if let Some(expected) = inner_keys {
            assert_eq!(sorted_keys(output), expected, "{path} output keys");
        }
        if let Some(expected) = item_keys {
            let item = output
                .as_array()
                .unwrap_or_else(|| panic!("{path} output is an array"))
                .first()
                .unwrap_or_else(|| panic!("{path} output non-empty"));
            assert_eq!(sorted_keys(item), expected, "{path} item keys");
        }
    }
    // runs.list row keys exactly (browserEgressRoute omitted when None).
    let response = post_raw("/rpc/runs/list", json!({ "json": {"filter": "active"} })).await;
    let body = body_json(response).await;
    let row = &body["json"]["runs"][0];
    assert_eq!(
        sorted_keys(row),
        [
            "agentMessage",
            "botId",
            "botName",
            "groupId",
            "groupName",
            "notificationsEnabled",
            "promptSnippet",
            "runId",
            "status",
            "threadId",
            "trigger",
            "updatedAt"
        ]
    );
}

#[tokio::test]
async fn error_envelope_400_validation_message_is_generic() {
    // Each domain module formats its own serde detail into the message;
    // the app.rs wrapper replaces it with TS's generic text (F5).
    for (path, payload) in [
        ("/rpc/pages/list", json!({ "json": null })),
        ("/rpc/meetings/list", json!({ "json": {} })),
        ("/rpc/mcpConsent", json!({ "json": null })),
        ("/rpc/models/setRole", json!({ "json": {} })),
    ] {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        let body = body_json(response).await;
        let err = assert_error_envelope(&body, 400, "BAD_REQUEST");
        assert_eq!(err["message"], VALIDATION_FAILED_MESSAGE, "{path}");
    }
    // Malformed JSON on the generic dispatcher: same generic message.
    let response = post_raw_str("/rpc/zzz/unknown", "{not json").await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 400, "BAD_REQUEST");
    assert_eq!(err["message"], VALIDATION_FAILED_MESSAGE);
}

#[tokio::test]
async fn error_envelope_401_across_domains() {
    // Signed-in procedures without an actor: TS `signedIn` answers
    // UNAUTHORIZED; Rust require_actor paths do the same (F6 aside).
    for (path, payload) in [
        (
            "/rpc/bots/get",
            json!({ "json": {"id": "bot_fixture_chief"} }),
        ),
        (
            "/rpc/threads/get",
            json!({ "json": {"botId": "bot_fixture_chief"} }),
        ),
        ("/rpc/organizations/list", json!({ "json": null })),
        ("/rpc/spaces/list", json!({ "json": null })),
    ] {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
        let body = body_json(response).await;
        let err = assert_error_envelope(&body, 401, "UNAUTHORIZED");
        assert_eq!(err["message"], "Unauthorized", "{path}");
    }
}

#[tokio::test]
async fn error_envelope_404_entity_not_found() {
    for (path, payload) in [
        ("/rpc/runs/get", json!({ "json": {"runId": "run_missing"} })),
        (
            "/rpc/mcp/servers/tools",
            json!({ "json": {"id": "srv_missing"} }),
        ),
        (
            "/rpc/computer/status",
            json!({ "json": {"botId": "bot_missing"} }),
        ),
        (
            "/rpc/pages/get",
            json!({ "json": {"pageId": "page_missing"} }),
        ),
    ] {
        let response = post_raw(path, payload).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body = body_json(response).await;
        assert_error_envelope(&body, 404, "NOT_FOUND");
    }
}

#[tokio::test]
async fn error_envelope_409_duplicate_skill_conflict() {
    // Seeded skill name ("Email triage") already taken -> CONFLICT.
    let response = post_raw(
        "/rpc/agentSkills/create",
        json!({ "json": {"name": "Email triage", "description": "duplicate seeded name"} }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 409, "CONFLICT");
    assert!(
        err["message"]
            .as_str()
            .is_some_and(|m| m.contains("already exists")),
        "conflict copy preserved (not a validation leak): {body}"
    );
}

#[tokio::test]
async fn error_responder_shapes_for_every_kind() {
    // Kinds not reachable unauthenticated over HTTP (403/422/429/503
    // need an actor or a seeded quota/source) are pinned at the shared
    // responder, which is the same serializer the wire paths use.
    for (err, status, code) in [
        (RpcError::validation_failed(), 400u16, "BAD_REQUEST"),
        (RpcError::unauthorized(), 401, "UNAUTHORIZED"),
        (RpcError::forbidden("no access"), 403, "FORBIDDEN"),
        (RpcError::not_found("x/y"), 404, "NOT_FOUND"),
        (RpcError::conflict("duplicate"), 409, "CONFLICT"),
        (
            RpcError::unprocessable("too large"),
            422,
            "UNPROCESSABLE_CONTENT",
        ),
        (
            RpcError::too_many_requests("slow down"),
            429,
            "TOO_MANY_REQUESTS",
        ),
        (
            RpcError::service_unavailable("down"),
            503,
            "SERVICE_UNAVAILABLE",
        ),
    ] {
        let response = error_response(err);
        assert_eq!(response.status().as_u16(), status, "{code}");
        let body = body_json(response).await;
        assert_error_envelope(&body, status, code);
    }
    // F4: optional `data` payload rides inside the error object.
    let response = error_response_with_data(
        RpcError::conflict("changed"),
        Some(json!({"reason": "approval_rules_changed"})),
    );
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = body_json(response).await;
    let err = assert_error_envelope(&body, 409, "CONFLICT").clone();
    assert_eq!(err["data"], json!({"reason": "approval_rules_changed"}));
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
#[ignore = "wave7 F3 mismatch: threads_stream frames are bare events, not {json:event} SSE data (mobile api-live.ts parses parsed.json). Request unwrap (F2) landed; un-ignore when frames wrap."]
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
async fn threads_subscribe_error_envelope_matches_ts_shape() {
    // Through the merged app router the pre-stream 400 is wrapped by the
    // app.rs envelope middleware (F1). The standalone subscribe router
    // still answers bare until threads_stream.rs wraps its own errors;
    // frame shape (F3) stays ignored below.
    let response = post_raw("/rpc/threads/subscribe", json!({ "json": {} })).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = body_json(response).await;
    assert_error_envelope(&body, 400, "BAD_REQUEST");
}
