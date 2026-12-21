//! Bots / threads / spaces RPC procedures over the shared store
//! (`store.rs` in memory, `store_pg.rs` when `RAKAZO_STORE=postgres`
//! selects it — see [`BtsStore`]), ported from TS:
//! - `apps/api/src/routes/bots.ts` (+ `bot-details.ts` for `bots.get`):
//!   list / get / create / update / remove / reorder.
//! - `apps/api/src/routes/threads.ts`: messages (page) / send /
//!   markRead (capped at `min(displayedSeq, latestSeq)`) / markUnread.
//! - `apps/api/src/routes/spaces.ts` + contracts `spaces-rpc.ts`:
//!   list (SpaceNavigation) / create (Space) / get (store lookup; TS has
//!   no `spaces.get` procedure — see `store.rs`).
//!
//! Wire shapes are `rakazo-contracts` structs serialized into the oRPC
//! `{"json": ...}` envelope used by `rpc.rs`; errors reuse `rpc::RpcError`.
//! All procedures are `signedIn` in TS: mount with
//! [`router_with_guard`] so `auth_guard::signed_in_guard` resolves the
//! actor (inserted as an axum extension) before any handler runs.
//!
//! Fixture fallback: `bots.list` without an actor extension (the
//! unguarded legacy mount in `app.rs::router` before a resolver is
//! wired) answers the same two fixture bots `rpc.rs` serves, so the
//! pre-existing envelope test keeps its shape. Every other procedure
//! without an actor is a typed 401 here, and a hard 401 from the guard
//! when the guard is mounted. The generic `rpc.rs` dispatch still owns
//! `runs.list` and everything not listed above; these static routes win
//! for their paths.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use rakazo_contracts::{
    bots::{Bot, CreateBotInput, ReorderBotsInput, UpdateBotInput},
    bots_rpc::{BotsListOutput, OkOutput, RemoveBotInput, RemoveBotOutput},
    ids::{ComputerMode, ConversationMode, ReplyMode},
    spaces::{CreateSpaceInput, Space, SpaceIdInput, SpaceNavigation},
    threads::ThreadSendInput,
    threads_rpc::{MarkReadInput, MarkReadOutput, MarkUnreadInput, ThreadMessagesInput},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
    store::{InMemoryStore, StoreError},
    store_pg::{PgStore, PgStoreError},
};

/// Store backend for the bots/threads/spaces procedures: the in-memory
/// store (default) or its Postgres twin (`RAKAZO_STORE=postgres`
/// selection in `app.rs`). Every procedure here has a PG twin.
#[derive(Clone)]
pub enum BtsStore {
    Memory(Arc<InMemoryStore>),
    Postgres(Arc<PgStore>),
}

/// Axum state for the bots/threads/spaces router.
#[derive(Clone)]
pub struct BtsState {
    pub store: BtsStore,
    /// Live event source `threads.send` publishes
    /// `thread.message.created` into (TS `appendEventInTransaction` +
    /// `events.notify`); `None` on the legacy/test mounts.
    pub event_source: Option<Arc<crate::threads_stream::InMemoryEventSource>>,
}

/// Add one static-route procedure to `router` (path is the full
/// `/rpc/<domain>/<procedure>` path).
macro_rules! proc_route {
    ($router:ident, $state:ident, $path:literal, $handler:ident) => {
        $router = $router.route($path, post($handler));
    };
}

/// Router for the bots/threads/spaces procedures without the auth guard:
/// handlers see no actor extension, so `bots.list` serves fixtures and
/// everything else answers 401. Tests and scripted runs use this; the
/// served binary should use [`router_with_guard`] once a real resolver
/// is wired (`app.rs::router_with_bts`).
pub fn router(store: Arc<InMemoryStore>) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Memory(store),
            event_source: None,
        },
        None,
    )
}

/// Postgres-backend twin of [`router`] (unguarded).
pub fn router_pg(store: Arc<PgStore>) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Postgres(store),
            event_source: None,
        },
        None,
    )
}

/// Router with the `signedIn` guard layered over these procedures only
/// (health and the `rpc.rs` procedures keep their existing auth posture).
pub fn router_with_guard(store: Arc<InMemoryStore>, guard: SignedInGuard) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Memory(store),
            event_source: None,
        },
        Some(guard),
    )
}

