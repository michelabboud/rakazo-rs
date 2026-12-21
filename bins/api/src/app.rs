//! Served routes and shared stores. TypeScript references: apps/api/src/app.ts
//! and http/rpc-route.ts.

use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, MatchedPath},
    http::{
        HeaderMap, Request, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::{
    auth_guard::{AuthGuardError, ProductSessionGuard, TrustedOrigins, require_product_session},
    health, public_api, rpc, rpc_bts, threads_stream,
};

pub use crate::postgres_startup::prepare_postgres;

/// TS `MAX_RPC_REQUEST_BYTES` (http/request-body-limit.ts): 16 MiB.
pub const MAX_RPC_REQUEST_BYTES: usize = 16 * 1024 * 1024;

// Same wait as the TypeScript pool. A shorter one ends live streams when the small pool is only busy.
const DATABASE_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct AppState {
    pub database_url: Option<String>,
    pub pool: Option<PgPool>,
    pub device_hub: Option<Arc<rakazo_adapters::paired_computer::DeviceHub>>,
    pub paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
}

impl AppState {
    /// Build the lazy pool shared by startup work, handlers and readiness.
    /// A malformed URL leaves the pool unset and ready to report the error.
    pub fn new(database_url: Option<String>) -> Self {
        let pool = database_url.as_deref().and_then(|url| {
            sqlx::postgres::PgPoolOptions::new()
                .max_connections(4)
                .acquire_timeout(DATABASE_ACQUIRE_TIMEOUT)
                .connect_lazy(url)
                .ok()
        });
        Self { database_url, pool, device_hub: None, paired_computers: None }
    }

    pub fn without_database() -> Self {
        Self { database_url: None, pool: None, device_hub: None, paired_computers: None }
    }
}

/// Backend selected by `RAKAZO_STORE`. Postgres mode shares a database
/// across auth sessions, space membership, bots, threads, and replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    Memory,
    Postgres,
}

/// Parse a `RAKAZO_STORE` value strictly: `None`, empty, or `memory` selects
/// `StoreKind::Memory`; `postgres` selects `StoreKind::Postgres`; anything
/// else is rejected so misconfigured deployments fail fast at boot.
pub fn parse_store_kind(value: Option<&str>) -> Result<StoreKind, String> {
    let trimmed = value.map(str::trim).unwrap_or("");
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("memory") {
        return Ok(StoreKind::Memory);
    }
    if trimmed.eq_ignore_ascii_case("postgres") {
        return Ok(StoreKind::Postgres);
    }
    Err(format!(
        "unknown RAKAZO_STORE value: {trimmed:?} (expected postgres or memory)"
    ))
}

