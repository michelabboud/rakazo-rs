//! `GET /api/audit-events/export` (ACC-2): the organization's audit
//! log as JSON Lines. The route is session-exempt in the guard (see
//! `NON_RPC_SESSION_EXEMPTIONS`): it checks its own session and
//! answers refusals in plain text, before any session read for the
//! cross-site cookie rules (X2).
//! TS source: apps/api/src/account/audit-export.ts,
//! apps/api/src/http/rpc-route.ts (`cookieAuthenticated`,
//! `crossSiteCookieGet`).

use std::collections::HashMap;
use std::io;

use axum::{
    Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::stream::try_unfold;
use serde_json::{Map, Value};
use sqlx::PgPool;

use rakazo_db::audit_events::{AuditActor, AuditEvent as AuditInput, record};
use rakazo_db::audit_log::{AuditFilter, access, list};

use crate::auth_guard::{ActorResolver, ProductSessionGuard, RequestAuthShape, TrustedOrigins};
use crate::rpc_audit_pg::{parse_filter, read_tx};

#[derive(Clone)]
struct AuditExportState {
    pool: PgPool,
    resolver: ActorResolver,
    origins: TrustedOrigins,
}

/// The export router when Postgres and the session guard are both
/// selected; an empty router otherwise (memory mode has no log).
pub(crate) fn mounted(pool: &Option<PgPool>, guard: &Option<ProductSessionGuard>) -> Router {
    match (pool, guard) {
        (Some(pool), Some(guard)) => router(pool.clone(), guard.clone()),
        _ => Router::new(),
    }
}

pub(crate) fn router(pool: PgPool, guard: ProductSessionGuard) -> Router {
    Router::new()
        .route("/api/audit-events/export", get(export))
        .with_state(AuditExportState {
            pool,
            resolver: guard.resolver(),
            origins: guard.trusted_origins(),
        })
}

fn refusal(status: StatusCode, text: &str) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        text.to_owned(),
    )
        .into_response()
}

/// TS `cookieAuthenticated`: cookies sent, no bearer token.
fn cookie_authenticated(headers: &HeaderMap) -> bool {
    if !headers.contains_key(header::COOKIE) {
        return false;
    }
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("Bearer "));
    !bearer
}

/// TS `crossSiteCookieGet`: an untrusted Origin, or Fetch Metadata
/// saying another site started the request with no Origin at all.
fn cross_site_cookie_get(headers: &HeaderMap, origins: &TrustedOrigins) -> bool {
    if !cookie_authenticated(headers) {
        return false;
    }
    if headers.contains_key(header::ORIGIN) {
        return origins.refuses_origin(headers);
    }
    let site = headers
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    site == "cross-site" || site == "same-site"
}

fn space_header_present(headers: &HeaderMap) -> bool {
    headers
        .get("x-rakazo-space-id")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| !value.trim().is_empty())
}

async fn export(
    State(state): State<AuditExportState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    // X2: refused before the session is read, with no audit event.
    if cross_site_cookie_get(&headers, &state.origins)
        || (cookie_authenticated(&headers) && !space_header_present(&headers))
    {
        return refusal(StatusCode::FORBIDDEN, "Forbidden");
    }
    let shape = RequestAuthShape::from_headers(&headers);
    let resolved = state.resolver.resolve(shape).await.unwrap_or_default();
    let Some(context) = resolved else {
        return refusal(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if context.space_paused == Some(true) {
        return refusal(StatusCode::FORBIDDEN, "Forbidden");
    }
    let user_id = context.actor.user_id.clone();
    let space_id = context.actor.space_id.clone();
    let mut tx = match read_tx(&state.pool).await {
        Ok(tx) => tx,
        Err(_) => return refusal(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
    };
    let access = match access(&mut tx, user_id.as_str(), space_id.as_str()).await {
        Ok(access) => access,
        Err(error) => {
            tracing::error!("audit export access failed: {error}");
            return refusal(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error");
        }
    };
    let Some(access) = access else {
        return refusal(StatusCode::FORBIDDEN, "Forbidden");
    };
    let mut object = Map::new();
    for field in ["from", "to", "spaceId", "actorId", "action"] {
        if let Some(value) = params.get(field) {
            object.insert(field.to_owned(), Value::String(value.clone()));
        }
    }
    let parsed = match parse_filter(&object) {
        Ok(parsed) => parsed,
        Err(_) => return refusal(StatusCode::BAD_REQUEST, "Invalid filter"),
    };
    let filter = parsed.filter.scoped(&access);
    // X4: the export itself is recorded before the first line.
    let mut metadata = Map::new();
    if let Some(from) = &parsed.from_raw {
        metadata.insert("from".to_owned(), Value::String(from.clone()));
    }
    if let Some(to) = &parsed.to_raw {
        metadata.insert("to".to_owned(), Value::String(to.clone()));
    }
    if let Some(space) = &filter.space_id {
        metadata.insert("spaceId".to_owned(), Value::String(space.clone()));
    }
    if let Some(actor) = &filter.actor_id {
        metadata.insert("actorId".to_owned(), Value::String(actor.clone()));
    }
    if let Some(action) = &filter.action {
        metadata.insert("action".to_owned(), Value::String(action.clone()));
    }
    let mut event = AuditInput::new("audit_log.exported", AuditActor::user(user_id.as_str()));
    event.organization_id = Some(access.organization_id.clone());
    event.metadata = metadata;
    record(&state.pool, &event).await;
    let stream = export_stream(state.pool.clone(), access.organization_id, filter);
    let today = chrono::Utc::now().format("%Y-%m-%d");
    let mut response = Body::from_stream(stream).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    headers.insert(
        header::CONTENT_TYPE,
        "application/x-ndjson".parse().unwrap(),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        format!("attachment; filename=\"rakazo-audit-log-{today}.jsonl\"")
            .parse()
            .unwrap(),
    );
    response
}

/// Newest-first JSON Lines in pages of 500, one system read per
/// page; dropping the body stops the reads (X5).
fn export_stream(
    pool: PgPool,
    organization_id: String,
    filter: AuditFilter,
) -> impl futures_util::Stream<Item = Result<String, io::Error>> {
    try_unfold(
        (pool, organization_id, filter, None::<String>, false),
        |(pool, organization_id, filter, cursor, done)| async move {
            if done {
                return Ok(None);
            }
            let mut tx = read_tx(&pool)
                .await
                .map_err(|error| io::Error::other(format!("{}: {}", error.code, error.message)))?;
            let page = list(&mut tx, &organization_id, &filter, cursor.as_deref(), 500)
                .await
                .map_err(|error| io::Error::other(format!("audit export read failed: {error}")))?;
            tx.commit().await.map_err(io::Error::other)?;
            let mut chunk = String::new();
            for event in &page.events {
                chunk.push_str(&serde_json::to_string(event).map_err(io::Error::other)?);
                chunk.push('\n');
            }
            let next = page.next_cursor.clone();
            let finished = next.is_none();
            Ok(Some((
                chunk,
                (pool, organization_id, filter, next, finished),
            )))
        },
    )
}