/// Postgres-backend twin of [`router_with_guard`].
pub fn router_with_guard_pg(store: Arc<PgStore>, guard: SignedInGuard) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Postgres(store),
            event_source: None,
        },
        Some(guard),
    )
}

/// Guarded router whose `threads.send` also publishes the
/// `thread.message.created` product event subscribers replay (the
/// served binary's mount; see `app::live_router`).
pub fn router_with_guard_and_events(
    store: Arc<InMemoryStore>,
    guard: SignedInGuard,
    event_source: Arc<crate::threads_stream::InMemoryEventSource>,
) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Memory(store),
            event_source: Some(event_source),
        },
        Some(guard),
    )
}

/// Postgres-backend twin of [`router_with_guard_and_events`] (the
/// served binary's PG mount; see `app::live_router`).
pub fn router_with_guard_and_events_pg(
    store: Arc<PgStore>,
    guard: SignedInGuard,
    event_source: Arc<crate::threads_stream::InMemoryEventSource>,
) -> Router {
    build_router(
        BtsState {
            store: BtsStore::Postgres(store),
            event_source: Some(event_source),
        },
        Some(guard),
    )
}

/// Mount routes with the shared event source under the app-wide guard.
pub(crate) fn router_with_state(state: BtsState) -> Router {
    build_router(state, None)
}

fn build_router(state: BtsState, guard: Option<SignedInGuard>) -> Router {
    let mut router = Router::new();
    proc_route!(router, state, "/rpc/bots/list", bots_list);
    proc_route!(router, state, "/rpc/bots/get", bots_get);
    proc_route!(router, state, "/rpc/bots/create", bots_create);
    proc_route!(router, state, "/rpc/bots/update", bots_update);
    proc_route!(router, state, "/rpc/bots/remove", bots_remove);
    // Assignment shorthand "delete" for the TS `bots.remove` procedure.
    proc_route!(router, state, "/rpc/bots/delete", bots_remove);
    proc_route!(router, state, "/rpc/bots/reorder", bots_reorder);
    proc_route!(router, state, "/rpc/threads/messages", threads_messages);
    proc_route!(router, state, "/rpc/threads/send", threads_send);
    proc_route!(router, state, "/rpc/threads/markRead", threads_mark_read);
    proc_route!(
        router,
        state,
        "/rpc/threads/markUnread",
        threads_mark_unread
    );
    proc_route!(router, state, "/rpc/spaces/list", spaces_list);
    proc_route!(router, state, "/rpc/spaces/get", spaces_get);
    proc_route!(router, state, "/rpc/spaces/create", spaces_create);
    let router = router.with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.clone())
        .ok_or_else(unauthorized)
}

fn store_error(err: StoreError) -> RpcError {
    match err {
        StoreError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Not found".into(),
            status: 404,
        },
        StoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        StoreError::BadRequest(message) => RpcError::bad_request(message),
        StoreError::Forbidden(message) => RpcError::forbidden(message),
        StoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
    }
}

/// Postgres-twin error mapping (same wire codes as [`store_error`];
/// raw database detail stays server-side behind the generic 500).
fn pg_error(err: PgStoreError) -> RpcError {
    match err {
        PgStoreError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Not found".into(),
            status: 404,
        },
        PgStoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        PgStoreError::BadRequest(message) => RpcError::bad_request(message),
        PgStoreError::Forbidden(message) => RpcError::forbidden(message),
        PgStoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
        PgStoreError::Db(detail) => {
            tracing::warn!(error = %detail, "postgres store error");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
    }
}

/// Unwrap the oRPC `{"json": ...}` request envelope (bare JSON and empty
/// bodies accepted, mirroring `rpc::handle_rpc`).
fn envelope_input(body: &Bytes) -> Result<Value, RpcError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice::<Value>(body)
        .map(|value| value.get("json").cloned().unwrap_or(value))
        .map_err(|err| RpcError::bad_request(format!("Request body is not valid JSON: {err}")))
}