/// Parse a `RAKAZO_STORE` value: `postgres` selects Postgres, anything
/// else (including unset/empty) keeps the in-memory default.
pub fn store_kind(value: Option<&str>) -> StoreKind {
    parse_store_kind(value).unwrap_or(StoreKind::Memory)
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

/// Router over a caller-owned bots/threads/spaces store and optional session guard.
pub fn router_with_bts(
    state: AppState,
    store: std::sync::Arc<crate::store::InMemoryStore>,
    guard: Option<crate::auth_guard::SignedInGuard>,
) -> Router {
    let guard = guard.map(|guard| {
        let trusted_origins =
            TrustedOrigins::from_process().unwrap_or_else(|error| panic!("{error}"));
        ProductSessionGuard::new(guard, trusted_origins)
    });
    let event_source = std::sync::Arc::new(threads_stream::InMemoryEventSource::new());
    let mut threads_state = threads_stream::ThreadsStreamState::new(event_source.clone());
    threads_state.resolve_thread = store_thread_resolver(store.clone(), None);
    build_router(
        state,
        store.clone(),
        rpc_bts::BtsStore::Memory(store.clone()),
        crate::rpc_bots2::Bots2Store::Memory(store),
        guard,
        None,
        Some(event_source),
        threads_state,
        public_api::PublicApiState::empty(),
    )
}

/// The served binary shares its auth store with the signed-in guard
/// and its thread event source with subscribers.
pub fn live_router(state: AppState) -> Router {
    try_live_router(state).unwrap_or_else(|error| panic!("{error}"))
}

/// Build the live router with validated origin, proxy and rate limit settings.
pub fn try_live_router(state: AppState) -> io::Result<Router> {
    let (client_ip, refresh) = crate::client_ip::ClientIpResolver::from_process()?;
    let router = live_router_with_client_ip(state, client_ip)?;
    refresh.start()?;
    Ok(router)
}

/// Build the served router and wait for the bounded initial proxy lookup.
pub async fn try_live_router_ready(
    state: AppState,
    mail: &crate::auth_routes::AuthMailQueue,
) -> io::Result<Router> {
    let (client_ip, refresh) = crate::client_ip::ClientIpResolver::from_process()?;
    let router = mail.build_router(|| live_router_with_client_ip(state, client_ip))?;
    if let Some(ready) = refresh.start()? {
        ready
            .await
            .map_err(|_| io::Error::other("trusted proxy refresh stopped during startup"))?;
    }
    Ok(router)
}

fn live_router_with_client_ip(
    state: AppState,
    client_ip: crate::client_ip::ClientIpResolver,
) -> io::Result<Router> {
    validate_production_encryption()?;
    let trusted_origins = TrustedOrigins::from_process()?;
    // H1: memory-mode appends derive search tokens when a content keyring
    // is configured (PG mode seals through `PgStore`'s own ring).
    let store = match rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
        Some(ring) => crate::store::InMemoryStore::with_content_ring(std::sync::Arc::new(ring)),
        None => crate::store::InMemoryStore::new(),
    };
    let store =
        std::sync::Arc::new(store.with_webhook_encryption_key(env_nonempty("ENCRYPTION_KEY")));
    let event_source = std::sync::Arc::new(threads_stream::InMemoryEventSource::new());
    // `RAKAZO_STORE=postgres` + a pool selects the PG twins for auth,
    // the session guard, bots/threads, the bots2 procedures and
    // subscribe resolution (see `BtsStore`/`Bots2Store`).
    let pg = selected_pg_stores(&state);
    if store_kind_from_env() == StoreKind::Postgres && pg.is_none() {
        // Review H3: explicit Postgres with no pool is a fatal startup
        // misconfiguration, not a silent in-memory serve — split-mode
        // serving would issue sessions/bots the durable stores never
        // see. Fail fast at boot instead.
        panic!(
            "RAKAZO_STORE=postgres requires a database pool (set DATABASE_URL); refusing to serve in-memory stores in explicit Postgres mode"
        );
    }
    let auth_store = match &pg {
        Some((_, pg_auth)) => {
            crate::auth_routes::AuthStore::new_in_memory().with_pg_backend(pg_auth.clone())
        }
        None => crate::auth_routes::AuthStore::new_in_memory(),
    };
    let limits = crate::auth_rate_limit::AuthRateLimits::from_process(&auth_store)?;
    let guard = ProductSessionGuard::new(
        crate::auth_guard::SignedInGuard::new(session_actor_resolver_with_pg(
            auth_store.clone(),
            store.clone(),
            pg.clone(),
        )),
        trusted_origins,
    );
    // H8: the subscribe replay source follows the selected store — PG
    // events + LISTEN wakeups in Postgres mode, the in-memory log else.
    let event_source_dyn: std::sync::Arc<dyn crate::threads_stream::EventSource> = match &pg {
        Some(_) => {
            let pool = state
                .pool
                .clone()
                .expect("Postgres selection implies a pool");
            let realtime_pool = sqlx::postgres::PgPoolOptions::new()
                .max_connections(2)
                .connect_lazy(
                    state
                        .database_url
                        .as_deref()
                        .expect("Postgres selection implies a database url"),
                )
                .expect("realtime pool options parse");
            let ring = rakazo_auth::content_rows::ContentKeyRing::from_process_env()
                .map(std::sync::Arc::new);
            std::sync::Arc::new(crate::threads_stream::PgEventSource::new(
                pool,
                realtime_pool,
                ring,
            ))
        }
        None => event_source.clone(),
    };
    let mut threads_state = threads_stream::ThreadsStreamState::new(event_source_dyn);
    threads_state.resolve_thread =
        store_thread_resolver(store.clone(), pg.as_ref().map(|(pg, _)| pg.clone()));
    let bts_store = match &pg {
        Some((pg_store, _)) => rpc_bts::BtsStore::Postgres(pg_store.clone()),
        None => rpc_bts::BtsStore::Memory(store.clone()),
    };
    // `/api/v1` over the same stores: bots/threads from `store` (or PG),
    // users from `auth_store`, and — with a PG pool — worker-dispatched
    // turns. Previously this mounted `PublicApiState::empty()`, so
    // every CLI/API key was refused by the served binary.
    let public_state = {
        let (pg_store, pg_pool) = match &pg {
            Some((pg_store, _)) => (Some(pg_store.clone()), state.pool.clone()),
            None => (None, None),
        };
        let public =
            public_api::PublicApiState::live(store.clone(), auth_store.clone(), pg_store, pg_pool);
        seed_public_api_from_env(&public, &store, pg.is_some());
        public
    };
    let bots2_store = match &pg {
        Some((pg_store, _)) => crate::rpc_bots2::Bots2Store::Postgres(std::sync::Arc::new(
            crate::rpc_bots2::PgBots2Store::new(pg_store.clone()),
        )),
        None => crate::rpc_bots2::Bots2Store::Memory(store.clone()),
    };
    Ok(build_router(
        state,
        store,
        bts_store,
        bots2_store,
        Some(guard),
        Some((auth_store, limits)),
        pg.is_none().then_some(event_source),
        threads_state,
        public_state,
    )
    .layer(middleware::from_fn_with_state(
        client_ip,
        crate::client_ip::resolve_client_ip,
    )))
}

