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
//! Deferred routes (501 stubs naming their TS source): browser, observe,
//! actions, files read/write, screen, screen-mode, terminal, input, and
//! screen release — all of routes.ts from :530 on, plus screens.ts,
//! computer-control.ts, and exec.ts streaming.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{DefaultBodyLimit, Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::backend::{
    BackendError, ComputerBackend, ComputerIdentity, CreateComputerRequest, ExecRequest,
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

fn deferred_response(route: &str) -> Response {
    let todo = match route {
        "browser" => {
            "routes.ts POST /computers/{id}/browser (page browser via rakazo-page-browser)"
        }
        "observe" => "routes.ts POST /computers/{id}/observe (screens.ts + computer-control.ts)",
        "actions" => "routes.ts POST /computers/{id}/actions (computer-control.ts + exec.ts)",
        "files-get" => "routes.ts GET /computers/{id}/files (exec.ts)",
        "files-post" => "routes.ts POST /computers/{id}/files (exec.ts writeContainerFile)",
        "screen" => "routes.ts GET /computers/{id}/screen (screens.ts)",
        "screen-mode" => "routes.ts POST /computers/{id}/screen-mode (screens.ts)",
        "terminal" => "routes.ts POST /computers/{id}/terminal (screens.ts)",
        "input" => "routes.ts POST /computers/{id}/input (exec.ts xdotool)",
        "screen-delete" => "routes.ts DELETE /computers/{id}/screen (screens.ts release)",
        _ => "routes.ts (supervisor screens/control surface)",
    };
    (
        StatusCode::NOT_IMPLEMENTED,
        Json(json!({ "error": "not implemented", "todo": todo })),
    )
        .into_response()
}

/// Build the supervisor router (routes.ts `supervisorApp`).
pub fn router(state: AppState) -> Router {
    let protected = Router::new()
        .route("/diagnostics/egress", get(diagnostics_egress))
        .route("/computers", post(create_computer).get(list_computers))
        .route("/computers/{id}", get(get_computer).delete(delete_computer))
        .route("/computers/{id}/exec", post(exec_computer))
        .route("/computers/{id}/stop", post(stop_computer))
        // Deferred TS surface (501 stubs above): browser, observe, actions,
        // files, screen, screen-mode, terminal, input, screen release.
        .route(
            "/computers/{id}/browser",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("browser") }),
        )
        .route(
            "/computers/{id}/observe",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("observe") }),
        )
        .route(
            "/computers/{id}/actions",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("actions") }),
        )
        .route(
            "/computers/{id}/files",
            get(|AxumPath(_id): AxumPath<String>| async { deferred_response("files-get") })
                .post(|AxumPath(_id): AxumPath<String>| async { deferred_response("files-post") }),
        )
        .route(
            "/computers/{id}/screen",
            get(|AxumPath(_id): AxumPath<String>| async { deferred_response("screen") }).delete(
                |AxumPath(_id): AxumPath<String>| async { deferred_response("screen-delete") },
            ),
        )
        .route(
            "/computers/{id}/screen-mode",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("screen-mode") }),
        )
        .route(
            "/computers/{id}/terminal",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("terminal") }),
        )
        .route(
            "/computers/{id}/input",
            post(|AxumPath(_id): AxumPath<String>| async { deferred_response("input") }),
        )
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
