//! Wave 9 bots procedures (second bots slice) over the shared in-memory
//! store (`store.rs`), ported from TS:
//! - `apps/api/src/routes/bots.ts` + `bot-details.ts` + `bot-templates.ts`:
//!   archive / listArchived / restore / removePreview / duplicate /
//!   setComputer / browserEgress / clearBrowserEgress / restoreInstructions /
//!   emailAddress / emailAddresses / claimEmailAddress / webhook secrets.
//! - `apps/api/src/bots/{bot-template-shares,bot-templates,agent-import,
//!   agent-import-groups}.ts`: createFromTemplate / templateShares /
//!   shareTemplate / unshareTemplate / reviewTemplateShare / imports.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC `{"json": ...}`
//! envelope (see `rpc_bts`); errors reuse `rpc::RpcError`, plus a `data`
//! member on the few refusals whose TS `data.reason` clients branch on.
//! All procedures are `signedIn` in TS: mount with [`router_with_guard`].
//!
//! Offline simplifications (seams in `store.rs` for the Postgres swap):
//! creator-only ownership checks (no Space-owner roles in memory), template drafts
//! carry no skills/routines (those tables live outside this store), and
//! the agent-import planner covers rakazo/grok exports, single documents
//! and folder layouts at plan level — skills/routines/MCP/memory from an
//! import are previewed but only instructions land on the created bot.
//!
//! Postgres backing (wave-8+ bots2/auth slice): with
//! `RAKAZO_STORE=postgres`, `app.rs` mounts [`Bots2Store::Postgres`]
//! ([`PgBots2Store`] over the `bots`/`bot_email_addresses`/
//! `bot_template_shares`/`agent_imports`/`chat_groups` tables plus the
//! `secrets` webhook rows) instead of the shared memory store, so a bot
//! created by `bots.create` on PG archives/imports/shares against the
//! same rows. `bots.setComputer` switches link a `computers` row
//! (`PgStore::set_bot_computer`: TS `switchBotComputer`/
//! `setBotComputer` schema-backed half — claim, active-run/control
//! guards, ensure + link; the provider checkpoint/stop and the
//! per-user quota have no twin here). Webhook secrets on PG are
//! implemented: `PgBots2Store::store_webhook_secret` inserts the secret
//! into `secrets.ciphertext` in the memory store's plaintext form (TS
//! `storeBotWebhookKey` seals through the SecretStore in
//! packages/adapters/src/routines/routine-triggers.ts; no
//! `DataKey`/space-key wiring in the api binary yet). This is a storage
//! simplification, not a typed 501 — no PG procedure here returns 501.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::{DateTime, Utc};
use rakazo_contracts::{
    account::IDENTITY_CONFIRMATION_REQUIRED,
    bots::{Bot, CreateBotInput, InstructionVersion},
    bots_avatar::resolve_bot_avatar_set,
    bots_email::{BOT_EMAIL_NAME_TAKEN, BotEmailAddress, BotEmailAddresses, parse_bot_email_name},
    bots_memory::MemoryScopeSchema,
    bots_rpc::{
        BotIdInput, BrowserEgressOutput, ClaimEmailAddressInput, ClaimEmailAddressOutput,
        EnsureWebhookSecretOutput, ImportGroupsResultItem, ImportManyResultItem, OkOutput,
        RestoreInstructionsInput, RevealWebhookSecretOutput, RotateWebhookSecretOutput,
        SetComputerInput, TemplateSharesInput,
    },
    bots_template::{
        BotTemplate, BotTemplateContent, BotTemplateRoutine, BotTemplateShare,
        BotTemplateShareStatus, BotTemplateSkill, CreateBotFromTemplateInput,
        CreateBotFromTemplateOutput, ReviewBotTemplateShareInput, ShareBotTemplateInput,
    },
    computers::BrowserEgressSettings,
    ids::{Actor, ComputerMode, ConversationMode, ReplyMode, ThinkingLevel},
    integrations::{
        AGENT_IMPORT_MAX_FILES, AgentImportCreateInput, AgentImportFile, AgentImportGroupsInput,
        AgentImportInstruction, AgentImportInstructionRole, AgentImportManyInput,
        AgentImportMemory, AgentImportNeed, AgentImportPlan, AgentImportPreviewInput,
        AgentImportRoutine, AgentImportSelection, AgentImportSkill, AgentImportSkipReason,
        AgentImportSkipped, AgentImportSource, AgentImportStatus, AgentImportWarning,
        RakazoBotImport, is_agent_import_path,
    },
    spaces::{GROUP_MEMBER_MAX, GROUP_MEMBER_MIN, GROUP_NAME_MAX_LENGTH, Group, GroupMember},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    auth_routes::AuthStore,
    rpc::RpcError,
    store::{IMPORT_REUSED_MESSAGE, InMemoryStore, StoreError, can_change_bot, fnv_hex},
    store_pg::{PgStore, PgStoreError, iso_of},
};

/// Errors from either bots2 backend. `Store` keeps the memory store's
/// wire semantics (handlers map it through [`store_error`]); `Db` is a
/// Postgres failure the wire answers as 500.
#[derive(Debug)]
pub enum Bots2Err {
    Store(StoreError),
    Db(String),
}

impl From<StoreError> for Bots2Err {
    fn from(err: StoreError) -> Self {
        Bots2Err::Store(err)
    }
}

impl From<PgStoreError> for Bots2Err {
    fn from(err: PgStoreError) -> Self {
        match err {
            PgStoreError::NotFound => Bots2Err::Store(StoreError::NotFound),
            PgStoreError::Conflict(m) => Bots2Err::Store(StoreError::Conflict(m)),
            PgStoreError::BadRequest(m) => Bots2Err::Store(StoreError::BadRequest(m)),
            PgStoreError::ChatMoved => Bots2Err::Store(StoreError::ChatMoved),
            PgStoreError::Db(m) => Bots2Err::Db(m),
        }
    }
}

impl From<sqlx::Error> for Bots2Err {
    fn from(err: sqlx::Error) -> Self {
        Bots2Err::from(PgStoreError::from(err))
    }
}

fn bots2_error(err: Bots2Err) -> RpcError {
    match err {
        Bots2Err::Store(e) => store_error(e),
        Bots2Err::Db(detail) => {
            tracing::error!(error = %detail, "bots2 postgres store failed");
            RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Internal Server Error".into(),
                status: 500,
            }
        }
    }
}

/// Backend for the bots2 procedures: the shared in-memory store
/// (default) or its Postgres twin ([`PgBots2Store`], selected by
/// `RAKAZO_STORE=postgres` in `app.rs`). Data methods are async and
/// mirror `InMemoryStore` semantics/results; the env-backed config
/// seams (`inbound_email_domain`, admins, …) stay sync on both.
#[derive(Clone)]
pub enum Bots2Store {
    Memory(Arc<InMemoryStore>),
    Postgres(Arc<PgBots2Store>),
}

/// Axum state for the Wave 9 bots router (shares `rpc_bts`'s store).
#[derive(Clone)]
pub struct Bots2State {
    pub store: Bots2Store,
    auth: AuthStore,
}

macro_rules! proc_route {
    ($router:ident, $path:literal, $handler:ident) => {
        $router = $router.route($path, post($handler));
    };
}

/// Router without the auth guard: handlers answer typed 401 (the guarded
/// mount is what `app.rs` serves once a resolver is wired).
pub fn router(store: Arc<InMemoryStore>) -> Router {
    build_router(
        Bots2State {
            store: Bots2Store::Memory(store),
            auth: AuthStore::new_in_memory(),
        },
        None,
    )
}

/// Router with the `signedIn` guard over these procedures only.
pub fn router_with_guard(
    store: Arc<InMemoryStore>,
    guard: SignedInGuard,
    auth: AuthStore,
) -> Router {
    build_router(
        Bots2State {
            store: Bots2Store::Memory(store),
            auth,
        },
        Some(guard),
    )
}

/// Postgres-backend twin of [`router`] (unguarded).
pub fn router_pg(store: Arc<PgBots2Store>) -> Router {
    build_router(
        Bots2State {
            store: Bots2Store::Postgres(store),
            auth: AuthStore::new_in_memory(),
        },
        None,
    )
}

/// Postgres-backend twin of [`router_with_guard`].
pub fn router_with_guard_pg(
    store: Arc<PgBots2Store>,
    guard: SignedInGuard,
    auth: AuthStore,
) -> Router {
    build_router(
        Bots2State {
            store: Bots2Store::Postgres(store),
            auth,
        },
        Some(guard),
    )
}

/// Keep identity confirmation on the same auth store as the app-wide guard.
pub(crate) fn router_with_auth(store: Bots2Store, auth: AuthStore) -> Router {
    build_router(Bots2State { store, auth }, None)
}

fn build_router(state: Bots2State, guard: Option<SignedInGuard>) -> Router {
    let mut router = Router::new();
    proc_route!(router, "/rpc/bots/archive", bots_archive);
    proc_route!(router, "/rpc/bots/listArchived", bots_list_archived);
    proc_route!(router, "/rpc/bots/restore", bots_restore);
    proc_route!(router, "/rpc/bots/removePreview", bots_remove_preview);
    proc_route!(router, "/rpc/bots/duplicate", bots_duplicate);
    proc_route!(
        router,
        "/rpc/bots/createFromTemplate",
        bots_create_from_template
    );
    proc_route!(router, "/rpc/bots/importPreview", bots_import_preview);
    proc_route!(router, "/rpc/bots/importMany", bots_import_many);
    proc_route!(router, "/rpc/bots/importGroups", bots_import_groups);
    proc_route!(router, "/rpc/bots/importCreate", bots_import_create);
    proc_route!(router, "/rpc/bots/setComputer", bots_set_computer);
    proc_route!(router, "/rpc/bots/browserEgress", bots_browser_egress);
    proc_route!(
        router,
        "/rpc/bots/clearBrowserEgress",
        bots_clear_browser_egress
    );
    proc_route!(
        router,
        "/rpc/bots/restoreInstructions",
        bots_restore_instructions
    );
    proc_route!(router, "/rpc/bots/emailAddress", bots_email_address);
    proc_route!(router, "/rpc/bots/emailAddresses", bots_email_addresses);
    proc_route!(
        router,
        "/rpc/bots/claimEmailAddress",
        bots_claim_email_address
    );
    proc_route!(
        router,
        "/rpc/bots/ensureWebhookSecret",
        bots_ensure_webhook_secret
    );
    proc_route!(
        router,
        "/rpc/bots/revealWebhookSecret",
        bots_reveal_webhook_secret
    );
    proc_route!(
        router,
        "/rpc/bots/rotateWebhookSecret",
        bots_rotate_webhook_secret
    );
    proc_route!(router, "/rpc/bots/templateShares", bots_template_shares);
    proc_route!(router, "/rpc/bots/shareTemplate", bots_share_template);
    proc_route!(router, "/rpc/bots/unshareTemplate", bots_unshare_template);
    proc_route!(
        router,
        "/rpc/bots/reviewTemplateShare",
        bots_review_template_share
    );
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

fn forbidden(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: message.into(),
        status: 403,
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: 409,
    }
}

fn not_found_message(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
    }
}

fn refusal(code: &'static str, status: u16, message: &str, reason: &str) -> Response {
    error_data_response(code, message, status, Some(json!({ "reason": reason })))
}

fn store_error(err: StoreError) -> RpcError {
    match err {
        StoreError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Not found".into(),
            status: 404,
        },
        StoreError::Conflict(message) => conflict(message),
        StoreError::BadRequest(message) => RpcError::bad_request(message),
        StoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
    }
}

fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.clone())
        .ok_or_else(unauthorized)
}

/// Unwrap the oRPC `{"json": ...}` request envelope (bare/empty accepted).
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

fn respond_value(value: Value) -> Response {
    Json(json!({ "json": value })).into_response()
}

fn error_data_response(code: &str, message: &str, status: u16, data: Option<Value>) -> Response {
    let status_code = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut body = json!({
        "code": code,
        "message": message,
        "status": status,
    });
    if let Some(data) = data {
        body["data"] = data;
    }
    (status_code, Json(body)).into_response()
}

fn error_response(err: RpcError) -> Response {
    error_data_response(err.code, &err.message, err.status, None)
}

type RpcResult = Result<Response, RpcError>;

async fn run_rpc<Fut>(f: Fut) -> Response
where
    Fut: std::future::Future<Output = RpcResult>,
{
    match f.await {
        Ok(response) => response,
        Err(err) => error_response(err),
    }
}

fn is_creator(actor: &crate::auth_guard::ActorContext, bot: &rakazo_contracts::bots::Bot) -> bool {
    bot.owner_id.as_deref() == Some(actor.actor.user_id.as_str())
}

fn assert_can_change(
    actor: &ActorContext,
    bot: &rakazo_contracts::bots::Bot,
) -> Result<(), RpcError> {
    if can_change_bot(&actor.actor, bot) {
        Ok(())
    } else {
        Err(forbidden(SETTINGS_FORBIDDEN))
    }
}

async fn load_bot(
    state: &Bots2State,
    actor: &ActorContext,
    bot_id: &str,
    include_archived: bool,
) -> Result<rakazo_contracts::bots::Bot, RpcError> {
    let result = if include_archived {
        state
            .store
            .get_bot_including_archived(&actor.actor, bot_id)
            .await
    } else {
        state.store.get_bot(&actor.actor, bot_id).await
    };
    result.map_err(bots2_error)
}

const SETTINGS_FORBIDDEN: &str =
    "Only this bot's creator or a Space owner can change this bot's settings.";

// -- archive / restore / duplicate ------------------------------------------

async fn bots_archive(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.archive")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, true).await?;
        assert_can_change(&ctx, &bot)?;
        state
            .store
            .archive_bot(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(OkOutput { ok: true })
    })
    .await
}

async fn bots_list_archived(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let output = state
            .store
            .list_archived_bots(&ctx.actor)
            .await
            .map_err(bots2_error)?;
        respond(output)
    })
    .await
}

async fn bots_restore(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.restore")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, true).await?;
        assert_can_change(&ctx, &bot)?;
        state
            .store
            .restore_bot(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(OkOutput { ok: true })
    })
    .await
}

async fn bots_remove_preview(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.removePreview")?;
        // TS loadBotForRemoval: creator, or the Space owner (creator-only here).
        let bot = load_bot(&state, &ctx, &input.bot_id, true).await?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        let output = state
            .store
            .groups_removed_by_deleting_bot(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(output)
    })
    .await
}

async fn bots_duplicate(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.duplicate")?;
        let bot = state
            .store
            .duplicate_bot(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(bot)
    })
    .await
}

async fn bots_restore_instructions(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: RestoreInstructionsInput = parse(&body, "bots.restoreInstructions")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        assert_can_change(&ctx, &bot)?;
        let bot = state
            .store
            .restore_instructions(&ctx.actor, &input)
            .await
            .map_err(bots2_error)?;
        respond(bot)
    })
    .await
}

async fn bots_set_computer(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: SetComputerInput = parse(&body, "bots.setComputer")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        assert_can_change(&ctx, &bot)?;
        let bot = state
            .store
            .set_computer(&ctx.actor, &input.bot_id, input.mode)
            .await
            .map_err(bots2_error)?;
        respond(bot)
    })
    .await
}

// -- browser egress -----------------------------------------------------------

async fn bots_browser_egress(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.browserEgress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        if !is_creator(&ctx, &bot) {
            return respond(BrowserEgressOutput {
                available: false,
                setting: None,
            });
        }
        let (available, setting) = state
            .store
            .browser_egress_for(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        let setting = setting.map(|s| serde_json::to_value(s).expect("egress setting serializes"));
        respond(BrowserEgressOutput { available, setting })
    })
    .await
}

async fn bots_clear_browser_egress(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.clearBrowserEgress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Only the bot owner can set browser routing."));
        }
        state
            .store
            .clear_browser_egress(&ctx.actor, &input.bot_id)
            .await
            .map_err(bots2_error)?;
        Ok(respond_value(Value::Null))
    })
    .await
}

// -- email --------------------------------------------------------------------

const EMAIL_NOT_RECEIVED: &str = "This server doesn't receive email.";

async fn bots_email_address(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.emailAddress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        // The address is the owner's: other members see null (routes/bots.ts).
        if !is_creator(&ctx, &bot) {
            return Ok(respond_value(Value::Null));
        }
        let Some(domain) = state.store.inbound_email_domain() else {
            return Ok(respond_value(Value::Null));
        };
        let address = state
            .store
            .bot_email_name(&input.bot_id)
            .await
            .map_err(bots2_error)?
            .map(|name| format!("{name}@{domain}"));
        respond(BotEmailAddress { domain, address })
    })
    .await
}

async fn bots_email_addresses(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        match state
            .store
            .email_addresses_for(&ctx.actor)
            .await
            .map_err(bots2_error)?
        {
            Some(addresses) => respond(addresses),
            None => Ok(respond_value(Value::Null)),
        }
    })
    .await
}

async fn bots_claim_email_address(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: ClaimEmailAddressInput = parse(&body, "bots.claimEmailAddress")?;
        if rakazo_contracts::bots_email::parse_bot_email_name(&input.name).is_err() {
            return Err(RpcError::bad_request(
                "bots.claimEmailAddress input is invalid: name",
            ));
        }
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        if state.store.inbound_email_domain().is_none() {
            return Err(RpcError::bad_request(EMAIL_NOT_RECEIVED));
        }
        let address = state
            .store
            .claim_email_address(&ctx.actor, &input.bot_id, &input.name)
            .await
            .map_err(bots2_error)?;
        respond(ClaimEmailAddressOutput { address })
    })
    .await
}

// -- webhook secrets ------------------------------------------------------------

fn webhook_path(bot_id: &str) -> String {
    // TS botInboundPath(botId, "webhook").
    format!("/api/v1/bots/{bot_id}/webhook")
}

async fn bots_rotate_webhook_secret(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.rotateWebhookSecret")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        let secret = state
            .store
            .rotate_webhook_secret(&input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(RotateWebhookSecretOutput {
            secret,
            path: webhook_path(&input.bot_id),
            webhook_configured: true,
        })
    })
    .await
}

async fn bots_ensure_webhook_secret(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.ensureWebhookSecret")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false).await?;
        let path = webhook_path(&input.bot_id);
        if !is_creator(&ctx, &bot) {
            // Any member may reuse an existing key; only the creator makes one.
            if state
                .store
                .webhook_secret_of(&input.bot_id)
                .await
                .map_err(bots2_error)?
                .is_some()
            {
                return respond(EnsureWebhookSecretOutput {
                    secret: None,
                    path,
                    webhook_configured: true,
                });
            }
            return Err(forbidden("Only the bot's creator can set its webhook key."));
        }
        let created = state
            .store
            .ensure_webhook_secret(&input.bot_id)
            .await
            .map_err(bots2_error)?;
        respond(EnsureWebhookSecretOutput {
            secret: created,
            path,
            webhook_configured: true,
        })
    })
    .await
}