fn parse<T: DeserializeOwned>(body: &Bytes, procedure: &str) -> Result<T, RpcError> {
    let input = envelope_input(body)?;
    serde_json::from_value(input)
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn respond<T: serde::Serialize>(output: T) -> Result<Response, RpcError> {
    let value = serde_json::to_value(output)
        .map_err(|err| RpcError::bad_request(format!("output is not serializable: {err}")))?;
    Ok(Json(json!({ "json": value })).into_response())
}

fn error_response(err: RpcError) -> Response {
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

type RpcResult = Result<Response, RpcError>;

async fn run_rpc<F>(f: F) -> Response
where
    F: std::future::Future<Output = RpcResult>,
{
    match f.await {
        Ok(response) => response,
        Err(err) => error_response(err),
    }
}

// -- bots -----------------------------------------------------------------

/// Fallback rows for an unguarded `bots.list` (see module doc). Mirrors
/// the `rpc.rs` fixtures exactly (ids, names, space, timestamps).
fn fixture_bots() -> Vec<Bot> {
    let fixture = |id: &str, name: &str, thread_id: &str| Bot {
        meetings_enabled: None,
        id: id.into(),
        space_id: "space_fixture".into(),
        owner_id: None,
        name: name.into(),
        title: String::new(),
        description: String::new(),
        instructions: String::new(),
        instruction_history: None,
        color: "#2563eb".into(),
        avatar_set: None,
        avatar_set_pinned: None,
        default_avatar_set: None,
        notify_on_finish: true,
        pinned: false,
        section_id: None,
        archived_at: None,
        unread: false,
        snoozed_until: None,
        parent_bot_id: None,
        memory_scope: None,
        thread_id: thread_id.into(),
        preview: String::new(),
        status: "idle".into(),
        thread_status: None,
        run_error_id: None,
        computer_mode: ComputerMode::Team,
        updated_at: "2026-12-11T00:00:00.000Z".into(),
        created_at: "2026-12-11T00:00:00.000Z".into(),
        voice_id: None,
        auto_speak: false,
        model_provider: None,
        model_id: None,
        model_credential_id: None,
        thinking_level: None,
        team_chat_ambient_enabled: false,
        team_chat_rules: String::new(),
        cross_space_communication: None,
        daily_check_ins: None,
        fleet_management: true,
        reply_mode: ReplyMode::default(),
        conversation_mode: ConversationMode::default(),
        can_change_conversation_mode: None,
        disabled_builtin_tools: Vec::new(),
        webhook_configured: false,
        spawn_key: None,
        incoming_call: None,
    };
    vec![
        fixture("bot_fixture_chief", "Chief", "thread_fixture_chief"),
        fixture("bot_fixture_helper", "Helper", "thread_fixture_helper"),
    ]
}

async fn bots_list(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    run_rpc(async {
        let output: BotsListOutput = match (&state.store, &actor) {
            (_, Some(Extension(ctx))) => match &state.store {
                BtsStore::Memory(store) => store.list_bots(&ctx.actor),
                BtsStore::Postgres(store) => store.list_bots(&ctx.actor).await.map_err(pg_error)?,
            },
            // Fixture fallback documented in the module header.
            _ => fixture_bots(),
        };
        respond(output)
    })
    .await
}

async fn bots_get(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: rakazo_contracts::bots_rpc::BotIdInput = parse(&body, "bots.get")?;
        let bot = match &state.store {
            BtsStore::Memory(store) => store
                .get_bot(&ctx.actor, &input.bot_id)
                .map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .get_bot(&ctx.actor, &input.bot_id)
                .await
                .map_err(pg_error)?,
        };
        respond(bot)
    })
    .await
}

async fn bots_create(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: CreateBotInput = parse(&body, "bots.create")?;
        let bot = match &state.store {
            BtsStore::Memory(store) => store.create_bot(&ctx.actor, &input).map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .create_bot(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(bot)
    })
    .await
}

async fn bots_update(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: UpdateBotInput = parse(&body, "bots.update")?;
        let bot = match &state.store {
            BtsStore::Memory(store) => store.update_bot(&ctx.actor, &input).map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .update_bot(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(bot)
    })
    .await
}

async fn bots_remove(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: RemoveBotInput = parse(&body, "bots.remove")?;
        let output: RemoveBotOutput = match &state.store {
            BtsStore::Memory(store) => store.remove_bot(&ctx.actor, &input).map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .remove_bot(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(output)
    })
    .await
}

async fn bots_reorder(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: ReorderBotsInput = parse(&body, "bots.reorder")?;
        match &state.store {
            BtsStore::Memory(store) => store
                .reorder_bots(&ctx.actor, &input)
                .map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .reorder_bots(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        }
        respond(OkOutput { ok: true })
    })
    .await
}

