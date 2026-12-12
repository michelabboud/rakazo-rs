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
//! creator-only ownership checks (no Space-owner roles in memory),
//! identity confirmation on webhook reveal is a no-op, template drafts
//! carry no skills/routines (those tables live outside this store), and
//! the agent-import planner covers rakazo/grok exports, single documents
//! and folder layouts at plan level — skills/routines/MCP/memory from an
//! import are previewed but only instructions land on the created bot.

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
    bots::CreateBotInput,
    bots_email::BotEmailAddress,
    bots_rpc::{
        BotIdInput, BrowserEgressOutput, ClaimEmailAddressInput, ClaimEmailAddressOutput,
        EnsureWebhookSecretOutput, ImportGroupsResultItem, ImportManyResultItem, OkOutput,
        RestoreInstructionsInput, RevealWebhookSecretOutput, RotateWebhookSecretOutput,
        SetComputerInput, TemplateSharesInput,
    },
    bots_template::{
        BotTemplate, BotTemplateContent, BotTemplateRoutine, BotTemplateSkill,
        CreateBotFromTemplateInput, CreateBotFromTemplateOutput, ReviewBotTemplateShareInput,
        ShareBotTemplateInput,
    },
    ids::{ComputerMode},
    integrations::{
        AGENT_IMPORT_MAX_FILES, AgentImportCreateInput, AgentImportFile, AgentImportGroupsInput,
        AgentImportInstruction, AgentImportInstructionRole, AgentImportManyInput,
        AgentImportMemory, AgentImportNeed, AgentImportPlan, AgentImportPreviewInput,
        AgentImportRoutine, AgentImportSelection, AgentImportSkill, AgentImportSkipReason,
        AgentImportSkipped, AgentImportSource, AgentImportStatus, AgentImportWarning,
        RakazoBotImport, is_agent_import_path,
    },
    spaces::GROUP_MEMBER_MAX,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
    store::{IMPORT_REUSED_MESSAGE, InMemoryStore, StoreError, can_change_bot, fnv_hex},
};

/// Axum state for the Wave 9 bots router (shares `rpc_bts`'s store).
#[derive(Clone)]
pub struct Bots2State {
    pub store: Arc<InMemoryStore>,
}

macro_rules! proc_route {
    ($router:ident, $path:literal, $handler:ident) => {
        $router = $router.route($path, post($handler));
    };
}

/// Router without the auth guard: handlers answer typed 401 (the guarded
/// mount is what `app.rs` serves once a resolver is wired).
pub fn router(store: Arc<InMemoryStore>) -> Router {
    build_router(Bots2State { store }, None)
}

/// Router with the `signedIn` guard over these procedures only.
pub fn router_with_guard(store: Arc<InMemoryStore>, guard: SignedInGuard) -> Router {
    build_router(Bots2State { store }, Some(guard))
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

async fn run_rpc<F>(f: F) -> Response
where
    F: FnOnce() -> RpcResult,
{
    match f() {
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

fn load_bot(
    state: &Bots2State,
    actor: &ActorContext,
    bot_id: &str,
    include_archived: bool,
) -> Result<rakazo_contracts::bots::Bot, RpcError> {
    let result = if include_archived {
        state.store.get_bot_including_archived(&actor.actor, bot_id)
    } else {
        state.store.get_bot(&actor.actor, bot_id)
    };
    result.map_err(store_error)
}

const SETTINGS_FORBIDDEN: &str =
    "Only this bot's creator or a Space owner can change this bot's settings.";

// -- archive / restore / duplicate ------------------------------------------

async fn bots_archive(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.archive")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, true)?;
        assert_can_change(&ctx, &bot)?;
        state
            .store
            .archive_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        respond(OkOutput { ok: true })
    })
    .await
}

async fn bots_list_archived(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let output = state.store.list_archived_bots(&ctx.actor);
        respond(output)
    })
    .await
}

async fn bots_restore(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.restore")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, true)?;
        assert_can_change(&ctx, &bot)?;
        state
            .store
            .restore_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        respond(OkOutput { ok: true })
    })
    .await
}

async fn bots_remove_preview(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.removePreview")?;
        // TS loadBotForRemoval: creator, or the Space owner (creator-only here).
        let bot = load_bot(&state, &ctx, &input.bot_id, true)?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        let output = state
            .store
            .groups_removed_by_deleting_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        respond(output)
    })
    .await
}

async fn bots_duplicate(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.duplicate")?;
        let bot = state
            .store
            .duplicate_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        respond(bot)
    })
    .await
}

async fn bots_restore_instructions(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: RestoreInstructionsInput = parse(&body, "bots.restoreInstructions")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        assert_can_change(&ctx, &bot)?;
        let bot = state
            .store
            .restore_instructions(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(bot)
    })
    .await
}

