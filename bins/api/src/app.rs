//! TS sources: ~/projects/rakazo/apps/api/src/app.ts (`createApp` wiring:
//! request logging, body limits) and http/rpc-route.ts (the `/rpc/*` mount).
//! This wave wires only `/health`, `/ready` and `/rpc/<domain>/<procedure>`.
//! TODO(wave-5+): auth routes, webhooks and the remaining raw HTTP routes
//! from `app.ts` mount here as their subsystems land.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    Json, Router,
    body::Body,
    extract::DefaultBodyLimit,
    http::{
        Request, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER},
    },
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Map, Value, json};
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
/// twins over the state's pool via [`selected_pg_stores`]. When
/// selected, [`live_router`] serves auth sessions (incl. OTP/reset/
/// passkey persistence), bots/threads, the bots2 archive/import/
/// template class, and subscribe resolution from Postgres
/// (`rpc_bts::BtsStore::Postgres`, `rpc_bots2::Bots2Store::Postgres`,
/// the PG-delegating `AuthStore`); bots update/remove/reorder,
/// spaces.*, and the `bots.setComputer` mode-switch have full PG
/// twins — never a silent split-brain for create/list/send.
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

/// [`router`] plus the bots/threads/spaces procedures (`rpc_bts`) over a
/// caller-owned store. Pass `Some(guard)` to mount the `signedIn` auth
/// guard over those routes; `None` keeps the legacy unguarded behavior
/// (`bots.list` fixture fallback, typed 401 elsewhere — see `rpc_bts`).
pub fn router_with_bts(
    state: AppState,
    store: std::sync::Arc<crate::store::InMemoryStore>,
    guard: Option<crate::auth_guard::SignedInGuard>,
) -> Router {
    build_router(
        state,
        store.clone(),
        rpc_bts::BtsStore::Memory(store.clone()),
        crate::rpc_bots2::Bots2Store::Memory(store),
        guard,
        crate::auth_routes::AuthStore::new_in_memory(),
        None,
        threads_stream::ThreadsStreamState::new(std::sync::Arc::new(
            threads_stream::InMemoryEventSource::new(),
        )),
        public_api::PublicApiState::empty(),
    )
}