// -- threads --------------------------------------------------------------

async fn threads_messages(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: ThreadMessagesInput = parse(&body, "threads.messages")?;
        if input.before.is_some_and(|before| before < 0) {
            return Err(RpcError::bad_request(
                "threads.messages input is invalid: before must be >= 0".to_owned(),
            ));
        }
        let page = match &state.store {
            BtsStore::Memory(store) => store
                .thread_messages(&ctx.actor, &input)
                .map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .thread_messages(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(page)
    })
    .await
}

async fn threads_send(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result = async {
        let ctx = require_actor(&actor)?;
        let input: ThreadSendInput = parse(&body, "threads.send")?;
        // H2: run the schema validator (TS superRefine) before admission.
        rakazo_contracts::threads::validate_thread_send_input_schema(&input).map_err(|e| {
            RpcError::bad_request(
                e.message
                    .as_deref()
                    .map(str::to_string)
                    .unwrap_or_else(|| e.code.to_string()),
            )
        })?;
        let (output, message) = match &state.store {
            BtsStore::Memory(store) => store
                .send_message_detailed(&ctx.actor, &input)
                .map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .send_message_detailed(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        Ok::<_, RpcError>((ctx, input, output, message))
    }
    .await;
    let (ctx, input, output, message) = match result {
        Ok(parts) => parts,
        Err(err) => return error_response(err),
    };
    // TS send appends the `thread.message.created` event in the send
    // transaction and notifies subscribers; a nonce replay appended
    // nothing, so it publishes nothing.
    if let (Some(source), Some(message)) = (&state.event_source, &message) {
        use rakazo_contracts::threads_events::{ProductEvent, ProductEventType};
        source
            .publish(ProductEvent {
                id: format!("event_{}", message.id),
                space_id: ctx.actor.space_id.as_str().to_owned(),
                thread_id: message.thread_id.clone(),
                bot_id: input
                    .target
                    .bot_id
                    .clone()
                    .unwrap_or_else(|| message.thread_id.clone()),
                seq: output.seq,
                type_: ProductEventType::ThreadMessageCreated,
                run_id: Some(output.run_id.clone()),
                created_at: message.created_at.clone(),
                payload: json!({
                    "messageId": message.id,
                    "role": "user",
                    "blocks": message.blocks,
                    "author": message.author,
                }),
            })
            .await;
    }
    // MSG-22: a member's message alerts the rest of the Space.
    // Not awaited: the reply does not wait on anyone's devices.
    // PG only: the notice reads live rows.
    if let (BtsStore::Postgres(store), Some(message)) = (&state.store, &message)
        && rakazo_core::messages::reactions::member_message_alerts(
            message.call_id.as_deref(),
            &message.blocks,
            message.reply_to_message_id.as_deref(),
        )
    {
        let pool = store.pool().clone();
        let sender = rakazo_db::chat_notices::ExpoPushSender::new(
            rakazo_adapters::expo_push::ExpoClient::new(
                std::env::var("EXPO_ACCESS_TOKEN")
                    .ok()
                    .filter(|value| !value.trim().is_empty()),
            ),
            Arc::new(rakazo_db::queue::PgJobQueue::new(pool.clone())),
        );
        let encryption_key = std::env::var("ENCRYPTION_KEY").unwrap_or_default();
        let space_id = ctx.actor.space_id.as_str().to_owned();
        let thread_id = message.thread_id.clone();
        let message_id = message.id.clone();
        let author_user_id = ctx.actor.user_id.as_str().to_owned();
        let text = input.text.as_deref().unwrap_or("").trim().to_owned();
        tokio::spawn(async move {
            if let Err(error) = crate::member_notices::notify_member_message(
                &pool,
                &encryption_key,
                &sender,
                &space_id,
                &thread_id,
                &author_user_id,
                &text,
                Some(&message_id),
            )
            .await
            {
                tracing::error!(class = "notification", error = %error, "member message notification");
            }
        });
    }
    match respond(output) {
        Ok(response) => response,
        Err(err) => error_response(err),
    }
}

async fn threads_mark_read(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: MarkReadInput = parse(&body, "threads.markRead")?;
        if input.displayed_seq.is_some_and(|seq| seq < 0) {
            return Err(RpcError::bad_request(
                "threads.markRead input is invalid: displayedSeq must be >= 0".to_owned(),
            ));
        }
        let output: MarkReadOutput = match &state.store {
            BtsStore::Memory(store) => store.mark_read(&ctx.actor, &input).map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .mark_read(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(output)
    })
    .await
}

async fn threads_mark_unread(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: MarkUnreadInput = parse(&body, "threads.markUnread")?;
        let output = match &state.store {
            BtsStore::Memory(store) => {
                store.mark_unread(&ctx.actor, &input).map_err(store_error)?
            }
            BtsStore::Postgres(store) => store
                .mark_unread(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(output)
    })
    .await
}

// -- spaces ---------------------------------------------------------------

async fn spaces_list(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: Option<rakazo_contracts::spaces::SpacesListInput> = parse(&body, "spaces.list")?;
        let avatar_files = input.is_some_and(|input| input.avatar_files == Some(true));
        let output: SpaceNavigation = match &state.store {
            BtsStore::Memory(store) => {
                if store.space_membership(ctx.actor.space_id.as_str(), ctx.actor.user_id.as_str())
                    == Some(false)
                {
                    return Err(store_error(StoreError::NotFound));
                }
                store.list_spaces(&ctx.actor)
            }
            BtsStore::Postgres(store) => store
                .list_spaces(&ctx.actor, avatar_files)
                .await
                .map_err(pg_error)?,
        };
        respond(output)
    })
    .await
}