/// TypeScript `isDevSecretAllowed`. A server on PostgreSQL counts as production
/// unless it says otherwise; the in-memory server keeps nothing, so only an
/// explicit `NODE_ENV=production` asks it for secrets.
fn runtime_secrets_required(store: StoreKind, read: impl Fn(&str) -> Option<String>) -> bool {
    let node_env = read("NODE_ENV");
    if node_env.as_deref() == Some("production") {
        return true;
    }
    store == StoreKind::Postgres
        && read("RAKAZO_ALLOW_DEV_SECRETS").as_deref() != Some("1")
        && !matches!(node_env.as_deref(), Some("development" | "test"))
}

fn validate_production_encryption() -> io::Result<()> {
    if !runtime_secrets_required(store_kind_from_env(), |name| std::env::var(name).ok()) {
        return Ok(());
    }
    const DEV_KEY_PLACEHOLDER: &str = "dev-encryption-key";
    const DEV_AUTH_SECRET_PLACEHOLDER: &str = "dev-secret-change-me-please-32chars";
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
    let key = env_nonempty("ENCRYPTION_KEY")
        .filter(|value| value.trim() != DEV_KEY_PLACEHOLDER)
        .ok_or_else(|| invalid("ENCRYPTION_KEY is required in production"))?;
    let read = |name: &str| match name {
        "ENCRYPTION_KEY" => Some(key.clone()),
        _ => std::env::var(name).ok(),
    };
    if std::env::var_os("ENCRYPTION_MASTER_KEYS").is_some_and(|value| value.to_str().is_none())
        || rakazo_auth::content_rows::master_keys_from_env(&read).is_err()
    {
        return Err(invalid(
            "ENCRYPTION_KEY and ENCRYPTION_MASTER_KEYS must configure valid content encryption",
        ));
    }
    // Mobile passkey handoffs use the auth secret even with a valid content key.
    if env_nonempty("BETTER_AUTH_SECRET")
        .is_none_or(|value| value.trim() == DEV_AUTH_SECRET_PLACEHOLDER)
    {
        return Err(invalid("BETTER_AUTH_SECRET is required in production"));
    }
    Ok(())
}

pub(crate) fn store_thread_resolver(
    store: std::sync::Arc<crate::store::InMemoryStore>,
    pg: Option<std::sync::Arc<crate::store_pg::PgStore>>,
) -> threads_stream::ThreadResolver {
    std::sync::Arc::new(move |actor, target| {
        let store = store.clone();
        let pg = pg.clone();
        Box::pin(async move {
            let Some(actor) = actor else {
                return Ok(None);
            };
            let resolved = match &pg {
                Some(pg_store) => pg_store
                    .resolve_subscribe_thread(
                        &actor,
                        target.bot_id.as_deref(),
                        target.group_id.as_deref(),
                        target.thread_id.as_deref(),
                    )
                    .await
                    .map_err(subscribe_target_lookup_failure)?,
                None => store.resolve_subscribe_thread(
                    &actor,
                    target.bot_id.as_deref(),
                    target.group_id.as_deref(),
                    target.thread_id.as_deref(),
                ),
            };
            Ok(resolved.map(
                |(thread_id, bot_id, space_id)| threads_stream::ResolvedThread {
                    thread_id,
                    bot_id,
                    space_id,
                },
            ))
        })
    })
}