/// The router the served binary mounts (`main.rs`): one shared auth
/// store, one shared bots/threads/spaces store, and one shared thread
/// event source behind the `signedIn` guard, so a session issued by
/// sign-up/sign-in actually authorizes RPC (`bots.create`,
/// `threads.send`) and `threads.send` publishes the
/// `thread.message.created` event `threads.subscribe` replays — the
/// TS single-database wiring (`http/rpc-route.ts` builds the actor
/// from the same session store the auth routes issue).
pub fn live_router(state: AppState) -> Router {
    // H1: memory-mode appends derive search tokens when a content keyring
    // is configured (PG mode seals through `PgStore`'s own ring).
    let store = match rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
        Some(ring) => std::sync::Arc::new(crate::store::InMemoryStore::with_content_ring(
            std::sync::Arc::new(ring),
        )),
        None => std::sync::Arc::new(crate::store::InMemoryStore::new()),
    };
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
    let guard = crate::auth_guard::SignedInGuard::new(session_actor_resolver_with_pg(
        auth_store.clone(),
        store.clone(),
        pg.clone(),
    ));
    let resolver_store = store.clone();
    let pg_resolver = pg.clone();
    // H8: the subscribe replay source follows the selected store — PG
    // events + LISTEN wakeups in Postgres mode, the in-memory log else.
    let event_source_dyn: std::sync::Arc<dyn crate::threads_stream::EventSource> =
        match &pg {
            Some(_) => {
                let pool =
                    state.pool.clone().expect("Postgres selection implies a pool");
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
    threads_state.resolve_thread = std::sync::Arc::new(move |target| {
        let store = resolver_store.clone();
        let pg = pg_resolver.clone();
        Box::pin(async move {
            let resolved = match &pg {
                Some((pg_store, _)) => pg_store
                    .resolve_subscribe_thread(
                        target.bot_id.as_deref(),
                        target.group_id.as_deref(),
                        target.thread_id.as_deref(),
                    )
                    .await
                    .ok()
                    .flatten(),
                None => store.resolve_subscribe_thread(
                    target.bot_id.as_deref(),
                    target.group_id.as_deref(),
                    target.thread_id.as_deref(),
                ),
            };
            let (thread_id, bot_id, space_id) = resolved?;
            Some(threads_stream::ResolvedThread {
                thread_id,
                bot_id,
                space_id,
            })
        })
    });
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
    build_router(
        state,
        store,
        bts_store,
        bots2_store,
        Some(guard),
        auth_store,
        Some(event_source),
        threads_state,
        public_state,
    )
}

/// The live actor resolver: presented session cookie/bearer -> user
/// (the shared `AuthStore`, signature-checked against its secret),
/// space from `x-rakazo-space-id` or the user's deterministic default
/// space, refused when the named space exists and the user is not a
/// member (TS `actorFromMembership`: a membership miss is "no actor").
fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Seed real state for the `/api/v1` lifecycle (CLI login -> task):
/// `RAKAZO_SEED_API_KEY` (plaintext `rkz_...`, hashed at seed) for
/// `RAKAZO_SEED_USER_ID` (default `user_1`) /
/// `RAKAZO_SEED_USER_EMAIL` (default `owner@example.com`). In memory
/// mode also seeds space `space_<user>` ("Home") with a "Chief" bot
/// into the shared store, so `GET /models` and task
/// creation work on a bare binary. In postgres mode the user/key seed
/// is the same; create the bot through the signed-in RPCs after
/// sign-up (`bots.create` in the default space) — it then appears in
/// `/models` through the PG store. No seed env, no seeded state (the
/// previous empty-store behavior for key auth).
fn seed_public_api_from_env(
    public: &public_api::PublicApiState,
    store: &std::sync::Arc<crate::store::InMemoryStore>,
    pg_mode: bool,
) {
    let Some(key) = env_nonempty("RAKAZO_SEED_API_KEY") else {
        return;
    };
    let user_id = env_nonempty("RAKAZO_SEED_USER_ID").unwrap_or_else(|| "user_1".to_owned());
    let email =
        env_nonempty("RAKAZO_SEED_USER_EMAIL").unwrap_or_else(|| "owner@example.com".to_owned());
    public.blocking_add_user(public_api::SeedUser {
        user_id: user_id.clone(),
        email: email.clone(),
        deactivated: false,
    });
    public.seed_api_key_plaintext_sync("key_seed_1", &user_id, "seed", &key);
    if pg_mode {
        // PG bots read through PgStore (default space, above); the
        // seeded core bot keeps `/models` + task creation working for
        // the seeded key before any signed-in `bots.create`, and wins
        // the merge by id once the PG bot exists under the same id.
        public.blocking_add_bot(public_api::SeedBot {
            id: "bot_chief".to_owned(),
            name: "Chief".to_owned(),
            space_id: format!("space_{user_id}"),
            space_name: "Home".to_owned(),
            space_paused: false,
            owner_user_id: user_id.clone(),
        });
        tracing::info!(
            user_id = %user_id,
            "seeded public API key from RAKAZO_SEED_API_KEY (postgres mode: create its bot via signed-in bots.create after sign-up)"
        );
        return;
    }
    let space_id = format!("space_{user_id}");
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
                name: "Chief".to_owned(),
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

/// [`session_actor_resolver`] with the Postgres twins installed: when
/// `pg` is `Some`, session resolution still goes through `auth` (which
/// delegates to its PG backend when one is installed — see
/// `AuthStore::with_pg_backend`) and space membership reads
/// `PgStore::space_membership` over `spaces`/`space_members`;
/// otherwise both reads stay in-memory.
pub fn session_actor_resolver_with_pg(
    auth: crate::auth_routes::AuthStore,
    store: std::sync::Arc<crate::store::InMemoryStore>,
    pg: Option<(
        std::sync::Arc<crate::store_pg::PgStore>,
        std::sync::Arc<crate::auth_store_pg::PgAuthStore>,
    )>,
) -> crate::auth_guard::ActorResolver {
    crate::auth_guard::ActorResolver::from_fn(move |shape| {
        let auth = auth.clone();
        let store = store.clone();
        let pg = pg.clone();
        async move {
            let secret = auth.secret();
            let Some(raw) = shape.presented_raw_token(secret.as_deref()) else {
                return Ok(None);
            };
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let resolved = auth
                .resolve_session_token(&raw, now_unix)
                .await
                .map_err(|e| crate::auth_guard::AuthGuardError::Internal(e.message.clone()))?;
            let Some((user, session)) = resolved else {
                return Ok(None);
            };
            let space_id = shape
                .space_id_header
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("space_{}", user.id));
            let refused = match &pg {
                Some((pg_store, _)) => match pg_store.space_membership(&space_id, &user.id).await {
                    Ok(membership) => membership == Some(false),
                    Err(err) => {
                        return Err(crate::auth_guard::AuthGuardError::Internal(err.to_string()));
                    }
                },
                None => store.space_membership(&space_id, &user.id) == Some(false),
            };
            if refused {
                return Ok(None);
            }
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
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            }))
        }
    })
}

