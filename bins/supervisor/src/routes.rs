//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/routes.ts
//! (auth middleware, /health, /diagnostics/egress, /computers lifecycle,
//! exec NDJSON streaming, stop/delete error shapes)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/request-limits.ts
//! (1 MiB body cap on /computers)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/supervisor-logic.ts
//! (`hasValidBearerToken`, `assertRequestIdentity`)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/identity.ts
//! (bot home path assertion, managed-container identity errors)
//!
//! Divergences, recorded deliberately:
//! - `GET /computers` (list) is an assignment addition; TS lists only
//!   `GET /computers/{id}`.
//! - `GET /diagnostics/egress` returns spec-derived JSON (assignment), where
//!   TS returns the same report as text (see egress.rs).
//! - Exec collects output then emits the TS NDJSON event shapes; true
//!   incremental streaming with 15 s keep-alives is deferred.
//! - Invalid request bodies answer 400 JSON where TS zod throws surface as
//!   Hono 500s.
//!
//! Wave 7 completes the routes.ts control surface from :530 on behind the
//! backend trait: browser, observe, actions, files read/write, screen,
//! screen-mode, terminal, input, and screen release. Per-route status and
//! error shapes follow the TS handlers (see each handler). Both backends
//! serve every path: the fake in memory, Docker through the screens.ts
//! desktop runtime (docker.rs). The 1 MiB request cap still applies to
//! file writes here, where TS allows a larger per-route limit
//! (request-limits.ts) — deferred.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::backend::{
    BackendError, BrowserRequest, ComputerAction, ComputerBackend, ComputerIdentity,
    CreateComputerRequest, ExecRequest, PointerActionType, PointerButton, SandboxInput,
};
use crate::config::{SupervisorConfig, has_valid_bearer_token};
use crate::egress::egress_report;
use crate::spec::bounded_sandbox_command_timeout_ms;

/// Shared handler state.
#[derive(Clone)]
pub struct AppState {
    pub config: SupervisorConfig,
    pub backend: Arc<dyn ComputerBackend>,
}

/// TS `MAX_SUPERVISOR_REQUEST_BYTES` (request-limits.ts).
const MAX_SUPERVISOR_REQUEST_BYTES: usize = 1024 * 1024;

/** The only paths that answer without the service token (routes.ts). */
pub const SUPERVISOR_PUBLIC_PATHS: [&str; 1] = ["/health"];

fn identity_headers(headers: &HeaderMap) -> ComputerIdentity {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    };
    ComputerIdentity {
        bot_id: get("x-rakazo-bot-id"),
        space_id: get("x-rakazo-space-id"),
        screen_id: get("x-rakazo-screen-id"),
        screen_lease_id: get("x-rakazo-screen-lease-id"),
    }
}