pub(crate) fn subscribe_target_lookup_failure(
    error: sqlx::Error,
) -> threads_stream::SubscribeError {
    if database_unavailable(&error) {
        tracing::warn!(
            failure_class = "storage_unavailable",
            "subscribe target lookup failed"
        );
        threads_stream::SubscribeError::StorageUnavailable
    } else {
        tracing::error!(failure_class = "internal", "subscribe target lookup failed");
        threads_stream::SubscribeError::Internal
    }
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

pub(crate) const SEED_BOT_NAME: &str = "Chief";

pub(crate) struct DevelopmentIdentity {
    pub(crate) user_id: String,
    pub(crate) email: String,
    pub(crate) key: String,
}

pub(crate) fn development_identity() -> Option<DevelopmentIdentity> {
    let key = env_nonempty("RAKAZO_SEED_API_KEY")?;
    Some(DevelopmentIdentity {
        user_id: env_nonempty("RAKAZO_SEED_USER_ID").unwrap_or_else(|| "user_1".to_owned()),
        email: env_nonempty("RAKAZO_SEED_USER_EMAIL")
            .unwrap_or_else(|| "owner@example.com".to_owned()),
        key,
    })
}

/// The development key lives for the lifetime of the configured process.
fn seed_public_api_from_env(
    public: &public_api::PublicApiState,
    store: &std::sync::Arc<crate::store::InMemoryStore>,
    pg_mode: bool,
) {
    let Some(DevelopmentIdentity {
        user_id,
        email,
        key,
    }) = development_identity()
    else {
        return;
    };
    public.seed_api_key_plaintext_sync("key_seed_1", &user_id, "seed", &key);
    if pg_mode {
        return;
    }
    public.blocking_add_user(public_api::SeedUser {
        user_id: user_id.clone(),
        email: email.clone(),
        deactivated: false,
    });
    let space_id = crate::auth_home_pg::home_space_id(&user_id);
    store.seed_space(&space_id, "Home", &[user_id.as_str()], true);
    let actor = (|| {
        Some(rakazo_contracts::ids::Actor {
            user_id: rakazo_contracts::ids::Id::new(user_id.clone()).ok()?,
            space_id: rakazo_contracts::ids::Id::new(space_id.clone()).ok()?,
            email: email.clone(),
            is_deployment_owner: false,
        })
    })();
    match actor {
        // No reserved id: `bot_chief` is not a reserved bot id, so the
        // store mints one; the CLI resolves the bot by its name.
        Some(actor) => match store.create_bot(
            &actor,
            &rakazo_contracts::bots::CreateBotInput {
                name: SEED_BOT_NAME.to_owned(),
                ..Default::default()
            },
        ) {
            Ok(bot) => tracing::info!(
                user_id = %user_id,
                bot_id = %bot.id,
                "seeded public API key and bot Chief from RAKAZO_SEED_API_KEY"
            ),
            Err(error) => tracing::warn!(
                ?error,
                "seeded public API key but bot create failed; /api/v1 will list no bots for the seeded user"
            ),
        },
        None => tracing::warn!(
            "seeded public API key but actor ids invalid; /api/v1 will list no bots for the seeded user"
        ),
    }
}

pub fn session_actor_resolver(
    auth: crate::auth_routes::AuthStore,
    store: std::sync::Arc<crate::store::InMemoryStore>,
) -> crate::auth_guard::ActorResolver {
    session_actor_resolver_with_pg(auth, store, None)
}

/// Resolve the session and selected space before dispatch. Postgres reads
/// membership and pause state together.
pub fn session_actor_resolver_with_pg(
    auth: crate::auth_routes::AuthStore,
    store: std::sync::Arc<crate::store::InMemoryStore>,
    pg: Option<(std::sync::Arc<crate::store_pg::PgStore>, std::sync::Arc<crate::auth_store_pg::PgAuthStore>)>,
) -> crate::auth_guard::ActorResolver {
    let pg_auth = auth.pg_backend().or_else(|| pg.map(|(_, auth)| auth));
    crate::auth_guard::ActorResolver::from_fn(move |shape| {
        let auth = auth.clone();
        let pg_auth = pg_auth.clone();
        let store = store.clone();
        async move {
            let Some(credential) = shape.presented_credential() else {
                return Ok(None);
            };
            let Some(raw) = credential.raw_token(auth.secret().as_deref()) else {
                return Ok(None);
            };
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let resolved = match auth.resolve_session_token(&raw, now_unix).await {
                Ok(resolved) => resolved,
                Err(_) => {
                    crate::health::readiness().note_failure();
                    let unavailable = match &pg_auth {
                        Some(store) => session_storage_unavailable(store.pool()).await,
                        None => false,
                    };
                    return Err(auth_lookup_failure("session", unavailable));
                }
            };
            let Some((user, session)) = resolved else {
                return Ok(None);
            };
            crate::health::readiness().note_success();
            let requested_space = shape
                .space_id_header
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let (space_id, space_paused) = if let Some(pg_auth) = &pg_auth {
                let Some(space) = pg_auth
                    .session_space(&user.id, &session.id, requested_space)
                    .await
                    .map_err(|error| {
                        auth_lookup_failure("space_membership", database_unavailable(&error))
                    })?
                else {
                    return Ok(None);
                };
                space
            } else {
                let default_space = crate::auth_home_pg::home_space_id(&user.id);
                let space_id = requested_space.unwrap_or(&default_space);
                match store.space_membership(space_id, &user.id) {
                    Some(true) => {}
                    // Memory mode still initializes the home on first use.
                    None if space_id == default_space => {}
                    _ => return Ok(None),
                }
                (space_id.to_owned(), false)
            };
            let (Ok(user_id), Ok(space_id)) = (
                rakazo_contracts::ids::Id::new(user.id.clone()),
                rakazo_contracts::ids::Id::new(space_id),
            ) else {
                return Ok(None);
            };
            Ok(Some(crate::auth_guard::ActorContext {
                actor: rakazo_contracts::ids::Actor {
                    user_id,
                    space_id,
                    email: user.email.clone(),
                    is_deployment_owner: false,
                },
                session_id: Some(session.id.clone()),
                space_paused: Some(space_paused),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            }))
        }
    })
}

const SESSION_STORAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

async fn session_storage_unavailable(pool: &PgPool) -> bool {
    // The auth store erases the database error type. Probe the same pool without session data.
    match tokio::time::timeout(
        SESSION_STORAGE_PROBE_TIMEOUT,
        sqlx::query("SELECT 1").execute(pool),
    )
    .await
    {
        Ok(Ok(_)) => false,
        Ok(Err(error)) => database_unavailable(&error),
        Err(_) => true,
    }
}

pub(crate) fn database_unavailable(error: &sqlx::Error) -> bool {
    // PostgreSQL codes from the TypeScript outage classifier.
    matches!(
        error,
        sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
    ) || error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| {
            matches!(
                code.as_ref(),
                "25006"
                    | "53300"
                    | "57P01"
                    | "57P02"
                    | "57P03"
                    | "08000"
                    | "08001"
                    | "08003"
                    | "08004"
                    | "08006"
            )
        })
}