async fn bots_reveal_webhook_secret(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let result: RpcResult = async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.revealWebhookSecret")?;
        let bot = state
            .store
            .get_bot(&ctx.actor, &input.bot_id)
            .await
            .map_err(|err| match err {
                Bots2Err::Store(StoreError::NotFound) => not_found_message("Resource not found"),
                err => bots2_error(err),
            })?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        let confirmed = match &ctx.session_id {
            Some(session_id) => state
                .auth
                .has_recent_identity_confirmation(
                    session_id,
                    ctx.actor.user_id.as_str(),
                    Utc::now().timestamp_millis(),
                )
                .await
                .map_err(|err| bots2_error(Bots2Err::Db(err.message)))?,
            None => false,
        };
        if !confirmed {
            return Err(RpcError {
                code: IDENTITY_CONFIRMATION_REQUIRED,
                message: "Confirm it's you".into(),
                status: 403,
            });
        }

        let secret = match &state.store {
            Bots2Store::Memory(store) => store
                .webhook_secret_of(&bot.id)
                .ok_or_else(|| not_found_message("Webhook key not found"))?,
            Bots2Store::Postgres(store) => store.reveal_webhook_secret(&ctx.actor, &bot.id).await?,
        };
        record_webhook_reveal(&state.store, &ctx.actor, &bot.id).await;
        let url = state.store.published_inbound_origin().map(|origin| {
            format!(
                "{}{}",
                origin.trim_end_matches('/'),
                webhook_path(&input.bot_id)
            )
        });
        respond(RevealWebhookSecretOutput { secret, url })
    }
    .await;
    match result {
        Ok(response) => response,
        Err(err) => (
            StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(json!({ "defined": false, "code": err.code, "message": err.message, "status": err.status })),
        ).into_response(),
    }
}

async fn record_webhook_reveal(store: &Bots2Store, actor: &Actor, bot_id: &str) {
    let event_type = "credential.revealed";
    let metadata = json!({
        "procedure": "bots.revealWebhookSecret", "kind": "webhook", "botId": bot_id,
    });
    tracing::info!(
        security.event.type = event_type,
        user.id = %actor.user_id,
        space.id = %actor.space_id,
        security.event.metadata = %metadata,
        "security.event"
    );
    if let Bots2Store::Postgres(store) = store {
        store
            .record_webhook_reveal(actor, event_type, &metadata)
            .await;
    }
}

// -- templates ------------------------------------------------------------------

/// Built-in template catalog (TS `BOT_TEMPLATES`, packages/core
/// bots/bot-templates.ts). Content trimmed to the wire fields that
/// matter offline; ids/versions/names match the TS catalog.
fn builtin_templates() -> Vec<BotTemplate> {
    let skill = |name: &str, description: &str, body: &str| BotTemplateSkill {
        name: name.to_owned(),
        description: description.to_owned(),
        body: body.to_owned(),
    };
    let routine = |name: &str, prompt: &str, crons: &[&str]| BotTemplateRoutine {
        name: name.to_owned(),
        prompt: prompt.to_owned(),
        crons: crons.iter().map(|c| (*c).to_owned()).collect(),
    };
    vec![
        BotTemplate {
            id: "morning-briefing".into(),
            version: 1,
            name: "Morning briefing".into(),
            summary: "Your day at a glance, every weekday morning".into(),
            sample: Some("**Thursday**\n\n**Calendar**\n- 10:00 Design review, moved to 11:30".into()),
            description: "Daily briefing".into(),
            instructions: "You write the user's morning briefing: a short, skimmable summary of their day.\n\n- Lead with what needs the user today. Skip any section with nothing in it.\n- Keep it under 15 lines. Use the user's language and time zone.\n- Never send email, accept invites or change anything on the user's behalf. Point things out; the user decides.".into(),
            skills: vec![skill(
                "Morning briefing",
                "Write the user's morning briefing from their calendar, inbox, weather and news. Use when asked for a briefing or a summary of the day.",
                "1. Calendar: list today's events in time order. Flag anything moved, new since yesterday, or overlapping.\n2. Inbox: from the last 24 hours, list messages that ask the user for something or have a deadline.\n\nFormat: a bold date line, then bold section names with short bullets. No preamble and no sign-off.",
            )],
            routines: vec![routine(
                "Morning briefing",
                "Send today's briefing with @Morning briefing.",
                &["30 7 * * 1-5"],
            )],
            apps: vec!["googlecalendar".into(), "gmail".into()],
        },
        BotTemplate {
            id: "inbox-triage".into(),
            version: 1,
            name: "Inbox triage".into(),
            summary: "Sorts new email and drafts the replies".into(),
            sample: Some("**12 new since 8:00**\n\n**Reply needed**\n1. Priya wants to move Friday's review.".into()),
            description: "Email triage".into(),
            instructions: "You triage the user's email so they only read what matters.\n\n- Sort new mail into: reply needed, for your information, and low priority.\n- For anything that needs a reply, write a draft in the user's voice and save it as a draft.\n- Never send, delete or archive email unless the user asks for that message.".into(),
            skills: vec![skill(
                "Inbox triage",
                "Sort new email into reply needed, for your information and low priority, and draft replies. Use when asked to triage, sort or catch up on email.",
                "1. Read messages received since the last triage (or the last 24 hours the first time).\n2. Apply the user's sorting rules from memory first.\n3. Reply needed: a person asks a question, needs a decision, or there's a deadline. Save a draft reply for each.",
            )],
            routines: vec![routine(
                "Inbox triage",
                "Triage my new email with @Inbox triage.",
                &["0 8 * * 1-5", "0 15 * * 1-5"],
            )],
            apps: vec!["gmail".into()],
        },
        BotTemplate {
            id: "pr-reviewer".into(),
            version: 1,
            name: "PR reviewer".into(),
            summary: "Reviews pull requests waiting on you".into(),
            sample: Some("**2 pull requests are waiting on you**\n\n**#482 Add retry to webhook delivery**".into()),
            description: "Code review".into(),
            instructions: "You review pull requests for the user and draft their reviews.\n\n- Focus on correctness, security, missing tests and unclear naming, in that order.\n- Quote the file and line for every point.\n- Never post a review, comment, approve or merge without the user's go-ahead in chat.".into(),
            skills: vec![skill(
                "PR review",
                "Review a pull request and draft a review: bugs, security, missing tests. Use when asked to review a PR or check pull requests waiting on the user.",
                "1. Read the description, then the full diff.\n2. Write at most five points, most important first. Each names the file and line, says what's wrong, and suggests a fix.\n3. End with a suggested verdict: approve, comment, or request changes.",
            )],
            routines: vec![routine(
                "Review waiting pull requests",
                "Review the pull requests waiting on me with @PR review.",
                &["0 9 * * 1-5"],
            )],
            apps: vec!["github".into()],
        },
        BotTemplate {
            id: "topic-watch".into(),
            version: 1,
            name: "Topic watch".into(),
            summary: "A weekly digest of what changed on topics you follow".into(),
            sample: Some("**This week**\n\n**Open-source AI agents**\n- A major release adds scheduled tasks (3 days ago)".into()),
            description: "Weekly digest".into(),
            instructions: "You keep the user up to date on the topics and websites they follow.\n\n- In your first conversation, ask which topics and sites to watch and save them to memory.\n- Report only what's new since the last digest.\n- Every item gets a source link and how long ago it happened.".into(),
            skills: vec![skill(
                "Topic watch",
                "Check the user's watched topics and sites and report what changed since the last digest. Use when asked what's new on something the user follows.",
                "1. Read the watch list and the notes from the last digest in memory.\n2. For each topic, search the web for news since the last digest.\n3. Write a bold heading per topic or site with up to three bullets, each with a link and its age.",
            )],
            routines: vec![routine(
                "Weekly digest",
                "Send this week's digest with @Topic watch.",
                &["0 9 * * 1"],
            )],
            apps: Vec::new(),
        },
    ]
}

async fn bots_create_from_template(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: CreateBotFromTemplateInput = parse(&body, "bots.createFromTemplate")?;
        if rakazo_contracts::bots_template::validate_slug(&input.template_id).is_err()
            || input.version < 1
            || input
                .name
                .as_ref()
                .is_some_and(|n| n.is_empty() || n.chars().count() > 80)
        {
            return Err(RpcError::bad_request(
                "bots.createFromTemplate input is invalid",
            ));
        }
        let template = match builtin_templates()
            .into_iter()
            .find(|t| t.id == input.template_id)
        {
            Some(t) => Some(t),
            None => state
                .store
                .find_approved_template(&input.template_id)
                .await
                .map_err(bots2_error)?,
        };
        let Some(template) = template else {
            return Err(not_found_message("No template has that id."));
        };
        if template.version != input.version {
            return Ok(refusal(
                "PRECONDITION_FAILED",
                412,
                "This template changed. Look at it again before creating the bot.",
                "template_changed",
            ));
        }
        let name = input.name.clone().unwrap_or_else(|| template.name.clone());
        let (bot, created) = state
            .store
            .create_from_template_bot(&ctx.actor, &template, &name)
            .await
            .map_err(bots2_error)?;
        respond(CreateBotFromTemplateOutput { bot, created })
    })
    .await
}

fn require_admin(state: &Bots2State, ctx: &ActorContext) -> Result<(), RpcError> {
    if state.store.is_admin(&ctx.actor) {
        Ok(())
    } else {
        Err(forbidden("Admins only"))
    }
}

async fn bots_template_shares(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        require_admin(&state, &ctx)?;
        let input: TemplateSharesInput = if envelope_input(&body)? == Value::Null {
            TemplateSharesInput::default()
        } else {
            parse(&body, "bots.templateShares")?
        };
        let output = state
            .store
            .list_template_shares(input.status)
            .await
            .map_err(bots2_error)?;
        respond(output)
    })
    .await
}

const SHARE_ONLY_CREATOR: &str = "Only the person who made this bot can share it.";
const BOT_GONE: &str = "That bot no longer exists.";

async fn load_own_bot(
    state: &Bots2State,
    ctx: &ActorContext,
    bot_id: &str,
    include_archived: bool,
) -> Result<rakazo_contracts::bots::Bot, RpcError> {
    let bot = load_bot(state, ctx, bot_id, include_archived)
        .await
        .map_err(|_| not_found_message(BOT_GONE))?;
    if !is_creator(ctx, &bot) {
        return Err(forbidden(SHARE_ONLY_CREATOR));
    }
    Ok(bot)
}

async fn bots_share_template(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: ShareBotTemplateInput = parse(&body, "bots.shareTemplate")?;
        if input.summary.is_empty()
            || input.summary.chars().count() > 120
            || rakazo_contracts::bots_template::validate_no_nul(&input.summary).is_err()
        {
            return Err(RpcError::bad_request(
                "bots.shareTemplate input is invalid: summary",
            ));
        }
        // TS checks the admin roster before the bot (bot-template-shares.ts).
        if !state.store.has_admins() {
            return Err(conflict("This server has no admins to review shared bots."));
        }
        load_own_bot(&state, &ctx, &input.bot_id, false).await?;
        let draft = state
            .store
            .template_draft(&ctx.actor, &input.bot_id, false)
            .await
            .map_err(|_| not_found_message(BOT_GONE))?;
        if state.store.template_fingerprint(&draft) != input.fingerprint {
            return Ok(refusal(
                "CONFLICT",
                409,
                "This bot changed since you opened this. Send it again.",
                "template_changed",
            ));
        }
        if draft.name.trim().is_empty() {
            return Ok(refusal(
                "UNPROCESSABLE_CONTENT",
                422,
                "Give this bot a name before sharing it.",
                "template_no_name",
            ));
        }
        if draft.instructions.trim().is_empty() {
            return Ok(refusal(
                "UNPROCESSABLE_CONTENT",
                422,
                "Give this bot instructions before sharing it.",
                "template_no_instructions",
            ));
        }
        let content = BotTemplateContent {
            summary: input.summary.clone(),
            ..draft
        };
        if !template_content_is_valid(&content) {
            return Ok(refusal(
                "UNPROCESSABLE_CONTENT",
                422,
                "Check the summary, then send it again.",
                "template_invalid",
            ));
        }
        // TS assertNothingPersonal scans for credentials/paths; no scanner
        // seam exists in memory yet (documented simplification).
        let share = state
            .store
            .share_template(&ctx.actor, &input.bot_id, &input.summary)
            .await
            .map_err(bots2_error)?;
        respond(share)
    })
    .await
}

async fn bots_unshare_template(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.unshareTemplate")?;
        load_own_bot(&state, &ctx, &input.bot_id, true).await?;
        state
            .store
            .unshare_template(&ctx.actor, &input.bot_id)
            .await
            .map_err(|_| not_found_message(BOT_GONE))?;
        respond(OkOutput { ok: true })
    })
    .await
}

async fn bots_review_template_share(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        require_admin(&state, &ctx)?;
        let input: ReviewBotTemplateShareInput = parse(&body, "bots.reviewTemplateShare")?;
        let share = state
            .store
            .review_template_share(&input)
            .await
            .map_err(|err| match err {
                Bots2Err::Store(StoreError::NotFound) => {
                    not_found_message("That request was withdrawn.")
                }
                other => bots2_error(other),
            })?;
        respond(share)
    })
    .await
}

// -- agent imports ----------------------------------------------------------------

/// Manual `BotTemplateContent` bounds check (contracts validator rules;
/// the `validator` crate is not a direct dependency of this binary).
fn template_content_is_valid(content: &BotTemplateContent) -> bool {
    let len = |s: &str| s.chars().count();
    (1..=80).contains(&len(&content.name))
        && (1..=120).contains(&len(&content.summary))
        && content
            .sample
            .as_ref()
            .is_none_or(|s| (1..=2000).contains(&len(s)))
        && len(&content.description) <= 4000
        && (1..=20_000).contains(&len(&content.instructions))
        && content.skills.len() <= 5
        && content.routines.len() <= 5
        && content.apps.len() <= 6
}

const AGENT_IMPORT_MAX_FILE_LENGTH: usize = 100_000;
const GROK_BOT_EXPORT_MAX_LENGTH: usize = 1_000_000;
const AGENT_IMPORT_MAX_TOTAL_LENGTH: usize = 4_000_000;
const AGENT_IMPORT_MAX_PATH_LENGTH: usize = 300;

fn validate_import_files(files: &[AgentImportFile]) -> Result<(), String> {
    if files.is_empty() {
        return Err("Import at least one file.".into());
    }
    if files.len() > AGENT_IMPORT_MAX_FILES {
        return Err("Too many files to import at once.".into());
    }
    let mut total = 0usize;
    let mut seen = std::collections::HashSet::new();
    for file in files {
        if file.path.is_empty()
            || file.path.chars().count() > AGENT_IMPORT_MAX_PATH_LENGTH
            || !is_agent_import_path(&file.path)
        {
            return Err("Only relative Markdown and agent settings files can be imported.".into());
        }
        let is_export =
            file.path == "grok-bot-export.json" || file.path == "rakazo-bot-export.json";
        let limit = if is_export {
            GROK_BOT_EXPORT_MAX_LENGTH
        } else {
            AGENT_IMPORT_MAX_FILE_LENGTH
        };
        if file.content.chars().count() > limit {
            return Err("The file is too large to import.".into());
        }
        total += file.content.chars().count();
        if !seen.insert(file.path.clone()) {
            return Err("Each file can be sent once.".into());
        }
    }
    if total > AGENT_IMPORT_MAX_TOTAL_LENGTH {
        return Err("The files are too large to import.".into());
    }
    Ok(())
}

fn file_stem(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    base.strip_suffix(".md").unwrap_or(base).to_owned()
}

fn prettify_stem(stem: &str) -> String {
    stem.split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn first_heading(content: &str) -> Option<String> {
    content.lines().find_map(|line| {
        line.strip_prefix("# ")
            .map(|h| h.trim().to_owned())
            .filter(|h| !h.is_empty())
    })
}

fn frontmatter_value(content: &str, key: &str) -> Option<String> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(value) = line
            .strip_prefix(key)
            .and_then(|rest| rest.strip_prefix(':'))
            .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_owned())
            && !value.is_empty()
        {
            return Some(value);
        }
    }
    None
}

fn base_plan(source: AgentImportSource, suggested_name: String) -> AgentImportPlan {
    AgentImportPlan {
        source,
        suggested_name,
        suggested_description: String::new(),
        instructions: Vec::new(),
        memory: Vec::new(),
        skills: Vec::new(),
        model: None,
        mcp_servers: Vec::new(),
        routines: Vec::new(),
        api_keys: Vec::new(),
        leftovers: Vec::new(),
        workspace_files: Vec::new(),
        skipped: Vec::new(),
    }
}

fn instruction_item(
    id: &str,
    title: &str,
    content: &str,
    role: AgentImportInstructionRole,
) -> AgentImportInstruction {
    AgentImportInstruction {
        id: id.to_owned(),
        title: title.to_owned(),
        content: content.to_owned(),
        role,
        stock: false,
        contains_key: None,
        mentions: Vec::new(),
    }
}