fn error_json(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// Bearer-token gate (routes.ts): every path but the public set needs a
/// valid `Authorization: Bearer <SANDBOX_SUPERVISOR_TOKEN>`.
async fn require_supervisor_token(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if SUPERVISOR_PUBLIC_PATHS.contains(&request.uri().path()) {
        return next.run(request).await;
    }
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    if !has_valid_bearer_token(authorization, &state.config.token) {
        return error_json(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    next.run(request).await
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    Json(json!({ "ok": true, "image": state.config.spec.image }))
}

async fn diagnostics_egress(State(state): State<AppState>) -> impl IntoResponse {
    Json(egress_report(&state.config.spec))
}

/// TS `POST /computers` body: botId/homePath/spaceId plus locale fields
/// (computer-locale.ts). Locale canonicalization via Intl is deferred; the
/// trimmed value is kept when it matches the TS shape regexes.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateComputerBody {
    bot_id: String,
    home_path: String,
    space_id: String,
    timezone: Option<String>,
    language: Option<String>,
}

fn resolve_locale(
    timezone: Option<&str>,
    language: Option<&str>,
) -> (Option<String>, Option<String>) {
    let timezone = timezone.map(str::trim).filter(|tz| {
        // /^[A-Za-z][A-Za-z0-9_+-]*(\/[A-Za-z0-9_+-]+){0,2}$/
        let mut parts = tz.split('/');
        let first_ok = parts.next().is_some_and(|first| {
            !first.is_empty()
                && first
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphabetic())
                && first
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
        });
        let rest: Vec<&str> = parts.collect();
        first_ok
            && rest.len() <= 2
            && rest.iter().all(|p| {
                !p.is_empty()
                    && p.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
            })
    });
    let language = language.map(|l| l.trim().replace('_', "-")).filter(|l| {
        // /^[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8}){0,2}$/
        let mut parts = l.split('-');
        let first = parts.next().unwrap_or_default();
        let first_ok =
            (2..=3).contains(&first.len()) && first.chars().all(|c| c.is_ascii_alphabetic());
        let rest: Vec<&str> = parts.collect();
        first_ok
            && rest.len() <= 2
            && rest
                .iter()
                .all(|p| (1..=8).contains(&p.len()) && p.chars().all(|c| c.is_ascii_alphanumeric()))
    });
    // TODO(deferred): Intl canonical zone/language spelling
    // (computer-locale.ts resolveComputerLocale).
    (timezone.map(str::to_string), language)
}

fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

async fn create_computer(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateComputerBody>,
) -> Response {
    if body.bot_id.is_empty() || body.home_path.is_empty() || body.space_id.is_empty() {
        return error_json(
            StatusCode::BAD_REQUEST,
            "botId, homePath and spaceId are required",
        );
    }
    let identity = identity_headers(&headers);
    // TS assertRequestIdentity runs inside the try: mismatch is a 500.
    if identity.bot_id.as_deref() != Some(body.bot_id.as_str())
        || identity.space_id.as_deref() != Some(body.space_id.as_str())
    {
        return error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "computer identity mismatch",
        );
    }
    // TS assertBotHomePath (identity.ts): home must be dataDir/homes/<botId>.
    let expected_home = state.config.data_dir.join("homes").join(&body.bot_id);
    if normalized(&expected_home) != normalized(Path::new(&body.home_path)) {
        return error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "computer home must be the bot's home directory",
        );
    }
    if let Err(e) = std::fs::create_dir_all(&body.home_path) {
        return error_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string());
    }

    let limit = state.config.spec.space_computer_limit;
    if limit > 0 {
        let existing = state.backend.list(&identity).await;
        let has_existing = existing.iter().any(|c| c.bot_id == body.bot_id);
        if !has_existing && state.backend.count_for_space(&body.space_id).await as i64 >= limit {
            return error_json(
                StatusCode::TOO_MANY_REQUESTS,
                &format!("Computer limit reached for space (max: {limit})"),
            );
        }
    }

    let (timezone, language) = resolve_locale(body.timezone.as_deref(), body.language.as_deref());
    match state
        .backend
        .create(
            &state.config.spec,
            CreateComputerRequest {
                bot_id: body.bot_id,
                home_path: body.home_path,
                space_id: body.space_id,
                timezone,
                language,
            },
        )
        .await
    {
        Ok(outcome) => {
            let mut reply = json!({
                "id": outcome.id,
                "image": outcome.image,
                "resumed": outcome.resumed,
            });
            if let Some(started) = outcome.started {
                reply["started"] = json!(started);
            }
            (StatusCode::OK, Json(reply)).into_response()
        }
        Err(e) => error_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

/// One computer in list/get replies (TS `GET /computers/{id}` shape plus ids).
#[derive(Serialize)]
struct ComputerSummary {
    id: String,
    #[serde(rename = "botId")]
    bot_id: String,
    #[serde(rename = "spaceId")]
    space_id: String,
    running: bool,
    image: String,
}

async fn list_computers(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    let identity = identity_headers(&headers);
    let records = state.backend.list(&identity).await;
    Json(
        records
            .into_iter()
            .map(|r| ComputerSummary {
                id: r.id,
                bot_id: r.bot_id,
                space_id: r.space_id,
                running: r.running,
                image: r.image,
            })
            .collect::<Vec<_>>(),
    )
}

async fn get_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    match state.backend.get(&id, &identity).await {
        Ok(record) => (
            StatusCode::OK,
            Json(json!({
                "id": record.id,
                "running": record.running,
                "image": record.image,
            })),
        )
            .into_response(),
        // TS catch-all: every lookup failure is a 404 carrying the message.
        Err(e) => error_json(StatusCode::NOT_FOUND, &e.message()),
    }
}

