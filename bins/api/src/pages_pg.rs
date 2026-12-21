//! Pages over Postgres (PAG-1): the five connected
//! `pages.*` procedures (list, get, rename, pin, remove)
//! over the real tables. The remaining pages2 routes keep
//! their seeded memory answers in memory mode and answer
//! not-connected here (`rpc_pages_pg`).
//! TS source: `apps/api/src/routes/pages.ts` over
//! `apps/api/src/content/pages.ts`.

pub(crate) mod ask;
pub(crate) mod app_changes;
pub mod app_routes;
pub(crate) mod apps;
pub(crate) mod listing;
pub(crate) mod mutations;

use std::future::Future;

use axum::body::Bytes;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use chrono::NaiveDateTime;
use rakazo_contracts::artifacts::{PageIconColor, PageSummary as PageSummaryDto, PageVisibility};
use rakazo_contracts::ids::{Actor, Id, IsoDate};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::artifact_storage::LocalArtifactStorage;
use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;
use crate::rpc_orgs::{envelope_input, require_actor};

/// One PG pages mount: the pool, the artifact storage the
/// removed pages' pictures leave, the auth secret behind
/// the share seals, the web origin links are built on, the
/// content keyring picture reads open with, the per-minute
/// request counters the app routes throttle on (TS
/// `windowCounter` pair), and the change-stream heartbeat.
#[derive(Clone)]
pub struct PagesPgState {
    pub pool: PgPool,
    pub artifacts: LocalArtifactStorage,
    pub auth_secret: Option<String>,
    pub web_origin: String,
    pub keyring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    pub app_requests: std::sync::Arc<crate::window_counter::WindowCounter>,
    pub addr_requests: std::sync::Arc<crate::window_counter::WindowCounter>,
    pub heartbeat: std::time::Duration,
    /// The PG thread store the ask route sends through.
    pub store: std::sync::Arc<crate::store_pg::PgStore>,
    /// The conversation event source the ask route follows.
    pub events: std::sync::Arc<dyn crate::threads_stream::EventSource>,
    /// How long an ask waits for its answer (TS
    /// `PAGE_ASK_WAIT_MS`); tests shorten it.
    pub ask_wait: std::time::Duration,
    /// Silence before another `working` (TS `HEARTBEAT_MS`).
    pub ask_heartbeat: std::time::Duration,
    /// How often a waiting stream re-checks its caller
    /// (TS `SESSION_RECHECK_MS`).
    pub ask_recheck: std::time::Duration,
}

impl PagesPgState {
    pub fn new(pool: PgPool, auth_secret: Option<String>, web_origin: String) -> Self {
        Self {
            artifacts: LocalArtifactStorage::from_env(),
            keyring: rakazo_auth::content_rows::ContentKeyRing::from_process_env()
                .map(std::sync::Arc::new),
            app_requests: std::sync::Arc::new(crate::window_counter::WindowCounter::new(
                std::time::Duration::from_secs(60),
            )),
            addr_requests: std::sync::Arc::new(crate::window_counter::WindowCounter::new(
                std::time::Duration::from_secs(60),
            )),
            heartbeat: std::time::Duration::from_secs(25),
            store: std::sync::Arc::new(crate::store_pg::PgStore::new(pool.clone())),
            events: std::sync::Arc::new(crate::threads_stream::PgEventSource::new(
                pool.clone(),
                std::sync::Arc::new(rakazo_db::realtime::Realtime::new(pool.clone())),
                rakazo_auth::content_rows::ContentKeyRing::from_process_env()
                    .map(std::sync::Arc::new),
            )),
            ask_wait: std::time::Duration::from_secs(600),
            ask_heartbeat: std::time::Duration::from_secs(20),
            ask_recheck: std::time::Duration::from_secs(10),
            pool,
            auth_secret,
            web_origin,
        }
    }
}

/// Run one procedure under the signed-in actor, in the
/// oRPC envelope (the `rpc_orgs_pg::run_pg` shape).
pub(crate) async fn run_pg<F, Fut>(
    state: &PagesPgState,
    actor: &Option<Extension<ActorContext>>,
    body: &Bytes,
    work: F,
) -> Response
where
    F: FnOnce(PagesPgState, Actor, Value) -> Fut,
    Fut: Future<Output = Result<Value, RpcError>>,
{
    let result = async {
        let actor = require_actor(actor)?;
        let input = envelope_input(body)?;
        work(state.clone(), actor, input).await
    }
    .await;
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => {
            let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            (
                status,
                Json(json!({
                    "code": err.code,
                    "message": err.message,
                    "status": err.status,
                })),
            )
                .into_response()
        }
    }
}

/// A storage failure answers as a plain internal error.
pub(crate) fn storage_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal server error".to_string(),
        status: 500,
    }
}

/// TS `IsolationError`: another owner's record reads as gone.
pub(crate) fn isolation_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".to_string(),
        status: 404,
    }
}

pub(crate) fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

pub(crate) fn to_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).expect("contracts value serializes")
}

fn wire_id(raw: &str) -> Result<Id, RpcError> {
    Id::new(raw.to_owned()).map_err(|_| storage_error())
}

fn wire_iso(stamp: NaiveDateTime) -> Result<IsoDate, RpcError> {
    IsoDate::new(iso_text(stamp)).map_err(|_| storage_error())
}

/// The ISO text TS `toISOString` writes for a stored stamp.
pub(crate) fn iso_text(stamp: NaiveDateTime) -> String {
    stamp.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The stored visibility word, mapped as TS `pageSummary` does.
fn wire_visibility(stored: &str) -> PageVisibility {
    match stored {
        "link" => PageVisibility::Link,
        "people" => PageVisibility::People,
        _ => PageVisibility::Private,
    }
}

fn wire_icon_color(stored: &Option<String>) -> Option<PageIconColor> {
    match stored.as_deref() {
        Some("blue") => Some(PageIconColor::Blue),
        Some("indigo") => Some(PageIconColor::Indigo),
        Some("purple") => Some(PageIconColor::Purple),
        Some("pink") => Some(PageIconColor::Pink),
        Some("red") => Some(PageIconColor::Red),
        Some("orange") => Some(PageIconColor::Orange),
        Some("yellow") => Some(PageIconColor::Yellow),
        Some("green") => Some(PageIconColor::Green),
        Some("teal") => Some(PageIconColor::Teal),
        Some("gray") => Some(PageIconColor::Gray),
        _ => None,
    }
}

/// Shape one stored row into the wire summary.
pub(crate) fn summary_dto(row: &rakazo_db::pages::PageSummary) -> Result<PageSummaryDto, RpcError> {
    Ok(PageSummaryDto {
        id: wire_id(&row.id)?,
        title: row.title.clone(),
        bot_id: row.bot_id.as_deref().map(wire_id).transpose()?,
        group_id: row.group_id.as_deref().map(wire_id).transpose()?,
        visibility: wire_visibility(&row.visibility),
        current_version: i64::from(row.current_version),
        pinned: row.pinned_at.is_some(),
        icon: row.icon.clone(),
        icon_color: wire_icon_color(&row.icon_color),
        created_at: wire_iso(row.created_at)?,
        updated_at: wire_iso(row.updated_at)?,
    })
}

/// `encodeURIComponent` for the id-bearing URLs (TS
/// `pageReviewPath`, `pageWebAppUrl`).
pub(crate) fn uri_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