fn auth_lookup_failure(operation: &'static str, unavailable: bool) -> AuthGuardError {
    if unavailable {
        tracing::warn!(
            operation,
            failure_class = "storage_unavailable",
            "authentication lookup failed"
        );
        AuthGuardError::StorageUnavailable
    } else {
        tracing::error!(
            operation,
            failure_class = "internal",
            "authentication lookup failed"
        );
        AuthGuardError::Internal
    }
}

/// H1 served search: BTS thread-history scan behind the misc2 provider
/// seam. The Postgres arm runs the bounded scan on a blocking thread
/// (current-thread test runtimes fall back to no hits).
#[allow(clippy::too_many_arguments)]
fn build_router(
    state: AppState,
    // The fill procedures use the memory store in both modes.
    store: std::sync::Arc<crate::store::InMemoryStore>,
    bts_store: rpc_bts::BtsStore,
    bots2_store: crate::rpc_bots2::Bots2Store,
    guard: Option<ProductSessionGuard>,
    auth: Option<(
        crate::auth_routes::AuthStore,
        crate::auth_rate_limit::AuthRateLimits,
    )>,
    event_source: Option<std::sync::Arc<threads_stream::InMemoryEventSource>>,
    threads_state: threads_stream::ThreadsStreamState,
    public_state: public_api::PublicApiState,
) -> Router {
    let supervisor: std::sync::Arc<dyn crate::rpc_computer2::ComputerSupervisor> =
        match crate::rpc_computer2::HttpComputerSupervisor::from_env() {
            Some(supervisor) => std::sync::Arc::new(supervisor),
            None => std::sync::Arc::new(crate::rpc_computer2::FakeSupervisor::new()),
        };
    let product_mail_pool = match &bts_store { rpc_bts::BtsStore::Postgres(p) => Some(p.pool().clone()), _ => None };
    // BIL-9: billing built once in the PG branch (U1/U2 stop the start).
    let billing_pg = product_mail_pool.as_ref().map(|pool| crate::billing_pg::provider::build_from_process(
        pool.clone(), crate::browser_egress_routes::web_origin_from_env(), guard.as_ref().map(|g| g.resolver())));
    let account_auth = auth.as_ref().map(|(store, _)| store.clone()); let mcp_limits = auth.as_ref().map(|(_, limits)| limits.clone());
    let (auth_store, auth_router) = match auth {
        Some((store, limits)) => {
            let router = crate::auth_routes::auth_router_with_limits_and_production_deletion(store.clone(), limits, state.pool.clone(), supervisor.clone(), &billing_pg);
            (store, router)
        }
        None => {
            let store = crate::auth_routes::AuthStore::new_in_memory();
            let router = crate::auth_routes::auth_router(store.clone());
            (store, router)
        }
    }; let mcp_oauth = product_mail_pool.clone().and_then(|pool| crate::mcp_oauth::McpOAuth::from_process(pool, &auth_store.base_url())); let mcp_limits = mcp_limits.unwrap_or_else(|| crate::auth_rate_limit::AuthRateLimits::from_process(&auth_store).expect("sign-in rate limits"));
    let bots2_router = crate::rpc_bots2::router_with_auth(bots2_store, auth_store.clone());
    let bts_router = rpc_bts::router_with_state(rpc_bts::BtsState {
        store: bts_store.clone(),
        event_source,
    });
    // meetings.ask reads transcripts from the same store as the meetings router.
    let meetings_store = std::sync::Arc::new(crate::rpc_meetings2::Meetings2Store::new_seeded());
    let fill_store = crate::rpc_registry_fill::FillStore::new().with_meetings_store(meetings_store.clone());
    let fill_router = crate::rpc_registry_fill::router_with_store_and_auth_pg(store.clone(), std::sync::Arc::new(fill_store), std::sync::Arc::new(auth_store.clone()), state.pool.is_none(), state.pool.is_none(), state.pool.is_none());
    // Routines use the same actor and bot store as conversations.
    let rrsm_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(pg_store) => {
            let pool = pg_store.pool().clone();
            let mut routine_repo = rakazo_db::RoutineRepository::new(pool.clone());
            if let Some(ring) = rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
                routine_repo = routine_repo.with_keyring(std::sync::Arc::new(ring));
            }
            let store = std::sync::Arc::new(
                crate::rpc_rrsm::RrsmStore::new_seeded().with_pg(routine_repo, pg_store.clone()),
            );
            crate::rpc_rrsm::router_with_store_without_saved_models(store)
        }
        rpc_bts::BtsStore::Memory(memory) => {
            crate::rpc_rrsm::router_with_store(std::sync::Arc::new(
                crate::rpc_rrsm::RrsmStore::new_seeded().with_memory(memory.clone()),
            ))
        }
    };
    let threads_store = crate::rpc_threads2::Threads2Store::new();
    let threads_store = match &bts_store {
        rpc_bts::BtsStore::Postgres(pg_store) => threads_store.with_pg(pg_store.clone()),
        rpc_bts::BtsStore::Memory(_) => threads_store.with_memory(store),
    };
    // Account preferences and billing share the spending-window timezone.
    let billing_store = std::sync::Arc::new(crate::rpc_billing2::Billing2Store::new_seeded());
    let account_store = crate::rpc_account::AccountStore::new_seeded()
        .with_billing_timezones(billing_store.clone());
    let account_store = match account_auth {
        Some(auth) => account_store.with_api_key_auth(auth),
        None => account_store,
    };
    let computer_router = match &state.pool {
        Some(pool) => crate::rpc_computer2::router_pg(pool.clone(), supervisor.clone()),
        None => crate::rpc_computer2::router(),
    };
    let artifacts_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(pg_store) => crate::rpc_artifacts2::router_pg(pg_store.pool().clone()),
        rpc_bts::BtsStore::Memory(_) => crate::rpc_artifacts2::router(),
    };
    let subscribe_router = match &guard {
        Some(guard) => threads_stream::threads_subscribe_router_with_session(threads_state, guard.resolver()),
        None => threads_stream::threads_subscribe_router(threads_state),
    };
    let mcp_store = crate::rpc_mcp2::McpStore::new_seeded();
    let mcp_store = match &bts_store {
        rpc_bts::BtsStore::Memory(memory) => mcp_store.with_memory_assignments(memory.clone()),
        rpc_bts::BtsStore::Postgres(_) => mcp_store,
    };
    if let rpc_bts::BtsStore::Postgres(pg_store) = &bts_store && let Some(secret) = auth_store.secret() {
        crate::referral_mail::start_if_enabled(pg_store.pool().clone(), secret.clone());
        crate::product_mail::install(crate::product_mail::WelcomeMail::from_env(pg_store.pool().clone(), secret)); crate::local_computer_host::spawn_startup_clear(pg_store.pool().clone());
    }
    let misc_store = crate::rpc_misc2::Misc2Store::new_seeded();
    let misc_store = match bts_store {
        rpc_bts::BtsStore::Memory(memory) => misc_store.with_memory_space_policy(memory.clone())
            .with_thread_search(std::sync::Arc::new(move |actor, query| memory.search_thread_messages(actor, query))),
        rpc_bts::BtsStore::Postgres(pg) => misc_store.with_pg_thread_search(pg.clone()).with_pg_pool(pg.pool().clone()),
    };
    // ACC-1: capture the events pool before `state` moves into the main router; it mounts the call-events layers below.
    let events_pool = state.pool.clone(); let phone_state = crate::phone_call_http::PhoneCallPgState::from_pool(events_pool.clone());
    let live_devices = crate::device_connect::live_devices(state.paired_computers.clone());
    let (device_hub, paired_computers) = (state.device_hub.clone(), state.paired_computers.clone());
    let main = Router::new()
        .merge(health::router())
        .route("/rpc/{domain}/{procedure}", post(rpc::handle_rpc))
        .with_state(state.clone());
    let auth_router = crate::call_events::layer_auth(auth_router, &events_pool);
    let router = main
        .merge(subscribe_router)
        .merge(public_api::public_api_router(public_state))
        .merge(crate::bot_avatar_files::mount(state.pool.clone(), std::sync::Arc::new(auth_store.clone())))
        .merge(Router::new().nest("/api/auth", auth_router.merge(crate::mcp_oauth::auth_router(mcp_oauth.clone(), auth_store.clone(), mcp_limits))))
        .merge(crate::rpc_account::router_with_store(std::sync::Arc::new(
            account_store,
        )))
        .merge(crate::audit_export::mounted(&events_pool, &guard))
        .merge(crate::home_store_adapters::export_mounted(&events_pool, auth_store.clone(), match &guard { Some(guard) => guard.resolver(), None => crate::auth_guard::ActorResolver::none() }))
        .merge(crate::paired_devices::mounted(&events_pool, &guard, live_devices.clone()))
        .merge(crate::device_connect::mounted_env(&events_pool, &device_hub))
        .merge(crate::browser_egress_routes::mounted(&events_pool, &guard, &paired_computers))
        .merge(rrsm_router)
        .merge(crate::rpc_memory2::router())
        .merge(match &product_mail_pool { Some(pool) => crate::rpc_mcp2::router_with_store_without_connections(std::sync::Arc::new(mcp_store)).merge(crate::rpc_connections_pg::router(pool.clone(), auth_store.secret(), crate::browser_egress_routes::web_origin_from_env())), None => crate::rpc_mcp2::router_with_store(std::sync::Arc::new(mcp_store)) })
        .merge(crate::rpc_thread_reads_pg::mount(state.pool.clone(), std::sync::Arc::new(threads_store)))
        .merge(crate::rpc_thread_runs_pg::mount(state.pool.clone(), supervisor.clone()))
        .merge(crate::rpc_thread_answers_pg::mount(state.pool.clone(), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new))).merge(crate::screen_target::mount(state.pool.clone())).merge(crate::rpc_reactions_pg::mount(state.pool.clone(), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new))).merge(crate::bot_webhooks::router(state.pool.clone(), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new))).merge(crate::rpc_updater_pg::mount(state.pool.clone())).merge(crate::local_computer_host::mount(state.pool.clone()))
        .merge(computer_router)
        .merge(match &product_mail_pool { Some(pool) => crate::rpc_orgs_pg::router(crate::rpc_orgs_pg::OrgsPgState::new(pool.clone(), crate::browser_egress_routes::web_origin_from_env(), crate::auth_routes::AuthMailQueue::current(), auth_store.secret().unwrap_or_default(), auth_store.email_enabled()).with_supervisor(supervisor.clone())), None => crate::rpc_orgs::router() })
        .merge(match &product_mail_pool { Some(_) => crate::rpc_models2::router_with_store_without_saved_paths(std::sync::Arc::new(crate::rpc_models2::Models2Store::new_seeded())), None => crate::rpc_models2::router() }).merge(crate::rpc_models_pg::mount(product_mail_pool.clone()))
        .merge(crate::messaging_installations_pg::messaging_router(&events_pool))
        .merge(crate::messaging_webhooks::router(state.pool.clone(), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new), Some(supervisor.clone())))
        .merge(match &product_mail_pool { Some(pool) => crate::rpc_pages_pg::router(pool.clone(), auth_store.secret(), crate::browser_egress_routes::web_origin_from_env()), None => crate::rpc_pages2::router() })
        .merge(crate::rpc_misc2::router_with_store(std::sync::Arc::new(
            misc_store,
        )))
        .merge(crate::rpc_skills2::router())
        .merge(crate::rpc_meetings2::router_with_store(meetings_store))
        .merge(match &state.pool { Some(pool) => crate::rpc_mail2::router_pg(pool.clone()), None => crate::rpc_mail2::router() }) .merge(crate::email_inbound::mounted(state.pool.clone()))
        .merge(crate::rpc_routines2::router())
        .merge(crate::rpc_groups_pg::mount(state.pool.clone(), supervisor.clone(), std::sync::Arc::new(rakazo_db::secrets::SecretStore::from_process_env().unwrap_or_else(|_| rakazo_db::secrets::SecretStore::with_key(String::new()))), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new)))
        .merge(match &product_mail_pool { Some(_) => crate::rpc_voice2::router_with_phone_pg(crate::rpc_phone_calls_pg::router(phone_state.clone())), None => crate::rpc_voice2::router() })
        .merge(artifacts_router)
        .merge(crate::billing_pg::merge_guarded(Router::new(), &billing_pg))
        .merge(crate::rpc_billing2::router_for_mode(billing_store, billing_pg.is_some()))
        .merge(crate::monitoring::router(
            crate::monitoring::MonitorState::from_env_with_auth(auth_store.clone()),
        ))
        .merge(crate::csp_report::router())
        .merge(crate::app_association::router(
            crate::app_association::AppAssociation::from_env(),
        ))
        .merge(crate::dev_emails::mounted_from_env())
        .merge(crate::product_mail::routes_from(product_mail_pool.clone(), auth_store.secret()))
        .merge(bts_router)
        .merge(bots2_router)
        .merge(fill_router).merge(crate::rpc_providers_pg::mount(state.pool.clone(), std::sync::Arc::new(auth_store.clone()), std::sync::Arc::new(rakazo_db::secrets::SecretStore::from_process_env().unwrap_or_else(|_| rakazo_db::secrets::SecretStore::with_key(String::new()))), rakazo_auth::content_rows::ContentKeyRing::from_process_env().map(std::sync::Arc::new)));
    // ACC-1: call-events layers (after_call + account area), still
    // inside the session guard layered just below.
    let page_app_secret = auth_store.secret(); let router = crate::call_events::mount_events(router, &events_pool, auth_store, live_devices);
    // Layer once after all mounts so new routes require an actor by default.
    let router = match guard {
        Some(guard) => router.route_layer(middleware::from_fn_with_state(
            guard,
            require_product_session,
        )),
        None => router,
    };
    // BIL-9: webhook + return sit outside the guard (U3).
    let router = crate::billing_pg::merge_public(router.merge(crate::mcp_oauth::metadata_router(mcp_oauth)), &billing_pg).merge(match &product_mail_pool { Some(pool) => crate::pages_pg::app_routes::router(crate::pages_pg::PagesPgState::new(pool.clone(), page_app_secret, crate::browser_egress_routes::web_origin_from_env())), None => Router::new() }).merge(crate::phone_call_http::mounted(phone_state));
    router
        .layer(DefaultBodyLimit::max(MAX_RPC_REQUEST_BYTES))
        .layer(middleware::from_fn(request_id_and_tracing))
        .layer(middleware::from_fn(wrap_rpc_error_envelope))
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
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("<unmatched>")
        .to_owned();
    let mut response = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(%method, %path, status = response.status().as_u16(), request_id = %request_id, "request");
    response
}