/// H1 served search: BTS thread-history scan behind the misc2 provider
/// seam. The Postgres arm runs the bounded scan on a blocking thread
/// (current-thread test runtimes fall back to no hits).
fn thread_search_provider(
    store: &crate::rpc_bts::BtsStore,
) -> crate::rpc_misc2::ThreadSearchProvider {
    match store {
        crate::rpc_bts::BtsStore::Memory(memory) => {
            let memory = memory.clone();
            std::sync::Arc::new(move |actor, query| memory.search_thread_messages(actor, query))
        }
        crate::rpc_bts::BtsStore::Postgres(pg) => {
            let pg = pg.clone();
            std::sync::Arc::new(move |actor, query| {
                let flavor = tokio::runtime::Handle::try_current()
                    .map(|h| h.runtime_flavor())
                    .ok();
                if flavor != Some(tokio::runtime::RuntimeFlavor::MultiThread) {
                    return Vec::new();
                }
                let actor = actor.clone();
                let query = query.to_string();
                let handle = tokio::runtime::Handle::current();
                let pg = pg.clone();
                tokio::task::block_in_place(|| {
                    handle.block_on(async move {
                        pg.search_thread_messages(&actor, &query)
                            .await
                            .unwrap_or_default()
                    })
                })
            })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_router(
    state: AppState,
    // Memory store for the registry-fill procedures; the bots2 and
    // bots/threads/spaces procedures run over `bots2_store` /
    // `bts_store` instead.
    store: std::sync::Arc<crate::store::InMemoryStore>,
    bts_store: rpc_bts::BtsStore,
    bots2_store: crate::rpc_bots2::Bots2Store,
    guard: Option<crate::auth_guard::SignedInGuard>,
    auth_store: crate::auth_routes::AuthStore,
    event_source: Option<std::sync::Arc<threads_stream::InMemoryEventSource>>,
    threads_state: threads_stream::ThreadsStreamState,
    public_state: public_api::PublicApiState,
) -> Router {
    let bots2_router = match (&bots2_store, &guard) {
        (crate::rpc_bots2::Bots2Store::Postgres(pg_bots2), Some(guard)) => {
            crate::rpc_bots2::router_with_guard_pg(
                pg_bots2.clone(),
                guard.clone(),
                auth_store.clone(),
            )
        }
        (crate::rpc_bots2::Bots2Store::Postgres(pg_bots2), None) => {
            crate::rpc_bots2::router_pg(pg_bots2.clone())
        }
        (crate::rpc_bots2::Bots2Store::Memory(_), Some(guard)) => {
            crate::rpc_bots2::router_with_guard(store.clone(), guard.clone(), auth_store.clone())
        }
        (crate::rpc_bots2::Bots2Store::Memory(_), None) => crate::rpc_bots2::router(store.clone()),
    };
    // One meetings store shared with the fill router so `meetings.ask`
    // reads transcripts the meetings router wrote.
    let meetings_store = std::sync::Arc::new(crate::rpc_meetings2::Meetings2Store::new_seeded());
    let fill_router = match &guard {
        Some(guard) => crate::rpc_registry_fill::router_with_guard_and_store_and_auth(
            store.clone(),
            std::sync::Arc::new(
                crate::rpc_registry_fill::FillStore::new()
                    .with_meetings_store(std::sync::Arc::clone(&meetings_store)),
            ),
            guard.clone(),
            std::sync::Arc::new(auth_store.clone()),
        ),
        None => crate::rpc_registry_fill::router_with_store(
            store.clone(),
            std::sync::Arc::new(
                crate::rpc_registry_fill::FillStore::new()
                    .with_meetings_store(std::sync::Arc::clone(&meetings_store)),
            ),
        ),
    };
    let bts_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(pg_store) => match (&guard, &event_source) {
            (Some(guard), Some(source)) => rpc_bts::router_with_guard_and_events_pg(
                pg_store.clone(),
                guard.clone(),
                source.clone(),
            ),
            (Some(guard), None) => rpc_bts::router_with_guard_pg(pg_store.clone(), guard.clone()),
            (None, _) => rpc_bts::router_pg(pg_store.clone()),
        },
        rpc_bts::BtsStore::Memory(_) => match (&guard, &event_source) {
            (Some(guard), Some(source)) => {
                rpc_bts::router_with_guard_and_events(store.clone(), guard.clone(), source.clone())
            }
            (Some(guard), None) => rpc_bts::router_with_guard(store.clone(), guard.clone()),
            (None, _) => rpc_bts::router(store.clone()),
        },
    };
    // The subscribe router carries its own state, so merge only after both
    // routers are fully built (Router<()>), then layer the shared middleware.
    // One shared billing store: account preference writes feed its
    // spending-window timezone (review M4).
    // Routines: Postgres-backed under the signed-in actor when the PG store
    // is selected (H7 slice 1); the seeded memory fixtures otherwise.
    let rrsm_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(_) => {
            let pool = state
                .pool
                .clone()
                .expect("Postgres bts store implies a pool");
            let mut routine_repo = rakazo_db::RoutineRepository::new(pool.clone());
            if let Some(ring) = rakazo_auth::content_rows::ContentKeyRing::from_process_env() {
                routine_repo = routine_repo.with_keyring(std::sync::Arc::new(ring));
            }
            let store = std::sync::Arc::new(crate::rpc_rrsm::RrsmStore::new_seeded().with_pg(
                routine_repo,
                std::sync::Arc::new(rakazo_db::PgJobQueue::new(pool)),
            ));
            match &guard {
                Some(guard) => crate::rpc_rrsm::router_with_guard(store, guard.clone()),
                None => crate::rpc_rrsm::router_with_store(store),
            }
        }
        rpc_bts::BtsStore::Memory(_) => crate::rpc_rrsm::router(),
    };
    // Threads2 pins (H8): Postgres-backed when the PG store is selected.
    let threads2_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(pg_store) => {
            let store = std::sync::Arc::new(
                crate::rpc_threads2::Threads2Store::new().with_pg(pg_store.clone()),
            );
            match &guard {
                Some(guard) => crate::rpc_threads2::router_with_guard(store, guard.clone()),
                None => crate::rpc_threads2::router(store),
            }
        }
        rpc_bts::BtsStore::Memory(_) => crate::rpc_threads2::router(std::sync::Arc::new(
            crate::rpc_threads2::Threads2Store::new(),
        )),
    };
    let billing_store = std::sync::Arc::new(crate::rpc_billing2::Billing2Store::new_seeded());
    let account_store = std::sync::Arc::new(
        crate::rpc_account::AccountStore::new_seeded()
            .with_billing_timezones(std::sync::Arc::clone(&billing_store)),
    );
    // API keys (H9a): one Postgres store behind account issuance and
    // public verification when the PG store is selected.
    let account_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(_) => {
            let pool = state
                .pool
                .clone()
                .expect("Postgres bts store implies a pool");
            let store = std::sync::Arc::new(
                crate::rpc_account::AccountStore::new_seeded()
                    .with_billing_timezones(std::sync::Arc::clone(&billing_store))
                    .with_pg_keys(rakazo_db::ApiKeyRepository::new(pool)),
            );
            match &guard {
                Some(guard) => crate::rpc_account::router_with_guard(store, guard.clone()),
                None => crate::rpc_account::router_with_store(store),
            }
        }
        rpc_bts::BtsStore::Memory(_) => crate::rpc_account::router_with_store(account_store),
    };
    // H13: Postgres mode serves computers from PgComputerStore
    // (reserved rows + control leases + computer_runs); memory mode
    // keeps the seeded store.
    let computer_router = match (&state.pool, &guard) {
        (Some(pool), Some(guard)) => {
            let supervisor: std::sync::Arc<dyn crate::rpc_computer2::ComputerSupervisor> =
                match crate::rpc_computer2::HttpComputerSupervisor::from_env() {
                    Some(supervisor) => std::sync::Arc::new(supervisor),
                    None => std::sync::Arc::new(crate::rpc_computer2::FakeSupervisor::new()),
                };
            crate::rpc_computer2::router_with_guard_pg(pool.clone(), supervisor, guard.clone())
        }
        (Some(pool), None) => {
            let supervisor: std::sync::Arc<dyn crate::rpc_computer2::ComputerSupervisor> =
                match crate::rpc_computer2::HttpComputerSupervisor::from_env() {
                    Some(supervisor) => std::sync::Arc::new(supervisor),
                    None => std::sync::Arc::new(crate::rpc_computer2::FakeSupervisor::new()),
                };
            crate::rpc_computer2::router_pg(pool.clone(), supervisor)
        }
        (None, _) => crate::rpc_computer2::router(),
    };
    let artifacts_router = match &bts_store {
        rpc_bts::BtsStore::Postgres(_) => {
            let pool = state
                .pool
                .clone()
                .expect("Postgres bts store implies a pool");
            match &guard {
                Some(guard) => crate::rpc_artifacts2::router_with_guard_pg(pool, guard.clone()),
                None => crate::rpc_artifacts2::router_pg(pool),
            }
        }
        rpc_bts::BtsStore::Memory(_) => crate::rpc_artifacts2::router(),
    };
    let main = Router::new()
        .route("/health", get(health::health))
        .route("/ready", get(health::ready))
        .route("/rpc/{domain}/{procedure}", post(rpc::handle_rpc))
        .with_state(state);
    main.merge(threads_stream::threads_subscribe_router(threads_state))
        .merge(public_api::public_api_router(public_state))
        .merge(Router::new().nest("/api/auth", crate::auth_routes::auth_router(auth_store)))
        .merge(account_router)
        .merge(rrsm_router)
        .merge(crate::rpc_memory2::router())
        .merge(crate::rpc_mcp2::router())
        .merge(threads2_router)
        .merge(computer_router)
        .merge(crate::rpc_orgs::router())
        .merge(crate::rpc_models2::router())
        .merge(crate::rpc_messaging2::router())
        .merge(crate::rpc_pages2::router())
        .merge(crate::rpc_misc2::router_with_store(std::sync::Arc::new(
            crate::rpc_misc2::Misc2Store::new_seeded()
                .with_thread_search(thread_search_provider(&bts_store)),
        )))
        .merge(crate::rpc_skills2::router())
        .merge(crate::rpc_meetings2::router_with_store(meetings_store))
        .merge(crate::rpc_mail2::router())
        .merge(crate::rpc_routines2::router())
        .merge(crate::rpc_vault2::router())
        .merge(crate::rpc_voice2::router())
        .merge(artifacts_router)
        .merge(crate::rpc_billing2::router_with_store(billing_store))
        .merge(crate::monitoring::router(
            crate::monitoring::MonitorState::from_env(),
        ))
        .merge(bts_router)
        .merge(bots2_router)
        .merge(fill_router)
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
    let path = req.uri().path().to_string();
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

