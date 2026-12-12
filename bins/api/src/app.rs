//! TS sources: ~/projects/rakazo/apps/api/src/app.ts (`createApp` wiring:
//! request logging, body limits) and http/rpc-route.ts (the `/rpc/*` mount).
//! This wave wires only `/health`, `/ready` and `/rpc/<domain>/<procedure>`.
//! TODO(wave-5+): auth routes, webhooks and the remaining raw HTTP routes
//! from `app.ts` mount here as their subsystems land.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{Request, header::HeaderValue},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
};
use sqlx::PgPool;

use crate::{health, public_api, rpc, rpc_bts, threads_stream};

/// TS `MAX_RPC_REQUEST_BYTES` (http/request-body-limit.ts): 16 MiB.
pub const MAX_RPC_REQUEST_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone)]
pub struct AppState {
    pub database_url: Option<String>,
    pub pool: Option<PgPool>,
}

impl AppState {
    /// A lazy pool: startup does not fail when Postgres is down, so `/ready`
    /// can report it (TS builds its pool the same way). A malformed URL
    /// leaves `pool` unset while `database_url` stays set for `/ready`.
    pub fn new(database_url: Option<String>) -> Self {
        let pool = database_url.as_deref().and_then(|url| {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(4)
                .connect_lazy(url)
                .ok()
        });
        Self { database_url, pool }
    }

    pub fn without_database() -> Self {
        Self {
            database_url: None,
            pool: None,
        }
    }
}

/// Store backend selected by `RAKAZO_STORE` (Wave 8): `memory`
/// (default, unchanged behavior) or `postgres`, which resolves the
/// [`crate::store_pg::PgStore`] / [`crate::auth_store_pg::PgAuthStore`]
/// twins over the state's pool via [`selected_pg_stores`]. The
/// `rpc_bts` / `auth_routes` handlers still take the concrete
/// in-memory stores, so the router keeps serving memory until the
/// integrator swaps those handler seams; this selection is the gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Memory,
    Postgres,
}

/// Parse a `RAKAZO_STORE` value: `postgres` selects Postgres, anything
/// else (including unset/empty) keeps the in-memory default.
pub fn store_kind(value: Option<&str>) -> StoreKind {
    match value.map(str::trim) {
        Some("postgres") => StoreKind::Postgres,
        _ => StoreKind::Memory,
    }
}

/// [`store_kind`] over the live process environment (`RAKAZO_STORE`).
pub fn store_kind_from_env() -> StoreKind {
    store_kind(std::env::var("RAKAZO_STORE").ok().as_deref())
}

/// The Postgres twins when `RAKAZO_STORE=postgres` and the state has a
/// pool; `None` otherwise (callers fall back to the in-memory stores).
pub fn selected_pg_stores(
    state: &AppState,
) -> Option<(
    std::sync::Arc<crate::store_pg::PgStore>,
    std::sync::Arc<crate::auth_store_pg::PgAuthStore>,
)> {
    if store_kind_from_env() != StoreKind::Postgres {
        return None;
    }
    let pool = state.pool.clone()?;
    Some((
        std::sync::Arc::new(crate::store_pg::PgStore::new(pool.clone())),
        std::sync::Arc::new(crate::auth_store_pg::PgAuthStore::new(pool)),
    ))
}

pub fn router(state: AppState) -> Router {
    router_with_bts(
        state,
        std::sync::Arc::new(crate::store::InMemoryStore::new()),
        None,
    )
}

/// [`router`] plus the bots/threads/spaces procedures (`rpc_bts`) over a
/// caller-owned store. Pass `Some(guard)` to mount the `signedIn` auth
/// guard over those routes; `None` keeps the legacy unguarded behavior
/// (`bots.list` fixture fallback, typed 401 elsewhere — see `rpc_bts`).
pub fn router_with_bts(
    state: AppState,
    store: std::sync::Arc<crate::store::InMemoryStore>,
    guard: Option<crate::auth_guard::SignedInGuard>,
) -> Router {
    let bots2_router = match &guard {
        Some(guard) => crate::rpc_bots2::router_with_guard(store.clone(), guard.clone()),
        None => crate::rpc_bots2::router(store.clone()),
    };
    let bts_router = match guard {
        Some(guard) => rpc_bts::router_with_guard(store.clone(), guard),
        None => rpc_bts::router(store.clone()),
    };
    // The subscribe router carries its own state, so merge only after both
    // routers are fully built (Router<()>), then layer the shared middleware.
    let main = Router::new()
        .route("/health", get(health::health))
        .route("/ready", get(health::ready))
        .route("/rpc/{domain}/{procedure}", post(rpc::handle_rpc))
        .with_state(state);
    main.merge(threads_stream::threads_subscribe_router(
        threads_stream::ThreadsStreamState::new(std::sync::Arc::new(
            threads_stream::InMemoryEventSource::new(),
        )),
    ))
    .merge(public_api::public_api_router(
        public_api::PublicApiState::empty(),
    ))
    .merge(Router::new().nest(
        "/api/auth",
        crate::auth_routes::auth_router(crate::auth_routes::AuthStore::new_in_memory()),
    ))
    .merge(crate::rpc_account::router())
    .merge(crate::rpc_rrsm::router())
    .merge(crate::rpc_memory2::router())
    .merge(crate::rpc_mcp2::router())
    .merge(crate::rpc_threads2::router(std::sync::Arc::new(
        crate::rpc_threads2::Threads2Store::new(),
    )))
    .merge(crate::rpc_computer2::router())
    .merge(crate::rpc_orgs::router())
    .merge(crate::rpc_models2::router())
    .merge(crate::rpc_messaging2::router())
    .merge(crate::rpc_pages2::router())
    .merge(crate::rpc_misc2::router())
    .merge(crate::rpc_skills2::router())
    .merge(crate::rpc_meetings2::router())
    .merge(crate::rpc_mail2::router())
    .merge(crate::rpc_routines2::router())
    .merge(crate::rpc_vault2::router())
    .merge(crate::rpc_voice2::router())
    .merge(crate::rpc_artifacts2::router())
    .merge(crate::rpc_billing2::router())
    .merge(crate::monitoring::router(
        crate::monitoring::MonitorState::from_env(),
    ))
    .merge(bts_router)
    .merge(bots2_router)
    .layer(DefaultBodyLimit::max(MAX_RPC_REQUEST_BYTES))
    .layer(middleware::from_fn(request_id_and_tracing))
}

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Passes an incoming `x-request-id` through or mints one, echoes it on the
/// response, and logs one tracing line per request (method, path, status).
async fn request_id_and_tracing(req: Request<Body>, next: Next) -> Response {
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let n = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("req-{}-{n}", std::process::id())
        });
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let mut response = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(%method, %path, status = response.status().as_u16(), request_id = %request_id, "request");
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_kind_defaults_to_memory() {
        assert_eq!(store_kind(None), StoreKind::Memory);
        assert_eq!(store_kind(Some("")), StoreKind::Memory);
        assert_eq!(store_kind(Some("memory")), StoreKind::Memory);
        assert_eq!(store_kind(Some("bogus")), StoreKind::Memory);
        assert_eq!(store_kind(Some("postgres")), StoreKind::Postgres);
        assert_eq!(store_kind(Some(" postgres ")), StoreKind::Postgres);
    }

    #[test]
    fn selected_pg_stores_none_without_pool_or_env() {
        // No pool: never resolves, whatever the env says.
        assert!(selected_pg_stores(&AppState::without_database()).is_none());
    }
}