async fn stop_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    // TODO(deferred): x-rakazo-discard-unsaved skips the browser-profile
    // checkpoint in TS (routes.ts stop); the checkpoint itself is deferred
    // with screens.ts.
    match state.backend.stop(&id, &identity).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(BackendError::IdentityMismatch | BackendError::MissingIdentity) => {
            error_json(StatusCode::FORBIDDEN, "invalid computer identity")
        }
        Err(BackendError::NotFound) => error_json(StatusCode::NOT_FOUND, "computer not found"),
        Err(_) => error_json(StatusCode::INTERNAL_SERVER_ERROR, "computer failed to stop"),
    }
}

async fn delete_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    if identity.bot_id.is_none() {
        // TS throws a plain Error here, landing in the 500 branch
        // ("computer failed to delete") rather than the identity 403.
        return error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "computer failed to delete",
        );
    }
    match state.backend.delete(&id, &identity).await {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(BackendError::IdentityMismatch | BackendError::MissingIdentity) => {
            error_json(StatusCode::FORBIDDEN, "invalid computer identity")
        }
        Err(BackendError::NotFound) => error_json(StatusCode::NOT_FOUND, "computer not found"),
        Err(_) => error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "computer failed to delete",
        ),
    }
}

#[derive(Debug, Deserialize)]
struct ExecBody {
    argv: Vec<String>,
    cwd: Option<String>,
    env: Option<HashMap<String, String>>,
    #[serde(rename = "timeoutMs")]
    timeout_ms: Option<u64>,
}

fn exec_json_error(message: &str) -> Response {
    // TS managed-container failures on exec answer 200 with the outcome
    // shape, not an HTTP error (routes.ts).
    (
        StatusCode::OK,
        Json(json!({ "stdout": "", "stderr": message, "code": 1 })),
    )
        .into_response()
}

async fn exec_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(body): Json<ExecBody>,
) -> Response {
    let identity = identity_headers(&headers);
    let record = match state.backend.get(&id, &identity).await {
        Ok(record) => record,
        Err(e) => return exec_json_error(&e.message()),
    };
    if !record.running {
        return error_json(StatusCode::CONFLICT, "computer is not running");
    }
    let env_timeout = std::env::var("SANDBOX_COMMAND_TIMEOUT_MS").ok();
    let timeout_ms = bounded_sandbox_command_timeout_ms(body.timeout_ms, env_timeout.as_deref());
    let outcome = match state
        .backend
        .exec(
            &id,
            &identity,
            ExecRequest {
                argv: body.argv,
                cwd: body.cwd,
                env: body.env.unwrap_or_default(),
                timeout_ms: Some(timeout_ms),
            },
        )
        .await
    {
        Ok(outcome) => outcome,
        Err(BackendError::NotRunning) => {
            return error_json(StatusCode::CONFLICT, "computer is not running");
        }
        Err(e) => crate::backend::ExecOutcome {
            stdout: String::new(),
            stderr: e.message(),
            code: 1,
        },
    };
    // TODO(deferred): incremental NDJSON streaming with 15 s keep-alives
    // (routes.ts exec). Output is collected, then emitted as the same
    // stdout/stderr/exit event lines.
    // TS emits these shapes via JSON.stringify in insertion order
    // (type first); serde_json::json! would sort keys, so assemble manually.
    let mut ndjson = String::new();
    if !outcome.stdout.is_empty() {
        ndjson.push_str(&format!(
            "{{\"type\":\"stdout\",\"data\":{}}}",
            serde_json::to_string(&outcome.stdout).unwrap_or_else(|_| "\"\"".into())
        ));
        ndjson.push('\n');
    }
    if !outcome.stderr.is_empty() {
        ndjson.push_str(&format!(
            "{{\"type\":\"stderr\",\"data\":{}}}",
            serde_json::to_string(&outcome.stderr).unwrap_or_else(|_| "\"\"".into())
        ));
        ndjson.push('\n');
    }
    ndjson.push_str(&format!("{{\"type\":\"exit\",\"code\":{}}}", outcome.code));
    ndjson.push('\n');
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header("x-accel-buffering", "no")
        .body(Body::from(ndjson))
        .expect("static response parts")
}