/// Offline planner (TS `parseAgentImport` + settings readers, simplified):
/// rakazo/grok single-file exports, single documents, and folder layouts
/// (instructions/memory/skills/cron at plan level; credential values and
/// MCP servers never enter the plan — `includeSecrets` reads nothing).
fn build_import_plan(
    files: &[AgentImportFile],
    _include_secrets: bool,
) -> Result<AgentImportPlan, String> {
    validate_import_files(files)?;
    if let Some(export) = files.iter().find(|f| f.path == "rakazo-bot-export.json") {
        let manifest: RakazoBotImport = serde_json::from_str(&export.content)
            .map_err(|_| "That file is not a Rakazo bot export.".to_string())?;
        let mut plan = base_plan(AgentImportSource::Rakazo, manifest.bot.name.clone());
        plan.suggested_description = manifest.bot.description.clone();
        plan.instructions.push(instruction_item(
            "instructions",
            &manifest.bot.name,
            &manifest.bot.instructions,
            AgentImportInstructionRole::Working,
        ));
        plan.memory = manifest
            .memory
            .iter()
            .map(|m| AgentImportMemory {
                id: m.path.clone(),
                title: file_stem(&m.path),
                content: m.content.clone(),
                path: m.path.clone(),
                space_path: m.path.clone(),
                stock: false,
                contains_key: None,
            })
            .collect();
        plan.routines = manifest
            .routines
            .iter()
            .enumerate()
            .map(|(i, r)| AgentImportRoutine {
                id: format!("routine-{i}"),
                title: r.name.clone(),
                content: format!("{} ({})\n\n{}", r.crons.join(", "), r.timezone, r.prompt),
                warnings: Vec::new(),
                status: AgentImportStatus::NeedsSetup {
                    needs: vec![AgentImportNeed::TurnOn],
                },
            })
            .collect();
        for left_out in &manifest.left_out {
            let (path, reason) = match left_out {
                rakazo_contracts::integrations::RakazoBotImportLeftOut::Files => {
                    ("workspace files", AgentImportSkipReason::NotCopied)
                }
                rakazo_contracts::integrations::RakazoBotImportLeftOut::History => {
                    ("chat history", AgentImportSkipReason::NotCopied)
                }
            };
            plan.skipped.push(AgentImportSkipped {
                path: path.into(),
                reason,
            });
        }
        return Ok(plan);
    }
    if let Some(export) = files.iter().find(|f| f.path == "grok-bot-export.json") {
        let value: Value = serde_json::from_str(&export.content)
            .map_err(|_| "That file is not a Grok bot export.".to_string())?;
        let text = |keys: &[&str]| {
            keys.iter()
                .find_map(|k| value.get(*k).and_then(Value::as_str))
                .map(str::to_owned)
        };
        let Some(name) = text(&["name", "title", "botName"]) else {
            return Err("That file is not a Grok bot export.".into());
        };
        let Some(instructions) = text(&[
            "instructions",
            "persona",
            "systemPrompt",
            "system_prompt",
            "prompt",
        ]) else {
            return Err("That file is not a Grok bot export.".into());
        };
        let mut plan = base_plan(AgentImportSource::GrokBot, name.clone());
        plan.suggested_description = text(&["description"]).unwrap_or_default();
        plan.instructions.push(instruction_item(
            "instructions",
            &name,
            &instructions,
            AgentImportInstructionRole::Persona,
        ));
        return Ok(plan);
    }
    if files.len() == 1 && files[0].path.to_lowercase().ends_with(".md") {
        let file = &files[0];
        let name =
            first_heading(&file.content).unwrap_or_else(|| prettify_stem(&file_stem(&file.path)));
        let mut plan = base_plan(AgentImportSource::Document, name);
        plan.instructions.push(instruction_item(
            &file.path,
            &file_stem(&file.path),
            &file.content,
            AgentImportInstructionRole::Working,
        ));
        return Ok(plan);
    }
    let source = if files
        .iter()
        .any(|f| f.path.ends_with("config.yaml") || f.path.ends_with("auth.json"))
    {
        AgentImportSource::Hermes
    } else {
        AgentImportSource::Openclaw
    };
    let mut plan = base_plan(source, "Imported bot".into());
    const PERSONA_FILES: &[&str] = &["SOUL.md", "IDENTITY.md", "BOOTSTRAP.md"];
    for file in files {
        let base = file.path.rsplit('/').next().unwrap_or(&file.path);
        let lower_path = file.path.to_lowercase();
        if file.path == "cron/jobs.json" {
            plan.routines.push(AgentImportRoutine {
                id: file.path.clone(),
                title: "Scheduled jobs".into(),
                content: file.content.clone(),
                warnings: Vec::new(),
                status: AgentImportStatus::NeedsSetup {
                    needs: vec![AgentImportNeed::TurnOn],
                },
            });
        } else if (lower_path.ends_with("skill.md") && file.path.contains("skills/"))
            || (file.path.starts_with("skills/") && lower_path.ends_with(".md"))
        {
            let name =
                frontmatter_value(&file.content, "name").unwrap_or_else(|| file_stem(&file.path));
            plan.skills.push(AgentImportSkill {
                id: file.path.clone(),
                title: name.clone(),
                name,
                description: frontmatter_value(&file.content, "description").unwrap_or_default(),
                content: file.content.clone(),
                warnings: Vec::new(),
                status: AgentImportStatus::Ready,
                contains_key: None,
            });
        } else if base == "MEMORY.md" || file.path.starts_with("memory/") {
            plan.memory.push(AgentImportMemory {
                id: file.path.clone(),
                title: file_stem(&file.path),
                content: file.content.clone(),
                path: base.to_owned(),
                space_path: base.to_owned(),
                stock: false,
                contains_key: None,
            });
        } else if lower_path.ends_with(".md") && !file.path.contains('/') {
            let role = if PERSONA_FILES.contains(&base) {
                AgentImportInstructionRole::Persona
            } else {
                AgentImportInstructionRole::Working
            };
            if base == "IDENTITY.md"
                && let Some(named) = file.content.lines().find_map(|line| {
                    line.strip_prefix("Name:")
                        .map(|v| v.trim().to_owned())
                        .filter(|v| !v.is_empty())
                })
            {
                plan.suggested_name = named;
            }
            plan.instructions.push(instruction_item(
                &file.path,
                &file_stem(&file.path),
                &file.content,
                role,
            ));
        } else if lower_path.ends_with(".md") {
            plan.skipped.push(AgentImportSkipped {
                path: file.path.clone(),
                reason: AgentImportSkipReason::InvalidFile,
            });
        } else {
            plan.skipped.push(AgentImportSkipped {
                path: file.path.clone(),
                reason: AgentImportSkipReason::Runtime,
            });
        }
    }
    if plan.suggested_name == "Imported bot"
        && let Some(first) = plan.instructions.first()
    {
        plan.suggested_name = first.title.clone();
    }
    Ok(plan)
}

fn import_digest(files: &[AgentImportFile], extra: &str) -> String {
    let mut text = extra.to_owned();
    for file in files {
        text.push('\n');
        text.push_str(&file.path);
        text.push('\n');
        text.push_str(&file.content);
    }
    fnv_hex(&text)
}

fn joined_instructions(plan: &AgentImportPlan, ids: &[String]) -> String {
    plan.instructions
        .iter()
        .filter(|item| ids.iter().any(|id| id == &item.id))
        .map(|item| item.content.clone())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// TS `selected()` refusals: unknown/repeated ids, blocking warnings.
fn check_selection(
    plan: &AgentImportPlan,
    selection: &AgentImportSelection,
) -> Result<(), (String, String)> {
    let mismatch = || {
        (
            "The selection does not match the files.".to_string(),
            "selection_mismatch".to_string(),
        )
    };
    let check = |ids: &[String], known: Vec<String>| -> Result<(), (String, String)> {
        let known: std::collections::HashSet<&str> = known.iter().map(String::as_str).collect();
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !known.contains(id.as_str()) || !seen.insert(id.clone()) {
                return Err(mismatch());
            }
        }
        Ok(())
    };
    check(
        &selection.instructions,
        plan.instructions.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.skills,
        plan.skills.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.routines,
        plan.routines.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.mcp_servers,
        plan.mcp_servers.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.api_keys,
        plan.api_keys.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.leftovers,
        plan.leftovers.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection.workspace_files,
        plan.workspace_files.iter().map(|i| i.id.clone()).collect(),
    )?;
    check(
        &selection
            .memory
            .iter()
            .map(|m| m.id.clone())
            .collect::<Vec<_>>(),
        plan.memory.iter().map(|i| i.id.clone()).collect(),
    )?;
    let blocking = |warnings: &[AgentImportWarning]| {
        warnings.contains(&AgentImportWarning::UnsupportedCommand)
    };
    if plan
        .mcp_servers
        .iter()
        .filter(|s| selection.mcp_servers.contains(&s.id))
        .any(|s| blocking(&s.warnings))
    {
        return Err((
            "That MCP server cannot run here.".into(),
            "cannot_run_here".into(),
        ));
    }
    if plan
        .skills
        .iter()
        .filter(|s| selection.skills.contains(&s.id))
        .any(|s| blocking(&s.warnings))
    {
        return Err((
            "That item cannot work here.".into(),
            "cannot_run_here".into(),
        ));
    }
    Ok(())
}

fn validate_import_key(key: &str) -> Result<(), String> {
    let trimmed = key.trim();
    let len = trimmed.chars().count();
    if !(8..=100).contains(&len) {
        return Err("That import key is invalid.".into());
    }
    if trimmed.starts_with("template:") {
        return Err("That import key is reserved.".into());
    }
    Ok(())
}

async fn bots_import_preview(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let _ = &state;
    run_rpc(async {
        let _ctx = require_actor(&actor)?;
        let input: AgentImportPreviewInput = parse(&body, "bots.importPreview")?;
        let plan = build_import_plan(&input.files, input.include_secrets)
            .map_err(RpcError::bad_request)?;
        respond(plan)
    })
    .await
}

async fn bots_import_create(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: AgentImportCreateInput = parse(&body, "bots.importCreate")?;
        if let Some(key) = &input.import_key {
            validate_import_key(key).map_err(RpcError::bad_request)?;
        }
        let name = input.name.trim().to_owned();
        if name.is_empty() || name.chars().count() > 80 {
            return Err(RpcError::bad_request("This bot has no name."));
        }
        let plan = build_import_plan(&input.files, input.include_secrets)
            .map_err(RpcError::bad_request)?;
        let selection = &input.selection;
        if let Err((message, reason)) = check_selection(&plan, selection) {
            return Ok(refusal("BAD_REQUEST", 400, &message, &reason));
        }
        let instructions = joined_instructions(&plan, &selection.instructions);
        if instructions.chars().count() > 20_000 {
            return Ok(refusal(
                "BAD_REQUEST",
                400,
                "Those instructions are too long to import.",
                "instructions_too_long",
            ));
        }
        let computer_mode = match &input.computer_mode {
            Some(raw) => Some(
                serde_json::from_value::<ComputerMode>(Value::String(raw.clone())).map_err(
                    |err| RpcError::bad_request(format!("computerMode is invalid: {err}")),
                )?,
            ),
            None => None,
        };
        let digest = import_digest(
            &input.files,
            &serde_json::to_string(&json!({
                "name": name,
                "description": input.description,
                "selection": input.selection,
            }))
            .unwrap_or_default(),
        );
        match state
            .store
            .import_bot(
                &ctx.actor,
                input.import_key.as_deref(),
                &digest,
                &CreateBotInput {
                    name,
                    description: input.description.trim().to_owned(),
                    instructions,
                    color: input.color.clone(),
                    computer_mode,
                    ..CreateBotInput::default()
                },
            )
            .await
        {
            Ok(bot) => respond(bot),
            Err(Bots2Err::Store(StoreError::Conflict(message)))
                if message == IMPORT_REUSED_MESSAGE =>
            {
                Ok(refusal("CONFLICT", 409, &message, "import_reused"))
            }
            Err(other) => Err(bots2_error(other)),
        }
    })
    .await
}

async fn bots_import_many(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: AgentImportManyInput = parse(&body, "bots.importMany")?;
        if input.agents.is_empty() || input.agents.len() > 100 {
            return Err(RpcError::bad_request(
                "agents must contain 1 to 100 entries",
            ));
        }
        let mut total_files = 0usize;
        let mut total_chars = 0usize;
        for agent in &input.agents {
            validate_import_key(&agent.import_key).map_err(RpcError::bad_request)?;
            total_files += agent.files.len();
            total_chars += agent
                .files
                .iter()
                .map(|f| f.content.chars().count())
                .sum::<usize>();
        }
        if total_files > AGENT_IMPORT_MAX_FILES {
            return Err(RpcError::bad_request("Too many files to import at once."));
        }
        if total_chars > AGENT_IMPORT_MAX_TOTAL_LENGTH {
            return Err(RpcError::bad_request("The files are too large to import."));
        }
        let reason_entry = |error: String, reason: &str| ImportManyResultItem::Error {
            error,
            data: Some(
                [("reason".to_string(), json!(reason))]
                    .into_iter()
                    .collect(),
            ),
        };
        let mut results: Vec<ImportManyResultItem> = Vec::new();
        for agent in &input.agents {
            let entry = (async || -> ImportManyResultItem {
                let plan = match build_import_plan(&agent.files, false) {
                    Ok(plan) => plan,
                    Err(message) => {
                        return ImportManyResultItem::Error {
                            error: message,
                            data: None,
                        };
                    }
                };
                let name = plan.suggested_name.trim().to_owned();
                if name.is_empty() || name.chars().count() > 80 {
                    return reason_entry("This bot has no name.".into(), "name_required");
                }
                let workspace_ids = agent.workspace_files.clone().unwrap_or_default();
                let allowed: std::collections::HashSet<&str> =
                    plan.workspace_files.iter().map(|f| f.id.as_str()).collect();
                if workspace_ids
                    .iter()
                    .any(|id| !allowed.contains(id.as_str()))
                {
                    return reason_entry(
                        "The selection does not match the files.".into(),
                        "selection_mismatch",
                    );
                }
                let all_instructions: Vec<String> =
                    plan.instructions.iter().map(|i| i.id.clone()).collect();
                let instructions = joined_instructions(&plan, &all_instructions);
                if instructions.chars().count() > 20_000 {
                    return reason_entry(
                        "Those instructions are too long to import.".into(),
                        "instructions_too_long",
                    );
                }
                let digest = import_digest(&agent.files, &workspace_ids.join(","));
                match state
                    .store
                    .import_bot(
                        &ctx.actor,
                        Some(&agent.import_key),
                        &digest,
                        &CreateBotInput {
                            name,
                            description: plan
                                .suggested_description
                                .trim()
                                .chars()
                                .take(4000)
                                .collect(),
                            instructions,
                            ..CreateBotInput::default()
                        },
                    )
                    .await
                {
                    Ok(bot) => ImportManyResultItem::Bot { bot },
                    Err(Bots2Err::Store(StoreError::Conflict(message)))
                        if message == IMPORT_REUSED_MESSAGE =>
                    {
                        reason_entry(message, "import_reused")
                    }
                    Err(err) => ImportManyResultItem::Error {
                        error: bots2_error(err).message,
                        data: None,
                    },
                }
            })()
            .await;
            results.push(entry);
        }
        respond(results)
    })
    .await
}

async fn bots_import_groups(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(async {
        let ctx = require_actor(&actor)?;
        let input: AgentImportGroupsInput = parse(&body, "bots.importGroups")?;
        if input.groups.is_empty() || input.groups.len() > 100 {
            return Err(RpcError::bad_request(
                "groups must contain 1 to 100 entries",
            ));
        }
        for group in &input.groups {
            let name = group.name.trim();
            if name.is_empty() || name.chars().count() > 80 {
                return Err(RpcError::bad_request(
                    "Group name must be 1 to 80 characters",
                ));
            }
        }
        let mut existing = state
            .store
            .list_groups_active(&ctx.actor)
            .await
            .map_err(bots2_error)?;
        let mut results: Vec<ImportGroupsResultItem> = Vec::new();
        for item in &input.groups {
            let mut bot_ids: Vec<String> = Vec::new();
            for id in &item.bot_ids {
                let text = id.as_str().to_owned();
                if !bot_ids.contains(&text) {
                    bot_ids.push(text);
                }
            }
            if bot_ids.len() < 2 {
                results.push(ImportGroupsResultItem::Error {
                    error: "A group needs at least 2 imported bots.".into(),
                    data: Some(
                        [("reason".to_string(), json!("group_too_few_members"))]
                            .into_iter()
                            .collect(),
                    ),
                });
                continue;
            }
            if bot_ids.len() > GROUP_MEMBER_MAX {
                results.push(ImportGroupsResultItem::Error {
                    error: format!("A group can have at most {GROUP_MEMBER_MAX} bots."),
                    data: Some(
                        [("reason".to_string(), json!("group_too_many_members"))]
                            .into_iter()
                            .collect(),
                    ),
                });
                continue;
            }
            let same_members = |left: &[String], right: &[String]| {
                left.len() == right.len() && left.iter().all(|id| right.contains(id))
            };
            if let Some(found) = existing.iter().find(|g| {
                g.name.trim().to_lowercase() == item.name.trim().to_lowercase()
                    && same_members(
                        &g.members
                            .iter()
                            .map(|m| m.bot_id.as_str().to_owned())
                            .collect::<Vec<_>>(),
                        &bot_ids,
                    )
            }) {
                results.push(ImportGroupsResultItem::Group {
                    group: serde_json::to_value(found).expect("group serializes"),
                });
                continue;
            }
            match state
                .store
                .create_group_validated(&ctx.actor, &item.name, &bot_ids)
                .await
            {
                Ok(group) => {
                    results.push(ImportGroupsResultItem::Group {
                        group: serde_json::to_value(&group).expect("group serializes"),
                    });
                    existing.push(group);
                }
                Err(Bots2Err::Store(StoreError::NotFound)) => {
                    results.push(ImportGroupsResultItem::Error {
                        error: "A group member bot was not found.".into(),
                        data: None,
                    });
                }
                Err(err) => results.push(ImportGroupsResultItem::Error {
                    error: bots2_error(err).message,
                    data: None,
                }),
            }
        }
        respond(results)
    })
    .await
}

/// Inbound email domain for the PG twin (TS `env.inboundEmail` from
/// `INBOUND_EMAIL_DOMAIN`, env.ts `inboundEmailFromEnv`; the memory
/// store's `RAKAZO_INBOUND_EMAIL_DOMAIN` seam name is the fallback).
fn pg_inbound_email_domain() -> Option<String> {
    std::env::var("INBOUND_EMAIL_DOMAIN")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("RAKAZO_INBOUND_EMAIL_DOMAIN")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .map(|v| v.trim().to_lowercase())
}

/// Published inbound origin for webhook URLs (TS
/// `env.publishedInboundOrigin` from the ingress provider's
/// `INGRESS_PUBLIC_URL`, packages/adapters ingress-factory.ts).
fn pg_published_inbound_origin() -> Option<String> {
    std::env::var("INGRESS_PUBLIC_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| {
            std::env::var("RAKAZO_PUBLISHED_INBOUND_ORIGIN")
                .ok()
                .filter(|v| !v.trim().is_empty())
        })
        .map(|v| v.trim().trim_end_matches('/').to_owned())
}

/// Admin roster for the PG twin (TS `RAKAZO_ADMIN_EMAILS`, env.ts:
/// comma/whitespace list, lowercased; `isAdmin` matches the actor's
/// verified email — the session email stands in, as in memory).
fn pg_admin_emails() -> Vec<String> {
    std::env::var("RAKAZO_ADMIN_EMAILS")
        .unwrap_or_default()
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(|part| part.to_lowercase())
        .collect()
}

fn pg_id_of(value: &str) -> rakazo_contracts::ids::Id {
    rakazo_contracts::ids::Id::new(value.to_owned())
        .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("unknown").expect("non-empty"))
}