/// TS `DATABASE_RETRY_AFTER_SECONDS` (`rpc-errors.ts`): a 503 from a
/// database outage asks the client to retry soon (mobile reads the
/// `Retry-After` header off every error, `api.ts` `httpError`).
const DATABASE_RETRY_AFTER_SECONDS: &str = "5";

pub(crate) fn set_database_retry_after(headers: &mut HeaderMap) {
    headers
        .entry(RETRY_AFTER)
        .or_insert(HeaderValue::from_static(DATABASE_RETRY_AFTER_SECONDS));
}

/// True when a client-visible message embeds serde/parse detail instead
/// of TS's generic validation text (wave7 F5). Replace it with
/// [`crate::rpc::VALIDATION_FAILED_MESSAGE`].
fn is_validation_leak(message: &str) -> bool {
    message.starts_with("Input validation failed:")
        || message.starts_with("Request body is not valid JSON:")
        || message.contains(" input is invalid:")
}

/// Aligns a bare or already-wrapped error object with the TS wire rules:
/// generic validation message, and `status` equal to the HTTP status
/// actually answered (web reads the body status, mobile the HTTP one).
/// Returns whether anything changed.
fn normalize_error_object(
    obj: &mut Map<String, Value>,
    http_status: u16,
    procedure: Option<&str>,
) -> bool {
    let mut changed = false;
    let message = obj.get("message").and_then(Value::as_str);
    let redact = message.is_some_and(is_validation_leak);
    if (redact || message == Some(rpc::VALIDATION_FAILED_MESSAGE))
        && let Some(procedure) = procedure
    {
        tracing::warn!(rpc_procedure = procedure, "RPC input validation failed");
    }
    if redact {
        obj.insert(
            "message".to_owned(),
            Value::String(crate::rpc::VALIDATION_FAILED_MESSAGE.to_owned()),
        );
        changed = true;
    }
    if obj.get("status") != Some(&json!(http_status)) {
        obj.insert("status".to_owned(), json!(http_status));
        changed = true;
    }
    changed
}