/// 501 shape for a backend `NotYetPorted` (Docker screen/browser paths).
fn not_yet_ported_response(message: &str) -> Response {
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": "not implemented", "todo": message })),
    )
        .into_response()
}

fn header_is(headers: &HeaderMap, name: &str, value: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == value)
}

/// TS control tokens: 1-128 chars of `[A-Za-z0-9_-]` (screen-mode, terminal).
fn valid_control_token(token: Option<&str>) -> bool {
    token.is_some_and(|token| {
        !token.is_empty()
            && token.len() <= 128
            && token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    })
}

// --- POST /computers/{id}/browser (routes.ts) ---

#[derive(Debug, Deserialize)]
struct BrowserBody {
    command: String,
    url: Option<String>,
    query: Option<String>,
    downloads: Option<String>,
    actions: Option<Vec<Value>>,
    points: Option<Vec<BrowserPoint>>,
    desktop: Option<bool>,
    enter: Option<bool>,
    unplaced: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct BrowserPoint {
    x: f64,
    y: f64,
}

fn invalid_browser_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "ok": false,
            "code": "invalid_browser_request",
            "error": "Invalid page browser request",
        })),
    )
        .into_response()
}

/// TS navigate URL: parseable http(s) URL, no credentials, at most 8192 chars.
fn valid_navigate_url(url: &str) -> bool {
    if url.is_empty() || url.len() > 8192 || url.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let Some(rest) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    !authority.is_empty() && !authority.contains('@')
}

fn valid_download_folder(downloads: &Option<String>) -> bool {
    downloads
        .as_ref()
        .is_none_or(|folder| !folder.is_empty() && folder.len() <= 1024)
}

fn str_field<'a>(step: &'a Value, name: &str) -> Option<&'a str> {
    step.get(name).and_then(Value::as_str)
}

fn str_field_len_ok(step: &Value, name: &str, min: usize, max: usize) -> bool {
    match step.get(name) {
        None => min == 0,
        Some(value) => value
            .as_str()
            .is_some_and(|s| (min..=max).contains(&s.len())),
    }
}

/// One validated `act` step (routes.ts browser action union + refines).
fn valid_browser_act_step(step: &Value) -> bool {
    let Some(kind) = str_field(step, "kind") else {
        return false;
    };
    match kind {
        "click" => {
            str_field_len_ok(step, "ref", 1, 200)
                && str_field_len_ok(step, "site", 0, 253)
                && str_field_len_ok(step, "label", 0, 200)
                && str_field_len_ok(step, "amount", 0, 100)
        }
        "upload" => {
            let paths_ok = step
                .get("paths")
                .and_then(Value::as_array)
                .is_some_and(|paths| {
                    (1..=10).contains(&paths.len())
                        && paths.iter().all(|path| {
                            path.as_str().is_some_and(|s| (1..=1024).contains(&s.len()))
                        })
                });
            let roots_ok = match step.get("roots") {
                None => true,
                Some(roots) => roots.as_array().is_some_and(|roots| {
                    roots.len() <= 2
                        && roots.iter().all(|root| {
                            root.as_str().is_some_and(|s| (1..=1024).contains(&s.len()))
                        })
                }),
            };
            str_field_len_ok(step, "ref", 1, 200) && paths_ok && roots_ok
        }
        "pay_token" => {
            str_field_len_ok(step, "text", 1, 4096)
                && str_field_len_ok(step, "origin", 1, 2048)
                && str_field_len_ok(step, "merchantAccountId", 1, 128)
        }
        "fill" | "type" => {
            if !str_field_len_ok(step, "text", 0, 32_000) || step.get("text").is_none() {
                return false;
            }
            if !str_field_len_ok(step, "ref", 0, 200) {
                return false;
            }
            let origin = str_field(step, "origin");
            let field = str_field(step, "field");
            let card_field = str_field(step, "cardField");
            if origin.is_some() && !str_field_len_ok(step, "origin", 0, 2048) {
                return false;
            }
            if !field.is_none_or(|f| ["username", "password", "card", "code"].contains(&f)) {
                return false;
            }
            if !card_field.is_none_or(|f| ["number", "expiry", "cvc", "postal_code"].contains(&f)) {
                return false;
            }
            // TS refines: saved-login fill needs its field; card needs its
            // origin; code needs fill+ref+origin; cardField only on card fill.
            if origin.is_some() && field.is_none() {
                return false;
            }
            if field == Some("card") && origin.is_none() {
                return false;
            }
            if field == Some("code")
                && !(kind == "fill" && str_field(step, "ref").is_some() && origin.is_some())
            {
                return false;
            }
            if card_field.is_some() {
                kind == "fill" && field == Some("card") && str_field(step, "ref").is_none()
            } else {
                str_field(step, "ref").is_some()
            }
        }
        _ => false,
    }
}