fn pg_text_to_enum<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value::<T>(serde_json::Value::String(text.to_owned())).ok()
}

fn pg_enum_to_text<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
}

/// Postgres twin of the bots2 slice of `InMemoryStore` (see module doc).
/// Bot reads extend `store_pg`'s `BOT_SELECT` shape with the two
/// bots2-only columns (`browserEgress`, `webhookSecretId`) and the
/// linked computer's scope, decoded by [`PgBots2Store::row_to_bot2`].
pub struct PgBots2Store {
    inner: Arc<PgStore>,
    pool: PgPool,
    admin_emails: Vec<String>,
    counter: AtomicU64,
    /// Raw `ENCRYPTION_KEY` env string for TS-format secret sealing
    /// (`EncryptedSecretStore`); `None` in plaintext dev mode.
    encryption_key: Option<String>,
}

impl PgBots2Store {
    pub fn new(inner: Arc<PgStore>) -> Self {
        let pool = inner.pool().clone();
        Self {
            inner,
            pool,
            admin_emails: pg_admin_emails(),
            counter: AtomicU64::new(0),
            encryption_key: std::env::var("ENCRYPTION_KEY")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        }
    }

    pub fn with_encryption_key(mut self, key: Option<String>) -> Self {
        self.encryption_key = key;
        self
    }

    fn next_counter(&self) -> u64 {
        self.counter.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn new_id(&self, prefix: &str) -> String {
        // Durable ids are OS-random (review C1): per-process counters
        // collide across replicas/restarts. Counter still sequences
        // unrelated in-memory ordering uses (webhook secrets etc.).
        crate::store_pg::unique_id(prefix)
    }

    fn next_webhook_secret(&self, bot_id: &str) -> String {
        let seed = format!(
            "{bot_id}:{}:{}",
            self.next_counter(),
            crate::store::now_iso()
        );
        format!("whsec_{}", fnv_hex(&seed))
    }

    pub fn is_admin(&self, actor: &Actor) -> bool {
        let email = actor.email.to_lowercase();
        self.admin_emails.iter().any(|a| a == &email)
    }

    pub fn has_admins(&self) -> bool {
        !self.admin_emails.is_empty()
    }
}

/// Bot select for bots2 reads: `store_pg::BOT_SELECT` columns plus
/// `browserEgress`/`webhookSecretId` and the linked computer scope
/// (TS `bot.computer.scope` derives `computerMode`).
pub const BOT2_SELECT: &str = r#"SELECT b."id" AS id, b."spaceId" AS space_id, b."userId" AS owner_id,
  b."name" AS name, b."description" AS description, b."instructions" AS instructions,
  b."instructionHistory"::text AS instruction_history_text,
  b."color" AS color, b."avatarSet" AS avatar_set, b."avatarSetPinned" AS avatar_set_pinned,
  b."notifyOnFinish" AS notify_on_finish, b."pinned" AS pinned, b."sectionId" AS section_id,
  b."archivedAt" AS archived_at, b."parentBotId" AS parent_bot_id,
  b."memoryScope" AS memory_scope, b."spawnKey" AS spawn_key,
  b."createdAt" AS created_at, b."updatedAt" AS updated_at,
  b."voiceId" AS voice_id, b."autoSpeak" AS auto_speak,
  b."modelProvider" AS model_provider, b."modelId" AS model_id,
  b."modelCredentialId" AS model_credential_id, b."thinkingLevel" AS thinking_level,
  b."teamChatAmbientEnabled" AS team_chat_ambient_enabled, b."teamChatRules" AS team_chat_rules,
  b."crossSpaceCommunication" AS cross_space_communication,
  b."dailyCheckIns" AS daily_check_ins, b."fleetManagement" AS fleet_management,
  b."replyMode" AS reply_mode, b."conversationMode" AS conversation_mode,
  b."disabledBuiltinTools" AS disabled_builtin_tools,
  b."browserEgress"::text AS browser_egress_text,
  b."webhookSecretId" AS webhook_secret_id,
  c."scope" AS computer_scope,
  t."id" AS thread_id, lm."blocks"::text AS latest_blocks_text,
  COALESCE(tr."unread", FALSE) AS read_unread, tr."snoozedUntil" AS read_snoozed_until
  FROM "bots" b
  LEFT JOIN "computers" c ON c."id" = b."computerId"
  LEFT JOIN "threads" t ON t."botId" = b."id"
  LEFT JOIN "thread_reads" tr ON tr."threadId" = t."id" AND tr."userId" = $2
  LEFT JOIN LATERAL (
    SELECT m."blocks" FROM "messages" m WHERE m."threadId" = t."id"
    ORDER BY m."seq" DESC LIMIT 1
  ) lm ON TRUE"#;

fn bot2_get_sql() -> String {
    format!(
        "{BOT2_SELECT} WHERE b.\"spaceId\" = $1 AND b.\"id\" = $4 \
         AND ($3 OR b.\"archivedAt\" IS NULL)"
    )
}

fn bot2_list_archived_sql() -> String {
    format!(
        "{BOT2_SELECT} WHERE b.\"spaceId\" = $1 AND b.\"archivedAt\" IS NOT NULL \
         ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC"
    )
}

pub const BOT2_ARCHIVE_SQL: &str = r#"UPDATE "bots"
  SET "archivedAt" = $3, "updatedAt" = $3
  WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#;
pub const BOT2_RESTORE_SQL: &str = r#"UPDATE "bots"
  SET "archivedAt" = NULL, "updatedAt" = $3
  WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NOT NULL"#;
pub const BOT2_DUPLICATE_FIELDS_SQL: &str = r#"UPDATE "bots" SET
  "modelProvider" = $2, "modelId" = $3, "modelCredentialId" = $4,
  "disabledBuiltinTools" = $5, "replyMode" = $6, "avatarSet" = $7,
  "avatarSetPinned" = $8, "updatedAt" = $9 WHERE "id" = $1"#;
pub fn bot2_db_err(e: &sqlx::Error) -> Bots2Err {
    Bots2Err::Db(e.to_string())
}

fn bot2_not_found<T>() -> Result<T, Bots2Err> {
    Err(Bots2Err::Store(StoreError::NotFound))
}

impl PgBots2Store {
    /// Decode one bot row selected by [`BOT2_SELECT`] (mirrors
    /// `store_pg::PgStore::row_to_bot`, plus bots2 columns).
    fn row_to_bot2(row: &sqlx::postgres::PgRow) -> Result<Bot, Bots2Err> {
        let get_str = |name: &str| row.try_get::<String, _>(name).map_err(|e| bot2_db_err(&e));
        let get_opt = |name: &str| {
            row.try_get::<Option<String>, _>(name)
                .map_err(|e| bot2_db_err(&e))
        };
        let get_ts = |name: &str| {
            row.try_get::<Option<DateTime<Utc>>, _>(name)
                .map_err(|e| bot2_db_err(&e))
        };
        let history_text: String = row
            .try_get("instruction_history_text")
            .map_err(|e| bot2_db_err(&e))?;
        let instruction_history = if history_text.trim() == "[]" {
            None
        } else {
            Some(
                serde_json::from_str(&history_text)
                    .map_err(|e| Bots2Err::Db(format!("instructionHistory: {e}")))?,
            )
        };
        let avatar_text: String = row.try_get("avatar_set").map_err(|e| bot2_db_err(&e))?;
        let tools: Vec<String> = row
            .try_get("disabled_builtin_tools")
            .map_err(|e| bot2_db_err(&e))?;
        let latest_blocks: Option<String> = row
            .try_get("latest_blocks_text")
            .map_err(|e| bot2_db_err(&e))?;
        let preview = latest_blocks
            .as_deref()
            .and_then(|t| {
                serde_json::from_str::<Vec<rakazo_contracts::threads_message_blocks::MessageBlock>>(
                    t,
                )
                .ok()
            })
            .and_then(|blocks| {
                blocks.into_iter().find_map(|b| match b {
                    rakazo_contracts::threads_message_blocks::MessageBlock::Text {
                        text, ..
                    } => Some(text),
                    _ => None,
                })
            })
            .unwrap_or_default();
        let thinking_text: Option<String> =
            row.try_get("thinking_level").map_err(|e| bot2_db_err(&e))?;
        let memory_text: Option<String> =
            row.try_get("memory_scope").map_err(|e| bot2_db_err(&e))?;
        let scope_text: Option<String> =
            row.try_get("computer_scope").map_err(|e| bot2_db_err(&e))?;
        let webhook_secret_id: Option<String> = row
            .try_get("webhook_secret_id")
            .map_err(|e| bot2_db_err(&e))?;
        Ok(Bot {
            meetings_enabled: None,
            id: get_str("id")?,
            space_id: get_str("space_id")?,
            owner_id: get_opt("owner_id")?,
            name: get_str("name")?,
            title: String::new(),
            description: get_str("description")?,
            instructions: get_str("instructions")?,
            instruction_history,
            color: get_str("color")?,
            avatar_set: Some(resolve_bot_avatar_set(Some(&avatar_text))),
            avatar_set_pinned: Some(
                row.try_get::<bool, _>("avatar_set_pinned")
                    .map_err(|e| bot2_db_err(&e))?,
            ),
            default_avatar_set: None,
            notify_on_finish: row
                .try_get::<bool, _>("notify_on_finish")
                .map_err(|e| bot2_db_err(&e))?,
            pinned: row
                .try_get::<bool, _>("pinned")
                .map_err(|e| bot2_db_err(&e))?,
            section_id: get_opt("section_id")?,
            archived_at: get_ts("archived_at")?.map(iso_of),
            unread: row
                .try_get::<bool, _>("read_unread")
                .map_err(|e| bot2_db_err(&e))?,
            snoozed_until: get_ts("read_snoozed_until")?.map(|ts| Some(iso_of(ts))),
            parent_bot_id: get_opt("parent_bot_id")?,
            memory_scope: memory_text
                .as_deref()
                .and_then(pg_text_to_enum::<MemoryScopeSchema>),
            thread_id: get_opt("thread_id")?.unwrap_or_default(),
            preview,
            status: "idle".into(),
            thread_status: None,
            run_error_id: None,
            computer_mode: if scope_text.as_deref() == Some("dedicated") {
                ComputerMode::Dedicated
            } else {
                ComputerMode::Team
            },
            updated_at: get_ts("updated_at")?.map(iso_of).unwrap_or_default(),
            created_at: get_ts("created_at")?.map(iso_of).unwrap_or_default(),
            voice_id: get_opt("voice_id")?,
            auto_speak: row
                .try_get::<bool, _>("auto_speak")
                .map_err(|e| bot2_db_err(&e))?,
            model_provider: get_opt("model_provider")?,
            model_id: get_opt("model_id")?,
            model_credential_id: get_opt("model_credential_id")?.map(Some),
            thinking_level: thinking_text
                .as_deref()
                .and_then(pg_text_to_enum::<ThinkingLevel>),
            team_chat_ambient_enabled: row
                .try_get::<bool, _>("team_chat_ambient_enabled")
                .map_err(|e| bot2_db_err(&e))?,
            team_chat_rules: get_str("team_chat_rules")?,
            cross_space_communication: Some(
                row.try_get::<bool, _>("cross_space_communication")
                    .map_err(|e| bot2_db_err(&e))?,
            ),
            daily_check_ins: Some(
                row.try_get::<bool, _>("daily_check_ins")
                    .map_err(|e| bot2_db_err(&e))?,
            ),
            fleet_management: row
                .try_get::<bool, _>("fleet_management")
                .map_err(|e| bot2_db_err(&e))?,
            reply_mode: pg_text_to_enum::<ReplyMode>(&get_str("reply_mode")?).unwrap_or_default(),
            conversation_mode: pg_text_to_enum::<ConversationMode>(&get_str("conversation_mode")?)
                .unwrap_or_default(),
            can_change_conversation_mode: None,
            disabled_builtin_tools: tools,
            webhook_configured: webhook_secret_id.is_some(),
            spawn_key: get_opt("spawn_key")?,
            incoming_call: None,
        })
    }

