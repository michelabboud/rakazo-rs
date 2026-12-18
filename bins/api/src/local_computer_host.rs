//! TOOL-60: the desktop app's host-computer choice route and the
//! refusal of old `/api/desktop-settings/rpc/*` calls. TS sources:
//! `apps/api/src/computers/local-settings.ts` (the mount) and the
//! `LOCAL_COMPUTER_HOST_PATH` / `LOCAL_SETTINGS_TOKEN_HEADER`
//! constants from `@rakazo/contracts`. Only the desktop app's own
//! main process holds the token; public sessions never authorize
//! the route. The choice is saved with an insert-or-update and is
//! never cached.

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::account_settings::{offers_host_computer, sandbox_provider_from_env};
use crate::http_body::read_bounded;

/// `LOCAL_COMPUTER_HOST_PATH` (`@rakazo/contracts`).
pub const LOCAL_COMPUTER_HOST_PATH: &str = "/api/desktop-settings/computer-host";
/// `LOCAL_SETTINGS_TOKEN_HEADER` (`@rakazo/contracts`).
pub const LOCAL_SETTINGS_TOKEN_HEADER: &str = "x-rakazo-local-settings-token";

const MAX_BODY_BYTES: usize = 1024;

/// TS `validLocalSettingsToken`: both sides are 64 lowercase hex
/// characters and equal in constant time. A missing or malformed
/// configured token never validates.
pub fn valid_local_settings_token(expected: Option<&str>, supplied: Option<&str>) -> bool {
    let (Some(expected), Some(supplied)) = (expected, supplied) else {
        return false;
    };
    if !is_lower_hex_64(expected) || !is_lower_hex_64(supplied) {
        return false;
    }
    let (expected, supplied) = (expected.as_bytes(), supplied.as_bytes());
    let mut diff = 0u8;
    for index in 0..expected.len() {
        diff |= expected[index] ^ supplied[index];
    }
    diff == 0
}

fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The route state: the pool the choice is saved on, the desktop
/// stack token (`RAKAZO_DESKTOP_STACK_TOKEN`), and whether the
/// configured sandbox provider offers a host computer.
#[derive(Clone)]
pub struct LocalComputerHostState {
    pub pool: PgPool,
    pub token: Option<String>,
    pub offers_host_computer: bool,
}

impl LocalComputerHostState {
    /// Process-env state for one provider (the app mount and the
    /// startup clear share the env reads).
    pub fn from_env(pool: PgPool) -> Self {
        let token = std::env::var("RAKAZO_DESKTOP_STACK_TOKEN")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        Self {
            pool,
            token,
            offers_host_computer: offers_host_computer(&sandbox_provider_from_env()),
        }
    }

    /// Explicit state (tests): the token and provider are given.
    pub fn with(pool: PgPool, token: Option<String>, provider: &str) -> Self {
        Self {
            pool,
            token,
            offers_host_computer: offers_host_computer(provider),
        }
    }
}

/// The unguarded mount: the refusal route always mounts (it needs
/// no database); the host-choice route mounts only with a pool, so
/// memory mode serves the refusal alone.
pub fn mount(pool: Option<PgPool>) -> Router {
    match pool {
        Some(pool) => refusal_router().merge(router_with_state(LocalComputerHostState::from_env(pool))),
        None => refusal_router(),
    }
}

/// The refusal router alone (memory mode, tests).
pub fn refusal_router() -> Router {
    Router::new().route(
        "/api/desktop-settings/rpc/{*path}",
        any(desktop_settings_refused),
    )
}

/// The host-choice router over explicit state (tests).
pub fn router_with_state(state: LocalComputerHostState) -> Router {
    Router::new()
        .route(LOCAL_COMPUTER_HOST_PATH, post(computer_host))
        .with_state(state)
}

/// TS: old native clients fail closed rather than select a profile
/// implicitly — every `/api/desktop-settings/rpc/*` call is 403.
async fn desktop_settings_refused() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({ "error": "Unavailable" })),
    )
        .into_response()
}

fn error_json(status: StatusCode, message: &str) -> Response {
    let mut response = (status, Json(json!({ "error": message }))).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

async fn computer_host(State(state): State<LocalComputerHostState>, headers: HeaderMap, body: Body) -> Response {
    // TS sets `cache-control: no-store` before any check; every
    // response of this route carries it.
    let supplied = headers
        .get(LOCAL_SETTINGS_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok());
    if !valid_local_settings_token(state.token.as_deref(), supplied) {
        return error_json(StatusCode::UNAUTHORIZED, "Local settings are unavailable");
    }
    if !state.offers_host_computer {
        return error_json(StatusCode::FORBIDDEN, "Unavailable");
    }
    let Some(body) = read_bounded(body, MAX_BODY_BYTES).await else {
        return error_json(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let computer_host = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("computerHost")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .filter(|host| host == "docker" || host == "this-mac");
    let Some(selected) = computer_host else {
        return error_json(StatusCode::BAD_REQUEST, "Invalid computer host");
    };
    if let Err(error) = sqlx::query(
        r#"INSERT INTO "deployment_settings" ("id", "computerHost", "createdAt", "updatedAt")
           VALUES ('default', $1, now(), now())
           ON CONFLICT ("id") DO UPDATE
             SET "computerHost" = EXCLUDED."computerHost", "updatedAt" = now()"#,
    )
    .bind(&selected)
    .execute(&state.pool)
    .await
    {
        tracing::error!(error = %error, "local computer host choice failed");
        return error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
        );
    }
    let mut response = (StatusCode::OK, Json(json!({ "ok": true }))).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response
}

/// TS mount-time clear: a choice saved under an earlier provider
/// would hand new bots a computer nothing can run, so when the
/// provider offers no host computer a saved `this-mac` is emptied.
pub async fn clear_unavailable_host_choice(pool: &PgPool, provider: &str) -> Result<(), sqlx::Error> {
    if offers_host_computer(provider) {
        return Ok(());
    }
    sqlx::query(
        r#"UPDATE "deployment_settings" SET "computerHost" = NULL WHERE "computerHost" = 'this-mac'"#,
    )
    .execute(pool)
    .await
    .map(|_| ())
}

/// Fire-and-forget startup clear (TS `void bestEffort(...)`): a
/// failure is logged, never fatal.
pub fn spawn_startup_clear(pool: PgPool) {
    let provider = sandbox_provider_from_env();
    if offers_host_computer(&provider) {
        return;
    }
    tokio::spawn(async move {
        if let Err(error) = clear_unavailable_host_choice(&pool, &provider).await {
            tracing::error!(
                error = %error,
                "clear a host computer choice this provider cannot offer"
            );
        }
    });
}