/// Validate the TS discriminated union and shape the backend request.
fn validated_browser_request(body: BrowserBody) -> Option<BrowserRequest> {
    let downloads_ok = valid_download_folder(&body.downloads);
    match body.command.as_str() {
        "navigate" => {
            let url = body.url?;
            if !downloads_ok || !valid_navigate_url(&url) {
                return None;
            }
            let mut payload = json!({ "command": "navigate", "url": url });
            if let Some(downloads) = &body.downloads {
                payload["downloads"] = json!(downloads);
            }
            Some(BrowserRequest {
                command: body.command,
                url: Some(url),
                downloads: body.downloads,
                action_count: 0,
                payload,
            })
        }
        "snapshot" => {
            let query_ok = body.query.as_ref().is_none_or(|query| query.len() <= 200);
            if !downloads_ok || !query_ok {
                return None;
            }
            let mut payload = json!({ "command": "snapshot" });
            if let Some(query) = &body.query {
                payload["query"] = json!(query);
            }
            if let Some(downloads) = &body.downloads {
                payload["downloads"] = json!(downloads);
            }
            Some(BrowserRequest {
                command: body.command,
                url: None,
                downloads: body.downloads,
                action_count: 0,
                payload,
            })
        }
        "purchase_check" => {
            let actions_ok = match &body.actions {
                None => true,
                Some(actions) => {
                    actions.len() <= 24
                        && actions.iter().all(|step| {
                            str_field_len_ok(step, "kind", 0, 40)
                                && step.get("kind").is_some()
                                && str_field_len_ok(step, "ref", 0, 200)
                        })
                }
            };
            let points_ok = match &body.points {
                None => true,
                Some(points) => {
                    points.len() <= 24
                        && points
                            .iter()
                            .all(|point| point.x.is_finite() && point.y.is_finite())
                }
            };
            if !actions_ok || !points_ok {
                return None;
            }
            // TS purchase_check has no downloads field; the helper body
            // carries only the schema fields that were supplied.
            let mut payload = json!({ "command": "purchase_check" });
            if let Some(actions) = &body.actions {
                payload["actions"] = json!(actions);
            }
            if let Some(desktop) = body.desktop {
                payload["desktop"] = json!(desktop);
            }
            if let Some(enter) = body.enter {
                payload["enter"] = json!(enter);
            }
            if let Some(unplaced) = body.unplaced {
                payload["unplaced"] = json!(unplaced);
            }
            if let Some(points) = &body.points {
                payload["points"] = json!(
                    points
                        .iter()
                        .map(|point| json!({ "x": point.x, "y": point.y }))
                        .collect::<Vec<_>>()
                );
            }
            Some(BrowserRequest {
                command: body.command,
                url: None,
                downloads: body.downloads,
                action_count: body.actions.as_ref().map_or(0, Vec::len),
                payload,
            })
        }
        "act" => {
            let actions = body.actions?;
            if !downloads_ok || actions.is_empty() || actions.len() > 24 {
                return None;
            }
            if !actions.iter().all(valid_browser_act_step) {
                return None;
            }
            let mut payload = json!({ "command": "act", "actions": actions });
            if let Some(downloads) = &body.downloads {
                payload["downloads"] = json!(downloads);
            }
            Some(BrowserRequest {
                command: body.command,
                url: None,
                downloads: body.downloads,
                action_count: actions.len(),
                payload,
            })
        }
        _ => None,
    }
}