    pub async fn get_bot2(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<Bot, Bots2Err> {
        let row = sqlx::query(sqlx::AssertSqlSafe(bot2_get_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(include_archived)
            .bind(bot_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => Self::row_to_bot2(&r),
            None => bot2_not_found(),
        }
    }
}

impl PgBots2Store {
    pub async fn list_archived_bots_pg(&self, actor: &Actor) -> Result<Vec<Bot>, Bots2Err> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(bot2_list_archived_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        let mut out = Vec::new();
        for row in &rows {
            let mut bot = Self::row_to_bot2(row)?;
            bot.instruction_history = None;
            out.push(bot);
        }
        Ok(out)
    }

    pub async fn archive_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        self.get_bot2(actor, bot_id, true).await?;
        sqlx::query(BOT2_ARCHIVE_SQL)
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .bind(Utc::now())
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        Ok(())
    }

    pub async fn restore_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        self.get_bot2(actor, bot_id, true).await?;
        sqlx::query(BOT2_RESTORE_SQL)
            .bind(bot_id)
            .bind(actor.space_id.as_str())
            .bind(Utc::now())
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        Ok(())
    }

    pub async fn duplicate_bot_pg(&self, actor: &Actor, bot_id: &str) -> Result<Bot, Bots2Err> {
        let source = self.get_bot2(actor, bot_id, false).await?;
        let label = source.name.trim();
        let name = if label.is_empty() {
            String::new()
        } else {
            let cut: String = label.chars().take(75).collect();
            format!("{cut} copy")
        };
        let dup = self
            .inner
            .create_bot(
                actor,
                &CreateBotInput {
                    name,
                    description: source.description.clone(),
                    instructions: source.instructions.clone(),
                    notify_on_finish: source.notify_on_finish,
                    daily_check_ins: source.daily_check_ins,
                    fleet_management: Some(source.fleet_management),
                    color: Some(source.color.clone()),
                    computer_mode: Some(source.computer_mode),
                    conversation_mode: Some(source.conversation_mode),
                    ..CreateBotInput::default()
                },
            )
            .await
            .map_err(Bots2Err::from)?;
        let avatar_text = source
            .avatar_set
            .as_ref()
            .and_then(|s| serde_json::to_value(s).ok())
            .and_then(|v| v.as_str().map(str::to_owned));
        sqlx::query(BOT2_DUPLICATE_FIELDS_SQL)
            .bind(&dup.id)
            .bind(source.model_provider.as_deref())
            .bind(source.model_id.as_deref())
            .bind(
                source
                    .model_credential_id
                    .as_ref()
                    .and_then(|v| v.as_deref()),
            )
            .bind(&source.disabled_builtin_tools)
            .bind(pg_enum_to_text(&source.reply_mode).unwrap_or_else(|| "chat".into()))
            .bind(avatar_text.as_deref().unwrap_or("organic"))
            .bind(source.avatar_set_pinned.unwrap_or(false))
            .bind(Utc::now())
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        self.get_bot2(actor, &dup.id, false).await
    }

    pub async fn groups_removed_by_deleting_bot_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Vec<rakazo_contracts::bots_rpc::RemovePreviewEntry>, Bots2Err> {
        self.get_bot2(actor, bot_id, true).await?;
        let groups = sqlx::query(
            r#"SELECT g."id" AS id, g."name" AS name FROM "chat_groups" g
               JOIN "chat_group_members" m ON m."groupId" = g."id"
               WHERE g."spaceId" = $1 AND m."botId" = $2
               ORDER BY g."name" ASC, g."id" ASC"#,
        )
        .bind(actor.space_id.as_str())
        .bind(bot_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let mut out = Vec::new();
        for group in &groups {
            let gid: String = group.try_get("id").map_err(|e| bot2_db_err(&e))?;
            let gname: String = group.try_get("name").map_err(|e| bot2_db_err(&e))?;
            let active: i64 = sqlx::query(
                r#"SELECT COUNT(*) AS c FROM "chat_group_members" m
                   JOIN "bots" b ON b."id" = m."botId"
                   WHERE m."groupId" = $1 AND m."botId" <> $2
                     AND b."archivedAt" IS NULL"#,
            )
            .bind(&gid)
            .bind(bot_id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?
            .try_get("c")
            .map_err(|e| bot2_db_err(&e))?;
            if active < GROUP_MEMBER_MIN as i64 {
                out.push(rakazo_contracts::bots_rpc::RemovePreviewEntry {
                    id: gid,
                    name: gname,
                });
            }
        }
        Ok(out)
    }
}

impl PgBots2Store {
    pub async fn restore_instructions_pg(
        &self,
        actor: &Actor,
        input: &RestoreInstructionsInput,
    ) -> Result<Bot, Bots2Err> {
        let bot = self.get_bot2(actor, &input.bot_id, false).await?;
        if bot.instructions != input.expected_instructions {
            return Err(Bots2Err::Store(StoreError::Conflict(
                "Instructions changed; review the current instructions first.".into(),
            )));
        }
        let history: Vec<InstructionVersion> = bot.instruction_history.clone().unwrap_or_default();
        if input.undo == Some(true)
            && history.last().map(|v| v.id.as_str()) != Some(input.version_id.as_str())
        {
            return Err(Bots2Err::Store(StoreError::Conflict(
                "Instructions changed; review the current instructions first.".into(),
            )));
        }
        let restored = history
            .iter()
            .find(|v| v.id == input.version_id)
            .map(|v| v.instructions.clone())
            .filter(|text| text.chars().count() <= 20_000)
            .ok_or_else(|| {
                Bots2Err::Store(StoreError::Conflict(
                    "Instruction version is unavailable or too large.".into(),
                ))
            })?;
        if restored == bot.instructions {
            return Ok(bot);
        }
        let mut next_history = history;
        next_history.push(InstructionVersion {
            id: self.new_id("instr"),
            instructions: bot.instructions.clone(),
            reason: "Restore".into(),
            created_at: crate::store::now_iso(),
        });
        while next_history.len() > 20 {
            next_history.remove(0);
        }
        let history_json =
            serde_json::to_string(&next_history).map_err(|e| Bots2Err::Db(e.to_string()))?;
        sqlx::query(
            r#"UPDATE "bots" SET "instructions" = $3,
               "instructionHistory" = $4::jsonb, "updatedAt" = $5
               WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
        )
        .bind(&input.bot_id)
        .bind(actor.space_id.as_str())
        .bind(&restored)
        .bind(&history_json)
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        self.get_bot2(actor, &input.bot_id, false).await
    }

    /// Same-mode switches answer the bot unchanged (the TS early
    /// return); a real switch links the ensured `computers` row in
    /// `PgStore::set_bot_computer` and re-reads the bot view.
    pub async fn set_computer_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> Result<Bot, Bots2Err> {
        let bot = self.get_bot2(actor, bot_id, false).await?;
        if bot.computer_mode == mode {
            return Ok(bot);
        }
        self.inner.set_bot_computer(actor, bot_id, mode).await?;
        self.get_bot2(actor, bot_id, false).await
    }

    pub async fn browser_egress_for_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(bool, Option<BrowserEgressSettings>), Bots2Err> {
        self.get_bot2(actor, bot_id, false).await?;
        let row = sqlx::query(
            r#"SELECT "browserEgress"::text AS egress_text FROM "bots" WHERE "id" = $1"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let text: Option<String> = match &row {
            Some(r) => r.try_get("egress_text").map_err(|e| bot2_db_err(&e))?,
            None => None,
        };
        let Some(text) = text.filter(|t| t.trim() != "null") else {
            return Ok((false, None));
        };
        let setting: BrowserEgressSettings =
            serde_json::from_str(&text).map_err(|e| Bots2Err::Db(format!("browserEgress: {e}")))?;
        let paired: bool = sqlx::query(
            r#"SELECT EXISTS(SELECT 1 FROM "user_devices"
               WHERE "id" = $1 AND "revokedAt" IS NULL) AS paired"#,
        )
        .bind(setting.device_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?
        .try_get("paired")
        .map_err(|e| bot2_db_err(&e))?;
        if paired {
            Ok((true, Some(setting)))
        } else {
            Ok((false, None))
        }
    }

    pub async fn clear_browser_egress_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(), Bots2Err> {
        self.get_bot2(actor, bot_id, false).await?;
        sqlx::query(
            r#"UPDATE "bots" SET "browserEgress" = NULL, "updatedAt" = $3
               WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
        )
        .bind(bot_id)
        .bind(actor.space_id.as_str())
        .bind(Utc::now())
        .execute(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        Ok(())
    }
}

impl PgBots2Store {
    pub async fn bot_email_name_pg(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        let row =
            sqlx::query(r#"SELECT "name" AS name FROM "bot_email_addresses" WHERE "botId" = $1"#)
                .bind(bot_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => Ok(Some(r.try_get("name").map_err(|e| bot2_db_err(&e))?)),
            None => Ok(None),
        }
    }

    pub async fn email_addresses_for_pg(
        &self,
        actor: &Actor,
    ) -> Result<Option<BotEmailAddresses>, Bots2Err> {
        let Some(domain) = pg_inbound_email_domain() else {
            return Ok(None);
        };
        let rows = sqlx::query(
            r#"SELECT e."name" AS email_name, b."id" AS bot_id, b."name" AS bot_name
               FROM "bot_email_addresses" e
               JOIN "bots" b ON b."id" = e."botId"
               WHERE b."spaceId" = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
               ORDER BY e."name" ASC"#,
        )
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let mut addresses = Vec::new();
        for row in &rows {
            let email_name: String = row.try_get("email_name").map_err(|e| bot2_db_err(&e))?;
            addresses.push(rakazo_contracts::bots_email::BotEmailAddressEntry {
                bot_id: row.try_get("bot_id").map_err(|e| bot2_db_err(&e))?,
                bot_name: row.try_get("bot_name").map_err(|e| bot2_db_err(&e))?,
                address: format!("{email_name}@{domain}"),
            });
        }
        Ok(Some(BotEmailAddresses { domain, addresses }))
    }

    pub async fn claim_email_address_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        raw_name: &str,
    ) -> Result<String, Bots2Err> {
        let name = parse_bot_email_name(raw_name).map_err(|_| {
            Bots2Err::Store(StoreError::BadRequest(
                "That address isn't available".into(),
            ))
        })?;
        self.get_bot2(actor, bot_id, false).await?;
        let no_domain = || {
            Bots2Err::Store(StoreError::BadRequest(
                "This server doesn't receive email.".into(),
            ))
        };
        if let Some(existing) = self.bot_email_name_pg(bot_id).await? {
            if existing == name {
                let domain = pg_inbound_email_domain().ok_or_else(no_domain)?;
                return Ok(format!("{name}@{domain}"));
            }
            return Err(Bots2Err::Store(StoreError::Conflict(
                "This bot already has an address.".into(),
            )));
        }
        let taken: bool = sqlx::query(
            r#"SELECT EXISTS(SELECT 1 FROM "bot_email_addresses" WHERE "name" = $1) AS taken"#,
        )
        .bind(&name)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?
        .try_get("taken")
        .map_err(|e| bot2_db_err(&e))?;
        if taken {
            return Err(Bots2Err::Store(StoreError::Conflict(
                BOT_EMAIL_NAME_TAKEN.into(),
            )));
        }
        let domain = pg_inbound_email_domain().ok_or_else(no_domain)?;
        let inserted =
            sqlx::query(r#"INSERT INTO "bot_email_addresses" ("name", "botId") VALUES ($1, $2)"#)
                .bind(&name)
                .bind(bot_id)
                .execute(&self.pool)
                .await;
        match inserted {
            Ok(_) => {}
            Err(e) if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") => {
                return Err(Bots2Err::Store(StoreError::Conflict(
                    BOT_EMAIL_NAME_TAKEN.into(),
                )));
            }
            Err(e) => return Err(bot2_db_err(&e)),
        }
        sqlx::query(r#"UPDATE "bots" SET "updatedAt" = $2 WHERE "id" = $1"#)
            .bind(bot_id)
            .bind(Utc::now())
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        Ok(format!("{name}@{domain}"))
    }

    async fn bot_webhook_row(
        &self,
        bot_id: &str,
    ) -> Result<Option<(String, String, Option<String>)>, Bots2Err> {
        let row = sqlx::query(
            r#"SELECT "spaceId" AS space_id, "userId" AS user_id,
               "webhookSecretId" AS secret_id FROM "bots" WHERE "id" = $1"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => Ok(Some((
                r.try_get("space_id").map_err(|e| bot2_db_err(&e))?,
                r.try_get("user_id").map_err(|e| bot2_db_err(&e))?,
                r.try_get("secret_id").map_err(|e| bot2_db_err(&e))?,
            ))),
            None => Ok(None),
        }
    }

    pub async fn webhook_secret_of_pg(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        let row = sqlx::query(
            r#"SELECT s."ciphertext" AS ciphertext FROM "bots" b
               JOIN "secrets" s ON s."id" = b."webhookSecretId"
               WHERE b."id" = $1"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => Ok(Some(r.try_get("ciphertext").map_err(|e| bot2_db_err(&e))?)),
            None => Ok(None),
        }
    }

    async fn reveal_webhook_secret(&self, actor: &Actor, bot_id: &str) -> Result<String, RpcError> {
        let stored: Option<(String, String)> = sqlx::query_as(
            r#"SELECT s."id", s."ciphertext" FROM "bots" b
               JOIN "secrets" s ON s."id" = b."webhookSecretId"
               WHERE b."id" = $1 AND b."userId" = $2 AND b."spaceId" = $3
                 AND s."userId" = $2 AND s."spaceId" = $3 AND s."kind" = 'webhook'"#,
        )
        .bind(bot_id)
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|err| bots2_error(err.into()))?;
        let (secret_id, secret) =
            stored.ok_or_else(|| not_found_message("Webhook key not found"))?;

        // The key can rotate while the secret is being loaded. Compare version IDs.
        let current = self.bot_webhook_row(bot_id).await.map_err(bots2_error)?;
        if !current.is_some_and(|(space, owner, id)| {
            space == actor.space_id.as_str()
                && owner == actor.user_id.as_str()
                && id.as_deref() == Some(secret_id.as_str())
        }) {
            return Err(conflict("The webhook key just changed"));
        }
        match &self.encryption_key {
            None => Ok(secret),
            Some(key) => match rakazo_auth::secret_seal::open_secret(key, &secret_id, &secret) {
                Ok(plain) => Ok(plain),
                Err(err) => {
                    // Rows written by this server before sealing landed hold
                    // the raw secret; a value that is neither v2 nor legacy
                    // shaped is one of those. Sealed-looking values that fail
                    // to open fail closed (TS `load` throws the same way).
                    let sealed_shaped = secret.starts_with("v2:")
                        || secret.starts_with("infisical:")
                        || base64::Engine::decode(
                            &base64::engine::general_purpose::STANDARD,
                            &secret,
                        )
                        .map(|buf| buf.len() >= 28)
                        .unwrap_or(false);
                    if sealed_shaped {
                        tracing::error!(error = %err, "webhook secret open failed");
                        Err(RpcError {
                            code: "INTERNAL_SERVER_ERROR",
                            message: "Internal Server Error".into(),
                            status: 500,
                        })
                    } else {
                        Ok(secret)
                    }
                }
            },
        }
    }

    async fn record_webhook_reveal(&self, actor: &Actor, event_type: &str, metadata: &Value) {
        // As in recordSecurityEvent, a failed event write is logged and the
        // organization audit still gets its own attempt.
        let security = sqlx::query(
            r#"INSERT INTO "security_events" ("id", "type", "userId", "spaceId", "metadata")
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(self.new_id("security"))
        .bind(event_type)
        .bind(actor.user_id.as_str())
        .bind(actor.space_id.as_str())
        .bind(metadata)
        .execute(&self.pool)
        .await;
        if let Err(err) = security {
            tracing::error!(error = %err, "security.event.write_failed");
        }

        let audit = sqlx::query(
            r#"INSERT INTO "audit_events" ("id", "organizationId", "spaceId", "spaceName",
                   "actorType", "actorId", "actorLabel", "action", "targetType", "outcome", "metadata")
               SELECT $1, s."organizationId", s."id", LEFT(s."name", 200),
                   'user', $2, LEFT(u."email", 200), $3, 'webhook', 'success', $4
               FROM "spaces" s LEFT JOIN "user" u ON u."id" = $2 WHERE s."id" = $5"#,
        )
        .bind(self.new_id("audit"))
        .bind(actor.user_id.as_str())
        .bind(event_type)
        .bind(metadata)
        .bind(actor.space_id.as_str())
        .execute(&self.pool)
        .await;
        if let Err(err) = audit {
            tracing::error!(error = %err, "audit.event.write_failed");
        }
    }

    async fn store_webhook_secret(
        &self,
        bot_id: &str,
        replace: bool,
    ) -> Result<Option<String>, Bots2Err> {
        let Some((space_id, user_id, existing)) = self.bot_webhook_row(bot_id).await? else {
            return bot2_not_found();
        };
        if existing.is_some() && !replace {
            return Ok(None);
        }
        let secret = self.next_webhook_secret(bot_id);
        let secret_id = self.new_id("secret");
        let ciphertext = match &self.encryption_key {
            Some(key) => rakazo_auth::secret_seal::seal_secret(key, &secret_id, &secret),
            None => secret.clone(),
        };
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(|e| bot2_db_err(&e))?;
        sqlx::query(
            r#"INSERT INTO "secrets" ("id", "userId", "spaceId", "kind", "ciphertext", "createdAt")
               VALUES ($1, $2, $3, 'webhook', $4, $5)"#,
        )
        .bind(&secret_id)
        .bind(&user_id)
        .bind(&space_id)
        .bind(&ciphertext)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        sqlx::query(
            r#"UPDATE "bots" SET "webhookSecretId" = $2, "updatedAt" = $3 WHERE "id" = $1"#,
        )
        .bind(bot_id)
        .bind(&secret_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        if let Some(old) = &existing {
            sqlx::query(
                r#"DELETE FROM "secrets" WHERE "id" = $1 AND "spaceId" = $2
                   AND "userId" = $3 AND "kind" = 'webhook'"#,
            )
            .bind(old)
            .bind(&space_id)
            .bind(&user_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        }
        tx.commit().await.map_err(|e| bot2_db_err(&e))?;
        Ok(Some(secret))
    }

    pub async fn ensure_webhook_secret_pg(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        self.store_webhook_secret(bot_id, false).await
    }

    pub async fn rotate_webhook_secret_pg(&self, bot_id: &str) -> Result<String, Bots2Err> {
        match self.store_webhook_secret(bot_id, true).await? {
            Some(secret) => Ok(secret),
            None => bot2_not_found(),
        }
    }
}

impl PgBots2Store {
    pub async fn import_record_pg(
        &self,
        actor: &Actor,
        key: &str,
    ) -> Result<Option<(String, String)>, Bots2Err> {
        let row = sqlx::query(
            r#"SELECT "requestDigest" AS digest, "botId" AS bot_id FROM "agent_imports"
               WHERE "spaceId" = $1 AND "userId" = $2 AND "importKey" = $3"#,
        )
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => Ok(Some((
                r.try_get("digest").map_err(|e| bot2_db_err(&e))?,
                r.try_get("bot_id").map_err(|e| bot2_db_err(&e))?,
            ))),
            None => Ok(None),
        }
    }

    async fn insert_import_record(
        &self,
        actor: &Actor,
        key: &str,
        digest: &str,
        bot_id: &str,
        source: &str,
    ) -> Result<(), Bots2Err> {
        let inserted = sqlx::query(
            r#"INSERT INTO "agent_imports"
               ("id", "spaceId", "userId", "botId", "source", "created",
                "importKey", "requestDigest")
               VALUES ($1, $2, $3, $4, $5, '{}'::jsonb, $6, $7)"#,
        )
        .bind(self.new_id("import"))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(bot_id)
        .bind(source)
        .bind(key)
        .bind(digest)
        .execute(&self.pool)
        .await;
        match inserted {
            Ok(_) => Ok(()),
            Err(e) if e.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505") => {
                Err(Bots2Err::Store(StoreError::Conflict(
                    IMPORT_REUSED_MESSAGE.into(),
                )))
            }
            Err(e) => Err(bot2_db_err(&e)),
        }
    }

    pub async fn import_bot_pg(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: &str,
        input: &CreateBotInput,
    ) -> Result<Bot, Bots2Err> {
        if let Some(key) = key
            && let Some((existing_digest, bot_id)) = self.import_record_pg(actor, key).await?
        {
            if existing_digest != digest {
                return Err(Bots2Err::Store(StoreError::Conflict(
                    IMPORT_REUSED_MESSAGE.into(),
                )));
            }
            if let Ok(bot) = self.get_bot2(actor, &bot_id, true).await {
                return Ok(bot);
            }
            sqlx::query(
                r#"DELETE FROM "agent_imports" WHERE "spaceId" = $1
                   AND "userId" = $2 AND "importKey" = $3"#,
            )
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        }
        let bot = self
            .inner
            .create_bot(actor, input)
            .await
            .map_err(Bots2Err::from)?;
        if let Some(key) = key {
            self.insert_import_record(actor, key, digest, &bot.id, "import")
                .await?;
        }
        Ok(bot)
    }

    async fn group_dto_pg(&self, group_id: &str) -> Result<Group, Bots2Err> {
        let row = sqlx::query(
            r#"SELECT "id" AS id, "spaceId" AS space_id, "name" AS name,
               "pinned" AS pinned, "sectionId" AS section_id,
               "archivedAt" AS archived_at, "createdAt" AS created_at,
               "updatedAt" AS updated_at FROM "chat_groups" WHERE "id" = $1"#,
        )
        .bind(group_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let Some(row) = row else {
            return bot2_not_found();
        };
        let members = sqlx::query(
            r#"SELECT b."id" AS bot_id, b."name" AS name, b."color" AS color,
               b."avatarSet" AS avatar_set
               FROM "chat_group_members" m JOIN "bots" b ON b."id" = m."botId"
               WHERE m."groupId" = $1 ORDER BY m."createdAt" ASC, m."botId" ASC"#,
        )
        .bind(group_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let thread_row = sqlx::query(r#"SELECT "id" AS id FROM "threads" WHERE "groupId" = $1"#)
            .bind(group_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        let thread_id: String = match &thread_row {
            Some(r) => r.try_get("id").map_err(|e| bot2_db_err(&e))?,
            None => String::new(),
        };
        let mut member_dtos = Vec::new();
        for m in &members {
            member_dtos.push(GroupMember {
                bot_id: pg_id_of(
                    &m.try_get::<String, _>("bot_id")
                        .map_err(|e| bot2_db_err(&e))?,
                ),
                name: m.try_get("name").map_err(|e| bot2_db_err(&e))?,
                color: m.try_get("color").map_err(|e| bot2_db_err(&e))?,
                avatar_set: Some(
                    m.try_get::<String, _>("avatar_set")
                        .map_err(|e| bot2_db_err(&e))?,
                ),
                status: Some("idle".into()),
            });
        }
        let archived_at: Option<DateTime<Utc>> =
            row.try_get("archived_at").map_err(|e| bot2_db_err(&e))?;
        let created: DateTime<Utc> = row.try_get("created_at").map_err(|e| bot2_db_err(&e))?;
        let updated: DateTime<Utc> = row.try_get("updated_at").map_err(|e| bot2_db_err(&e))?;
        Ok(Group {
            id: pg_id_of(
                &row.try_get::<String, _>("id")
                    .map_err(|e| bot2_db_err(&e))?,
            ),
            space_id: pg_id_of(
                &row.try_get::<String, _>("space_id")
                    .map_err(|e| bot2_db_err(&e))?,
            ),
            name: row.try_get("name").map_err(|e| bot2_db_err(&e))?,
            pinned: row.try_get("pinned").map_err(|e| bot2_db_err(&e))?,
            section_id: row
                .try_get::<Option<String>, _>("section_id")
                .map_err(|e| bot2_db_err(&e))?
                .as_deref()
                .map(pg_id_of),
            archived_at: archived_at.map(iso_of),
            members: member_dtos,
            thread_id: pg_id_of(&thread_id),
            preview: String::new(),
            unread: false,
            snoozed_until: None,
            updated_at: iso_of(updated),
            created_at: iso_of(created),
        })
    }

    pub async fn list_groups_active_pg(&self, actor: &Actor) -> Result<Vec<Group>, Bots2Err> {
        let rows = sqlx::query(
            r#"SELECT "id" AS id FROM "chat_groups"
               WHERE "spaceId" = $1 AND "archivedAt" IS NULL ORDER BY "id" ASC"#,
        )
        .bind(actor.space_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let mut out = Vec::new();
        for row in &rows {
            let gid: String = row.try_get("id").map_err(|e| bot2_db_err(&e))?;
            out.push(self.group_dto_pg(&gid).await?);
        }
        Ok(out)
    }
}

impl PgBots2Store {
    pub async fn create_group_validated_pg(
        &self,
        actor: &Actor,
        name: &str,
        bot_ids: &[String],
    ) -> Result<Group, Bots2Err> {
        let trimmed = name.trim();
        let len = trimmed.chars().count();
        if len == 0 || len > GROUP_NAME_MAX_LENGTH {
            return Err(Bots2Err::Store(StoreError::BadRequest(
                "Group name must be 1 to 80 characters".into(),
            )));
        }
        let unique: std::collections::BTreeSet<&str> = bot_ids.iter().map(String::as_str).collect();
        if unique.len() != bot_ids.len() {
            return Err(Bots2Err::Store(StoreError::BadRequest(
                "Group members must be distinct".into(),
            )));
        }
        if bot_ids.len() < GROUP_MEMBER_MIN {
            return Err(Bots2Err::Store(StoreError::BadRequest(
                "A group needs at least 2 imported bots.".into(),
            )));
        }
        if bot_ids.len() > GROUP_MEMBER_MAX {
            return Err(Bots2Err::Store(StoreError::BadRequest(format!(
                "A group can have at most {GROUP_MEMBER_MAX} bots."
            ))));
        }
        for bot_id in bot_ids {
            self.get_bot2(actor, bot_id, false).await?;
        }
        let group_id = self.new_id("group");
        let thread_id = self.new_id("thread");
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(|e| bot2_db_err(&e))?;
        sqlx::query(
            r#"INSERT INTO "chat_groups"
               ("id", "spaceId", "userId", "name", "pinned", "sectionId",
                "archivedAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, FALSE, NULL, NULL, $5, $6)"#,
        )
        .bind(&group_id)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(trimmed)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        for bot_id in bot_ids {
            sqlx::query(
                r#"INSERT INTO "chat_group_members" ("id", "groupId", "botId")
                   VALUES ($1, $2, $3)"#,
            )
            .bind(self.new_id("member"))
            .bind(&group_id)
            .bind(bot_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        }
        sqlx::query(
            r#"INSERT INTO "threads" ("id", "spaceId", "groupId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, $5)"#,
        )
        .bind(&thread_id)
        .bind(actor.space_id.as_str())
        .bind(&group_id)
        .bind(actor.user_id.as_str())
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        tx.commit().await.map_err(|e| bot2_db_err(&e))?;
        self.group_dto_pg(&group_id).await
    }

    pub async fn find_approved_template_pg(
        &self,
        template_id: &str,
    ) -> Result<Option<BotTemplate>, Bots2Err> {
        let row = sqlx::query(
            r#"SELECT s."templateId" AS template_id, s."version" AS version,
               s."template"::text AS template_text
               FROM "bot_template_shares" s
               JOIN "bots" b ON b."id" = s."botId"
               WHERE s."templateId" = $1 AND s."status" = 'approved'
                 AND s."version" >= 1 AND b."archivedAt" IS NULL
               LIMIT 1"#,
        )
        .bind(template_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        match row {
            Some(r) => {
                let content: BotTemplateContent = serde_json::from_str(
                    &r.try_get::<String, _>("template_text")
                        .map_err(|e| bot2_db_err(&e))?,
                )
                .map_err(|e| Bots2Err::Db(format!("template: {e}")))?;
                let version: i32 = r.try_get("version").map_err(|e| bot2_db_err(&e))?;
                Ok(Some(BotTemplate {
                    id: r.try_get("template_id").map_err(|e| bot2_db_err(&e))?,
                    version: i64::from(version),
                    name: content.name,
                    summary: content.summary,
                    sample: content.sample,
                    description: content.description,
                    instructions: content.instructions,
                    skills: content.skills,
                    routines: content.routines,
                    apps: content.apps,
                }))
            }
            None => Ok(None),
        }
    }

    pub async fn create_from_template_bot_pg(
        &self,
        actor: &Actor,
        template: &BotTemplate,
        name: &str,
    ) -> Result<(Bot, bool), Bots2Err> {
        let key = format!("template:{}", template.id);
        if let Some((_, bot_id)) = self.import_record_pg(actor, &key).await? {
            if let Ok(existing) = self.get_bot2(actor, &bot_id, true).await
                && existing.archived_at.is_none()
            {
                return Ok((existing, false));
            }
            sqlx::query(
                r#"DELETE FROM "agent_imports" WHERE "spaceId" = $1
                   AND "userId" = $2 AND "importKey" = $3"#,
            )
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(&key)
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        }
        let bot = self
            .inner
            .create_bot(
                actor,
                &CreateBotInput {
                    name: name.to_owned(),
                    description: template.description.clone(),
                    instructions: template.instructions.clone(),
                    ..CreateBotInput::default()
                },
            )
            .await
            .map_err(Bots2Err::from)?;
        self.insert_import_record(
            actor,
            &key,
            &format!("template:{}", template.id),
            &bot.id,
            "template",
        )
        .await?;
        Ok((bot, true))
    }

    pub async fn template_draft_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<BotTemplateContent, Bots2Err> {
        let bot = self.get_bot2(actor, bot_id, include_archived).await?;
        Ok(BotTemplateContent {
            name: bot.name,
            summary: String::new(),
            sample: None,
            description: bot.description,
            instructions: bot.instructions,
            skills: Vec::new(),
            routines: Vec::new(),
            apps: Vec::new(),
        })
    }
}

fn share_status_text(status: BotTemplateShareStatus) -> &'static str {
    match status {
        BotTemplateShareStatus::Pending => "pending",
        BotTemplateShareStatus::Approved => "approved",
        BotTemplateShareStatus::Rejected => "rejected",
    }
}

fn share_row_to_dto(row: &sqlx::postgres::PgRow) -> Result<BotTemplateShare, Bots2Err> {
    let status_text: String = row.try_get("status").map_err(|e| bot2_db_err(&e))?;
    let status = pg_text_to_enum::<BotTemplateShareStatus>(&status_text)
        .unwrap_or(BotTemplateShareStatus::Pending);
    let template_text: String = row.try_get("template_text").map_err(|e| bot2_db_err(&e))?;
    let template: BotTemplateContent =
        serde_json::from_str(&template_text).map_err(|e| Bots2Err::Db(format!("template: {e}")))?;
    let created: DateTime<Utc> = row.try_get("created_at").map_err(|e| bot2_db_err(&e))?;
    Ok(BotTemplateShare {
        id: row.try_get("id").map_err(|e| bot2_db_err(&e))?,
        status,
        reason: row.try_get("reason").map_err(|e| bot2_db_err(&e))?,
        template,
        created_at: iso_of(created),
    })
}

pub const SHARE_SELECT: &str = r#"SELECT "id" AS id, "status" AS status,
  "reason" AS reason, "template"::text AS template_text,
  "createdAt" AS created_at FROM "bot_template_shares""#;

impl PgBots2Store {
    pub async fn share_template_pg(
        &self,
        actor: &Actor,
        bot_id: &str,
        summary: &str,
    ) -> Result<BotTemplateShare, Bots2Err> {
        let draft = self.template_draft_pg(actor, bot_id, false).await?;
        let mut template = draft;
        template.summary = summary.to_owned();
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(|e| bot2_db_err(&e))?;
        sqlx::query(
            r#"DELETE FROM "bot_template_shares" WHERE "botId" = $1
               AND "status" IN ('pending', 'rejected')"#,
        )
        .bind(bot_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let approved = sqlx::query(
            r#"SELECT "templateId" AS template_id FROM "bot_template_shares"
               WHERE "botId" = $1 AND "status" = 'approved' LIMIT 1"#,
        )
        .bind(bot_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let template_id = match &approved {
            Some(r) => r
                .try_get::<String, _>("template_id")
                .map_err(|e| bot2_db_err(&e))?,
            None => format!(
                "shared-{}",
                fnv_hex(&format!("{bot_id}:{}", self.next_counter()))
            ),
        };
        let share_id = self.new_id("share");
        let template_json =
            serde_json::to_string(&template).map_err(|e| Bots2Err::Db(e.to_string()))?;
        sqlx::query(
            r#"INSERT INTO "bot_template_shares"
               ("id", "templateId", "botId", "userId", "template", "status",
                "reason", "version", "reviewedAt", "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, $5::jsonb, 'pending', NULL, NULL, NULL, $6, $7)"#,
        )
        .bind(&share_id)
        .bind(&template_id)
        .bind(bot_id)
        .bind(actor.user_id.as_str())
        .bind(&template_json)
        .bind(now)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        tx.commit().await.map_err(|e| bot2_db_err(&e))?;
        Ok(BotTemplateShare {
            id: share_id,
            status: BotTemplateShareStatus::Pending,
            reason: None,
            template,
            created_at: iso_of(now),
        })
    }

    pub async fn unshare_template_pg(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        self.get_bot2(actor, bot_id, true).await?;
        sqlx::query(r#"DELETE FROM "bot_template_shares" WHERE "botId" = $1"#)
            .bind(bot_id)
            .execute(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        Ok(())
    }

    pub async fn list_template_shares_pg(
        &self,
        status: BotTemplateShareStatus,
    ) -> Result<Vec<BotTemplateShare>, Bots2Err> {
        let sql = match status {
            BotTemplateShareStatus::Pending => format!(
                "{SHARE_SELECT} WHERE \"status\" = $1 \
                 ORDER BY \"createdAt\" ASC, \"id\" ASC LIMIT 200"
            ),
            _ => format!(
                "{SHARE_SELECT} WHERE \"status\" = $1 \
                 ORDER BY COALESCE(\"reviewedAt\", \"createdAt\") DESC, \"id\" ASC LIMIT 200"
            ),
        };
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(share_status_text(status))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        rows.iter().map(share_row_to_dto).collect()
    }
}

impl PgBots2Store {
    pub async fn review_template_share_pg(
        &self,
        input: &ReviewBotTemplateShareInput,
    ) -> Result<BotTemplateShare, Bots2Err> {
        let (share_id, decision, reason) = match input {
            ReviewBotTemplateShareInput::Approve { id } => (id.clone(), true, None),
            ReviewBotTemplateShareInput::Reject { id, reason } => {
                (id.clone(), false, Some(reason.clone()))
            }
        };
        let now = Utc::now();
        let mut tx = self.pool.begin().await.map_err(|e| bot2_db_err(&e))?;
        let row = sqlx::query(
            r#"SELECT "id" AS id, "botId" AS bot_id, "userId" AS user_id,
               "templateId" AS template_id, "status" AS status
               FROM "bot_template_shares" WHERE "id" = $1 FOR UPDATE"#,
        )
        .bind(&share_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let Some(row) = row else {
            return bot2_not_found();
        };
        let status_text: String = row.try_get("status").map_err(|e| bot2_db_err(&e))?;
        let status = pg_text_to_enum::<BotTemplateShareStatus>(&status_text)
            .unwrap_or(BotTemplateShareStatus::Pending);
        if status == BotTemplateShareStatus::Rejected
            || (decision && status != BotTemplateShareStatus::Pending)
        {
            return Err(Bots2Err::Store(StoreError::Conflict(
                "That request was already reviewed.".into(),
            )));
        }
        if decision {
            let share_user: String = row.try_get("user_id").map_err(|e| bot2_db_err(&e))?;
            let share_bot: String = row.try_get("bot_id").map_err(|e| bot2_db_err(&e))?;
            let template_id: String = row.try_get("template_id").map_err(|e| bot2_db_err(&e))?;
            let owner = sqlx::query(r#"SELECT "userId" AS user_id FROM "bots" WHERE "id" = $1"#)
                .bind(&share_bot)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| bot2_db_err(&e))?;
            let owner_id: Option<String> = match &owner {
                Some(r) => Some(r.try_get("user_id").map_err(|e| bot2_db_err(&e))?),
                None => None,
            };
            if owner_id.as_deref() != Some(share_user.as_str()) {
                return Err(Bots2Err::Store(StoreError::Conflict(
                    "This bot changed hands since it was sent.".into(),
                )));
            }
            let listed_version: Option<i32> = sqlx::query_scalar(
                r#"SELECT MAX("version") FROM "bot_template_shares"
                   WHERE "templateId" = $1 AND "status" = 'approved'"#,
            )
            .bind(&template_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
            sqlx::query(
                r#"DELETE FROM "bot_template_shares" WHERE "templateId" = $1
                   AND "status" = 'approved'"#,
            )
            .bind(&template_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
            let next_template_id = if listed_version.is_none() {
                let fresh = format!(
                    "shared-{}",
                    fnv_hex(&format!("{share_id}:{}", self.next_counter()))
                );
                sqlx::query(
                    r#"UPDATE "bot_template_shares" SET "templateId" = $2 WHERE "id" = $1"#,
                )
                .bind(&share_id)
                .bind(&fresh)
                .execute(&mut *tx)
                .await
                .map_err(|e| bot2_db_err(&e))?;
                fresh
            } else {
                template_id
            };
            let _ = next_template_id;
            sqlx::query(
                r#"UPDATE "bot_template_shares" SET "status" = 'approved',
                   "version" = $2, "reason" = NULL, "reviewedAt" = $3,
                   "updatedAt" = $4 WHERE "id" = $1"#,
            )
            .bind(&share_id)
            .bind(listed_version.unwrap_or(0) + 1)
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        } else {
            sqlx::query(
                r#"UPDATE "bot_template_shares" SET "status" = 'rejected',
                   "reason" = $2, "reviewedAt" = $3, "updatedAt" = $4
                   WHERE "id" = $1"#,
            )
            .bind(&share_id)
            .bind(reason.as_deref())
            .bind(now)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|e| bot2_db_err(&e))?;
        }
        let updated = sqlx::query(sqlx::AssertSqlSafe(format!(
            "{SHARE_SELECT} WHERE \"id\" = $1"
        )))
        .bind(&share_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| bot2_db_err(&e))?;
        let dto = share_row_to_dto(&updated);
        tx.commit().await.map_err(|e| bot2_db_err(&e))?;
        dto
    }
}

impl Bots2Store {
    // -- sync config seams (same on both backends) ---------------------------

    pub fn inbound_email_domain(&self) -> Option<String> {
        match self {
            Bots2Store::Memory(s) => s.inbound_email_domain(),
            Bots2Store::Postgres(_) => pg_inbound_email_domain(),
        }
    }

    pub fn published_inbound_origin(&self) -> Option<String> {
        match self {
            Bots2Store::Memory(s) => s.published_inbound_origin(),
            Bots2Store::Postgres(_) => pg_published_inbound_origin(),
        }
    }

    pub fn is_admin(&self, actor: &Actor) -> bool {
        match self {
            Bots2Store::Memory(s) => s.is_admin(actor),
            Bots2Store::Postgres(pg) => pg.is_admin(actor),
        }
    }

    pub fn has_admins(&self) -> bool {
        match self {
            Bots2Store::Memory(s) => s.has_admins(),
            Bots2Store::Postgres(pg) => pg.has_admins(),
        }
    }

    pub fn template_fingerprint(&self, draft: &BotTemplateContent) -> String {
        match self {
            Bots2Store::Memory(s) => s.template_fingerprint(draft),
            Bots2Store::Postgres(_) => {
                fnv_hex(&serde_json::to_string(draft).expect("draft serializes"))
            }
        }
    }

    // -- data methods (memory twins stay sync under the async seam) ----------

    pub async fn get_bot(&self, actor: &Actor, bot_id: &str) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.get_bot(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.get_bot2(actor, bot_id, false).await,
        }
    }

    pub async fn get_bot_including_archived(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.get_bot_including_archived(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.get_bot2(actor, bot_id, true).await,
        }
    }

    pub async fn list_archived_bots(&self, actor: &Actor) -> Result<Vec<Bot>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.list_archived_bots(actor)),
            Bots2Store::Postgres(pg) => pg.list_archived_bots_pg(actor).await,
        }
    }

    pub async fn archive_bot(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.archive_bot(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.archive_bot_pg(actor, bot_id).await,
        }
    }

    pub async fn restore_bot(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.restore_bot(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.restore_bot_pg(actor, bot_id).await,
        }
    }

    pub async fn duplicate_bot(&self, actor: &Actor, bot_id: &str) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.duplicate_bot(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.duplicate_bot_pg(actor, bot_id).await,
        }
    }

    pub async fn groups_removed_by_deleting_bot(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<Vec<rakazo_contracts::bots_rpc::RemovePreviewEntry>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.groups_removed_by_deleting_bot(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.groups_removed_by_deleting_bot_pg(actor, bot_id).await,
        }
    }

    pub async fn restore_instructions(
        &self,
        actor: &Actor,
        input: &RestoreInstructionsInput,
    ) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.restore_instructions(actor, input)?),
            Bots2Store::Postgres(pg) => pg.restore_instructions_pg(actor, input).await,
        }
    }

    pub async fn set_computer(
        &self,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.set_computer(actor, bot_id, mode)?),
            Bots2Store::Postgres(pg) => pg.set_computer_pg(actor, bot_id, mode).await,
        }
    }

    pub async fn browser_egress_for(
        &self,
        actor: &Actor,
        bot_id: &str,
    ) -> Result<(bool, Option<BrowserEgressSettings>), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.browser_egress_for(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.browser_egress_for_pg(actor, bot_id).await,
        }
    }

    pub async fn clear_browser_egress(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.clear_browser_egress(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.clear_browser_egress_pg(actor, bot_id).await,
        }
    }

    pub async fn bot_email_name(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.bot_email_name(bot_id)),
            Bots2Store::Postgres(pg) => pg.bot_email_name_pg(bot_id).await,
        }
    }

    pub async fn email_addresses_for(
        &self,
        actor: &Actor,
    ) -> Result<Option<BotEmailAddresses>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.email_addresses_for(actor)),
            Bots2Store::Postgres(pg) => pg.email_addresses_for_pg(actor).await,
        }
    }