async fn spaces_get(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: SpaceIdInput = parse(&body, "spaces.get")?;
        let space: Space = match &state.store {
            BtsStore::Memory(store) => store.get_space(&ctx.actor, &input).map_err(store_error)?,
            BtsStore::Postgres(store) => store
                .get_space(&ctx.actor, &input)
                .await
                .map_err(pg_error)?,
        };
        respond(space)
    })
    .await
}

async fn spaces_create(
    State(state): State<BtsState>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: CreateSpaceInput = parse(&body, "spaces.create")?;
        let space: Space = match &state.store {
            BtsStore::Memory(store) => store
                .create_space(&ctx.actor, &input)
                .map_err(store_error)?,
            // Postgres: the shared db creation (ORG-4):
            // home organization, deletion and limit guards,
            // sealed first memory document; audit and the
            // roster signal follow the commit (M5, M6).
            BtsStore::Postgres(store) => {
                let masters = crate::auth_home_pg::home_master_keys(|name| std::env::var_os(name))
                    .map_err(|error| {
                        crate::rpc_orgs_pg::space_error(rakazo_db::spaces::SpaceError::Database(
                            error,
                        ))
                    })?;
                let created = rakazo_db::spaces::create_for_member(
                    store.pool(),
                    &rakazo_db::spaces::NewSpace {
                        user_id: ctx.actor.user_id.as_str(),
                        current_space_id: ctx.actor.space_id.as_str(),
                        name: &input.name,
                    },
                    masters.as_deref(),
                )
                .await
                .map_err(crate::rpc_orgs_pg::space_error)?;
                let mut event = rakazo_db::audit_events::AuditEvent::new(
                    "space.created",
                    rakazo_db::audit_events::AuditActor::user(ctx.actor.user_id.as_str()),
                );
                event.space_id = Some(created.id.clone());
                event.target = Some(
                    rakazo_db::audit_events::AuditTarget::new("space")
                        .with_id(Some(&created.id))
                        .with_label(Some(&created.name)),
                );
                rakazo_db::audit_events::record(store.pool(), &event).await;
                rakazo_db::change_signals::roster(store.pool(), &[], &[ctx.actor.user_id.as_str()]);
                Space {
                    id: rakazo_contracts::ids::Id::new(created.id).unwrap_or_else(|_| {
                        rakazo_contracts::ids::Id::new("unknown").expect("non-empty")
                    }),
                    name: created.name,
                    is_default: false,
                    has_content: false,
                    can_rename: Some(true),
                    can_delete: Some(true),
                    shared: None,
                    has_guests: None,
                    bot_count: Some(0),
                    bots: Vec::new(),
                    groups: Vec::new(),
                    external_conversations: Vec::new(),
                    bot_sections: Vec::new(),
                }
            }
        };
        respond(space)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use rakazo_contracts::ids::{Actor, Id};
    use tower::ServiceExt;

    use crate::auth_guard::ActorResolver;

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: Id::new(user).unwrap(),
            space_id: Id::new(space).unwrap(),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn context(user: &str, space: &str) -> ActorContext {
        ActorContext {
            actor: actor(user, space),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        }
    }

    /// Guarded app over a seeded store; returns the router and the store.
    fn guarded_app() -> (Router, Arc<InMemoryStore>) {
        let store = Arc::new(InMemoryStore::new());
        store.seed_space("space_1", "Work", &["user_1"], true);
        store.seed_space("space_2", "Home", &["user_2"], true);
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), context("user_1", "space_1"));
        tokens.insert("tok2".to_owned(), context("user_2", "space_2"));
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        (router_with_guard(store.clone(), guard), store)
    }

    async fn call(
        app: &Router,
        path: &str,
        token: Option<&str>,
        space: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(space) = space {
            builder = builder.header("x-rakazo-space-id", space);
        }
        let response = app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(body.to_string()))
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).expect("body is JSON");
        (status, value)
    }

    async fn call1(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
        call(app, path, Some("tok1"), Some("space_1"), body).await
    }

    #[tokio::test]
    async fn guarded_procedures_require_actor_401() {
        let (app, _store) = guarded_app();
        let (status, body) = call(
            &app,
            "/rpc/bots/create",
            None,
            None,
            json!({"json": {"name": "Nope"}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");
        assert_eq!(body["status"], 401);

        // Unguarded mount: non-list procedures still answer typed 401.
        let open = router(Arc::new(InMemoryStore::new()));
        let (status, body) = call(
            &open,
            "/rpc/threads/send",
            None,
            None,
            json!({"json": {"botId": "b1", "text": "hi"}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");
    }

    #[tokio::test]
    async fn bots_list_fixture_fallback_without_actor() {
        let open = router(Arc::new(InMemoryStore::new()));
        let (status, body) = call(&open, "/rpc/bots/list", None, None, json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK);
        let bots = body["json"].as_array().expect("bots array");
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0]["name"], "Chief");
        assert_eq!(bots[0]["spaceId"], "space_fixture");

        // Guarded + store-backed: the actor's empty space lists empty.
        let (app, _store) = guarded_app();
        let (status, body) = call1(&app, "/rpc/bots/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"].as_array().expect("bots array").len(), 0);
    }

    #[tokio::test]
    async fn bots_crud_round_trip_and_reorder_conflict() {
        let (app, _store) = guarded_app();

        let (status, body) = call1(
            &app,
            "/rpc/bots/create",
            json!({"json": {"name": "Alpha", "instructions": "do things", "spawnKey": "onboarding:first"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let alpha = body["json"]["id"].as_str().expect("bot id").to_owned();
        assert_eq!(body["json"]["spaceId"], "space_1");
        assert_eq!(body["json"]["status"], "idle");

        // Spawn-key replay returns the same bot instead of duplicating.
        let (status, body) = call1(
            &app,
            "/rpc/bots/create",
            json!({"json": {"name": "Alpha clone", "spawnKey": "onboarding:first"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["id"], alpha);

        let (status, body) =
            call1(&app, "/rpc/bots/create", json!({"json": {"name": "Beta"}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let beta = body["json"]["id"].as_str().expect("bot id").to_owned();

        let (status, body) = call1(&app, "/rpc/bots/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids: Vec<&str> = body["json"]
            .as_array()
            .expect("bots")
            .iter()
            .map(|b| b["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![alpha.as_str(), beta.as_str()]);

        // Stale expected order conflicts (TS reorderBots).
        let (status, body) = call1(
            &app,
            "/rpc/bots/reorder",
            json!({"json": {"botIds": [beta.clone(), alpha.clone()], "expectedBotIds": [beta.clone(), alpha.clone()]}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "CONFLICT");

        let (status, body) = call1(
            &app,
            "/rpc/bots/reorder",
            json!({"json": {"botIds": [beta.clone(), alpha.clone()], "expectedBotIds": [alpha.clone(), beta.clone()]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);

        // Update: stale expectedInstructions conflicts, then a real rename.
        let (status, body) = call1(
            &app,
            "/rpc/bots/update",
            json!({"json": {"botId": alpha.clone(), "expectedInstructions": "stale", "name": "Alpha2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/bots/update",
            json!({"json": {"botId": alpha.clone(), "name": "Alpha2", "pinned": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Alpha2");
        assert_eq!(body["json"]["pinned"], true);

        // Pinned sorts first after the update.
        let (status, body) = call1(&app, "/rpc/bots/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"][0]["id"], alpha);

        // Get, then remove (and the delete alias on a missing bot 404s).
        let (status, body) = call1(
            &app,
            "/rpc/bots/get",
            json!({"json": {"botId": beta.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Beta");

        let (status, body) =
            call1(&app, "/rpc/bots/remove", json!({"json": {"botId": beta}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);

        let (status, body) = call1(
            &app,
            "/rpc/bots/get",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "NOT_FOUND");

        // Cross-space isolation: user_2 cannot see user_1's bot.
        let (status, body) = call(
            &app,
            "/rpc/bots/get",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"botId": alpha}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn threads_send_page_and_mark_read_cap() {
        let (app, store) = guarded_app();

        let (status, body) =
            call1(&app, "/rpc/bots/create", json!({"json": {"name": "Chief"}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bot_id = body["json"]["id"].as_str().expect("bot id").to_owned();
        let thread_id = body["json"]["threadId"]
            .as_str()
            .expect("thread id")
            .to_owned();

        // User send lands at seq 0 (TS zero-based); a nonce replay
        // returns the same seq.
        let (status, body) = call1(
            &app,
            "/rpc/threads/send",
            json!({"json": {"botId": bot_id.clone(), "text": "hello", "clientNonce": "nonce-1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["seq"], 0);
        let (status, body) = call1(
            &app,
            "/rpc/threads/send",
            json!({"json": {"botId": bot_id.clone(), "text": "hello again", "clientNonce": "nonce-1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["seq"], 0);

        // Two bot replies (seq 1, 2) mark the chat unread from seq 0.
        let actor1 = actor("user_1", "space_1");
        store
            .seed_bot_message(&actor1, &bot_id, "reply one")
            .expect("seed reply 1");
        store
            .seed_bot_message(&actor1, &bot_id, "reply two")
            .expect("seed reply 2");
        let read = store.read_state(&thread_id, "user_1").expect("read row");
        assert!(read.unread);
        assert_eq!(read.last_read_seq, 0);

        let (status, body) = call1(
            &app,
            "/rpc/threads/messages",
            json!({"json": {"botId": bot_id.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let messages = body["json"]["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0]["seq"], 0);
        assert_eq!(messages[2]["seq"], 2);
        assert_eq!(body["json"]["threadId"], thread_id);
        let first_message_id = messages[0]["id"].as_str().expect("msg id").to_owned();

        // before=1 pages older than seq 1.
        let (status, body) = call1(
            &app,
            "/rpc/threads/messages",
            json!({"json": {"botId": bot_id.clone(), "before": 1}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let page = body["json"]["messages"].as_array().expect("messages");
        assert_eq!(page.len(), 1);
        assert_eq!(page[0]["seq"], 0);

        // markRead capped at displayedSeq=1 (latest is 2): cursor stops
        // at 1, unread flag retained, divider anchors at the old cursor 0.
        let (status, body) = call1(
            &app,
            "/rpc/threads/markRead",
            json!({"json": {"botId": bot_id.clone(), "displayedSeq": 1}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        assert_eq!(body["json"]["unreadAfterSeq"], 0);
        let read = store.read_state(&thread_id, "user_1").expect("read row");
        assert!(read.unread, "partial read keeps unread");
        assert_eq!(read.last_read_seq, 1);

        // Cap beyond latest clamps to latest and clears unread.
        let (status, body) = call1(
            &app,
            "/rpc/threads/markRead",
            json!({"json": {"botId": bot_id.clone(), "displayedSeq": 99}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["unreadAfterSeq"], 1);
        let read = store.read_state(&thread_id, "user_1").expect("read row");
        assert!(!read.unread);
        assert_eq!(read.last_read_seq, 2);

        // Already current: no divider.
        let (status, body) = call1(
            &app,
            "/rpc/threads/markRead",
            json!({"json": {"botId": bot_id.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["unreadAfterSeq"], Value::Null);

        // markUnread from a message moves the divider above it (seq 0 -> -1).
        let (status, body) = call1(
            &app,
            "/rpc/threads/markUnread",
            json!({"json": {"botId": bot_id.clone(), "messageId": first_message_id}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let read = store.read_state(&thread_id, "user_1").expect("read row");
        assert!(read.unread);
        assert_eq!(read.last_read_seq, -1);

        // Unknown message id is NOT_FOUND (thread-read-state.ts).
        let (status, body) = call1(
            &app,
            "/rpc/threads/markUnread",
            json!({"json": {"botId": bot_id, "messageId": "msg_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "NOT_FOUND");
    }

    #[tokio::test]
    async fn threads_send_creates_durable_run_and_cancels_superseded() {
        // Review C2 regression: a bot-targeted send must create a
        // durable run record (not a bare minted receipt id), a nonce
        // replay must return the same run, and a second send must
        // cancel the superseded queued run (TS semantics).
        let (app, store) = guarded_app();
        let (status, body) =
            call1(&app, "/rpc/bots/create", json!({"json": {"name": "Chief"}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bot_id = body["json"]["id"].as_str().expect("bot id").to_owned();

        let (status, first) = call1(
            &app,
            "/rpc/threads/send",
            json!({"json": {"botId": bot_id.clone(), "text": "first", "clientNonce": "n1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let run1 = first["json"]["runId"].as_str().expect("run id").to_owned();
        let run = store.memory_run(&run1).expect("durable run record");
        assert_eq!(run.status, "queued");
        assert_eq!(run.bot_id, bot_id);
        assert_eq!(run.prompt, "first");

        let (status, replay) = call1(
            &app,
            "/rpc/threads/send",
            json!({"json": {"botId": bot_id.clone(), "text": "first", "clientNonce": "n1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["json"]["runId"], run1);

        let (status, second) = call1(
            &app,
            "/rpc/threads/send",
            json!({"json": {"botId": bot_id.clone(), "text": "second", "clientNonce": "n2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        let run2 = second["json"]["runId"].as_str().expect("run id").to_owned();
        assert_ne!(run1, run2);
        assert_eq!(store.memory_run(&run1).expect("run1").status, "cancelled");
        assert_eq!(store.memory_run(&run2).expect("run2").status, "queued");
        assert_eq!(store.memory_run(&run2).expect("run2").prompt, "second");
    }

    #[tokio::test]
    async fn spaces_create_list_get_round_trip() {
        let (app, _store) = guarded_app();

        let (status, body) = call1(
            &app,
            "/rpc/spaces/create",
            json!({"json": {"name": "  Side project  "}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let new_space = body["json"]["id"].as_str().expect("space id").to_owned();
        assert_eq!(body["json"]["name"], "Side project");
        assert_eq!(body["json"]["isDefault"], false);
        assert_eq!(body["json"]["botCount"], 0);
        assert_eq!(body["json"]["bots"].as_array().expect("bots").len(), 0);

        let (status, body) = call1(&app, "/rpc/spaces/list", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["current"]["id"], "space_1");
        assert_eq!(body["json"]["current"]["name"], "Work");
        let spaces = body["json"]["spaces"].as_array().expect("spaces");
        assert_eq!(spaces.len(), 2);
        assert!(spaces.iter().any(|s| s["id"] == new_space));
        assert!(
            spaces
                .iter()
                .any(|s| s["id"] == "space_1" && s["isDefault"] == true)
        );

        let (status, body) = call1(
            &app,
            "/rpc/spaces/get",
            json!({"json": {"spaceId": new_space.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Side project");

        // Another user's space and unknown ids are both NOT_FOUND.
        let (status, body) = call1(
            &app,
            "/rpc/spaces/get",
            json!({"json": {"spaceId": "space_2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/spaces/get",
            json!({"json": {"spaceId": "space_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Blank names are refused (spaceName min 1 after trim).
        let (status, body) =
            call1(&app, "/rpc/spaces/create", json!({"json": {"name": "   "}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "BAD_REQUEST");
    }

    #[tokio::test]
    async fn app_router_serves_fixture_bots_list_without_guard() {
        // The pre-existing envelope test path: app::router mounts the
        // unguarded bots/threads/spaces routes ahead of rpc.rs dispatch,
        // and bots.list falls back to fixtures until a resolver is wired.
        let app = crate::app::router(crate::app::AppState::without_database());
        let (status, body) = call(&app, "/rpc/bots/list", None, None, json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bots = body["json"].as_array().expect("bots array");
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0]["name"], "Chief");
        assert_eq!(bots[0]["spaceId"], "space_fixture");
    }
}