async fn browser_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: BrowserBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(_) => return invalid_browser_response(),
    };
    let Some(request) = validated_browser_request(body) else {
        return invalid_browser_response();
    };
    let uncertain = request.command == "act";
    match state.backend.browser(&id, &identity, request).await {
        Ok(reply) => (StatusCode::OK, Json(reply)).into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        // TS catch: 200 fallback reply; only the unavailable sentinel is
        // replaced by the inspect-the-screen sentence.
        Err(e) => {
            let message = e.message();
            // TS catch: the bare unavailable sentinel gains the
            // inspect-the-screen sentence; any other detail passes through.
            let error =
                if message.is_empty() || message == "Page browser unavailable or interrupted" {
                    "Page browser unavailable or interrupted. Inspect the screen before continuing."
                        .to_string()
                } else {
                    message
                };
            (
                StatusCode::OK,
                Json(json!({
                    "ok": false,
                    "fallback": "computer_act",
                    "uncertain": uncertain,
                    "error": error,
                })),
            )
                .into_response()
        }
    }
}

// --- POST /computers/{id}/observe + /actions (routes.ts) ---

async fn observe_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    match state.backend.observe(&id, &identity).await {
        Ok(observation) => (StatusCode::OK, Json(observation)).into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::INTERNAL_SERVER_ERROR, &e.message()),
    }
}

#[derive(Debug, Deserialize)]
struct ActionsBody {
    actions: Vec<ComputerAction>,
    observe: Option<bool>,
    #[serde(rename = "settleMs")]
    settle_ms: Option<f64>,
}

async fn actions_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: ActionsBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(e) => return error_json(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    if body.actions.len() > 24 {
        return error_json(StatusCode::BAD_REQUEST, "actions exceeds maximum of 24");
    }
    let settle_ms = body.settle_ms.unwrap_or(0.0);
    if !(0.0..=5_000.0).contains(&settle_ms) {
        return error_json(
            StatusCode::BAD_REQUEST,
            "settleMs must be between 0 and 5000",
        );
    }
    let observe = body.observe != Some(false);
    match state
        .backend
        .actions(&id, &identity, body.actions, observe, settle_ms as u64)
        .await
    {
        Ok(outcome) => {
            let mut reply = json!({ "completed": outcome.completed });
            if let Some(observation) = outcome.observation {
                reply["observation"] = serde_json::to_value(observation).unwrap_or(Value::Null);
            }
            (StatusCode::OK, Json(reply)).into_response()
        }
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::INTERNAL_SERVER_ERROR, &e.message()),
    }
}

// --- GET|POST /computers/{id}/files (routes.ts) ---

#[derive(Debug, Deserialize)]
struct FilesQuery {
    path: Option<String>,
    mode: Option<String>,
    #[serde(rename = "maxBytes")]
    max_bytes: Option<String>,
}

/// TS `Number(maxBytes)` + safe-integer + non-negative gate.
fn parse_max_bytes(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Some(0);
    }
    if !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let value: u64 = raw.parse().ok()?;
    // Number.isSafeInteger upper bound.
    (value <= 9_007_199_254_740_991).then_some(value)
}

async fn files_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Query(query): Query<FilesQuery>,
) -> Response {
    let identity = identity_headers(&headers);
    let path = query.path.unwrap_or_default();
    if query.mode.as_deref() == Some("read") {
        let max_bytes = match &query.max_bytes {
            None => None,
            Some(raw) => match parse_max_bytes(raw) {
                Some(value) => Some(value),
                None => return error_json(StatusCode::BAD_REQUEST, "invalid maxBytes"),
            },
        };
        return match state
            .backend
            .read_file(&id, &identity, &path, max_bytes)
            .await
        {
            Ok(bytes) => (
                StatusCode::OK,
                Json(json!({ "content": BASE64.encode(bytes) })),
            )
                .into_response(),
            Err(BackendError::TooLarge(message)) => {
                error_json(StatusCode::PAYLOAD_TOO_LARGE, &message)
            }
            Err(BackendError::FileNotFound(message)) => error_json(StatusCode::NOT_FOUND, &message),
            Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
            // TS catch-all for this route is 400 {error}.
            Err(e) => error_json(StatusCode::BAD_REQUEST, &e.message()),
        };
    }
    match state.backend.list_files(&id, &identity, &path).await {
        Ok(entries) => (StatusCode::OK, Json(entries)).into_response(),
        Err(BackendError::FileNotFound(message)) => error_json(StatusCode::NOT_FOUND, &message),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::BAD_REQUEST, &e.message()),
    }
}