/// True when a client-visible message embeds serde/parse detail instead
/// of TS's generic validation text (wave7 F5). The detail is logged
/// server-side by the wrapper and replaced with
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
fn normalize_error_object(obj: &mut Map<String, Value>, http_status: u16, path: &str) -> bool {
    let mut changed = false;
    if let Some(message) = obj
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_owned)
        && is_validation_leak(&message)
    {
        tracing::warn!(rpc_path = %path, detail = %message, "rpc validation message normalized");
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

/// Wave7 F1/F4/F5 central normalization for the merged router: every
/// `/rpc/*` error answers `{"json": {code, message, status[, data]}}`
/// at its HTTP status — the shape the TS oRPC server emits
/// (`router.test.ts` error assertions, `client-build.ts` 426 body) and
/// both clients parse (web RPCLink, mobile `api.ts` `parsed.json`).
/// Domain modules still emit bare `{code, message, status}` bodies;
/// this outermost layer wraps them (preserving `data` and any extra
/// keys), normalizes validation messages, synthesizes the typed
/// `NOT_FOUND`/`METHOD_NOT_SUPPORTED` envelope for axum's empty
/// 404/405 on unmatched `/rpc/*` paths, and adds `Retry-After: 5` to
/// 503s. Non-RPC surfaces (`/api/auth/*`, `/api/v1/*`, monitoring,
/// health) and all success/streaming responses pass through untouched.
async fn wrap_rpc_error_envelope(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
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
        Err(err) => {
            tracing::warn!(rpc_path = %path, error = %err, "rpc error body unreadable");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"json": {"code": "INTERNAL_SERVER_ERROR", "message": "Internal Server Error", "status": 500}})),
            )
                .into_response();
        }
    };
    if status == StatusCode::SERVICE_UNAVAILABLE
        && !parts.headers.contains_key(RETRY_AFTER)
        && let Ok(value) = HeaderValue::from_str(DATABASE_RETRY_AFTER_SECONDS)
    {
        parts.headers.insert(RETRY_AFTER, value);
    }
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    let rebuilt: Option<Value> = match &parsed {
        Some(Value::Object(obj)) if obj.contains_key("code") => {
            let mut inner = obj.clone();
            normalize_error_object(&mut inner, status.as_u16(), &path);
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
                if normalize_error_object(&mut inner, status.as_u16(), &path) {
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

    /// Smoke of the served binary's wiring: a session issued by
    /// sign-up authorizes `bots.create`/`threads.send` through the
    /// shared stores, and the send's `thread.message.created` event
    /// is the subscribe stream's first replayed frame.
    #[tokio::test]
    async fn live_router_session_authorizes_bots_and_threads() {
        use futures_util::StreamExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, live_router(AppState::without_database()))
                .await
                .unwrap();
        });
        let base = format!("http://{addr}");
        let client = reqwest::Client::new();

        // Unauthenticated guarded procedure stays a typed 401.
        let denied = client
            .post(format!("{base}/rpc/bots/create"))
            .json(&serde_json::json!({"json": {"name": "Nope"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 401);

        // Sign-up issues the session the guard resolves (no secret
        // configured: raw legacy presentation).
        let signup = client
            .post(format!("{base}/api/auth/sign-up/email"))
            .json(&serde_json::json!({
                "email": "live@example.com", "password": "correct-horse-1", "name": "Live"
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(signup.status(), 200);
        let token = signup.json::<serde_json::Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let cookie = format!("better-auth.session_token={token}");

        // bots.create + list under the session cookie.
        let created = client
            .post(format!("{base}/rpc/bots/create"))
            .header("cookie", &cookie)
            .json(&serde_json::json!({"json": {"name": "LiveBot"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200, "bots.create must accept the session");
        let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
        assert_eq!(bot["name"], "LiveBot");
        let bot_id = bot["id"].as_str().unwrap().to_owned();

        let listed = client
            .post(format!("{base}/rpc/bots/list"))
            .header("cookie", &cookie)
            .json(&serde_json::json!({"json": {}}))
            .send()
            .await
            .unwrap();
        let names: Vec<String> = listed.json::<serde_json::Value>().await.unwrap()["json"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["name"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(names, vec!["LiveBot".to_owned()]);

        // threads.send under the same session, then subscribe replays it.
        let sent = client
            .post(format!("{base}/rpc/threads/send"))
            .header("cookie", &cookie)
            .json(&serde_json::json!({"json": {"botId": bot_id, "text": "hello live"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(sent.status(), 200, "threads.send must accept the session");

        let mut stream = client
            .post(format!("{base}/rpc/threads/subscribe"))
            .header("cookie", &cookie)
            .json(&serde_json::json!({"json": {"botId": bot_id, "cursor": -1}}))
            .send()
            .await
            .unwrap()
            .bytes_stream();
        let first = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
            .await
            .expect("first subscribe frame arrives")
            .expect("stream item")
            .expect("first subscribe frame bytes");
        let text = String::from_utf8_lossy(&first);
        assert!(
            text.contains("thread.message.created") && text.contains("hello live"),
            "first frame replays the send event: {text}"
        );
    }

    async fn call_get(router: Router, uri: &str) -> (StatusCode, axum::http::HeaderMap, Value) {
        use tower::ServiceExt;
        let resp = router
            .oneshot(
                axum::http::Request::builder()
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    #[tokio::test]
    async fn wrap_preserves_data_and_validates_message() {
        use axum::routing::get;
        let router = Router::new()
            .route(
                "/rpc/bare",
                get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({
                            "code": "FORBIDDEN",
                            "message": "voice.status input is invalid: missing field `botId`",
                            "status": 999,
                            "data": {"reason": "stale"},
                        })),
                    )
                }),
            )
            .layer(middleware::from_fn(wrap_rpc_error_envelope));
        let (status, _headers, body) = call_get(router, "/rpc/bare").await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        // Bare body wrapped, status aligned to HTTP, validation detail
        // replaced, `data` payload preserved (wave7 F1/F4/F5).
        assert_eq!(
            body,
            json!({"json": {"code": "FORBIDDEN", "message": "Input validation failed", "status": 403, "data": {"reason": "stale"}}})
        );
    }

    #[tokio::test]
    async fn wrap_synthesizes_not_found_and_retry_after() {
        use axum::routing::get;
        let router = Router::new()
            .route(
                "/rpc/down",
                get(|| async {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"code": "SERVICE_UNAVAILABLE", "message": "db down", "status": 503})),
                    )
                }),
            )
            .layer(middleware::from_fn(wrap_rpc_error_envelope));
        let (status, headers, body) = call_get(router.clone(), "/rpc/down").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["json"]["code"], "SERVICE_UNAVAILABLE");
        assert_eq!(
            headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok()),
            Some(DATABASE_RETRY_AFTER_SECONDS)
        );

        let (status, _headers, body) = call_get(router, "/rpc/nope/deep/path").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"json": {"code": "NOT_FOUND", "message": "Procedure nope/deep/path not found", "status": 404}})
        );
    }

    #[test]
    fn parse_store_kind_rejects_unknown_values() {
        assert_eq!(parse_store_kind(None), Ok(StoreKind::Memory));
        assert_eq!(parse_store_kind(Some("")), Ok(StoreKind::Memory));
        assert_eq!(parse_store_kind(Some("Memory")), Ok(StoreKind::Memory));
        assert_eq!(parse_store_kind(Some("POSTGRES")), Ok(StoreKind::Postgres));
        assert!(parse_store_kind(Some("sqlite")).is_err());
    }
}