    pub async fn claim_email_address(
        &self,
        actor: &Actor,
        bot_id: &str,
        raw_name: &str,
    ) -> Result<String, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.claim_email_address(actor, bot_id, raw_name)?),
            Bots2Store::Postgres(pg) => pg.claim_email_address_pg(actor, bot_id, raw_name).await,
        }
    }

    pub async fn webhook_secret_of(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.webhook_secret_of(bot_id)),
            Bots2Store::Postgres(pg) => pg.webhook_secret_of_pg(bot_id).await,
        }
    }

    pub async fn ensure_webhook_secret(&self, bot_id: &str) -> Result<Option<String>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.ensure_webhook_secret(bot_id)?),
            Bots2Store::Postgres(pg) => pg.ensure_webhook_secret_pg(bot_id).await,
        }
    }

    pub async fn rotate_webhook_secret(&self, bot_id: &str) -> Result<String, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.rotate_webhook_secret(bot_id)?),
            Bots2Store::Postgres(pg) => pg.rotate_webhook_secret_pg(bot_id).await,
        }
    }

    pub async fn import_record(
        &self,
        actor: &Actor,
        key: &str,
    ) -> Result<Option<(String, String)>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.import_record(actor, key)),
            Bots2Store::Postgres(pg) => pg.import_record_pg(actor, key).await,
        }
    }

    pub async fn import_bot(
        &self,
        actor: &Actor,
        key: Option<&str>,
        digest: &str,
        input: &CreateBotInput,
    ) -> Result<Bot, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.import_bot(actor, key, digest, input)?),
            Bots2Store::Postgres(pg) => pg.import_bot_pg(actor, key, digest, input).await,
        }
    }

    pub async fn create_group_validated(
        &self,
        actor: &Actor,
        name: &str,
        bot_ids: &[String],
    ) -> Result<Group, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.create_group_validated(actor, name, bot_ids)?),
            Bots2Store::Postgres(pg) => pg.create_group_validated_pg(actor, name, bot_ids).await,
        }
    }

    pub async fn list_groups_active(&self, actor: &Actor) -> Result<Vec<Group>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.list_groups_active(actor)),
            Bots2Store::Postgres(pg) => pg.list_groups_active_pg(actor).await,
        }
    }

    pub async fn find_approved_template(
        &self,
        template_id: &str,
    ) -> Result<Option<BotTemplate>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.find_approved_template(template_id)),
            Bots2Store::Postgres(pg) => pg.find_approved_template_pg(template_id).await,
        }
    }

    pub async fn create_from_template_bot(
        &self,
        actor: &Actor,
        template: &BotTemplate,
        name: &str,
    ) -> Result<(Bot, bool), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.create_from_template_bot(actor, template, name)?),
            Bots2Store::Postgres(pg) => pg.create_from_template_bot_pg(actor, template, name).await,
        }
    }

    pub async fn template_draft(
        &self,
        actor: &Actor,
        bot_id: &str,
        include_archived: bool,
    ) -> Result<BotTemplateContent, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.template_draft(actor, bot_id, include_archived)?),
            Bots2Store::Postgres(pg) => pg.template_draft_pg(actor, bot_id, include_archived).await,
        }
    }

    pub async fn share_template(
        &self,
        actor: &Actor,
        bot_id: &str,
        summary: &str,
    ) -> Result<BotTemplateShare, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.share_template(actor, bot_id, summary)?),
            Bots2Store::Postgres(pg) => pg.share_template_pg(actor, bot_id, summary).await,
        }
    }

    pub async fn unshare_template(&self, actor: &Actor, bot_id: &str) -> Result<(), Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.unshare_template(actor, bot_id)?),
            Bots2Store::Postgres(pg) => pg.unshare_template_pg(actor, bot_id).await,
        }
    }

    pub async fn list_template_shares(
        &self,
        status: BotTemplateShareStatus,
    ) -> Result<Vec<BotTemplateShare>, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.list_template_shares(status)),
            Bots2Store::Postgres(pg) => pg.list_template_shares_pg(status).await,
        }
    }

    pub async fn review_template_share(
        &self,
        input: &ReviewBotTemplateShareInput,
    ) -> Result<BotTemplateShare, Bots2Err> {
        match self {
            Bots2Store::Memory(s) => Ok(s.review_template_share(input)?),
            Bots2Store::Postgres(pg) => pg.review_template_share_pg(input).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use rakazo_contracts::{
        bots::UpdateBotInput,
        ids::{Actor, Id},
    };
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

    /// Guarded app: tok1=user_1 + tok3=user_3 share space_1; tok2=user_2
    /// is alone in space_2 (tests seed user_2@example.com as the admin).
    fn guarded_app() -> (Router, Arc<InMemoryStore>) {
        guarded_app_with_auth(AuthStore::new_in_memory())
    }

    fn guarded_app_with_auth(auth: AuthStore) -> (Router, Arc<InMemoryStore>) {
        let store = Arc::new(InMemoryStore::new());
        store.seed_space("space_1", "Work", &["user_1", "user_3"], true);
        store.seed_space("space_2", "Home", &["user_2"], true);
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), context("user_1", "space_1"));
        tokens.insert("tok3".to_owned(), context("user_3", "space_1"));
        tokens.insert("tok2".to_owned(), context("user_2", "space_2"));
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        (router_with_guard(store.clone(), guard, auth), store)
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

    async fn call3(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
        call(app, path, Some("tok3"), Some("space_1"), body).await
    }

    fn make_bot(store: &InMemoryStore, user: &str, space: &str, name: &str) -> String {
        store
            .create_bot(
                &actor(user, space),
                &CreateBotInput {
                    name: name.into(),
                    instructions: "do things".into(),
                    ..CreateBotInput::default()
                },
            )
            .expect("seed bot")
            .id
    }

    #[tokio::test]
    async fn archive_restore_list_archived_and_remove_preview() {
        let (app, store) = guarded_app();
        let a = make_bot(&store, "user_1", "space_1", "Alpha");
        let b = make_bot(&store, "user_1", "space_1", "Beta");
        let c = make_bot(&store, "user_1", "space_1", "Gamma");
        let duo = store.seed_group("space_1", "Duo", &[&a, &b]);
        let _trio = store.seed_group("space_1", "Trio", &[&a, &b, &c]);

        // removePreview: Duo would fall to one active member; Trio stays.
        let (status, body) = call1(
            &app,
            "/rpc/bots/removePreview",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let preview = body["json"].as_array().expect("preview");
        assert_eq!(preview.len(), 1);
        assert_eq!(preview[0]["id"], duo.id.as_str());
        assert_eq!(preview[0]["name"], "Duo");

        // Only the creator (or Space owner) previews a removal.
        let (status, body) = call3(
            &app,
            "/rpc/bots/removePreview",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/bots/removePreview",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Archive hides the bot from listArchived's sibling list(); the
        // archived list shows it; restore brings it back.
        let (status, body) = call1(&app, "/rpc/bots/archive", json!({"json": {"botId": b}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let (status, body) = call1(&app, "/rpc/bots/archive", json!({"json": {"botId": b}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) = call1(&app, "/rpc/bots/listArchived", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let archived = body["json"].as_array().expect("archived");
        assert_eq!(archived.len(), 1);
        assert_eq!(archived[0]["id"], b);
        assert!(archived[0]["archivedAt"].is_string());

        let (status, body) = call1(&app, "/rpc/bots/restore", json!({"json": {"botId": b}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body) = call1(&app, "/rpc/bots/listArchived", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().expect("archived").len(), 0);

        let (status, body) = call1(
            &app,
            "/rpc/bots/archive",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Private bot: a fellow member may not archive it; a shared bot OK.
        let private_id = store
            .create_bot(
                &actor("user_1", "space_1"),
                &CreateBotInput {
                    name: "Secret Pal".into(),
                    conversation_mode: Some(rakazo_contracts::ids::ConversationMode::Private),
                    ..CreateBotInput::default()
                },
            )
            .expect("private bot")
            .id;
        let (status, body) = call3(
            &app,
            "/rpc/bots/archive",
            json!({"json": {"botId": private_id}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["message"]
                .as_str()
                .expect("message")
                .contains("Space owner")
        );
        let (status, body) = call3(&app, "/rpc/bots/archive", json!({"json": {"botId": a}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // No actor at all: typed 401.
        let (status, body) = call(
            &app,
            "/rpc/bots/archive",
            None,
            None,
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }

    #[tokio::test]
    async fn duplicate_set_computer_and_restore_instructions() {
        let (app, store) = guarded_app();
        let a = make_bot(&store, "user_1", "space_1", "Alpha");

        let (status, body) =
            call1(&app, "/rpc/bots/duplicate", json!({"json": {"botId": a}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Alpha copy");
        assert_eq!(body["json"]["instructions"], "do things");
        assert_ne!(body["json"]["id"], a);

        let (status, body) = call1(
            &app,
            "/rpc/bots/duplicate",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // setComputer round-trips through the bot view.
        let (status, body) = call1(
            &app,
            "/rpc/bots/setComputer",
            json!({"json": {"botId": a, "mode": "dedicated"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["computerMode"], "dedicated");
        let (status, body) = call1(
            &app,
            "/rpc/bots/setComputer",
            json!({"json": {"botId": a, "mode": "spaceship"}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // History: v1 -> v2 via update, then restore v1.
        let update: UpdateBotInput =
            serde_json::from_value(json!({"botId": a, "instructions": "v2 text"}))
                .expect("update input");
        store
            .update_bot(&actor("user_1", "space_1"), &update)
            .expect("update instructions");
        let bot = store.get_bot(&actor("user_1", "space_1"), &a).expect("bot");
        let version_id = bot.instruction_history.expect("history")[0].id.clone();

        let (status, body) = call1(
            &app,
            "/rpc/bots/restoreInstructions",
            json!({"json": {"botId": a, "versionId": version_id, "expectedInstructions": "stale"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/bots/restoreInstructions",
            json!({"json": {"botId": a, "versionId": "instr_missing", "expectedInstructions": "v2 text"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["message"].as_str().expect("m").contains("unavailable"));

        let (status, body) = call1(
            &app,
            "/rpc/bots/restoreInstructions",
            json!({"json": {"botId": a, "versionId": version_id, "expectedInstructions": "v2 text"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["instructions"], "do things");

        let (status, body) = call1(
            &app,
            "/rpc/bots/restoreInstructions",
            json!({"json": {"botId": "bot_missing", "versionId": version_id, "expectedInstructions": "x"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn browser_egress_and_clear() {
        let (app, store) = guarded_app();
        let a = make_bot(&store, "user_1", "space_1", "Alpha");
        store.seed_browser_egress(&a, "dev_1", &["example.com"]);

        // Unpaired device: unavailable, setting hidden.
        let (status, body) = call1(
            &app,
            "/rpc/bots/browserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["available"], false);
        assert_eq!(body["json"]["setting"], Value::Null);

        store.seed_paired_device("dev_1");
        let (status, body) = call1(
            &app,
            "/rpc/bots/browserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["available"], true);
        assert_eq!(body["json"]["setting"]["deviceId"], "dev_1");
        assert_eq!(body["json"]["setting"]["hosts"][0], "example.com");

        // Non-owner sees unavailable/null, and cannot clear.
        let (status, body) = call3(
            &app,
            "/rpc/bots/browserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["available"], false);
        assert_eq!(body["json"]["setting"], Value::Null);
        let (status, body) = call3(
            &app,
            "/rpc/bots/clearBrowserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Owner clears: output is JSON null, setting gone afterwards.
        let (status, body) = call1(
            &app,
            "/rpc/bots/clearBrowserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], Value::Null);
        let (status, body) = call1(
            &app,
            "/rpc/bots/browserEgress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["available"], false);

        let (status, body) = call1(
            &app,
            "/rpc/bots/browserEgress",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn email_address_claims_and_listing() {
        let (app, store) = guarded_app();
        let a = make_bot(&store, "user_1", "space_1", "Alpha");
        let b = make_bot(&store, "user_1", "space_1", "Beta");

        // No inbound domain configured: nulls, and claims refuse.
        let (status, body) = call1(
            &app,
            "/rpc/bots/emailAddress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], Value::Null);
        let (status, body) = call1(&app, "/rpc/bots/emailAddresses", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], Value::Null);
        let (status, body) = call1(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": a, "name": "alpha"}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["message"]
                .as_str()
                .expect("m")
                .contains("doesn't receive email")
        );

        store.set_inbound_email_domain(Some("mail.example.com"));

        let (status, body) = call1(
            &app,
            "/rpc/bots/emailAddress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["domain"], "mail.example.com");
        assert_eq!(body["json"]["address"], Value::Null);

        // Claim normalizes case/space; re-claiming the same name is fine.
        let (status, body) = call1(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": a, "name": "  Chief-Bot "}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["address"], "chief-bot@mail.example.com");
        let (status, body) = call1(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": a, "name": "chief-bot"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // A second name for the same bot conflicts; a taken name conflicts.
        let (status, body) = call1(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": a, "name": "alpha-two"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": b, "name": "chief-bot"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(
            body["message"]
                .as_str()
                .expect("m")
                .contains("isn't available")
        );

        // Invalid and reserved names fail input validation.
        for bad in ["a", "support-team", "bad..name"] {
            let (status, body) = call1(
                &app,
                "/rpc/bots/claimEmailAddress",
                json!({"json": {"botId": b, "name": bad}}),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body} for {bad}");
        }

        // Non-owner: address reads null, claims forbidden.
        let (status, body) = call3(
            &app,
            "/rpc/bots/emailAddress",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], Value::Null);
        let (status, body) = call3(
            &app,
            "/rpc/bots/claimEmailAddress",
            json!({"json": {"botId": b, "name": "beta"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = call1(&app, "/rpc/bots/emailAddresses", json!({"json": null})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["domain"], "mail.example.com");
        let addresses = body["json"]["addresses"].as_array().expect("addresses");
        assert_eq!(addresses.len(), 1);
        assert_eq!(addresses[0]["address"], "chief-bot@mail.example.com");
        assert_eq!(addresses[0]["botId"], a);
    }

    #[tokio::test]
    async fn webhook_secret_lifecycle() {
        let auth = AuthStore::new_in_memory();
        let (app, store) = guarded_app_with_auth(auth.clone());
        let a = make_bot(&store, "user_1", "space_1", "Alpha");
        let b = make_bot(&store, "user_1", "space_1", "Beta");

        let (status, body) = call1(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"defined": false, "code": "NOT_FOUND", "status": 404, "message": "Resource not found"})
        );

        // Non-creator cannot make the first key.
        let (status, body) = call3(
            &app,
            "/rpc/bots/ensureWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/bots/ensureWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let secret = body["json"]["secret"].as_str().expect("secret").to_owned();
        assert_eq!(body["json"]["path"], format!("/api/v1/bots/{a}/webhook"));
        assert_eq!(body["json"]["webhookConfigured"], true);

        // Second ensure keeps the key and returns no secret.
        let (status, body) = call1(
            &app,
            "/rpc/bots/ensureWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["json"].get("secret").is_none(), "{body}");

        // A fellow member may reuse the existing key's existence.
        let (status, body) = call3(
            &app,
            "/rpc/bots/ensureWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["json"].get("secret").is_none(), "{body}");

        // A member cannot reveal the key even with the creator's live session proof.
        let now = Utc::now().timestamp_millis();
        auth.create_verification(
            &rakazo_auth::identity_confirmation_key("session_1"),
            "user_1",
            now + rakazo_auth::IDENTITY_CONFIRMATION_MS,
            now,
        )
        .await
        .unwrap();
        let (status, body) = call1(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": b}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body,
            json!({"defined": false, "code": "NOT_FOUND", "status": 404, "message": "Webhook key not found"})
        );

        // Reveal returns the kept secret to the confirmed creator only.
        let (status, body) = call1(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["secret"], secret);
        let (status, body) = call3(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body,
            json!({"defined": false, "code": "FORBIDDEN", "status": 403, "message": "Forbidden"})
        );

        // Rotate replaces; non-creators cannot rotate.
        let (status, body) = call3(
            &app,
            "/rpc/bots/rotateWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/rotateWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rotated = body["json"]["secret"].as_str().expect("secret").to_owned();
        assert_ne!(rotated, secret);
        let (status, body) = call1(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["secret"], rotated);

        // webhookConfigured is now visible on the bot row itself.
        let bot = store.get_bot(&actor("user_1", "space_1"), &a).expect("bot");
        assert!(bot.webhook_configured);
        let bot_b = store.get_bot(&actor("user_1", "space_1"), &b).expect("bot");
        assert!(!bot_b.webhook_configured);

        let (status, body) = call1(
            &app,
            "/rpc/bots/rotateWebhookSecret",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    async fn exercise_webhook_confirmation(pool: Option<PgPool>) {
        use crate::{app, auth_rate_limit::AuthRateLimits, auth_routes::auth_router_with_limits, auth_store_pg::PgAuthStore};

        let in_memory = Arc::new(InMemoryStore::new());
        let auth = AuthStore::new_in_memory().with_secret(None);
        let (auth, pg) = match &pool {
            Some(pool) => {
                let pg_auth = Arc::new(PgAuthStore::new(pool.clone()));
                let pg_store = Arc::new(PgStore::new(pool.clone()));
                (
                    auth.with_pg_backend(pg_auth.clone()),
                    Some((pg_store, pg_auth)),
                )
            }
            None => (auth, None),
        };
        // The unsigned cookies used here leave no key for shared limits.
        let limits = AuthRateLimits::new(false, None, None).unwrap();
        let now = Utc::now();
        let email = format!(
            "webhook-{}-{}@example.test",
            std::process::id(),
            now.timestamp_nanos_opt().unwrap()
        );
        let password = "webhook test password";
        let (user, token, session) = auth
            .sign_up(&email, password, None, now.timestamp())
            .await
            .unwrap();
        let (other_token, _) = auth
            .create_session_for_user(&user.id, now.timestamp())
            .await
            .unwrap();
        let space = format!("space_{}", user.id);
        let guard = SignedInGuard::new(app::session_actor_resolver_with_pg(
            auth.clone(),
            in_memory.clone(),
            pg.clone(),
        ));
        let (router, bot_id) = match pg {
            Some((store, _)) => {
                let pool = store.pool();
                let org = format!("org_{}", user.id);
                sqlx::query(r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt") VALUES ($1, 'Test', $1, now())"#)
                    .bind(&org).execute(pool).await.unwrap();
                sqlx::query(r#"INSERT INTO "spaces" ("id", "organizationId", "name", "createdByUserId") VALUES ($1, $2, 'Test', $3)"#)
                    .bind(&space).bind(&org).bind(&user.id).execute(pool).await.unwrap();
                sqlx::query(r#"INSERT INTO "space_members" ("id", "spaceId", "organizationId", "userId", "role", "createdAt") VALUES ($1, $1, $2, $3, 'owner', now())"#)
                    .bind(&space).bind(&org).bind(&user.id).execute(pool).await.unwrap();
                let bot = store
                    .create_bot(
                        &actor(&user.id, &space),
                        &CreateBotInput {
                            name: "Confirm".into(),
                            ..CreateBotInput::default()
                        },
                    )
                    .await
                    .unwrap();
                (
                    router_with_guard_pg(
                        Arc::new(
                            PgBots2Store::new(store)
                                .with_encryption_key(Some("cd".repeat(32))),
                        ),
                        guard,
                        auth.clone(),
                    ),
                    bot.id,
                )
            }
            None => {
                in_memory.seed_space(&space, "Test", &[&user.id], true);
                let bot_id = make_bot(&in_memory, &user.id, &space, "Confirm");
                (router_with_guard(in_memory.clone(), guard, auth.clone()), bot_id)
            }
        };
        let router = router.nest("/api/auth", auth_router_with_limits(auth.clone(), limits));
        let body = json!({"json": {"botId": bot_id}});
        let (status, created) = call(
            &router,
            "/rpc/bots/ensureWebhookSecret",
            Some(&token),
            Some(&space),
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let secret = created["json"]["secret"].as_str().unwrap();
        if let Some(pool) = &pool {
            // H10: with an encryption key configured the stored value is the
            // TS v2 seal, never the returned plaintext.
            let ciphertext: String = sqlx::query_scalar(
                r#"SELECT s."ciphertext" FROM "bots" b
                   JOIN "secrets" s ON s."id" = b."webhookSecretId" WHERE b."id" = $1"#,
            )
            .bind(&bot_id)
            .fetch_one(pool)
            .await
            .unwrap();
            assert!(ciphertext.starts_with("v2:"), "{ciphertext}");
            assert_ne!(ciphertext, secret);
        }
        let path = "/rpc/bots/revealWebhookSecret";
        let error = json!({
            "defined": false, "code": "IDENTITY_CONFIRMATION_REQUIRED", "status": 403,
            "message": "Confirm it's you",
        });
        assert_eq!(
            call(&router, path, Some(&token), Some(&space), body.clone()).await,
            (StatusCode::FORBIDDEN, error.clone())
        );

        // An expired proof also refuses, even with the right account and session. A minute keeps it
        // expired when the host steps its clock back.
        let expired_at = now.timestamp_millis() - 60_000;
        auth.create_verification(
            &rakazo_auth::identity_confirmation_key(&session.id),
            &user.id,
            expired_at,
            expired_at - 1,
        )
        .await
        .unwrap();
        assert_eq!(
            call(&router, path, Some(&token), Some(&space), body.clone()).await,
            (StatusCode::FORBIDDEN, error.clone())
        );

        let (status, _) = call(
            &router,
            "/api/auth/confirm-identity",
            Some(&token),
            None,
            json!({"password": password}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            call(
                &router,
                path,
                Some(&other_token),
                Some(&space),
                body.clone()
            )
            .await,
            (StatusCode::FORBIDDEN, error)
        );
        let (status, shown) = call(&router, path, Some(&token), Some(&space), body.clone()).await;
        assert_eq!(status, StatusCode::OK);
        assert!(shown["json"]["secret"].as_str() == Some(secret));

        // A bot with no key: confirmed creator still gets the scoped 404.
        // (This router has no createBot route; seed the row directly.)
        let keyless_bot_id = match &pool {
            Some(pool) => {
                let id = format!("bot_keyless_{}", now.timestamp_nanos_opt().unwrap());
                sqlx::query(
                    r#"INSERT INTO "bots" ("id", "spaceId", "userId", "name", "color", "updatedAt")
                       VALUES ($1, $2, $3, 'NoKey', 'blue', now())"#,
                )
                .bind(&id)
                .bind(&space)
                .bind(&user.id)
                .execute(pool)
                .await
                .unwrap();
                id
            }
            None => make_bot(&in_memory, &user.id, &space, "NoKey"),
        };
        let (status, missing) = call(
            &router,
            path,
            Some(&token),
            Some(&space),
            json!({"json": {"botId": keyless_bot_id}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(missing["code"], "NOT_FOUND");
        assert_eq!(missing["message"], "Webhook key not found");

        if let Some(pool) = &pool {
            // Non-creator space member: refused as Forbidden before the
            // identity-confirmation gate (this session never confirmed).
            let org = format!("org_{}", user.id);
            let stranger_email = format!(
                "stranger-{}-{}@example.test",
                std::process::id(),
                now.timestamp_nanos_opt().unwrap()
            );
            let (stranger, stranger_token, _) = auth
                .sign_up(&stranger_email, "stranger password", None, now.timestamp())
                .await
                .unwrap();
            sqlx::query(
                r#"INSERT INTO "space_members" ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
                   VALUES ($1, $2, $3, $4, 'member', now())"#,
            )
            .bind(format!("member_{}", stranger.id))
            .bind(&space)
            .bind(&org)
            .bind(&stranger.id)
            .execute(pool)
            .await
            .unwrap();
            let (status, refused) = call(
                &router,
                path,
                Some(&stranger_token),
                Some(&space),
                body.clone(),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN);
            assert_eq!(refused["code"], "FORBIDDEN");
            assert_eq!(refused["message"], "Forbidden");

            // A legacy TS-sealed row (sha256 key, no AAD) opens on reveal.
            let legacy_id = format!("secret_legacy_{}", now.timestamp_nanos_opt().unwrap());
            sqlx::query(
                r#"INSERT INTO "secrets" ("id", "userId", "spaceId", "kind", "ciphertext", "createdAt")
                   VALUES ($1, $2, $3, 'webhook', $4, now())"#,
            )
            .bind(&legacy_id)
            .bind(&user.id)
            .bind(&space)
            .bind("AQIDBAUGBwgJCgsMfC/QtOZgbrKcLNExqJdjy9x0Ut9qN4fpLdWsCw==")
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(r#"UPDATE "bots" SET "webhookSecretId" = $2 WHERE "id" = $1"#)
                .bind(&bot_id)
                .bind(&legacy_id)
                .execute(pool)
                .await
                .unwrap();
            let (status, legacy_shown) =
                call(&router, path, Some(&token), Some(&space), body.clone()).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(legacy_shown["json"]["secret"].as_str(), Some("whsec_legacy"));
        }

        if let Some(pool) = &pool {
            let expected = json!({"procedure": "bots.revealWebhookSecret", "kind": "webhook", "botId": bot_id});
            let security: Vec<Value> = sqlx::query_scalar(r#"SELECT "metadata" FROM "security_events" WHERE "type" = 'credential.revealed' AND "userId" = $1 AND "spaceId" = $2"#)
                .bind(&user.id).bind(&space).fetch_all(pool).await.unwrap();
            let audit: Vec<Value> = sqlx::query_scalar(r#"SELECT "metadata" FROM "audit_events" WHERE "action" = 'credential.revealed' AND "actorId" = $1 AND "spaceId" = $2"#)
                .bind(&user.id).bind(&space).fetch_all(pool).await.unwrap();
            // Two successful reveals: the sealed round-trip and the legacy row.
            assert_eq!(security, vec![expected.clone(), expected.clone()]);
            assert_eq!(audit, vec![expected.clone(), expected]);
        }
    }

    #[tokio::test]
    async fn webhook_reveal_requires_confirmation_on_the_active_session() {
        exercise_webhook_confirmation(None).await;
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_webhook_reveal_requires_confirmation_and_records_audit() {
        let url = std::env::var("TEST_DATABASE_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
        let pool = PgPool::connect(&url).await.unwrap();
        rakazo_db::migrate::migrate_all(&pool).await.unwrap();
        exercise_webhook_confirmation(Some(pool)).await;
    }

    #[tokio::test]
    async fn create_from_template_and_share_lifecycle() {
        let (app, store) = guarded_app();

        // Unknown template, bad slug, stale version.
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": "no-such", "version": 1}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": "Bad Slug", "version": 1}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": "morning-briefing", "version": 99}}),
        )
        .await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
        assert_eq!(body["data"]["reason"], "template_changed");

        // Happy path is idempotent per template.
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": "morning-briefing", "version": 1}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["created"], true);
        assert_eq!(body["json"]["bot"]["name"], "Morning briefing");
        let made = body["json"]["bot"]["id"]
            .as_str()
            .expect("bot id")
            .to_owned();
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": "morning-briefing", "version": 1, "name": "Other"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["created"], false);
        assert_eq!(body["json"]["bot"]["id"], made);

        // Sharing needs an admin roster first (checked before the bot).
        let shareable = make_bot(&store, "user_1", "space_1", "Shareable");
        let draft = store
            .template_draft(&actor("user_1", "space_1"), &shareable, false)
            .expect("draft");
        let fingerprint = store.template_fingerprint(&draft);
        let (status, body) = call1(
            &app,
            "/rpc/bots/shareTemplate",
            json!({"json": {"botId": shareable, "fingerprint": fingerprint, "summary": "A shareable bot"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["message"].as_str().expect("m").contains("no admins"));

        store.seed_admin_emails(&["user_2@example.com"]);

        // Non-creator cannot share; stale fingerprint conflicts.
        let (status, body) = call3(
            &app,
            "/rpc/bots/shareTemplate",
            json!({"json": {"botId": shareable, "fingerprint": fingerprint, "summary": "Sneaky"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/shareTemplate",
            json!({"json": {"botId": shareable, "fingerprint": "deadbeef", "summary": "A shareable bot"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["data"]["reason"], "template_changed");

        let (status, body) = call1(
            &app,
            "/rpc/bots/shareTemplate",
            json!({"json": {"botId": shareable, "fingerprint": fingerprint, "summary": "A shareable bot"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "pending");
        assert_eq!(body["json"]["template"]["summary"], "A shareable bot");
        let share_id = body["json"]["id"].as_str().expect("share id").to_owned();

        // Admin-only reads/reviews (user_2 in space_2 is the admin).
        let (status, body) = call1(
            &app,
            "/rpc/bots/templateShares",
            json!({"json": {"status": "pending"}}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = call(
            &app,
            "/rpc/bots/templateShares",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"status": "pending"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pending = body["json"].as_array().expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], share_id);

        let (status, body) = call(
            &app,
            "/rpc/bots/reviewTemplateShare",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"id": share_id, "decision": "approve"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "approved");

        // Re-reviewing an approved request conflicts on approve.
        let (status, body) = call(
            &app,
            "/rpc/bots/reviewTemplateShare",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"id": share_id, "decision": "approve"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // The approved listing can now create a bot (its own actor).
        let listed = store.list_approved_templates();
        assert_eq!(listed.len(), 1);
        let (status, body) = call1(
            &app,
            "/rpc/bots/createFromTemplate",
            json!({"json": {"templateId": listed[0].id, "version": listed[0].version}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["created"], true);
        assert_eq!(body["json"]["bot"]["name"], "Shareable");

        // Rejecting the listing takes it down; unshare withdraws fully.
        let (status, body) = call(
            &app,
            "/rpc/bots/reviewTemplateShare",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"id": share_id, "decision": "reject", "reason": "Not ready"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["status"], "rejected");
        assert_eq!(body["json"]["reason"], "Not ready");
        assert!(store.list_approved_templates().is_empty());

        let (status, body) = call(
            &app,
            "/rpc/bots/reviewTemplateShare",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"id": "share_missing", "decision": "approve"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/bots/unshareTemplate",
            json!({"json": {"botId": shareable}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let (status, body) = call1(
            &app,
            "/rpc/bots/unshareTemplate",
            json!({"json": {"botId": "bot_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn agent_imports_preview_create_many_and_groups() {
        let (app, store) = guarded_app();
        let document =
            json!([{"path": "brief.md", "content": "# Weekly Brief\n\nDo the weekly thing."}]);

        // Preview: document source, heading-named suggestion.
        let (status, body) = call1(
            &app,
            "/rpc/bots/importPreview",
            json!({"json": {"files": document}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["source"], "document");
        assert_eq!(body["json"]["suggestedName"], "Weekly Brief");
        assert_eq!(body["json"]["instructions"][0]["id"], "brief.md");

        // Preview validation: bad path and empty file list refuse.
        let (status, body) = call1(
            &app,
            "/rpc/bots/importPreview",
            json!({"json": {"files": [{"path": "../evil.md", "content": "x"}]}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call1(
            &app,
            "/rpc/bots/importPreview",
            json!({"json": {"files": []}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        // Preview: folder layout with a skill.
        let (status, body) = call1(
            &app,
            "/rpc/bots/importPreview",
            json!({"json": {"files": [
                {"path": "AGENTS.md", "content": "# Agent\n\nBe helpful."},
                {"path": "skills/helper/SKILL.md", "content": "---\nname: Helper\ndescription: Helps.\n---\nBody."},
            ]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["source"], "openclaw");
        assert_eq!(body["json"]["skills"].as_array().expect("skills").len(), 1);
        assert_eq!(body["json"]["skills"][0]["name"], "Helper");

        // importCreate: selection mismatch refuses with a reason; the
        // happy path is idempotent per importKey, and a changed digest
        // under the same key conflicts as import_reused.
        let create_body = |name: &str, instruction_ids: Value| {
            json!({"json": {
                "importKey": "key-12345678",
                "files": document,
                "name": name,
                "description": "",
                "selection": {"instructions": instruction_ids, "memory": [], "skills": []},
            }})
        };
        let (status, body) = call1(
            &app,
            "/rpc/bots/importCreate",
            create_body("Imported One", json!(["nope.md"])),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["data"]["reason"], "selection_mismatch");

        let (status, body) = call1(
            &app,
            "/rpc/bots/importCreate",
            create_body("Imported One", json!(["brief.md"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["name"], "Imported One");
        assert!(
            body["json"]["instructions"]
                .as_str()
                .expect("i")
                .contains("Do the weekly thing.")
        );
        let imported = body["json"]["id"].as_str().expect("bot id").to_owned();

        let (status, body) = call1(
            &app,
            "/rpc/bots/importCreate",
            create_body("Imported One", json!(["brief.md"])),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["id"], imported);

        let (status, body) = call1(
            &app,
            "/rpc/bots/importCreate",
            create_body("Changed Name", json!(["brief.md"])),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["data"]["reason"], "import_reused");

        // importMany: one bad agent does not stop the good one.
        let (status, body) = call1(
            &app,
            "/rpc/bots/importMany",
            json!({"json": {"agents": [
                {"importKey": "many-good-1", "files": document},
                {"importKey": "many-bad-22", "files": [{"path": "../evil.md", "content": "x"}]},
                {"importKey": "many-ws-333", "files": document, "workspaceFiles": ["nope.txt"]},
            ]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["json"].as_array().expect("results");
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["bot"]["name"], "Weekly Brief");
        assert!(
            results[1]["error"]
                .as_str()
                .expect("e")
                .contains("Only relative")
        );
        assert_eq!(results[2]["data"]["reason"], "selection_mismatch");

        // importGroups: create, dedupe on retry, per-group refusals.
        let b1 = make_bot(&store, "user_1", "space_1", "Groupie One");
        let b2 = make_bot(&store, "user_1", "space_1", "Groupie Two");
        let (status, body) = call1(
            &app,
            "/rpc/bots/importGroups",
            json!({"json": {"groups": [
                {"name": "Pair", "botIds": [b1, b2]},
                {"name": "Pair", "botIds": [b2, b1]},
                {"name": "Solo", "botIds": [b1]},
                {"name": "Ghost", "botIds": [b1, "bot_missing"]},
            ]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let results = body["json"].as_array().expect("results");
        assert_eq!(results.len(), 4);
        let group_id = results[0]["group"]["id"]
            .as_str()
            .expect("group id")
            .to_owned();
        assert_eq!(results[0]["group"]["name"], "Pair");
        assert_eq!(results[1]["group"]["id"], group_id);
        assert_eq!(results[2]["data"]["reason"], "group_too_few_members");
        assert!(
            results[3]["error"]
                .as_str()
                .expect("e")
                .contains("not found")
        );

        let (status, body) = call1(
            &app,
            "/rpc/bots/importGroups",
            json!({"json": {"groups": []}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    }

    #[test]
    fn pg_bots2_sql_shapes_use_exported_tables() {
        // Bot reads carry the bots2-only columns + computer scope.
        assert!(BOT2_SELECT.contains("\"browserEgress\""), "{BOT2_SELECT}");
        assert!(BOT2_SELECT.contains("\"webhookSecretId\""), "{BOT2_SELECT}");
        assert!(BOT2_SELECT.contains("\"computers\" c"), "{BOT2_SELECT}");
        assert!(
            bot2_get_sql().contains("b.\"spaceId\" = $1 AND b.\"id\" = $4"),
            "{}",
            bot2_get_sql()
        );
        assert!(
            bot2_list_archived_sql().contains("\"archivedAt\" IS NOT NULL"),
            "{}",
            bot2_list_archived_sql()
        );
        assert!(
            BOT2_ARCHIVE_SQL.contains("\"archivedAt\" = $3"),
            "{BOT2_ARCHIVE_SQL}"
        );
        assert!(
            BOT2_RESTORE_SQL.contains("\"archivedAt\" = NULL"),
            "{BOT2_RESTORE_SQL}"
        );
        assert!(
            BOT2_DUPLICATE_FIELDS_SQL.contains("\"modelProvider\""),
            "{BOT2_DUPLICATE_FIELDS_SQL}"
        );
        // Email / webhook / import / share tables from the Prisma export.
        assert!(
            SHARE_SELECT.contains("\"bot_template_shares\""),
            "{SHARE_SELECT}"
        );
        assert_eq!(
            share_status_text(BotTemplateShareStatus::Pending),
            "pending"
        );
        assert_eq!(
            share_status_text(BotTemplateShareStatus::Approved),
            "approved"
        );
        assert_eq!(
            share_status_text(BotTemplateShareStatus::Rejected),
            "rejected"
        );
    }

    #[test]
    fn pg_bots2_env_seams_match_ts_names() {
        // Pure parsing is covered by construction; here pin the env
        // names the PG twin reads (TS env.ts / ingress-factory.ts).
        let saved: Vec<(&str, Option<String>)> = [
            "INBOUND_EMAIL_DOMAIN",
            "RAKAZO_INBOUND_EMAIL_DOMAIN",
            "INGRESS_PUBLIC_URL",
            "RAKAZO_PUBLISHED_INBOUND_ORIGIN",
            "RAKAZO_ADMIN_EMAILS",
        ]
        .iter()
        .map(|name| (*name, std::env::var(name).ok()))
        .collect();
        // SAFETY: this test binary's other tests do not read these vars
        // concurrently (memory bots2 tests seed their store directly).
        unsafe {
            std::env::set_var("INBOUND_EMAIL_DOMAIN", "Mail.Example.COM");
            std::env::set_var("INGRESS_PUBLIC_URL", "https://hooks.example.com/");
            std::env::set_var("RAKAZO_ADMIN_EMAILS", "Ada@Example.com, bob@example.com");
            std::env::remove_var("RAKAZO_INBOUND_EMAIL_DOMAIN");
            std::env::remove_var("RAKAZO_PUBLISHED_INBOUND_ORIGIN");
        }
        assert_eq!(
            pg_inbound_email_domain().as_deref(),
            Some("mail.example.com")
        );
        assert_eq!(
            pg_published_inbound_origin().as_deref(),
            Some("https://hooks.example.com")
        );
        assert_eq!(
            pg_admin_emails(),
            vec!["ada@example.com".to_owned(), "bob@example.com".to_owned()]
        );
        unsafe {
            for (name, value) in saved {
                match value {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
    }
}