#[derive(Debug, Deserialize)]
struct FileWriteBody {
    path: String,
    content: String,
    executable: Option<bool>,
}

async fn write_file_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: FileWriteBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(e) => return error_json(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let content = match BASE64.decode(&body.content) {
        Ok(content) => content,
        Err(e) => {
            return error_json(
                StatusCode::BAD_REQUEST,
                &format!("invalid base64 content: {e}"),
            );
        }
    };
    match state
        .backend
        .write_file(
            &id,
            &identity,
            &body.path,
            content,
            body.executable.unwrap_or(false),
        )
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::BAD_REQUEST, &e.message()),
    }
}

// --- GET|POST /computers/{id}/screen[-mode], terminal, input, DELETE screen ---

async fn get_screen(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    match state.backend.get_screen(&id, &identity).await {
        Ok(url) => Response::builder()
            .status(StatusCode::FOUND)
            .header(header::LOCATION, url)
            .body(Body::empty())
            .expect("static response parts"),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        // TS catch-all: every screen failure reads as not found.
        Err(_) => error_json(StatusCode::NOT_FOUND, "computer not found"),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ScreenModeBody {
    interactive: bool,
    control_token: Option<String>,
    revoke_control: Option<bool>,
}

async fn screen_mode_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: ScreenModeBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(e) => return error_json(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    if body.interactive && !valid_control_token(body.control_token.as_deref()) {
        return error_json(
            StatusCode::BAD_REQUEST,
            "interactive screen requires a control token",
        );
    }
    if body.control_token.is_some() && !valid_control_token(body.control_token.as_deref()) {
        return error_json(StatusCode::BAD_REQUEST, "Invalid control token");
    }
    match state
        .backend
        .set_screen_mode(
            &id,
            &identity,
            body.interactive,
            body.control_token,
            body.revoke_control,
        )
        .await
    {
        Ok(url) => (StatusCode::OK, Json(json!({ "screenUrl": url }))).into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::BAD_REQUEST, &e.message()),
    }
}

#[derive(Debug, Deserialize)]
struct TerminalBody {
    #[serde(rename = "controlToken")]
    control_token: String,
    cwd: Option<String>,
}

async fn terminal_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: TerminalBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(e) => return error_json(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    if !valid_control_token(Some(&body.control_token)) {
        return error_json(StatusCode::BAD_REQUEST, "Invalid control token");
    }
    let cwd = body.cwd.unwrap_or_default();
    if cwd.len() > 4096 {
        return error_json(StatusCode::BAD_REQUEST, "Invalid cwd");
    }
    match state
        .backend
        .terminal(&id, &identity, &body.control_token, &cwd)
        .await
    {
        Ok(url) => (StatusCode::OK, Json(json!({ "terminalUrl": url }))).into_response(),
        Err(BackendError::ControlReleased) => {
            error_json(StatusCode::CONFLICT, "screen control is not active")
        }
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => error_json(StatusCode::BAD_REQUEST, &e.message()),
    }
}

#[derive(Debug, Deserialize)]
struct InputBody {
    input: InputRaw,
    #[serde(rename = "leaseId")]
    lease_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct InputRaw {
    kind: String,
    key: Option<String>,
    modifiers: Option<Vec<String>>,
    x: Option<f64>,
    y: Option<f64>,
    button: Option<String>,
    #[serde(rename = "type")]
    action_type: Option<String>,
    text: Option<String>,
}

/// TS `toSandboxInput` (supervisor-logic.ts): kind defaults applied.
fn to_sandbox_input(raw: InputRaw) -> Result<SandboxInput, String> {
    match raw.kind.as_str() {
        "key" => Ok(SandboxInput::Key {
            key: raw.key.unwrap_or_default(),
            modifiers: raw.modifiers,
        }),
        "clipboard" => Ok(SandboxInput::Clipboard {
            text: raw.text.unwrap_or_default(),
        }),
        "pointer" => {
            let button = match raw.button.as_deref() {
                None => None,
                Some("left") => Some(PointerButton::Left),
                Some("right") => Some(PointerButton::Right),
                Some(other) => return Err(format!("invalid button: {other}")),
            };
            let action_type = match raw.action_type.as_deref() {
                None | Some("click") => PointerActionType::Click,
                Some("move") => PointerActionType::Move,
                Some("down") => PointerActionType::Down,
                Some("up") => PointerActionType::Up,
                Some(other) => return Err(format!("invalid pointer type: {other}")),
            };
            Ok(SandboxInput::Pointer {
                x: raw.x.unwrap_or(0.0),
                y: raw.y.unwrap_or(0.0),
                button,
                action_type,
            })
        }
        other => Err(format!("invalid input kind: {other}")),
    }
}

async fn input_computer(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
    Json(value): Json<Value>,
) -> Response {
    let identity = identity_headers(&headers);
    let body: InputBody = match serde_json::from_value(value) {
        Ok(body) => body,
        Err(e) => return error_json(StatusCode::BAD_REQUEST, &e.to_string()),
    };
    let input = match to_sandbox_input(body.input) {
        Ok(input) => input,
        Err(message) => return error_json(StatusCode::BAD_REQUEST, &message),
    };
    match state.backend.input(&id, &identity, input).await {
        Ok(()) => (
            StatusCode::OK,
            Json(json!({ "ok": true, "leaseId": body.lease_id })),
        )
            .into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "ok": false, "error": e.message() })),
        )
            .into_response(),
    }
}