async fn bots_set_computer(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SetComputerInput = parse(&body, "bots.setComputer")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        assert_can_change(&ctx, &bot)?;
        let bot = state
            .store
            .set_computer(&ctx.actor, &input.bot_id, input.mode)
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.browserEgress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        if !is_creator(&ctx, &bot) {
            return respond(BrowserEgressOutput {
                available: false,
                setting: None,
            });
        }
        let (available, setting) = state
            .store
            .browser_egress_for(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.clearBrowserEgress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Only the bot owner can set browser routing."));
        }
        state
            .store
            .clear_browser_egress(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.emailAddress")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        match state.store.email_addresses_for(&ctx.actor) {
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ClaimEmailAddressInput = parse(&body, "bots.claimEmailAddress")?;
        if rakazo_contracts::bots_email::parse_bot_email_name(&input.name).is_err() {
            return Err(RpcError::bad_request(
                "bots.claimEmailAddress input is invalid: name",
            ));
        }
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        if state.store.inbound_email_domain().is_none() {
            return Err(RpcError::bad_request(EMAIL_NOT_RECEIVED));
        }
        let address = state
            .store
            .claim_email_address(&ctx.actor, &input.bot_id, &input.name)
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.rotateWebhookSecret")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        let secret = state
            .store
            .rotate_webhook_secret(&input.bot_id)
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.ensureWebhookSecret")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        let path = webhook_path(&input.bot_id);
        if !is_creator(&ctx, &bot) {
            // Any member may reuse an existing key; only the creator makes one.
            if state.store.webhook_secret_of(&input.bot_id).is_some() {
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
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.revealWebhookSecret")?;
        let bot = load_bot(&state, &ctx, &input.bot_id, false)?;
        if !is_creator(&ctx, &bot) {
            return Err(forbidden("Forbidden"));
        }
        // TS requireIdentityConfirmation gates here; the memory store has
        // no confirmation seam yet, so the check is a documented no-op.
        let secret = state
            .store
            .webhook_secret_of(&input.bot_id)
            .ok_or_else(|| not_found_message("Webhook key not found"))?;
        let url = state.store.published_inbound_origin().map(|origin| {
            format!(
                "{}{}",
                origin.trim_end_matches('/'),
                webhook_path(&input.bot_id)
            )
        });
        respond(RevealWebhookSecretOutput { secret, url })
    })
    .await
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
    run_rpc(|| {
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
        let template = builtin_templates()
            .into_iter()
            .find(|t| t.id == input.template_id)
            .or_else(|| state.store.find_approved_template(&input.template_id));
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
            .map_err(store_error)?;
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        require_admin(&state, &ctx)?;
        let input: TemplateSharesInput = if envelope_input(&body)? == Value::Null {
            TemplateSharesInput::default()
        } else {
            parse(&body, "bots.templateShares")?
        };
        let output = state.store.list_template_shares(input.status);
        respond(output)
    })
    .await
}

const SHARE_ONLY_CREATOR: &str = "Only the person who made this bot can share it.";
const BOT_GONE: &str = "That bot no longer exists.";

fn load_own_bot(
    state: &Bots2State,
    ctx: &ActorContext,
    bot_id: &str,
    include_archived: bool,
) -> Result<rakazo_contracts::bots::Bot, RpcError> {
    let bot =
        load_bot(state, ctx, bot_id, include_archived).map_err(|_| not_found_message(BOT_GONE))?;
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
    run_rpc(|| {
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
        load_own_bot(&state, &ctx, &input.bot_id, false)?;
        let draft = state
            .store
            .template_draft(&ctx.actor, &input.bot_id, false)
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
            .map_err(store_error)?;
        respond(share)
    })
    .await
}

async fn bots_unshare_template(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInput = parse(&body, "bots.unshareTemplate")?;
        load_own_bot(&state, &ctx, &input.bot_id, true)?;
        state
            .store
            .unshare_template(&ctx.actor, &input.bot_id)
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
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        require_admin(&state, &ctx)?;
        let input: ReviewBotTemplateShareInput = parse(&body, "bots.reviewTemplateShare")?;
        let share = state
            .store
            .review_template_share(&input)
            .map_err(|err| match err {
                StoreError::NotFound => not_found_message("That request was withdrawn."),
                other => store_error(other),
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
    run_rpc(|| {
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
    run_rpc(|| {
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
        match state.store.import_bot(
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
        ) {
            Ok(bot) => respond(bot),
            Err(StoreError::Conflict(message)) if message == IMPORT_REUSED_MESSAGE => {
                Ok(refusal("CONFLICT", 409, &message, "import_reused"))
            }
            Err(other) => Err(store_error(other)),
        }
    })
    .await
}

async fn bots_import_many(
    State(state): State<Bots2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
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
            let entry = (|| -> ImportManyResultItem {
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
                match state.store.import_bot(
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
                ) {
                    Ok(bot) => ImportManyResultItem::Bot { bot },
                    Err(StoreError::Conflict(message)) if message == IMPORT_REUSED_MESSAGE => {
                        reason_entry(message, "import_reused")
                    }
                    Err(err) => ImportManyResultItem::Error {
                        error: store_error(err).message,
                        data: None,
                    },
                }
            })();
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
    run_rpc(|| {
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
        let mut existing = state.store.list_groups_active(&ctx.actor);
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
            {
                Ok(group) => {
                    results.push(ImportGroupsResultItem::Group {
                        group: serde_json::to_value(&group).expect("group serializes"),
                    });
                    existing.push(group);
                }
                Err(StoreError::NotFound) => {
                    results.push(ImportGroupsResultItem::Error {
                        error: "A group member bot was not found.".into(),
                        data: None,
                    });
                }
                Err(err) => results.push(ImportGroupsResultItem::Error {
                    error: store_error(err).message,
                    data: None,
                }),
            }
        }
        respond(results)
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
        let store = Arc::new(InMemoryStore::new());
        store.seed_space("space_1", "Work", &["user_1", "user_3"], true);
        store.seed_space("space_2", "Home", &["user_2"], true);
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), context("user_1", "space_1"));
        tokens.insert("tok3".to_owned(), context("user_3", "space_1"));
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
        let (app, store) = guarded_app();
        let a = make_bot(&store, "user_1", "space_1", "Alpha");
        let b = make_bot(&store, "user_1", "space_1", "Beta");

        // Nothing to reveal yet.
        let (status, body) = call1(
            &app,
            "/rpc/bots/revealWebhookSecret",
            json!({"json": {"botId": a}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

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

        // Reveal returns the kept secret to the creator only.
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
}