/// Normalize RPC errors at the served boundary while preserving error data
/// and passing successful and streaming responses through.
async fn wrap_rpc_error_envelope(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let matched_path = req.extensions().get::<MatchedPath>().cloned();
    let procedure = matched_path
        .as_ref()
        .and_then(|path| path.as_str().strip_prefix("/rpc/"));
    let response = next.run(req).await;
    if !path.starts_with("/rpc/")
        || !(response.status().is_client_error() || response.status().is_server_error())
    {
        return response;
    }
    let status = response.status();
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_RPC_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            tracing::warn!("rpc error body unreadable");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"json": {"code": "INTERNAL_SERVER_ERROR", "message": "Internal Server Error", "status": 500}})),
            )
                .into_response();
        }
    };
    if status == StatusCode::SERVICE_UNAVAILABLE {
        set_database_retry_after(&mut parts.headers);
    }
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    let rebuilt: Option<Value> = match &parsed {
        Some(Value::Object(obj)) if obj.contains_key("code") => {
            let mut inner = obj.clone();
            normalize_error_object(&mut inner, status.as_u16(), procedure);
            if !inner.contains_key("message") {
                inner.insert(
                    "message".to_owned(),
                    Value::String(
                        StatusCode::from_u16(status.as_u16())
                            .ok()
                            .and_then(|s| s.canonical_reason())
                            .unwrap_or("Error")
                            .to_owned(),
                    ),
                );
            }
            Some(json!({ "json": inner }))
        }
        Some(Value::Object(obj)) => match obj.get("json").and_then(Value::as_object).cloned() {
            Some(mut inner) if inner.contains_key("code") => {
                if normalize_error_object(&mut inner, status.as_u16(), procedure) {
                    let mut outer = obj.clone();
                    outer.insert("json".to_owned(), Value::Object(inner));
                    Some(Value::Object(outer))
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    };
    let synthesized: Option<Value> = if rebuilt.is_none() && parsed.is_none_or(|v| !v.is_object()) {
        // Axum's empty-body 404/405 for unmatched /rpc/* paths (3+-segment
        // procedures no static router owns) gets the typed envelope the
        // generic dispatcher already answers for 2-segment paths.
        match status {
            StatusCode::NOT_FOUND => Some(json!({"json": {
                "code": "NOT_FOUND",
                "message": format!("Procedure {} not found", path.trim_start_matches("/rpc/")),
                "status": 404,
            }})),
            StatusCode::METHOD_NOT_ALLOWED => Some(json!({"json": {
                "code": "METHOD_NOT_SUPPORTED",
                "message": "Method not allowed",
                "status": 405,
            }})),
            _ => None,
        }
    } else {
        None
    };
    match rebuilt.or(synthesized) {
        Some(value) => {
            let body = serde_json::to_vec(&value).expect("envelope serializes");
            parts.headers.remove(CONTENT_LENGTH);
            parts
                .headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            Response::from_parts(parts, Body::from(body))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

#[cfg(test)]
mod tests;