async fn release_screen(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    let identity = identity_headers(&headers);
    let cancel_run_work = header_is(&headers, "x-rakazo-cancel-run-work", "1");
    let preserve_screen = header_is(&headers, "x-rakazo-preserve-screen", "1") && !cancel_run_work;
    match state
        .backend
        .release_screen(&id, &identity, cancel_run_work, preserve_screen)
        .await
    {
        Ok(()) => (StatusCode::OK, Json(json!({ "ok": true }))).into_response(),
        Err(BackendError::NotYetPorted(message)) => not_yet_ported_response(&message),
        Err(BackendError::IdentityMismatch | BackendError::MissingIdentity) => {
            error_json(StatusCode::FORBIDDEN, "invalid computer identity")
        }
        Err(BackendError::NotFound) => error_json(StatusCode::NOT_FOUND, "computer not found"),
        Err(e) => {
            let message = e.message();
            error_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                if message.is_empty() {
                    "computer screen failed to stop"
                } else {
                    &message
                },
            )
        }
    }
}

/// Build the supervisor router (routes.ts `supervisorApp`).
pub fn router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/diagnostics/egress", get(diagnostics_egress))
        .route("/computers", post(create_computer).get(list_computers))
        .route("/computers/{id}", get(get_computer).delete(delete_computer))
        .route("/computers/{id}/exec", post(exec_computer))
        .route("/computers/{id}/stop", post(stop_computer))
        // TS routes.ts control surface (:530 on), backend-trait backed.
        .route("/computers/{id}/browser", post(browser_computer))
        .route("/computers/{id}/observe", post(observe_computer))
        .route("/computers/{id}/actions", post(actions_computer))
        .route(
            "/computers/{id}/files",
            get(files_computer).post(write_file_computer),
        )
        .route(
            "/computers/{id}/screen",
            get(get_screen).delete(release_screen),
        )
        .route("/computers/{id}/screen-mode", post(screen_mode_computer))
        .route("/computers/{id}/terminal", post(terminal_computer))
        .route("/computers/{id}/input", post(input_computer))
        .layer(DefaultBodyLimit::max(MAX_SUPERVISOR_REQUEST_BYTES))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_supervisor_token,
        ));
    Router::new()
        .route("/health", get(health))
        .merge(protected)
        .with_state(state)
}
