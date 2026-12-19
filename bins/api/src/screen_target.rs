//! `POST /api/internal/screen-target` (TOOL-32): the web proxy's
//! resolve step (TS `apps/api/src/computers/screen-proxy.ts`).
//! The sealed capability, not a session, names the bot and
//! computer; the bearer secret is compared in constant time and
//! a sealed path or provider address is never logged.

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use chrono::Utc;
use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::PgPool;

use rakazo_core::node::screen_capability::{SCREEN_TARGET_ENDPOINT, open_screen_capability};
use rakazo_db::computer_control::computer_control_row;

use crate::rpc_computer2::screen_pg::resolve_screen_proxy_secret;

pub fn mount(pool: Option<PgPool>) -> Router {
    let Some(pool) = pool else {
        return Router::new();
    };
    Router::new()
        .route(SCREEN_TARGET_ENDPOINT, post(screen_target))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(pool)
}

fn forbidden() -> Response {
    (
        StatusCode::FORBIDDEN,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        Bytes::new(),
    )
        .into_response()
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let left_digest = Sha256::digest(left);
    let right_digest = Sha256::digest(right);
    let mut diff = 0u8;
    for i in 0..32 {
        diff |= left_digest[i] ^ right_digest[i];
    }
    diff == 0
}

async fn screen_target(State(pool): State<PgPool>, headers: HeaderMap, body: Bytes) -> Response {
    let secret = match resolve_screen_proxy_secret() {
        Ok(secret) if !secret.is_empty() => secret,
        _ => return forbidden(),
    };
    let supplied = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if supplied.is_empty()
        || !constant_time_eq(supplied.as_bytes(), format!("Bearer {secret}").as_bytes())
    {
        return forbidden();
    }
    let Ok(value) = serde_json::from_slice::<Value>(&body) else {
        return forbidden();
    };
    let Some(path) = value.get("path").and_then(Value::as_str) else {
        return forbidden();
    };
    let Some(capability) =
        open_screen_capability(Some(path), &secret, Utc::now().timestamp_millis())
    else {
        return forbidden();
    };
    let scope = &capability.scope;
    let target = &capability.target;
    let computer = match computer_control_row(&pool, &scope.computer_id).await {
        Ok(computer) => computer,
        Err(error) => {
            tracing::error!(error = %error, "screen target lookup failed");
            return (StatusCode::INTERNAL_SERVER_ERROR).into_response();
        }
    };
    let Some(computer) = computer else {
        return forbidden();
    };
    // The sealed capability, not a session, names the bot and
    // computer: the bot must be served by this computer at the
    // sealed generation, and a private bot's shared computer is
    // off, so a link from its shared days stops working.
    let serves: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM bots b
             WHERE b.id = $1 AND b."archivedAt" IS NULL AND b."screenGeneration" = $2
               AND b."computerId" = $3
           ) OR EXISTS (
             SELECT 1 FROM computers c JOIN bots b ON b.id = c."memberBotId"
             WHERE c.id = $3 AND c.scope = 'member' AND b.id = $1
               AND b."archivedAt" IS NULL AND b."conversationMode" = 'private'
               AND b."screenGeneration" = $2
           )"#,
    )
    .bind(&scope.bot_id)
    .bind(i32::try_from(scope.bot_generation).unwrap_or(i32::MIN))
    .bind(&scope.computer_id)
    .fetch_optional(&pool)
    .await
    .ok()
    .flatten()
    .unwrap_or(false);
    let shared_private_off = computer.scope != "member" && {
        // A private bot's shared computer is off, so a link from
        // its shared days stops working.
        let mode: Option<String> =
            sqlx::query_scalar(r#"SELECT "conversationMode" FROM bots WHERE id = $1"#)
                .bind(&scope.bot_id)
                .fetch_optional(&pool)
                .await
                .unwrap_or(None);
        mode.as_deref() == Some("private")
    };
    if !serves
        || shared_private_off
        || i64::from(computer.screen_generation) != scope.computer_generation
        || computer.provider_ref.is_none()
        || !matches!(
            computer.state.as_str(),
            "running" | "booting" | "suspending"
        )
        || (target.interactive
            && (!computer.has_active_control(Utc::now())
                || scope.control_lease_id.is_none()
                || computer.control_lease_id != scope.control_lease_id
                || computer.control_bot_id.as_deref() != Some(scope.bot_id.as_str())))
    {
        return forbidden();
    }
    (
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::to_value(target).expect("target serializes")),
    )
        .into_response()
}
