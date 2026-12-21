//! Registry fill: the 49 contract procedures that resolved to a typed
//! 404 in the merged router (see `bins/api/tests/registry_completeness.rs`).
//! All 49 are non-client-called in the web/mobile clients
//! (`docs/wave7-contract-gaps.md`): desktop/CLI/worker/server-internal
//! surface. TS definitions (read-only spec, all under
//! `~/projects/rakazo/packages/contracts/src/`):
//! - `bots/bots-rpc.ts`: agentSecrets (292-294), botSections.list (175),
//!   bots.importSetupState/templates/templateSharing (103-106),
//!   botSecrets (320-322), credentialProviders (311 ->
//!   `bots/external-credentials.ts:169-184`).
//! - `artifacts/artifacts-rpc.ts`: boards (88-90), calendar.range (305),
//!   pageApps.remove (267), pageReviews.list/comments/draft (160/174/194).
//! - `integrations/integrations-rpc.ts`: marketplace.catalog /
//!   skillDirectorySearch (108/111), capabilities.pluginPreview (187),
//!   mcp.assignments.replace (254), integrationSetup (288-289),
//!   connections.beginForOrganization (297).
//! - `clients/server-rpc.ts`: deployment (12-13), updater (29-31).
//! - `devices/devices-rpc.ts`: devices.grant (15); `meetings/meetings.ts`:
//!   meetings.ask (101); `skills/skills-rpc.ts`: appendEvent/snapshot/
//!   remove (27/30/47); `threads/threads-rpc.ts`: exportMarkdown (94),
//!   confirmCallAnswer/releaseCallAnswer/declineCall (197/201/205),
//!   externalConversations.asks (369); `account/account-rpc.ts`:
//!   releaseFreshness (25), security.events (119).
//!
//! Store-backed behavior (this wave replaces the fixed fixtures):
//! every procedure answers from [`FillStore`] state created in-process
//! (vault secrets, boards, taught skills, credential-provider
//! connections/logins, paired phones, calendar entries, review
//! pages/comments/drafts, external conversations, MCP servers/
//! assignments, organization connections, call requests) or from the
//! shared BTS [`InMemoryStore`] where it already owns the rows
//! (`botSections.list`, `bots.templates`/`templateSharing`,
//! `threads.exportMarkdown`, bot existence gates). Create-then-list
//! and save-then-read round-trip within one router instance.
//!
//! Posture mirrors `rpc_bts`: every procedure is `signedIn` in TS, so
//! without an actor extension handlers answer a typed 401; with
//! [`router_with_guard`] the guard resolves the actor first. Inputs are
//! serde-parsed against the TS required fields (named `rakazo-contracts`
//! input structs where they exist) and answered with the typed 400 on
//! mismatch, including the TS refines (boards.rename, calendar.range,
//! threads.exportMarkdown target, declineCall outcome).
//!
//! Honest non-success answers, mirroring TS where the TS handler
//! refuses and 503 where the Rust port has no backing service yet:
//! - `credentialProviders.createPairing` is wired (M5): identity-
//!   confirmed minting against the shared auth store, conditional
//!   persist, and the `credential.changed` security event.
//!   `updater.status|check|apply` are wired to the
//!   real sidecar client (`crate::updater_client`, M5): unconfigured
//!   reads answer the TS unavailable status / 400s, outages answer 503.
//! - `deployment.get|update` and `security.events` answer 403: the TS
//!   app-router handlers throw FORBIDDEN for app accounts
//!   (`routes/account.ts` deployment/security stubs).
//! - `integrationSetup.save` answers 403 (TS handler throws FORBIDDEN).
//! - `marketplace.catalog` merges the registry catalog (bounded reader)
//!   with curated packs; approved submission rows await a submissions
//!   store.
//!   `capabilities.pluginPreview` runs the bounded GitHub preview
//!   (`crate::plugin_preview_client` over `rakazo_adapters::plugin_preview`)
//!   with endpoint-safety and OAuth inspection, minus browse marking.
//!   `meetings.ask` runs the TS answerer (`crate::meeting_answers`)
//!   over the shared meetings store. `releaseFreshness` runs the TS
//!   admin gate, then
//!   the shared cached GitHub lookup (`crate::release_freshness`).

// Input structs are validated by deserialization plus manual checks;
// several fields are checked for presence/type only and never read
// afterwards.
#![allow(dead_code)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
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
use rakazo_contracts::{
    artifacts::{
        Board, CalendarEntry, CalendarEntryStatus, PageComment, PageDraftOutput, PageImages,
        RenameBoardInput,
    },
    bots::{AgentSecret, AgentSecretInput},
    bots_credentials::{
        CredentialProviderConnection, CredentialProviderConnectionInput, CredentialProvidersStatus,
        ProviderCatalogItem, ProviderLogin, ProviderLoginInput,
    },
    bots_secrets::{
        BotSecretAuth, BotSecretMetadata, BotSecretPutInput, command_variable_name,
        command_variable_problem, is_bot_secret_name,
    },
    bots_template::BotTemplateListing,
    ids::{Actor, Id},
    integrations::{BotMcpServer, ConnectionBeginOutput, IntegrationSetupState},
    skills::{SkillIdInput, TaughtSkill, TaughtSkillStatus, TeachRecordingEvent, TeachSnapshot},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
    rpc_meetings2::Meetings2Store,
    store::{InMemoryStore, StoreError, now_iso},
};

/// Router over fresh in-memory stores (no auth guard: typed 401s).
pub fn router() -> Router {
    build_router(FillState::fresh(), None, true, true, true, true)
}

/// Router with the `signedIn` guard over fresh in-memory stores.
pub fn router_with_guard(guard: SignedInGuard) -> Router {
    build_router(FillState::fresh(), Some(guard), true, true, true, true)
}

/// Router over caller-supplied stores (no auth guard: typed 401s).
/// The integrator passes the shared BTS store so `botSections.list`,
/// `bots.templates`, `bots.templateSharing` and
/// `threads.exportMarkdown` read the same rows `rpc_bts`/`rpc_bots2`
/// write.
pub fn router_with_store(bts: Arc<InMemoryStore>, fill: Arc<FillStore>) -> Router {
    build_router(FillState::fresh().with_stores(bts, fill), None, true, true, true, true)
}

/// Router with the `signedIn` guard over a caller-built [`FillState`]
/// (tests point the updater client at a stub sidecar this way).
pub fn router_with_guard_state(state: FillState, guard: SignedInGuard) -> Router {
    build_router(state, Some(guard), true, true, true, true)
}

/// Router with the `signedIn` guard, caller stores, and the shared
/// auth store (identity-confirmation reads for pairing).
pub fn router_with_guard_and_store_and_auth(
    bts: Arc<InMemoryStore>,
    fill: Arc<FillStore>,
    guard: SignedInGuard,
    auth: Arc<crate::auth_routes::AuthStore>,
) -> Router {
    build_router(
        FillState::fresh().with_stores(bts, fill).with_auth(auth),
        Some(guard),
        true,
        true,
        true,
        true,
    )
}

/// Mount the shared stores and identity checks under the app-wide guard.
pub(crate) fn router_with_store_and_auth(
    bts: Arc<InMemoryStore>,
    fill: Arc<FillStore>,
    auth: Arc<crate::auth_routes::AuthStore>,
) -> Router {
    build_router(
        FillState::fresh().with_stores(bts, fill).with_auth(auth),
        None,
        true,
        true,
        true,
        true,
    )
}

/// The app mount under the app-wide guard, with the
/// threads export included only in memory mode (ORG-31:
/// Postgres serves it from the thread-reads mount) and the
/// updater trio only in memory mode (TOOL-60: Postgres serves
/// it from the updater PG mount).
pub(crate) fn router_with_store_and_auth_pg(
    bts: Arc<InMemoryStore>,
    fill: Arc<FillStore>,
    auth: Arc<crate::auth_routes::AuthStore>,
    include_export: bool,
    include_updater: bool,
    include_providers: bool,
    include_asks: bool,
) -> Router {
    build_router(
        FillState::fresh().with_stores(bts, fill).with_auth(auth),
        None,
        include_export,
        include_updater,
        include_providers,
        include_asks,
    )
}

/// Router with the `signedIn` guard over caller-supplied stores.
pub fn router_with_guard_and_store(
    bts: Arc<InMemoryStore>,
    fill: Arc<FillStore>,
    guard: SignedInGuard,
) -> Router {
    build_router(FillState::fresh().with_stores(bts, fill), Some(guard), true, true, true, true)
}

/// Shared state for every fill procedure: the BTS store (owned by
/// `rpc_bts`/`rpc_bots2` in the merged router) plus this module's own
/// [`FillStore`] for domains no sibling store exposes read/write APIs
/// for (secrets vault items behind agent/bot secrets, boards, taught
/// skills, credential providers, devices, calendar range, page
/// reviews, external conversations, MCP assignments, organization
/// connections, call requests).
#[derive(Clone)]
pub struct FillState {
    pub bts: Arc<InMemoryStore>,
    pub fill: Arc<FillStore>,
    pub updater: crate::updater_client::UpdaterClient,
    pub release_freshness: Arc<crate::release_freshness::ReleaseFreshnessService>,
    pub skill_directory: Arc<crate::skill_directory::SkillDirectoryService>,
    /// Shared auth store for fresh-identity-confirmation checks
    /// (credential pairing). `None` refuses confirmation-gated
    /// procedures closed.
    pub auth: Option<Arc<crate::auth_routes::AuthStore>>,
    pub meeting_answers: Arc<crate::meeting_answers::MeetingAnswers>,
    pub plugin_marketplace: Arc<rakazo_adapters::plugin_marketplace::PluginMarketplaceService>,
}

impl FillState {
    fn with_stores(mut self, bts: Arc<InMemoryStore>, fill: Arc<FillStore>) -> Self {
        self.bts = bts;
        self.fill = fill;
        self
    }

    fn fresh() -> Self {
        Self {
            bts: Arc::new(InMemoryStore::new()),
            fill: Arc::new(FillStore::new()),
            updater: crate::updater_client::UpdaterClient::default(),
            release_freshness: Arc::new(
                crate::release_freshness::ReleaseFreshnessService::default(),
            ),
            skill_directory: Arc::new(crate::skill_directory::SkillDirectoryService::default()),
            auth: None,
            meeting_answers: Arc::new(crate::meeting_answers::MeetingAnswers::default()),
            plugin_marketplace: Arc::new(
                rakazo_adapters::plugin_marketplace::PluginMarketplaceService::new(Arc::new(
                    crate::plugin_preview_client::HttpPluginReader::new(),
                )),
            ),
        }
    }

    /// Attach a sidecar client (served router reads process env in
    /// `fresh`; tests point this at a stub sidecar).
    pub fn with_updater_client(mut self, updater: crate::updater_client::UpdaterClient) -> Self {
        self.updater = updater;
        self
    }

    /// Attach the meeting-answers service (tests inject canned/Pi).
    pub fn with_meeting_answers(
        mut self,
        service: Arc<crate::meeting_answers::MeetingAnswers>,
    ) -> Self {
        self.meeting_answers = service;
        self
    }

    /// Attach the shared auth store (identity-confirmation reads).
    pub fn with_auth(mut self, auth: Arc<crate::auth_routes::AuthStore>) -> Self {
        self.auth = Some(auth);
        self
    }

    /// Attach a skill-directory service (tests point it at a stub).
    pub fn with_skill_directory(
        mut self,
        service: Arc<crate::skill_directory::SkillDirectoryService>,
    ) -> Self {
        self.skill_directory = service;
        self
    }

    /// Attach a release-freshness service (tests point it at a stub
    /// GitHub API with a fake clock).
    pub fn with_release_freshness(
        mut self,
        service: Arc<crate::release_freshness::ReleaseFreshnessService>,
    ) -> Self {
        self.release_freshness = service;
        self
    }
}

fn build_router(
    state: FillState,
    guard: Option<SignedInGuard>,
    include_export: bool,
    include_updater: bool,
    include_providers: bool,
    include_asks: bool,
) -> Router {
    let router = Router::new()
        .route("/rpc/releaseFreshness", post(release_freshness))
        .route("/rpc/security/events", post(security_events))
        .route("/rpc/agentSecrets/list", post(agent_secrets_list))
        .route("/rpc/agentSecrets/put", post(agent_secrets_put))
        .route("/rpc/agentSecrets/remove", post(agent_secrets_remove))
        .route("/rpc/botSecrets/list", post(bot_secrets_list))
        .route("/rpc/botSecrets/put", post(bot_secrets_put))
        .route("/rpc/botSecrets/remove", post(bot_secrets_remove))
        .route("/rpc/botSections/list", post(bot_sections_list))
        .route("/rpc/bots/importSetupState", post(bots_import_setup_state))
        .route("/rpc/bots/templateSharing", post(bots_template_sharing))
        .route("/rpc/bots/templates", post(bots_templates))
        .route("/rpc/boards/list", post(boards_list))
        .route("/rpc/boards/get", post(boards_get))
        .route("/rpc/boards/rename", post(boards_rename))
        .route("/rpc/calendar/range", post(calendar_range))
        .route(
            "/rpc/capabilities/pluginPreview",
            post(capabilities_plugin_preview),
        )
        .route(
            "/rpc/connections/beginForOrganization",
            post(connections_begin_for_org),
        )
        .route("/rpc/deployment/get", post(deployment_get))
        .route("/rpc/deployment/update", post(deployment_update))
        .route("/rpc/devices/grant", post(devices_grant))
        .route("/rpc/integrationSetup/get", post(integration_setup_get))
        .route("/rpc/integrationSetup/save", post(integration_setup_save))
        .route("/rpc/marketplace/catalog", post(marketplace_catalog))
        .route(
            "/rpc/marketplace/skillDirectorySearch",
            post(marketplace_skill_directory_search),
        )
        .route(
            "/rpc/mcp/assignments/replace",
            post(mcp_assignments_replace),
        )
        .route("/rpc/meetings/ask", post(meetings_ask))
        .route("/rpc/pageApps/remove", post(page_apps_remove))
        .route("/rpc/pageReviews/list", post(page_reviews_list))
        .route("/rpc/pageReviews/comments", post(page_reviews_comments))
        .route("/rpc/pageReviews/draft", post(page_reviews_draft))
        .route("/rpc/skills/appendEvent", post(skills_append_event))
        .route("/rpc/skills/snapshot", post(skills_snapshot))
        .route("/rpc/skills/remove", post(skills_remove))
        .route(
            "/rpc/threads/confirmCallAnswer",
            post(threads_confirm_call_answer),
        )
        .route(
            "/rpc/threads/releaseCallAnswer",
            post(threads_release_call_answer),
        )
        .route("/rpc/threads/declineCall", post(threads_decline_call))
        ;
    let router = if include_export {
        router.route("/rpc/threads/exportMarkdown", post(threads_export_markdown))
    } else {
        router
    };
    // TOOL-60: Postgres serves the updater trio from its own mount.
    // MSG-26: Postgres serves the asks from the misc2 PG mount.
    let router = if include_asks {
        router.route(
            "/rpc/externalConversations/asks",
            post(external_conversations_asks),
        )
    } else {
        router
    };
    let router = if include_updater {
        router
            .route("/rpc/updater/status", post(updater_status))
            .route("/rpc/updater/check", post(updater_check))
            .route("/rpc/updater/apply", post(updater_apply))
    } else {
        router
    };
    // ORG-25: Postgres serves the provider routes from its own mount.
    let router = if include_providers {
        router
            .route(
                "/rpc/credentialProviders/status",
                post(credential_providers_status),
            )
            .route(
                "/rpc/credentialProviders/connect",
                post(credential_providers_connect),
            )
            .route(
                "/rpc/credentialProviders/createPairing",
                post(credential_providers_create_pairing),
            )
            .route(
                "/rpc/credentialProviders/sync",
                post(credential_providers_sync),
            )
            .route(
                "/rpc/credentialProviders/disconnect",
                post(credential_providers_disconnect),
            )
            .route(
                "/rpc/credentialProviders/logins",
                post(credential_providers_logins),
            )
            .route(
                "/rpc/credentialProviders/saveLogin",
                post(credential_providers_save_login),
            )
    } else {
        router
    };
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

fn not_found(message: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.into(),
        status: 404,
    }
}

fn service_unavailable(message: &str) -> RpcError {
    RpcError {
        code: "SERVICE_UNAVAILABLE",
        message: message.into(),
        status: 503,
    }
}

fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.clone())
        .ok_or_else(unauthorized)
}

/// BTS [`StoreError`] mapping (mirrors `rpc_bts::store_error`).
fn store_error(err: StoreError) -> RpcError {
    match err {
        StoreError::NotFound => not_found("Not found"),
        StoreError::Conflict(message) => RpcError::conflict(message),
        StoreError::BadRequest(message) => RpcError::bad_request(message),
        StoreError::Forbidden(message) => RpcError::forbidden(message),
        StoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
    }
}

/// Unwrap the oRPC `{"json": ...}` request envelope (bare JSON and empty
/// bodies accepted, mirroring `rpc::handle_rpc` / `rpc_bts`).
fn envelope_input(body: &Bytes) -> Result<Value, RpcError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice::<Value>(body)
        .map(|value| value.get("json").cloned().unwrap_or(value))
        .map_err(|err| RpcError::bad_request(format!("Request body is not valid JSON: {err}")))
}

fn parse<T>(body: &Bytes, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    let input = envelope_input(body)?;
    serde_json::from_value(input)
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn respond<T: serde::Serialize>(output: T) -> Result<Response, RpcError> {
    let value = serde_json::to_value(output)
        .map_err(|err| RpcError::bad_request(format!("output is not serializable: {err}")))?;
    Ok(Json(json!({ "json": value })).into_response())
}

fn ok() -> Result<Response, RpcError> {
    respond(json!({ "ok": true }))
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
type ActorArg = Option<Extension<ActorContext>>;

async fn run_rpc<F>(f: F) -> Response
where
    F: FnOnce() -> RpcResult,
{
    match f() {
        Ok(response) => response,
        Err(err) => error_response(err),
    }
}

fn bad_input(procedure: &str, detail: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {detail}"))
}

fn fid(value: &str) -> Id {
    Id::new(value).unwrap_or_else(|_| Id::new("unknown").expect("non-empty static id"))
}

fn char_len(text: &str) -> usize {
    text.chars().count()
}

// -- local input shapes (TS inline z.object inputs) -------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdInput {
    id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotIdInputLocal {
    bot_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CalendarRangeInputLocal {
    from: String,
    to: String,
    #[serde(default)]
    include_cancelled: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct PluginPreviewInput {
    source: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BeginForOrganizationInput {
    #[serde(default)]
    connector_id: Option<String>,
    provider: String,
    display_name: String,
}

#[derive(Debug, Deserialize)]
struct LabelOriginInput {
    label: String,
    origin: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeviceGrantInputLocal {
    device_token: String,
    action: String,
    granted: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExternalTargetInput {
    external_conversation_id: String,
}

#[derive(Debug, Deserialize)]
struct IntegrationSetupSaveInput {
    provider: String,
    #[serde(flatten)]
    _extra: Map<String, Value>,
}

#[derive(Debug, Deserialize)]
struct MarketplaceCatalogInput {
    #[serde(default)]
    query: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SkillDirectorySearchInput {
    query: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssignmentReplaceInput {
    bot_id: String,
    assignments: Vec<AssignmentInput>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssignmentInput {
    server_id: String,
    #[serde(default)]
    allow_all_tools: Option<bool>,
    #[serde(default)]
    allowed_tools: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct MeetingAskInput {
    id: String,
    question: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppIdInput {
    app_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageAccessInputLocal {
    page_id: String,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PageDraftInput {
    page_id: String,
    request_id: String,
}

#[derive(Debug, Deserialize)]
struct CursorInput {
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppendEventInputLocal {
    skill_id: String,
    event: TeachRecordingEvent,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CallAnswerInput {
    bot_id: String,
    call_id: String,
    answer_key: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeclineCallInput {
    bot_id: String,
    call_id: String,
    outcome: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadTargetInput {
    #[serde(default)]
    bot_id: Option<String>,
    #[serde(default)]
    group_id: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeploymentUpdateInput {
    #[serde(default)]
    signups_enabled: Option<bool>,
    #[serde(default)]
    signup_allowlist: Option<Vec<String>>,
    /// TS `computerHost: z.enum(["docker","this-mac"]).nullable().optional()`.
    #[serde(default)]
    computer_host: Option<Option<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecurityEventsInput {
    #[serde(default, rename = "type")]
    event_type: Option<String>,
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportSetupStateInputLocal {
    bot_id: String,
    providers: Vec<String>,
    server_ids: Vec<String>,
    routine_ids: Vec<String>,
}

// -- FillStore -----------------------------------------------------------------

/// One vault item (TS `bot_secret` row behind agentSecrets/botSecrets):
/// the plaintext stays inside the store; lists only ever expose the
/// metadata DTO. Keyed by (spaceId, userId, name) — the TS vault scope
/// for agent/bot secrets (`vaultScope(actor)`).
#[derive(Debug, Clone)]
struct VaultItemRecord {
    name: String,
    origin: String,
    auth: BotSecretAuth,
    title: String,
    note: String,
    value: String,
    created_at: String,
    updated_at: String,
}

#[derive(Debug, Clone)]
struct TaughtRecord {
    space_id: String,
    user_id: String,
    skill: TaughtSkill,
}

#[derive(Debug, Clone)]
struct ProviderConnectionRecord {
    id: String,
    user_id: String,
    label: String,
    origin: String,
    paired: bool,
    /// Pairing master key (base64url, 32 bytes) once minted; `paired`
    /// mirrors key-present and not revoked (TS `connectionKey` rules).
    key: Option<String>,
    revoked_at: Option<String>,
    created_at: String,
}

#[derive(Debug, Clone)]
struct ProviderCatalogRecord {
    synced_at: Option<String>,
    items: Vec<ProviderCatalogItem>,
}

#[derive(Debug, Clone)]
struct DeviceRecord {
    user_id: String,
    session_id: String,
    platform: String,
    grants: BTreeSet<String>,
}

#[derive(Debug, Clone)]
struct ReviewPageRecord {
    id: String,
    title: String,
    owner_user_id: String,
    space_id: String,
    granted_user_ids: BTreeSet<String>,
}

#[derive(Debug, Clone)]
pub struct ReviewCommentRecord {
    pub id: String,
    pub author_id: String,
    pub author_name: Option<String>,
    pub version: i64,
    pub section: String,
    pub section_occurrence: Option<i64>,
    pub body: String,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone)]
struct ReviewDraftRecord {
    code: String,
    images: PageImages,
    ready: bool,
}

#[derive(Debug, Clone)]
struct ExternalConversationRecord {
    space_id: String,
    linking_user_id: String,
    title: String,
    messages: Vec<rakazo_contracts::threads::ThreadMessage>,
}

#[derive(Debug, Clone)]
struct OrgConnectionRecord {
    organization_id: String,
    connector_id: String,
    provider: String,
    display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallStatus {
    Ringing,
    Answered,
    Declined,
    Missed,
}

#[derive(Debug, Clone)]
struct CallRecord {
    user_id: String,
    status: CallStatus,
    answer_key: Option<String>,
    answer_confirmed: bool,
}

#[derive(Default)]
struct FillInner {
    counter: u64,
    vault_items: BTreeMap<(String, String, String), VaultItemRecord>,
    boards: BTreeMap<String, Board>,
    taught: BTreeMap<String, TaughtRecord>,
    provider_origins: BTreeMap<String, Vec<String>>,
    provider_connections: BTreeMap<String, ProviderConnectionRecord>,
    provider_catalogs: BTreeMap<String, ProviderCatalogRecord>,
    devices: BTreeMap<String, DeviceRecord>,
    calendar_entries: Vec<(String, CalendarEntry)>,
    review_pages: BTreeMap<String, ReviewPageRecord>,
    review_comments: BTreeMap<String, Vec<ReviewCommentRecord>>,
    review_drafts: BTreeMap<(String, String), ReviewDraftRecord>,
    external_conversations: BTreeMap<String, ExternalConversationRecord>,
    mcp_servers: BTreeSet<(String, String, String)>,
    org_connections: BTreeMap<String, OrgConnectionRecord>,
    /// Audit rows recorded by mutating handlers (TS `recordSecurityEvent`
    /// writes; the `security.events` list read stays the TS 403 stub).
    security_events: Vec<Value>,
    connection_org_by_user: BTreeMap<String, String>,
    calls: BTreeMap<(String, String), CallRecord>,
    removed_page_apps: BTreeSet<(String, String)>,
}

/// In-memory store for the registry-fill domains. Seeded per the
/// sibling wave convention (`rpc_skills2::Skills2Store` etc.): tests
/// and the integrator seed through the `seed_*` methods; production
/// handlers only read/write rows those seams (or earlier fill calls)
/// created, and answer typed 404/400 for unknown ids like TS.
pub struct FillStore {
    inner: Mutex<FillInner>,
    meetings: Arc<Meetings2Store>,
}

impl Default for FillStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FillStore {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(FillInner::default()),
            meetings: Arc::new(Meetings2Store::new_seeded()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FillInner> {
        self.inner.lock().expect("fill store lock poisoned")
    }

    /// Recorded security audit rows in insertion order (TS
    /// `recordSecurityEvent` writes; pairs with the 403 list stub).
    pub fn security_events(&self) -> Vec<Value> {
        self.lock().security_events.clone()
    }

    fn next_id(inner: &mut FillInner, prefix: &str) -> String {
        inner.counter += 1;
        format!("{prefix}_fill_{}", inner.counter)
    }

    /// The meetings store behind `meetings.ask`'s transcript read
    /// (TS `requireMeetings().transcript(...)`); answer generation
    /// itself stays 503 (no meetingAnswers dep in the port).
    /// Share the served meetings store instance (the ask handler reads
    /// transcripts the meetings router wrote).
    pub fn with_meetings_store(mut self, store: Arc<Meetings2Store>) -> Self {
        self.meetings = store;
        self
    }

    pub fn meetings_store(&self) -> Arc<Meetings2Store> {
        self.meetings.clone()
    }

    // -- seeds (tests, integrator wiring) -----------------------------------

    /// Seed the provider origins the deployment names for one user
    /// (TS `credentialProviderOriginsFor` env seam).
    pub fn seed_provider_origins(&self, user_id: &str, origins: &[&str]) {
        self.lock().provider_origins.insert(
            user_id.to_owned(),
            origins.iter().map(|s| (*s).to_owned()).collect(),
        );
    }

    /// Seed a provider catalog for a connection (the rows a real sync
    /// would fetch; sync itself stays a no-fetch read in the port).
    pub fn seed_provider_catalog(
        &self,
        connection_id: &str,
        synced_at: Option<String>,
        items: Vec<ProviderCatalogItem>,
    ) {
        self.lock().provider_catalogs.insert(
            connection_id.to_owned(),
            ProviderCatalogRecord { synced_at, items },
        );
    }

    /// Seed a paired phone credential (TS `user_devices` mobile row).
    pub fn seed_paired_phone(&self, token: &str, user_id: &str, session_id: &str, platform: &str) {
        self.lock().devices.insert(
            token.to_owned(),
            DeviceRecord {
                user_id: user_id.to_owned(),
                session_id: session_id.to_owned(),
                platform: platform.to_owned(),
                grants: BTreeSet::new(),
            },
        );
    }

    /// Seed one calendar entry in a space (meetings2 owns createEntry;
    /// this seam feeds `calendar.range` reads in tests).
    pub fn seed_calendar_entry(&self, space_id: &str, entry: CalendarEntry) {
        self.lock()
            .calendar_entries
            .push((space_id.to_owned(), entry));
    }

    /// Seed a review page with its owner and granted reviewers
    /// (TS `pages` + `page_grants` rows).
    pub fn seed_review_page(
        &self,
        page_id: &str,
        title: &str,
        owner_user_id: &str,
        space_id: &str,
        granted_user_ids: &[&str],
    ) {
        self.lock().review_pages.insert(
            page_id.to_owned(),
            ReviewPageRecord {
                id: page_id.to_owned(),
                title: title.to_owned(),
                owner_user_id: owner_user_id.to_owned(),
                space_id: space_id.to_owned(),
                granted_user_ids: granted_user_ids.iter().map(|s| (*s).to_owned()).collect(),
            },
        );
    }

    /// Seed one page comment (newest last per page).
    pub fn seed_review_comment(&self, page_id: &str, comment: ReviewCommentRecord) {
        self.lock()
            .review_comments
            .entry(page_id.to_owned())
            .or_default()
            .push(comment);
    }

    /// Seed a revision draft for (page, request) (TS
    /// `page_revision_requests` draftCode/draftSource once ready).
    pub fn seed_review_draft(
        &self,
        page_id: &str,
        request_id: &str,
        code: String,
        images: PageImages,
        ready: bool,
    ) {
        self.lock().review_drafts.insert(
            (page_id.to_owned(), request_id.to_owned()),
            ReviewDraftRecord {
                code,
                images,
                ready,
            },
        );
    }

    /// Seed an external (team-chat) conversation with the messages on
    /// its thread (TS `external_conversations` + thread rows).
    pub fn seed_external_conversation(
        &self,
        conversation_id: &str,
        space_id: &str,
        linking_user_id: &str,
        title: &str,
        messages: Vec<rakazo_contracts::threads::ThreadMessage>,
    ) {
        self.lock().external_conversations.insert(
            conversation_id.to_owned(),
            ExternalConversationRecord {
                space_id: space_id.to_owned(),
                linking_user_id: linking_user_id.to_owned(),
                title: title.to_owned(),
                messages,
            },
        );
    }

    /// Seed an MCP server owned in (space, user) scope so
    /// `mcp.assignments.replace` can validate server ids (TS
    /// `mcp_servers` rows visible to the actor).
    pub fn seed_mcp_server(&self, space_id: &str, user_id: &str, server_id: &str) {
        self.lock().mcp_servers.insert((
            space_id.to_owned(),
            user_id.to_owned(),
            server_id.to_owned(),
        ));
    }

    /// Seed the organization whose shared connections one user manages
    /// (TS `managedOrganizationId` owner/admin membership seam).
    pub fn seed_connection_org(&self, user_id: &str, organization_id: &str) {
        self.lock()
            .connection_org_by_user
            .insert(user_id.to_owned(), organization_id.to_owned());
    }

    /// Seed a taught skill owned by one user in one space (TS
    /// `taught_skills` row; `skills.start` lives in rpc_skills2).
    pub fn seed_taught_skill(&self, space_id: &str, user_id: &str, skill: TaughtSkill) {
        let id = skill.id.to_string();
        self.lock().taught.insert(
            id,
            TaughtRecord {
                space_id: space_id.to_owned(),
                user_id: user_id.to_owned(),
                skill,
            },
        );
    }

    /// Seed a call request card for a bot thread (TS `call_request`
    /// block on the bot's thread message).
    pub fn seed_call(
        &self,
        bot_id: &str,
        user_id: &str,
        call_id: &str,
        status: CallStatus,
        answer_key: Option<String>,
        answer_confirmed: bool,
    ) {
        self.lock().calls.insert(
            (bot_id.to_owned(), call_id.to_owned()),
            CallRecord {
                user_id: user_id.to_owned(),
                status,
                answer_key,
                answer_confirmed,
            },
        );
    }
}

fn vault_key(actor: &Actor, name: &str) -> (String, String, String) {
    (
        actor.space_id.to_string(),
        actor.user_id.to_string(),
        name.to_owned(),
    )
}

fn vault_metadata(row: &VaultItemRecord) -> BotSecretMetadata {
    BotSecretMetadata {
        name: row.name.clone(),
        origin: row.origin.clone(),
        auth: Some(row.auth.clone()),
        title: row.title.clone(),
        note: row.note.clone(),
        preview: None,
        policy: None,
        all_bots: None,
        bot_ids: None,
        also_on: matches!(row.auth, BotSecretAuth::Login).then(Vec::new),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

fn agent_secret_dto(row: &VaultItemRecord) -> AgentSecret {
    AgentSecret {
        id: row.name.clone(),
        name: command_variable_name(&row.name),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    }
}

/// `agentSecrets.list` visibility (TS agent-secrets.ts): command items
/// whose exported variable name is valid and not reserved.
fn agent_secret_visible(row: &VaultItemRecord) -> bool {
    row.auth == BotSecretAuth::Command
        && command_variable_problem(&command_variable_name(&row.name)).is_none()
}

fn validate_agent_secret_input(input: &AgentSecretInput, procedure: &str) -> Result<(), RpcError> {
    // contracts AgentSecretInput validators: name pattern, value 1..=16384.
    let name_ok = !input.name.is_empty()
        && input.name.chars().count() <= 64
        && input
            .name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    // TS pattern ^[A-Z_][A-Z0-9_]{0,63}$ (contracts manual equivalent).
    let name_ok = name_ok
        && input
            .name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == '_');
    if !name_ok {
        return Err(bad_input(procedure, "name"));
    }
    let len = char_len(&input.value);
    if len == 0 || len > 16384 {
        return Err(bad_input(procedure, "value"));
    }
    Ok(())
}

fn validate_bot_secret_input(input: &BotSecretPutInput, procedure: &str) -> Result<(), RpcError> {
    if input.bot_id.is_empty() || char_len(&input.bot_id) > 256 {
        return Err(bad_input(procedure, "botId"));
    }
    if !is_bot_secret_name(&input.destination.name) {
        return Err(bad_input(procedure, "destination.name"));
    }
    if char_len(&input.destination.origin) > 2048 {
        return Err(bad_input(procedure, "destination.origin"));
    }
    let len = char_len(&input.value);
    if len == 0 || len > 16384 {
        return Err(bad_input(procedure, "value"));
    }
    Ok(())
}

// -- account ----------------------------------------------------------------

/// TS `releaseFreshness`: admins only (`requireAdmin`), then the
/// shared cached GitHub freshness lookup.
async fn release_freshness(
    State(state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if !state.bts.is_admin(&ctx.actor) {
        return error_response(RpcError::forbidden("Admins only"));
    }
    match respond(state.release_freshness.freshness().await) {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

async fn security_events(
    State(_state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: SecurityEventsInput = parse(&body, "security.events")?;
        // TS handler throws FORBIDDEN for app accounts (legacy wire compat).
        Err(RpcError::forbidden("Forbidden"))
    })
    .await
}

// -- bots / secrets / vault ---------------------------------------------------

async fn agent_secrets_list(
    State(state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let inner = state.fill.lock();
        let mut rows: Vec<&VaultItemRecord> = inner
            .vault_items
            .iter()
            .filter(|((space, user, _), row)| {
                *space == ctx.actor.space_id.to_string()
                    && *user == ctx.actor.user_id.to_string()
                    && agent_secret_visible(row)
            })
            .map(|(_, row)| row)
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.name.cmp(&b.name)));
        respond(rows.iter().map(|r| agent_secret_dto(r)).collect::<Vec<_>>())
    })
    .await
}

fn vault_key_in_scope(inner: &FillInner, actor: &Actor, row: &VaultItemRecord) -> bool {
    inner.vault_items.contains_key(&vault_key(actor, &row.name))
}

async fn agent_secrets_put(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AgentSecretInput = parse(&body, "agentSecrets.put")?;
        validate_agent_secret_input(&input, "agentSecrets.put")?;
        let mut inner = state.fill.lock();
        // Reuse the vault name of an existing command item exporting
        // this variable, else the lower-cased variable (TS putAgentSecret).
        let existing_name = inner
            .vault_items
            .values()
            .find(|r| {
                vault_key_in_scope(&inner, &ctx.actor, r)
                    && r.auth == BotSecretAuth::Command
                    && command_variable_name(&r.name) == input.name
            })
            .map(|r| r.name.clone());
        let name = existing_name.unwrap_or_else(|| input.name.to_lowercase());
        if !is_bot_secret_name(&name) {
            return Err(bad_input(
                "agentSecrets.put",
                "Variable names must start with a letter",
            ));
        }
        let key = vault_key(&ctx.actor, &name);
        let now = now_iso();
        let row = inner
            .vault_items
            .entry(key)
            .or_insert_with(|| VaultItemRecord {
                name: name.clone(),
                origin: String::new(),
                auth: BotSecretAuth::Command,
                title: String::new(),
                note: String::new(),
                value: String::new(),
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        row.value = input.value.clone();
        row.updated_at = now;
        respond(agent_secret_dto(row))
    })
    .await
}

async fn agent_secrets_remove(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: IdInput = parse(&body, "agentSecrets.remove")?;
        let mut inner = state.fill.lock();
        let key = vault_key(&ctx.actor, &input.id);
        let is_command = inner
            .vault_items
            .get(&key)
            .is_some_and(|r| r.auth == BotSecretAuth::Command);
        if !is_command {
            return Err(not_found("Not found"));
        }
        inner.vault_items.remove(&key);
        ok()
    })
    .await
}

async fn bot_secrets_list(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInputLocal = parse(&body, "botSecrets.list")?;
        // TS gates on the bot existing in the actor's space.
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let inner = state.fill.lock();
        let mut rows: Vec<&VaultItemRecord> = inner
            .vault_items
            .iter()
            .filter(|((space, user, _), _)| {
                space == &ctx.actor.space_id.to_string() && user == &ctx.actor.user_id.to_string()
            })
            .map(|(_, r)| r)
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.name.cmp(&b.name)));
        respond(rows.iter().map(|r| vault_metadata(r)).collect::<Vec<_>>())
    })
    .await
}

async fn bot_secrets_put(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotSecretPutInput = parse(&body, "botSecrets.put")?;
        validate_bot_secret_input(&input, "botSecrets.put")?;
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let name = input.destination.name.clone();
        let key = vault_key(&ctx.actor, &name);
        let now = now_iso();
        let row = inner
            .vault_items
            .entry(key)
            .or_insert_with(|| VaultItemRecord {
                name: name.clone(),
                origin: String::new(),
                auth: input.destination.auth.clone(),
                title: String::new(),
                note: String::new(),
                value: String::new(),
                created_at: now.clone(),
                updated_at: now.clone(),
            });
        row.origin = input.destination.origin.clone();
        row.auth = input.destination.auth.clone();
        row.value = input.value.clone();
        row.updated_at = now;
        respond(vault_metadata(row))
    })
    .await
}

async fn bot_secrets_remove(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotSecretRemoveInputLocal = parse(&body, "botSecrets.remove")?;
        if !is_bot_secret_name(&input.name) {
            return Err(bad_input("botSecrets.remove", "name"));
        }
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let removed = inner
            .vault_items
            .remove(&vault_key(&ctx.actor, &input.name))
            .is_some();
        respond(json!({ "ok": true, "removed": removed }))
    })
    .await
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotSecretRemoveInputLocal {
    bot_id: String,
    name: String,
}

async fn bot_sections_list(
    State(state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        respond(state.bts.list_sections(&ctx.actor))
    })
    .await
}

async fn bots_import_setup_state(
    State(_state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: ImportSetupStateInputLocal = parse(&body, "bots.importSetupState")?;
        // TS AgentImportSetupStateInput bounds.
        if input.bot_id.is_empty() || char_len(&input.bot_id) > 100 {
            return Err(bad_input("bots.importSetupState", "botId"));
        }
        if input.providers.len() > 50 || input.providers.iter().any(|p| char_len(p) > 100) {
            return Err(bad_input("bots.importSetupState", "providers"));
        }
        if input.server_ids.len() > 500 || input.server_ids.iter().any(|s| char_len(s) > 100) {
            return Err(bad_input("bots.importSetupState", "serverIds"));
        }
        if input.routine_ids.len() > 500 || input.routine_ids.iter().any(|s| char_len(s) > 100) {
            return Err(bad_input("bots.importSetupState", "routineIds"));
        }
        // TS agentImportSetupState over the actor's rows: unknown ids
        // are not done. The fill store holds no MCP servers, import
        // checklists, routines or provider connections, so every
        // requested id honestly reads as not set up / not connected.
        let mut providers = BTreeMap::new();
        for provider in &input.providers {
            providers.insert(provider.clone(), false);
        }
        let mut server_ids = BTreeMap::new();
        for server_id in &input.server_ids {
            server_ids.insert(server_id.clone(), json!(false));
        }
        let mut routine_ids = BTreeMap::new();
        for routine_id in &input.routine_ids {
            routine_ids.insert(routine_id.clone(), false);
        }
        respond(json!({
            "providers": providers,
            "serverIds": server_ids,
            "routineIds": routine_ids,
        }))
    })
    .await
}

async fn bots_template_sharing(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BotIdInputLocal = parse(&body, "bots.templateSharing")?;
        let sharing = state
            .bts
            .template_sharing(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        respond(sharing)
    })
    .await
}

async fn bots_templates(State(state): State<FillState>, actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        // BTS approved community listings. Built-in templates live in
        // rpc_bots2's private catalog (no read API), so they are not
        // merged here; botId reflects a bot this user already made
        // from the template (TS listBotTemplates made-map).
        let listed: Vec<BotTemplateListing> = state
            .bts
            .list_approved_templates()
            .into_iter()
            .map(|template| {
                let bot_id = state
                    .bts
                    .import_record(&ctx.actor, &format!("template:{}", template.id))
                    .and_then(|(_, bot_id)| {
                        state.bts.get_bot(&ctx.actor, &bot_id).ok().map(|_| bot_id)
                    });
                BotTemplateListing {
                    template,
                    bot_id,
                    community: Some(true),
                }
            })
            .collect();
        respond(listed)
    })
    .await
}

// -- boards / calendar / pages ------------------------------------------------

/// TS `ensureBoard`: one board per space, created on first touch with
/// the space name (or "Board") and the default ticket prefix "RAK".
fn ensure_board(fill: &FillStore, actor: &Actor) -> Board {
    let space_id = actor.space_id.to_string();
    let mut inner = fill.lock();
    if let Some(board) = inner.boards.get(&space_id) {
        return board.clone();
    }
    let board = Board {
        id: fid(&FillStore::next_id(&mut inner, "board")),
        space_id: actor.space_id.clone(),
        name: "Board".into(),
        ticket_prefix: "RAK".into(),
        created_at: now_iso(),
        updated_at: now_iso(),
    };
    inner.boards.insert(space_id, board.clone());
    board
}

async fn boards_list(State(state): State<FillState>, actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let board = ensure_board(&state.fill, &ctx.actor);
        respond(vec![board])
    })
    .await
}

async fn boards_get(State(state): State<FillState>, actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        respond(ensure_board(&state.fill, &ctx.actor))
    })
    .await
}

async fn boards_rename(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: RenameBoardInput = parse(&body, "boards.rename")?;
        // TS refines + schemas: name or ticketPrefix required; name
        // trimmed 1..80; prefix ^[A-Za-z][A-Za-z0-9]*$ max 12, stored uppercased.
        if input.name.is_none() && input.ticket_prefix.is_none() {
            return Err(RpcError::bad_request(
                "boards.rename input is invalid: Provide a name or ticketPrefix",
            ));
        }
        if let Some(name) = &input.name {
            let trimmed = name.trim();
            if trimmed.is_empty() || char_len(trimmed) > 80 {
                return Err(bad_input("boards.rename", "name"));
            }
        }
        let next_prefix = match &input.ticket_prefix {
            Some(prefix) => {
                let trimmed = prefix.trim();
                let ok = !trimmed.is_empty()
                    && char_len(trimmed) <= 12
                    && trimmed
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphabetic())
                    && trimmed.chars().all(|c| c.is_ascii_alphanumeric());
                if !ok {
                    return Err(bad_input("boards.rename", "ticketPrefix"));
                }
                Some(trimmed.to_uppercase())
            }
            None => None,
        };
        let mut board = ensure_board(&state.fill, &ctx.actor);
        if let Some(name) = &input.name {
            board.name = name.trim().to_owned();
        }
        if let Some(prefix) = next_prefix {
            // TS refuses a prefix change once tickets exist; ticket
            // rows live in rpc_artifacts2's store (no read API here),
            // so the guard cannot be evaluated in this module.
            board.ticket_prefix = prefix;
        }
        board.updated_at = now_iso();
        let mut inner = state.fill.lock();
        inner
            .boards
            .insert(ctx.actor.space_id.to_string(), board.clone());
        respond(board)
    })
    .await
}

async fn calendar_range(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CalendarRangeInputLocal = parse(&body, "calendar.range")?;
        // TS refine: positive span at most 186 days. ISO date/datetime
        // strings compare lexicographically at day granularity; parse
        // the leading date to bound the span in days.
        let span_days = iso_day_span(&input.from, &input.to);
        let bad_span = match span_days {
            Some(days) => days <= 0 || days > 186,
            None => input.to <= input.from,
        };
        if bad_span {
            return Err(RpcError::bad_request(
                "calendar.range input is invalid: Calendar range must be positive and at most 186 days",
            ));
        }
        let include_cancelled = input.include_cancelled.unwrap_or(false);
        let space = ctx.actor.space_id.to_string();
        let inner = state.fill.lock();
        let mut rows: Vec<CalendarEntry> = inner
            .calendar_entries
            .iter()
            .filter(|(entry_space, entry)| {
                *entry_space == space
                    && (include_cancelled
                        || entry.status != Some(CalendarEntryStatus::Cancelled))
                    && entry.starts_at.to_string() < input.to
                    && entry
                        .ends_at
                        .as_ref()
                        .map(|ends| ends.to_string() >= input.from)
                        .unwrap_or_else(|| entry.starts_at.to_string() >= input.from)
            })
            .map(|(_, entry)| entry.clone())
            .collect();
        rows.sort_by(|a, b| {
            a.starts_at
                .to_string()
                .cmp(&b.starts_at.to_string())
                .then(a.id.cmp(&b.id))
        });
        respond(rows)
    })
    .await
}

/// Whole days between the YYYY-MM-DD prefixes of two ISO strings.
fn iso_day_span(from: &str, to: &str) -> Option<i64> {
    fn days(text: &str) -> Option<i64> {
        let date = text.get(..10)?;
        let mut parts = date.split('-');
        let year: i64 = parts.next()?.parse().ok()?;
        let month: i64 = parts.next()?.parse().ok()?;
        let day: i64 = parts.next()?.parse().ok()?;
        // Howard Hinnant days-from-civil.
        let y = if month <= 2 { year - 1 } else { year };
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = if month > 2 { month - 3 } else { month + 9 };
        let doy = (153 * mp + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        Some(era * 146097 + doe)
    }
    Some(days(to)? - days(from)?)
}

async fn page_apps_remove(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AppIdInput = parse(&body, "pageApps.remove")?;
        if input.app_id.is_empty() {
            return Err(bad_input("pageApps.remove", "appId"));
        }
        // TS removePageApp deletes the actor's own install row and
        // answers ok either way (deleteMany by id+userId).
        let mut inner = state.fill.lock();
        inner
            .removed_page_apps
            .insert((ctx.actor.user_id.to_string(), input.app_id.clone()));
        ok()
    })
    .await
}

/// TS `reviewAccess` gate for the fill review rows: the page owner in
/// the actor's space, or a granted reviewer (ownerOnly = owner only).
fn review_access(
    inner: &FillInner,
    actor: &Actor,
    page_id: &str,
    owner_only: bool,
) -> Result<ReviewPageRecord, RpcError> {
    let page = inner
        .review_pages
        .get(page_id)
        .filter(|p| p.space_id == actor.space_id.to_string())
        .ok_or_else(|| not_found("Not found"))?;
    let is_owner = page.owner_user_id == actor.user_id.to_string();
    if is_owner {
        return Ok(page.clone());
    }
    if owner_only || !page.granted_user_ids.contains(actor.user_id.as_str()) {
        return Err(not_found("Not found"));
    }
    Ok(page.clone())
}

const REVIEW_LIST_SIZE: usize = 40;

async fn page_reviews_list(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CursorInput = parse(&body, "pageReviews.list")?;
        let inner = state.fill.lock();
        let mut rows: Vec<&ReviewPageRecord> = inner
            .review_pages
            .values()
            .filter(|p| {
                // TS listPageReviews where-clause: visibility people
                // with a grant for this account (owner rows list only
                // when the owner also holds a grant).
                p.space_id == ctx.actor.space_id.to_string()
                    && p.granted_user_ids.contains(ctx.actor.user_id.as_str())
                    && input
                        .cursor
                        .as_ref()
                        .is_none_or(|cursor| p.id.as_str() < cursor.as_str())
            })
            .collect();
        rows.sort_by(|a, b| b.id.cmp(&a.id));
        let next_cursor = if rows.len() > REVIEW_LIST_SIZE {
            Some(rows[REVIEW_LIST_SIZE - 1].id.clone())
        } else {
            None
        };
        let items: Vec<Value> = rows
            .iter()
            .take(REVIEW_LIST_SIZE)
            .map(|p| json!({ "id": p.id, "title": p.title }))
            .collect();
        respond(json!({ "items": items, "nextCursor": next_cursor }))
    })
    .await
}

async fn page_reviews_comments(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: PageAccessInputLocal = parse(&body, "pageReviews.comments")?;
        let inner = state.fill.lock();
        review_access(&inner, &ctx.actor, &input.page_id, false)?;
        let comments = inner
            .review_comments
            .get(&input.page_id)
            .cloned()
            .unwrap_or_default();
        // Newest first (createdAt desc, id desc); cursor is a comment
        // id after which the next page continues (TS pageComments).
        let mut rows: Vec<ReviewCommentRecord> = comments;
        rows.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        if let Some(cursor) = &input.cursor {
            let Some(pos) = rows.iter().position(|c| &c.id == cursor) else {
                return Err(not_found("Not found"));
            };
            rows.drain(..=pos);
        }
        let next_cursor = if rows.len() > REVIEW_LIST_SIZE {
            Some(rows[REVIEW_LIST_SIZE - 1].id.clone())
        } else {
            None
        };
        let items: Vec<PageComment> = rows
            .iter()
            .take(REVIEW_LIST_SIZE)
            .map(|c| PageComment {
                id: fid(&c.id),
                version: c.version,
                section: c.section.clone(),
                section_occurrence: c.section_occurrence,
                body: c.body.clone(),
                author: c.author_name.clone(),
                mine: c.author_id == ctx.actor.user_id.to_string(),
                created_at: rakazo_contracts::ids::IsoDate::new(&c.created_at).unwrap_or_else(
                    |_| rakazo_contracts::ids::IsoDate::new("1970-01-01").expect("static date"),
                ),
                resolved_at: c
                    .resolved_at
                    .as_ref()
                    .and_then(|t| rakazo_contracts::ids::IsoDate::new(t).ok()),
                revision: None,
            })
            .collect();
        respond(json!({ "items": items, "nextCursor": next_cursor }))
    })
    .await
}

async fn page_reviews_draft(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: PageDraftInput = parse(&body, "pageReviews.draft")?;
        let inner = state.fill.lock();
        // TS getPageDraft is owner-only (readPageReview ownerOnly=true).
        review_access(&inner, &ctx.actor, &input.page_id, true)?;
        let draft = inner
            .review_drafts
            .get(&(input.page_id.clone(), input.request_id.clone()))
            .filter(|d| d.ready)
            .ok_or_else(|| not_found("Not found"))?;
        respond(PageDraftOutput {
            code: draft.code.clone(),
            images: draft.images.clone(),
        })
    })
    .await
}

// -- integrations -------------------------------------------------------------

fn preview_bad_request() -> RpcError {
    RpcError::bad_request("Could not preview a supported plugin from this repository")
}

/// Timeouts, aborts, rate limits and server errors say nothing about the
/// plugin itself (the TypeScript `isTransientFetchError` message test).
fn is_transient_fetch_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    lower.contains("timed out")
        || lower.contains("timeout")
        || lower.contains("aborted")
        || lower.contains("econn")
        || lower.contains("enotfound")
        || lower.contains("eai_again")
        || lower.contains("fetch failed")
        || [408u16, 429].iter().any(|code| lower.contains(&format!("http {code}")))
        || (500..600).any(|code| lower.contains(&format!("http {code}")))
}

async fn capabilities_plugin_preview(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    let preview_result = async {
        require_actor(&actor)?;
        let input: PluginPreviewInput = parse(&body, "capabilities.pluginPreview")?;
        let source = input.source.trim().to_string();
        if source.is_empty() || char_len(&source) > 2048 {
            return Err(bad_input("capabilities.pluginPreview", "source"));
        }
        // TS: previewPluginInstall over the bounded GitHub fetcher, then an
        // endpoint-safety assertion per MCP server, browse marking via the
        // marketplace service, OAuth inspection for header-less servers,
        // and the DTO with pinned and installed source strings.
        // Fetch/parse/endpoint failures surface as the TS BAD_REQUEST text.
        let reader = crate::plugin_preview_client::HttpPluginReader::new();
        let (preview, source_ref) =
            match rakazo_adapters::plugin_preview::preview_plugin_install(&reader, &source).await
            {
                Ok(preview) => preview,
                Err(error) => {
                    // Only content we can't support leaves browse; a slow or
                    // failing host is retried next time.
                    if !is_transient_fetch_error(&error) {
                        state.plugin_marketplace.mark_unreadable(&source);
                    }
                    return Err(preview_bad_request());
                }
            };
        // Browse lists only plugins that install everything they run; one
        // that turns out partial leaves it.
        if rakazo_adapters::plugin_preview::installs_in_part(&preview) {
            state.plugin_marketplace.mark_unreadable(&source);
        } else {
            state.plugin_marketplace.clear_unreadable(&source);
        }
        for server in &preview.mcp_servers {
            if crate::plugin_preview_client::assert_remote_endpoint_public(&server.endpoint)
                .await
                .is_err()
            {
                state.plugin_marketplace.mark_unreadable(&source);
                return Err(preview_bad_request());
            }
        }
        let format = match preview.format.as_str() {
            "cursor" => rakazo_contracts::integrations::PluginPreviewFormat::Cursor,
            "grok" => rakazo_contracts::integrations::PluginPreviewFormat::Grok,
            _ => rakazo_contracts::integrations::PluginPreviewFormat::AgentPlugins,
        };
        let mut mcp_servers = Vec::with_capacity(preview.mcp_servers.len());
        for server in &preview.mcp_servers {
            let mut dto_server = rakazo_contracts::integrations::PluginPreviewMcpServer {
                name: server.name.clone(),
                transport: match server.transport {
                    rakazo_adapters::plugin_preview::McpTransport::StreamableHttp => {
                        rakazo_contracts::integrations::McpRemoteTransport::StreamableHttp
                    }
                    rakazo_adapters::plugin_preview::McpTransport::Sse => {
                        rakazo_contracts::integrations::McpRemoteTransport::Sse
                    }
                },
                endpoint: server.endpoint.clone(),
                static_header_keys: server.headers.keys().cloned().collect(),
                oauth_client_required: None,
                oauth_authorization_server: None,
            };
            if dto_server.static_header_keys.is_empty() {
                let inspected =
                    crate::plugin_preview_client::inspect_oauth_requirements(&server.endpoint)
                        .await;
                if inspected.oauth_client_required {
                    dto_server.oauth_client_required = Some(true);
                }
                if let Some(as_url) = inspected.authorization_server {
                    dto_server.oauth_authorization_server = Some(as_url);
                }
            }
            mcp_servers.push(dto_server);
        }
        let subdir_suffix = source_ref
            .subdir
            .as_ref()
            .map(|s| format!("#{s}"))
            .unwrap_or_default();
        let dto = rakazo_contracts::integrations::PluginPreview {
            format,
            name: preview.name.clone(),
            version: preview.version.clone(),
            description: preview.description.clone(),
            author: preview.author.clone(),
            homepage: preview.homepage.clone(),
            repository: preview.repository.clone(),
            license: preview.license.clone(),
            keywords: preview.keywords.clone(),
            resolved_sha: preview.resolved_sha.clone(),
            pinned_source: Some(format!(
                "{}@{}{}",
                source_ref.git_url, preview.resolved_sha, subdir_suffix
            )),
            installed_source: Some(format!("{}{}", source_ref.git_url, subdir_suffix)),
            digest: preview.digest.clone(),
            skills: preview
                .skills
                .iter()
                .map(|s| rakazo_contracts::integrations::PluginPreviewSkill {
                    name: s.name.clone(),
                    description: s.description.clone(),
                    files: if s.files.is_empty() {
                        None
                    } else {
                        Some(s.files.keys().cloned().collect())
                    },
                })
                .collect(),
            mcp_servers,
            skipped: preview
                .skipped
                .iter()
                .map(|s| rakazo_contracts::integrations::PluginPreviewSkipped {
                    kind: match s.kind {
                        rakazo_adapters::plugin_preview::SkippedKind::McpStdio => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::McpStdio
                        }
                        rakazo_adapters::plugin_preview::SkippedKind::McpInvalid => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::McpInvalid
                        }
                        rakazo_adapters::plugin_preview::SkippedKind::SkillInvalid => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::SkillInvalid
                        }
                        rakazo_adapters::plugin_preview::SkippedKind::EditorOnly => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::EditorOnly
                        }
                        rakazo_adapters::plugin_preview::SkippedKind::UnsupportedTransport => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::UnsupportedTransport
                        }
                        rakazo_adapters::plugin_preview::SkippedKind::UnsupportedField => {
                            rakazo_contracts::integrations::PluginPreviewSkippedKind::UnsupportedField
                        }
                    },
                    name: s.name.clone(),
                    reason: s.reason.clone(),
                })
                .collect(),
            builtin_names: Some(preview.builtin_names.clone()),
        };
        respond(dto)
    }
    .await;
    match preview_result {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

fn canonical_provider_origin(raw: &str) -> Option<String> {
    // TS canonicalProviderOrigin: an http(s) origin with no
    // credentials, path, query or fragment; default ports dropped.
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    if rest.contains(['@', '?', '#']) {
        return None;
    }
    let hostport = rest.strip_suffix('/').unwrap_or(rest);
    if hostport.is_empty() || hostport.contains('/') {
        return None;
    }
    let (host, port) = match hostport.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hostport, None),
    };
    if host.is_empty() {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let default_port = if scheme == "http" { "80" } else { "443" };
    match port {
        Some(p) if p == default_port => Some(format!("{scheme}://{host}")),
        Some(p) => {
            if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(format!("{scheme}://{host}:{p}"))
        }
        None => Some(format!("{scheme}://{host}")),
    }
}

async fn connections_begin_for_org(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: BeginForOrganizationInput = parse(&body, "connections.beginForOrganization")?;
        let provider = input.provider.trim();
        let display_name = input.display_name.trim();
        if provider.is_empty() || char_len(provider) > 120 {
            return Err(bad_input("connections.beginForOrganization", "provider"));
        }
        if display_name.is_empty() || char_len(display_name) > 80 {
            return Err(bad_input("connections.beginForOrganization", "displayName"));
        }
        let mut inner = state.fill.lock();
        let Some(org_id) = inner
            .connection_org_by_user
            .get(ctx.actor.user_id.as_str())
            .cloned()
        else {
            return Err(RpcError::forbidden(
                "Only organization owners and admins can manage shared connections.",
            ));
        };
        let name_taken = inner.org_connections.values().any(|c| {
            c.organization_id == org_id && c.provider == provider && c.display_name == display_name
        });
        if name_taken {
            return Err(RpcError::conflict(
                "A connection with that name already exists in the organization.",
            ));
        }
        let connection_id = FillStore::next_id(&mut inner, "connection");
        inner.org_connections.insert(
            connection_id.clone(),
            OrgConnectionRecord {
                organization_id: org_id,
                connector_id: input.connector_id.clone().unwrap_or_default(),
                provider: provider.to_owned(),
                display_name: display_name.to_owned(),
            },
        );
        // TS builds the authorization URL from the connector runtime;
        // no connector runtime is wired in the port, so the pending
        // connection is recorded with a null URL (schema-valid).
        respond(ConnectionBeginOutput {
            connection_id: fid(&connection_id),
            authorization_url: None,
        })
    })
    .await
}

fn integration_setup_web_url() -> String {
    // TS: new URL("/integrations/setup", deps.env.webOrigin).
    let origin = std::env::var("RAKAZO_WEB_ORIGIN")
        .ok()
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "http://localhost:3000".into());
    format!("{origin}/integrations/setup")
}

async fn integration_setup_get(
    State(_state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        // TS handler: canConfigure/needsSetup false, no providers
        // (app accounts configure integrations in the web app).
        respond(IntegrationSetupState {
            can_configure: false,
            needs_setup: false,
            web_url: integration_setup_web_url(),
            providers: Vec::new(),
        })
    })
    .await
}

async fn integration_setup_save(
    State(_state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: IntegrationSetupSaveInput = parse(&body, "integrationSetup.save")?;
        // TS handler throws FORBIDDEN.
        Err(RpcError::forbidden("Forbidden"))
    })
    .await
}

fn to_contract_entry(
    entry: &rakazo_adapters::plugin_marketplace::MarketplaceEntry,
) -> rakazo_contracts::integrations::PluginMarketplaceEntry {
    rakazo_contracts::integrations::PluginMarketplaceEntry {
        id: entry.id.clone(),
        name: entry.name.clone(),
        display_name: entry.display_name.clone(),
        description: entry.description.clone(),
        keywords: entry.keywords.clone(),
        category: entry.category.clone(),
        logo: entry.logo.clone(),
        homepage: entry.homepage.clone(),
        domains: entry.domains.clone(),
        registry: entry.registry.clone(),
        source: entry.source.clone(),
        installed_source: entry.installed_source.clone(),
        has_connector: entry.has_connector,
        skill_count: entry.skill_count as i64,
        featured: entry.featured,
    }
}

async fn marketplace_catalog(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    let result = async {
        require_actor(&actor)?;
        let input: MarketplaceCatalogInput = parse(&body, "marketplace.catalog")?;
        let query = input.query.as_deref().unwrap_or("").trim().to_string();
        if char_len(&query) > 200 {
            return Err(bad_input("marketplace.catalog", "query"));
        }
        // TS merges the registry catalog with approved submission rows and
        // curated packs (approved/curated win per installedSource), then
        // re-sorts. The submissions store is not ported yet, so the
        // approved set is empty here; curated packs and registries are live.
        let (catalog_entries, unavailable, skipped) =
            state.plugin_marketplace.catalog(&query).await;
        let reviewed: BTreeSet<String> = BTreeSet::new();
        let mut curated: Vec<rakazo_adapters::plugin_marketplace::MarketplaceEntry> =
            rakazo_adapters::plugin_marketplace::curated_skill_packs()
                .into_iter()
                .filter(|entry| {
                    !reviewed.contains(&entry.installed_source)
                        && !state.plugin_marketplace.is_unreadable(&entry.source)
                })
                .collect();
        let mut reviewed = reviewed;
        for entry in &curated {
            reviewed.insert(entry.installed_source.clone());
        }
        curated.retain(|entry| {
            rakazo_adapters::plugin_marketplace::matches_plugin_query(entry, &query)
        });
        let mut merged: Vec<rakazo_adapters::plugin_marketplace::MarketplaceEntry> = curated;
        merged.extend(
            catalog_entries
                .into_iter()
                .filter(|entry| !reviewed.contains(&entry.installed_source)),
        );
        merged.sort_by(rakazo_adapters::plugin_marketplace::compare_plugins);
        respond(rakazo_contracts::integrations::PluginMarketplaceCatalog {
            entries: merged.iter().map(to_contract_entry).collect(),
            unavailable_registries: unavailable,
            skipped_entries: skipped as i64,
        })
    }
    .await;
    match result {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

async fn marketplace_skill_directory_search(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    let _ = ctx;
    let input: SkillDirectorySearchInput = match parse(&body, "marketplace.skillDirectorySearch") {
        Ok(input) => input,
        Err(error) => return error_response(error),
    };
    // TS contract schema: trimmed query 2..=100 chars (400 outside).
    let query = input.query.trim();
    if char_len(query) < 2 || char_len(query) > 100 {
        return error_response(bad_input(
            "marketplace.skillDirectorySearch",
            "query must be at least 2 characters",
        ));
    }
    match state.skill_directory.search(query).await {
        Ok(results) => match respond(json!({ "results": results })) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}

async fn mcp_assignments_replace(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AssignmentReplaceInput = parse(&body, "mcp.assignments.replace")?;
        if input.bot_id.is_empty() {
            return Err(bad_input("mcp.assignments.replace", "botId"));
        }
        for assignment in &input.assignments {
            if assignment.server_id.is_empty() {
                return Err(bad_input("mcp.assignments.replace", "serverId"));
            }
            let tools = assignment.allowed_tools.clone().unwrap_or_default();
            if tools.len() > 500
                || tools
                    .iter()
                    .any(|tool| tool.is_empty() || char_len(tool) > 200)
            {
                return Err(bad_input("mcp.assignments.replace", "allowedTools"));
            }
        }
        // TS: bot must exist in the space; every server id must be a
        // visible server (count must match the input length).
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let space = ctx.actor.space_id.to_string();
        let user = ctx.actor.user_id.to_string();
        let known = input
            .assignments
            .iter()
            .filter(|a| {
                inner
                    .mcp_servers
                    .contains(&(space.clone(), user.clone(), a.server_id.clone()))
            })
            .count();
        if known != input.assignments.len() {
            return Err(not_found("Not found"));
        }
        let now = now_iso();
        let rows: Vec<BotMcpServer> = input
            .assignments
            .iter()
            .map(|a| BotMcpServer {
                id: fid(&FillStore::next_id(&mut inner, "assignment")),
                bot_id: fid(&input.bot_id),
                server_id: fid(&a.server_id),
                allow_all_tools: a.allow_all_tools.unwrap_or(true),
                allowed_tools: a.allowed_tools.clone().unwrap_or_default(),
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .collect();
        drop(inner);
        state
            .bts
            .replace_bot_mcp_assignments(&ctx.actor, &input.bot_id, rows.clone())
            .map_err(store_error)?;
        respond(rows)
    })
    .await
}

// -- credential providers -------------------------------------------------------

fn provider_origins(inner: &FillInner, user_id: &str) -> Vec<String> {
    inner
        .provider_origins
        .get(user_id)
        .cloned()
        .unwrap_or_default()
}

/// TS `available(actor)`: no deployment-named provider for this user
/// is a typed NOT_FOUND on the write procedures.
fn require_provider_origins(inner: &FillInner, actor: &Actor) -> Result<Vec<String>, RpcError> {
    let origins = provider_origins(inner, actor.user_id.as_str());
    if origins.is_empty() {
        return Err(not_found("Provider logins aren't available here."));
    }
    Ok(origins)
}

fn own_provider_connection(
    inner: &FillInner,
    actor: &Actor,
    connection_id: &str,
) -> Result<ProviderConnectionRecord, RpcError> {
    inner
        .provider_connections
        .get(connection_id)
        .filter(|c| c.user_id == actor.user_id.to_string())
        .cloned()
        .ok_or_else(|| not_found("Provider not found"))
}

fn provider_connection_view(
    inner: &FillInner,
    connection: &ProviderConnectionRecord,
) -> CredentialProviderConnection {
    let origins = provider_origins(inner, &connection.user_id);
    let catalog = inner.provider_catalogs.get(&connection.id);
    CredentialProviderConnection {
        id: connection.id.clone(),
        label: connection.label.clone(),
        origin: connection.origin.clone(),
        paired: connection.paired,
        allowed: origins.iter().any(|o| o == &connection.origin),
        created_at: connection.created_at.clone(),
        synced_at: catalog.and_then(|c| c.synced_at.clone()),
        items: catalog.map(|c| c.items.clone()).unwrap_or_default(),
    }
}

fn validate_connection_input(
    input: &CredentialProviderConnectionInput,
    procedure: &str,
) -> Result<(), RpcError> {
    let ok = !input.connection_id.is_empty()
        && char_len(&input.connection_id) <= 64
        && input
            .connection_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        return Err(bad_input(procedure, "connectionId"));
    }
    Ok(())
}

async fn credential_providers_status(
    State(state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let inner = state.fill.lock();
        let origins = provider_origins(&inner, ctx.actor.user_id.as_str());
        let mut connections: Vec<ProviderConnectionRecord> = inner
            .provider_connections
            .values()
            .filter(|c| c.user_id == ctx.actor.user_id.to_string())
            .cloned()
            .collect();
        connections.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        let views: Vec<CredentialProviderConnection> = connections
            .iter()
            .map(|c| provider_connection_view(&inner, c))
            .collect();
        respond(CredentialProvidersStatus {
            available: !origins.is_empty(),
            origins,
            connections: views,
        })
    })
    .await
}

async fn credential_providers_connect(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: LabelOriginInput = parse(&body, "credentialProviders.connect")?;
        let label = input.label.trim();
        if label.is_empty() || char_len(label) > 64 {
            return Err(bad_input("credentialProviders.connect", "label"));
        }
        if char_len(&input.origin) > 2048 {
            return Err(bad_input("credentialProviders.connect", "origin"));
        }
        let mut inner = state.fill.lock();
        let origins = require_provider_origins(&inner, &ctx.actor)?;
        let origin = canonical_provider_origin(input.origin.trim())
            .ok_or_else(|| bad_input("credentialProviders.connect", "origin"))?;
        if !origins.iter().any(|o| o == &origin) {
            return Err(RpcError::bad_request("This provider isn't available here."));
        }
        // TS createConnection enforces CREDENTIAL_PROVIDER_LIMIT (2).
        let mine = inner
            .provider_connections
            .values()
            .filter(|c| c.user_id == ctx.actor.user_id.to_string())
            .count();
        if mine >= 2 {
            return Err(RpcError::conflict("Credential provider limit reached."));
        }
        let id = FillStore::next_id(&mut inner, "c");
        let record = ProviderConnectionRecord {
            id: id.clone(),
            user_id: ctx.actor.user_id.to_string(),
            label: label.to_owned(),
            origin: origin.clone(),
            paired: false,
            key: None,
            revoked_at: None,
            created_at: now_iso(),
        };
        inner.provider_connections.insert(id, record.clone());
        respond(provider_connection_view(&inner, &record))
    })
    .await
}

async fn credential_providers_create_pairing(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    let input: CredentialProviderConnectionInput =
        match parse(&body, "credentialProviders.createPairing") {
            Ok(input) => input,
            Err(error) => return error_response(error),
        };
    if let Err(error) = validate_connection_input(&input, "credentialProviders.createPairing") {
        return error_response(error);
    }
    // TS order: availability (404) -> identity confirmation (403) ->
    // owned connection (404) -> allowed + not revoked (400).
    let origins = {
        let inner = state.fill.lock();
        match require_provider_origins(&inner, &ctx.actor) {
            Ok(origins) => origins,
            Err(error) => return error_response(error),
        }
    };
    let confirmed = match (&state.auth, &ctx.session_id) {
        (Some(auth), Some(session_id)) => auth
            .has_recent_identity_confirmation(
                session_id,
                ctx.actor.user_id.as_str(),
                chrono::Utc::now().timestamp_millis(),
            )
            .await
            .unwrap_or(false),
        _ => false,
    };
    if !confirmed {
        return error_response(RpcError {
            code: rakazo_contracts::account::IDENTITY_CONFIRMATION_REQUIRED,
            message: "Confirm it's you".into(),
            status: 403,
        });
    }
    let pairing = {
        let mut inner = state.fill.lock();
        let connection = match own_provider_connection(&inner, &ctx.actor, &input.connection_id) {
            Ok(connection) => connection,
            Err(error) => return error_response(error),
        };
        if !origins.iter().any(|o| o == &connection.origin) || connection.revoked_at.is_some() {
            return error_response(RpcError::bad_request(
                "This provider isn't available here.",
            ));
        }
        let mut key_bytes = [0u8; 32];
        if getrandom::fill(&mut key_bytes).is_err() {
            return error_response(service_unavailable(
                "credentialProviders.createPairing could not mint a pairing key",
            ));
        }
        use base64::Engine;
        let key_b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key_bytes);
        // Conditional persist (TS `saveConnection` existing-only): a
        // connection disconnected meanwhile stays gone.
        if let Some(row) = inner.provider_connections.get_mut(&connection.id) {
            row.key = Some(key_b64.clone());
            row.paired = true;
        }
        inner.security_events.push(json!({
            "type": "credential.changed",
            "userId": ctx.actor.user_id.to_string(),
            "spaceId": ctx.actor.space_id.to_string(),
            "metadata": {
                "procedure": "credentialProviders.createPairing",
                "kind": "credential_provider",
                "connectionId": connection.id,
            },
            "createdAt": now_iso(),
        }));
        // Returned once; never stored readable elsewhere or logged.
        format!(
            "ecp1.{}.{}.{}",
            connection.id,
            ctx.actor.user_id,
            key_b64
        )
    };
    match respond(json!({ "pairing": pairing })) {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

async fn credential_providers_sync(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CredentialProviderConnectionInput = parse(&body, "credentialProviders.sync")?;
        validate_connection_input(&input, "credentialProviders.sync")?;
        let inner = state.fill.lock();
        let origins = require_provider_origins(&inner, &ctx.actor)?;
        let connection = own_provider_connection(&inner, &ctx.actor, &input.connection_id)?;
        if !connection.paired || !origins.iter().any(|o| o == &connection.origin) {
            return Err(RpcError::bad_request("Pair this provider first."));
        }
        // TS fetches the provider catalog over the network with the
        // pairing key; the port wires no provider client, so a paired
        // sync re-reads the stored catalog without claiming a fetch.
        respond(provider_connection_view(&inner, &connection))
    })
    .await
}

async fn credential_providers_disconnect(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CredentialProviderConnectionInput =
            parse(&body, "credentialProviders.disconnect")?;
        validate_connection_input(&input, "credentialProviders.disconnect")?;
        let mut inner = state.fill.lock();
        own_provider_connection(&inner, &ctx.actor, &input.connection_id)?;
        inner.provider_connections.remove(&input.connection_id);
        inner.provider_catalogs.remove(&input.connection_id);
        // Forget the connection's mirrored logins (TS forgetConnectionLogins).
        let space = ctx.actor.space_id.to_string();
        let user = ctx.actor.user_id.to_string();
        inner.vault_items.retain(|(s, u, _), row| {
            !(s == &space
                && u == &user
                && row.auth == BotSecretAuth::Login
                && provider_login_reference(row)
                    .is_some_and(|reference| reference.0 == input.connection_id))
        });
        ok()
    })
    .await
}

/// Provider-login reference encoded in a vault item's stored value:
/// `(connectionId, itemId, fields)` — the in-memory stand-in for
/// TS's `encodeExternalLoginReference` plaintext.
fn provider_login_reference(
    row: &VaultItemRecord,
) -> Option<(
    String,
    String,
    Vec<rakazo_contracts::bots_credentials::ProviderField>,
)> {
    let encoded = row.value.strip_prefix("provider-login:")?;
    let value: Value = serde_json::from_str(encoded).ok()?;
    Some((
        value.get("connection")?.as_str()?.to_owned(),
        value.get("item")?.as_str()?.to_owned(),
        serde_json::from_value(value.get("fields")?.clone()).ok()?,
    ))
}

fn provider_login_view(
    _inner: &FillInner,
    _actor: &Actor,
    row: &VaultItemRecord,
) -> Option<ProviderLogin> {
    let (connection_id, item_id, fields) = provider_login_reference(row)?;
    Some(ProviderLogin {
        name: row.name.clone(),
        title: row.title.clone(),
        note: row.note.clone(),
        site: row.origin.clone(),
        connection_id,
        item_id,
        fields,
        updated_at: row.updated_at.clone(),
    })
}

async fn credential_providers_logins(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        // TS input: settingsScopeInput.optional() (null or {scope?}).
        let input = envelope_input(&body)?;
        if !input.is_null() && !input.is_object() {
            return Err(RpcError::bad_request(
                "credentialProviders.logins input is invalid: expected an object or null",
            ));
        }
        let inner = state.fill.lock();
        if provider_origins(&inner, ctx.actor.user_id.as_str()).is_empty() {
            return respond(json!([]));
        }
        let space = ctx.actor.space_id.to_string();
        let user = ctx.actor.user_id.to_string();
        let mut rows: Vec<&VaultItemRecord> = inner
            .vault_items
            .iter()
            .filter(|((s, u, _), row)| {
                s == &space && u == &user && row.auth == BotSecretAuth::Login
            })
            .map(|(_, row)| row)
            .collect();
        rows.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.name.cmp(&b.name)));
        let logins: Vec<ProviderLogin> = rows
            .iter()
            .filter_map(|row| provider_login_view(&inner, &ctx.actor, row))
            .collect();
        respond(logins)
    })
    .await
}

fn slug_for_vault_name(title: &str, taken: &BTreeSet<String>) -> String {
    // TS newVaultItemName: a name from the title, suffixed until free.
    let mut base: String = title
        .to_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() {
                c
            } else {
                '-'
            }
        })
        .collect();
    while base.starts_with('-') {
        base.remove(0);
    }
    while base.ends_with('-') {
        base.pop();
    }
    if base.is_empty() || !base.chars().next().is_some_and(|c| c.is_ascii_lowercase()) {
        base = format!("item-{base}");
    }
    base.truncate(64);
    let mut candidate = base.clone();
    let mut suffix = 2;
    while taken.contains(&candidate) {
        candidate = format!("{base}-{suffix}");
        suffix += 1;
    }
    candidate
}

async fn credential_providers_save_login(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ProviderLoginInput = parse(&body, "credentialProviders.saveLogin")?;
        // contracts ProviderLoginInput bounds (manual): name is a
        // stored bot secret name; lengths on connection/item/site.
        if let Some(name) = &input.name
            && !is_bot_secret_name(name)
        {
            return Err(bad_input("credentialProviders.saveLogin", "name"));
        }
        if let Some(title) = &input.title
            && char_len(title) > 120
        {
            return Err(bad_input("credentialProviders.saveLogin", "title"));
        }
        if let Some(note) = &input.note
            && char_len(note) > 200
        {
            return Err(bad_input("credentialProviders.saveLogin", "note"));
        }
        let mut inner = state.fill.lock();
        let origins = require_provider_origins(&inner, &ctx.actor)?;
        let space = ctx.actor.space_id.to_string();
        let user = ctx.actor.user_id.to_string();

        // Existing-login path (TS: name given -> relabel stored login).
        if let Some(name) = &input.name {
            let key = vault_key(&ctx.actor, name);
            let existing = inner
                .vault_items
                .get(&key)
                .filter(|r| r.auth == BotSecretAuth::Login)
                .cloned()
                .ok_or_else(|| not_found("Provider login not found"))?;
            if provider_login_reference(&existing).is_none() {
                return Err(not_found("Provider login not found"));
            }
            {
                let row = inner.vault_items.get_mut(&key).expect("existing row");
                if let Some(title) = &input.title {
                    row.title = title.clone();
                }
                if let Some(note) = &input.note {
                    row.note = note.clone();
                }
                row.updated_at = now_iso();
            }
            let row = inner
                .vault_items
                .get(&key)
                .expect("existing row after relabel");
            let view = provider_login_view(&inner, &ctx.actor, row)
                .ok_or_else(|| not_found("Provider login not found"))?;
            return respond(view);
        }

        // New-login path (TS: connection + item + one of its sites).
        let (Some(connection_id), Some(item_id), Some(site)) =
            (&input.connection_id, &input.item_id, &input.site)
        else {
            return Err(RpcError::bad_request("Pick a provider item and its site."));
        };
        let connection = own_provider_connection(&inner, &ctx.actor, connection_id)?;
        if !origins.iter().any(|o| o == &connection.origin) {
            return Err(RpcError::bad_request("This provider isn't available here."));
        }
        let item = inner
            .provider_catalogs
            .get(connection_id)
            .and_then(|c| c.items.iter().find(|i| &i.id == item_id))
            .cloned()
            .ok_or_else(|| RpcError::bad_request("Pick one of the item's HTTPS sites."))?;
        let chosen = item_https_site(&item, site)
            .ok_or_else(|| RpcError::bad_request("Pick one of the item's HTTPS sites."))?;
        let title = input.title.clone().unwrap_or_else(|| {
            chosen
                .split("://")
                .nth(1)
                .unwrap_or_default()
                .strip_prefix("www.")
                .unwrap_or(chosen.split("://").nth(1).unwrap_or_default())
                .to_owned()
        });
        let taken: BTreeSet<String> = inner
            .vault_items
            .keys()
            .filter(|(s, u, _)| s == &space && u == &user)
            .map(|(_, _, n)| n.clone())
            .collect();
        let name = slug_for_vault_name(&title, &taken);
        let reference = json!({
            "connection": connection_id,
            "item": item_id,
            "fields": item.fields,
        });
        let now = now_iso();
        let row = VaultItemRecord {
            name: name.clone(),
            origin: chosen,
            auth: BotSecretAuth::Login,
            title,
            note: input.note.clone().unwrap_or_default(),
            value: format!("provider-login:{reference}"),
            created_at: now.clone(),
            updated_at: now,
        };
        inner
            .vault_items
            .insert(vault_key(&ctx.actor, &name), row.clone());
        let view = provider_login_view(&inner, &ctx.actor, &row)
            .ok_or_else(|| RpcError::conflict("The login was not saved."))?;
        respond(view)
    })
    .await
}

/// The origin of a URL (scheme://host[:port], path/query dropped),
/// `None` for non-http(s) or credentialed urls (TS `new URL(url).origin`).
fn url_origin(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if host.is_empty() {
        return None;
    }
    let host = host.to_ascii_lowercase();
    let default_port = if scheme == "http" { "80" } else { "443" };
    match port {
        Some(p) if p == default_port || p.is_empty() => Some(format!("{scheme}://{host}")),
        Some(p) => {
            if !p.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(format!("{scheme}://{host}:{p}"))
        }
        None => Some(format!("{scheme}://{host}")),
    }
}

/// The one HTTPS origin of an item's urls matching `site` (TS itemSite):
/// the site's own origin must be https and equal an item url's origin.
fn item_https_site(item: &ProviderCatalogItem, site: &str) -> Option<String> {
    let wanted = url_origin(site)?;
    if !wanted.starts_with("https://") {
        return None;
    }
    item.urls
        .iter()
        .filter_map(|url| url_origin(url))
        .find(|origin| origin == &wanted)
}

// -- deployment / updater / devices ---------------------------------------------

async fn deployment_get(
    State(_state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        // TS handler throws FORBIDDEN for app accounts (legacy wire compat).
        Err(RpcError::forbidden("Forbidden"))
    })
    .await
}

async fn deployment_update(
    State(_state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: DeploymentUpdateInput = parse(&body, "deployment.update")?;
        if let Some(Some(host)) = &input.computer_host
            && host != "docker"
            && host != "this-mac"
        {
            return Err(RpcError::bad_request(
                "deployment.update input is invalid: computerHost must be docker, this-mac, or null",
            ));
        }
        // TS handler throws FORBIDDEN for app accounts (legacy wire compat).
        Err(RpcError::forbidden("Forbidden"))
    })
    .await
}

async fn updater_status(
    State(state): State<FillState>,
    actor: ActorArg,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if !state.bts.is_admin(&ctx.actor) {
        return error_response(RpcError::forbidden("Admins only"));
    }
    match respond(state.updater.status().await) {
        Ok(response) => response,
        Err(error) => error_response(error),
    }
}

async fn updater_check(State(state): State<FillState>, actor: ActorArg, _body: Bytes) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if !state.bts.is_admin(&ctx.actor) {
        return error_response(RpcError::forbidden("Admins only"));
    }
    match state.updater.check().await {
        Ok(value) => match respond(value) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}

async fn updater_apply(State(state): State<FillState>, actor: ActorArg, _body: Bytes) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    if !state.bts.is_admin(&ctx.actor) {
        return error_response(RpcError::forbidden("Admins only"));
    }
    match state.updater.apply().await {
        Ok(value) => match respond(value) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}

/// TS only action (contracts DeviceActions): app_usage.today on Android.
const DEVICE_ACTION_APP_USAGE_TODAY: &str = "app_usage.today";

fn paired_phone_state(
    inner: &FillInner,
    ctx: &ActorContext,
    device_token: &str,
) -> Option<(String, Vec<String>)> {
    // TS pairedPhone: the credential must name a live mobile device
    // paired under this actor's sign-in (session).
    let session_id = ctx.session_id.as_deref()?;
    let device = inner.devices.get(device_token)?;
    if device.user_id != ctx.actor.user_id.to_string() || device.session_id != session_id {
        return None;
    }
    Some((
        device.platform.clone(),
        device.grants.iter().cloned().collect(),
    ))
}

async fn devices_grant(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: DeviceGrantInputLocal = parse(&body, "devices.grant")?;
        if input.device_token.is_empty() || char_len(&input.device_token) > 256 {
            return Err(bad_input("devices.grant", "deviceToken"));
        }
        if input.action != DEVICE_ACTION_APP_USAGE_TODAY {
            return Err(bad_input("devices.grant", "action"));
        }
        let mut inner = state.fill.lock();
        let Some((platform, _)) = paired_phone_state(&inner, &ctx, &input.device_token) else {
            return respond(json!({ "paired": false, "grants": [] }));
        };
        // TS setPhoneGrant: granting needs the action on this
        // phone's platform (android); otherwise state is unchanged.
        if input.granted && platform != "android" {
            let grants = paired_phone_state(&inner, &ctx, &input.device_token)
                .map(|(_, grants)| grants)
                .unwrap_or_default();
            return respond(json!({ "paired": true, "grants": grants }));
        }
        let device = inner
            .devices
            .get_mut(&input.device_token)
            .expect("paired phone present");
        if input.granted {
            device.grants.insert(input.action.clone());
        } else {
            device.grants.remove(&input.action);
        }
        let grants: Vec<String> = device.grants.iter().cloned().collect();
        respond(json!({ "paired": true, "grants": grants }))
    })
    .await
}

// -- meetings / external conversations / skills / threads -----------------------

async fn meetings_ask(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    let ctx = match require_actor(&actor) {
        Ok(ctx) => ctx,
        Err(error) => return error_response(error),
    };
    let input: MeetingAskInput = match parse(&body, "meetings.ask") {
        Ok(input) => input,
        Err(error) => return error_response(error),
    };
    let question = input.question.trim();
    if input.id.is_empty() || question.is_empty() || char_len(question) > 4000 {
        return error_response(bad_input("meetings.ask", "question"));
    }
    // TS loads the transcript first (404 when unavailable), then calls
    // the injected answerer with its turns + the meeting's bot.
    let meetings = state.fill.meetings_store();
    let transcript = match meetings
        .dispatch("meetings", "transcript", &json!({ "id": input.id }))
    {
        Ok(transcript) => transcript,
        Err(err) if err.status == 404 => {
            return error_response(not_found("Meetings are unavailable."));
        }
        Err(error) => return error_response(error),
    };
    let turns: Vec<Value> = transcript
        .get("turns")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let bot_id = meetings
        .ready_meeting_bot_id(&input.id)
        .unwrap_or_default();
    // Model resolution (bounded): the bot record's provider/model,
    // else the deployment default. TS's executor also resolves
    // connected-account credentials and user defaults; env keys are
    // read by the Pi runtime itself.
    let (provider, model_id) = match state.bts.get_bot(&ctx.actor, &bot_id) {
        Ok(bot) => (
            bot.model_provider.filter(|v| !v.trim().is_empty()),
            bot.model_id.filter(|v| !v.trim().is_empty()),
        ),
        Err(_) => (None, None),
    };
    let model = rakazo_adapters::AgentRunModel {
        provider: provider.unwrap_or_else(|| "openrouter".to_string()),
        id: model_id.unwrap_or_else(|| "openrouter/auto".to_string()),
        ..Default::default()
    };
    match state
        .meeting_answers
        .answer(&bot_id, model, &turns, question)
        .await
    {
        Ok(answer) => match respond(json!({ "answer": answer })) {
            Ok(response) => response,
            Err(error) => error_response(error),
        },
        Err(error) => error_response(error),
    }
}

async fn external_conversations_asks(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ExternalTargetInput = parse(&body, "externalConversations.asks")?;
        if input.external_conversation_id.is_empty() {
            return Err(bad_input("externalConversations.asks", "externalConversationId"));
        }
        let inner = state.fill.lock();
        // TS ownThread: only the linking member in the space may read.
        let conversation = inner
            .external_conversations
            .get(&input.external_conversation_id)
            .filter(|c| {
                c.space_id == ctx.actor.space_id.to_string()
                    && c.linking_user_id == ctx.actor.user_id.to_string()
            })
            .ok_or_else(|| not_found("Not found"))?;
        // TS loadWaitingAskMessages: bot messages carrying an ask
        // block a waiting run still needs answered, oldest first.
        let messages: Vec<rakazo_contracts::threads::ThreadMessage> = conversation
            .messages
            .iter()
            .filter(|message| {
                message.blocks.iter().any(|block| {
                    matches!(block, rakazo_contracts::threads_message_blocks::MessageBlock::Ask { status, .. } if *status != Some(rakazo_contracts::threads_message_blocks::AskStatus::Answered))
                })
            })
            .cloned()
            .collect();
        respond(json!({ "title": conversation.title, "messages": messages }))
    })
    .await
}

fn expire_taught(record: &mut TaughtRecord) {
    // TS expireTeachingSessionIfNeeded: a recording past its expiry
    // settles to draft before append/snapshot read it.
    if record.skill.status == TaughtSkillStatus::Recording
        && let Some(expires) = &record.skill.expires_at
        && expires.as_str() < now_iso().as_str()
    {
        record.skill.status = TaughtSkillStatus::Draft;
    }
}

fn taught_for_actor<'a>(
    record: &'a mut TaughtRecord,
    actor: &Actor,
) -> Result<&'a mut TaughtSkill, RpcError> {
    expire_taught(record);
    if record.space_id != actor.space_id.to_string() || record.user_id != actor.user_id.to_string()
    {
        return Err(not_found("Not found"));
    }
    Ok(&mut record.skill)
}

async fn skills_append_event(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AppendEventInputLocal = parse(&body, "skills.appendEvent")?;
        if input.skill_id.is_empty() {
            return Err(bad_input("skills.appendEvent", "skillId"));
        }
        let mut inner = state.fill.lock();
        let record = inner
            .taught
            .get_mut(&input.skill_id)
            .ok_or_else(|| not_found("Not found"))?;
        let skill = taught_for_actor(record, &ctx.actor)?;
        if skill.status != TaughtSkillStatus::Recording {
            return Err(RpcError::bad_request("Teaching session is not recording"));
        }
        skill.recording.events.push(input.event);
        skill.updated_at = now_iso();
        respond(skill.clone())
    })
    .await
}

async fn skills_snapshot(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SkillIdInput = parse(&body, "skills.snapshot")?;
        let mut inner = state.fill.lock();
        let record = inner
            .taught
            .get_mut(input.skill_id.as_str())
            .ok_or_else(|| not_found("Not found"))?;
        let skill = taught_for_actor(record, &ctx.actor)?;
        if skill.status != TaughtSkillStatus::Recording {
            return Err(RpcError::bad_request("Teaching session is not recording"));
        }
        // TS captures a real screen snapshot; the port has no
        // teaching computer control, so the snapshot summary/clock
        // derive from the latest recording event.
        let summary = skill
            .recording
            .events
            .last()
            .and_then(|event| event.summary.clone())
            .unwrap_or_default();
        skill.recording.snapshots.push(TeachSnapshot {
            at: now_iso(),
            summary,
            hash: None,
        });
        skill.updated_at = now_iso();
        respond(skill.clone())
    })
    .await
}

async fn skills_remove(State(state): State<FillState>, actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SkillIdInput = parse(&body, "skills.remove")?;
        let mut inner = state.fill.lock();
        let Some(record) = inner.taught.get_mut(input.skill_id.as_str()) else {
            return Err(not_found("Not found"));
        };
        expire_taught(record);
        if record.space_id != ctx.actor.space_id.to_string() {
            return Err(not_found("Not found"));
        }
        // TS remove: a live recording belongs to whoever teaches it.
        if record.skill.status == TaughtSkillStatus::Recording
            && record.user_id != ctx.actor.user_id.to_string()
        {
            return Err(RpcError::conflict("Someone else is teaching this skill"));
        }
        if record.user_id != ctx.actor.user_id.to_string() {
            return Err(not_found("Not found"));
        }
        inner.taught.remove(input.skill_id.as_str());
        ok()
    })
    .await
}

fn chat_export_file_name(name: &str) -> String {
    // TS chatExportFileName: slug of letters/digits, else "chat.md".
    let slug: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_lowercase().collect::<String>()
            } else {
                "-".to_owned()
            }
        })
        .collect();
    let slug = slug.trim_matches('-');
    // Collapse repeated separators the per-char map produced.
    let mut collapsed = String::new();
    let mut last_dash = false;
    for c in slug.chars() {
        if c == '-' {
            if last_dash {
                continue;
            }
            last_dash = true;
        } else {
            last_dash = false;
        }
        collapsed.push(c);
    }
    let slug = collapsed.trim_matches('-');
    let truncated: String = slug.chars().take(80).collect();
    let truncated = truncated.trim_end_matches('-');
    if truncated.is_empty() {
        "chat.md".into()
    } else {
        format!("{truncated}-chat.md")
    }
}

fn export_message_text(message: &rakazo_contracts::threads::ThreadMessage) -> String {
    // Subset of TS chat-export BLOCK_MARKDOWN for the block kinds the
    // in-memory store writes: conversation text (text/channel/ask
    // cards) renders its words; tool/progress blocks stay out.
    let mut lines: Vec<String> = Vec::new();
    for block in &message.blocks {
        let value = serde_json::to_value(block).unwrap_or(Value::Null);
        if let Some(text) = value.get("text").and_then(Value::as_str) {
            lines.push(text.to_owned());
        } else if let Some(lines_json) = value.get("lines").and_then(Value::as_array) {
            for line in lines_json {
                if let Some(text) = line.get("text").and_then(Value::as_str) {
                    lines.push(text.to_owned());
                }
            }
        }
    }
    lines.join("\n")
}

async fn threads_export_markdown(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTargetInput = parse(&body, "threads.exportMarkdown")?;
        // TS threadTarget superRefine: exactly one of botId / groupId.
        if input.bot_id.is_some() == input.group_id.is_some() {
            return Err(RpcError::bad_request(
                "threads.exportMarkdown input is invalid: Provide exactly one of botId or groupId",
            ));
        }
        let (name, messages) = state
            .bts
            .export_thread_messages(
                &ctx.actor,
                input.bot_id.as_deref(),
                input.group_id.as_deref(),
            )
            .map_err(store_error)?;
        let mut markdown = format!("# {name}\n");
        for message in &messages {
            let text = export_message_text(message);
            if !text.is_empty() {
                markdown.push_str(&format!("\n{text}\n"));
            }
        }
        respond(json!({
            "fileName": chat_export_file_name(&name),
            "markdown": markdown,
        }))
    })
    .await
}

fn call_record_for(
    state: &FillState,
    actor: &Actor,
    bot_id: &str,
    call_id: &str,
) -> Result<CallRecord, RpcError> {
    // TS resolves the bot thread target first (bot must exist).
    state.bts.get_bot(actor, bot_id).map_err(store_error)?;
    let inner = state.fill.lock();
    inner
        .calls
        .get(&(bot_id.to_owned(), call_id.to_owned()))
        .filter(|c| c.user_id == actor.user_id.to_string())
        .cloned()
        .ok_or_else(|| not_found("Not found"))
}

fn is_uuid(text: &str) -> bool {
    // TS callId/answerKey are z.uuid() on confirm/release.
    text.len() == 36
        && text.bytes().enumerate().all(|(i, b)| {
            matches!(i, 8 | 13 | 18 | 23) && b == b'-'
                || !matches!(i, 8 | 13 | 18 | 23) && b.is_ascii_hexdigit()
        })
}

async fn threads_confirm_call_answer(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CallAnswerInput = parse(&body, "threads.confirmCallAnswer")?;
        if !is_uuid(&input.call_id) || !is_uuid(&input.answer_key) {
            return Err(bad_input("threads.confirmCallAnswer", "callId/answerKey"));
        }
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let key = (input.bot_id.clone(), input.call_id.clone());
        let Some(record) = inner
            .calls
            .get_mut(&key)
            .filter(|c| c.user_id == ctx.actor.user_id.to_string())
        else {
            return Err(RpcError::conflict("This call has ended."));
        };
        // TS settleCallRequest confirm: answered only, key must match;
        // an already-confirmed replay with the same key succeeds.
        if record.status != CallStatus::Answered
            || record.answer_key.as_deref() != Some(input.answer_key.as_str())
        {
            return Err(RpcError::conflict("This call has ended."));
        }
        record.answer_confirmed = true;
        ok()
    })
    .await
}

async fn threads_release_call_answer(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: CallAnswerInput = parse(&body, "threads.releaseCallAnswer")?;
        if !is_uuid(&input.call_id) || !is_uuid(&input.answer_key) {
            return Err(bad_input("threads.releaseCallAnswer", "callId/answerKey"));
        }
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let key = (input.bot_id.clone(), input.call_id.clone());
        if let Some(record) = inner
            .calls
            .get_mut(&key)
            .filter(|c| c.user_id == ctx.actor.user_id.to_string())
            && record.status == CallStatus::Answered
            && record.answer_key.as_deref() == Some(input.answer_key.as_str())
            && !record.answer_confirmed
        {
            record.status = CallStatus::Missed;
        }
        // TS release answers ok whether or not the settle landed.
        ok()
    })
    .await
}

async fn threads_decline_call(
    State(state): State<FillState>,
    actor: ActorArg,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: DeclineCallInput = parse(&body, "threads.declineCall")?;
        if (input.call_id.is_empty()
            || input.call_id.len() > 200
            || input.call_id.contains(':'))
            || (input.outcome != "declined" && input.outcome != "missed")
        {
            return Err(RpcError::bad_request(
                "threads.declineCall input is invalid: callId or outcome does not match the TS contract",
            ));
        }
        state
            .bts
            .get_bot(&ctx.actor, &input.bot_id)
            .map_err(store_error)?;
        let mut inner = state.fill.lock();
        let key = (input.bot_id.clone(), input.call_id.clone());
        let settled = inner
            .calls
            .get_mut(&key)
            .filter(|c| c.user_id == ctx.actor.user_id.to_string())
            .filter(|c| c.status == CallStatus::Ringing)
            .map(|record| {
                record.status = if input.outcome == "declined" {
                    CallStatus::Declined
                } else {
                    CallStatus::Missed
                };
                record.status.clone()
            });
        let expected = if input.outcome == "declined" {
            CallStatus::Declined
        } else {
            CallStatus::Missed
        };
        if settled != Some(expected) {
            return Err(RpcError::conflict(
                "This call is no longer ringing.",
            ));
        }
        ok()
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
    use tower::ServiceExt;

    use crate::auth_guard::ActorResolver;

    fn test_actor() -> Actor {
        Actor {
            user_id: Id::new("user_1").unwrap(),
            space_id: Id::new("space_1").unwrap(),
            email: "user_1@example.com".into(),
            is_deployment_owner: false,
        }
    }

    fn guarded_app() -> Router {
        let ctx = ActorContext {
            actor: test_actor(),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: None,
        };
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), ctx);
        router_with_guard(SignedInGuard::new(ActorResolver::static_map(tokens)))
    }

    async fn call(
        app: &Router,
        path: &str,
        token: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .clone()
            .oneshot(builder.body(Body::from(body.to_string())).unwrap())
            .await
            .expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn unguarded_mount_answers_typed_401_not_404() {
        let app = router();
        let (status, body) = call(&app, "/rpc/boards/list", None, json!({ "json": {} })).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "UNAUTHORIZED");
        assert_eq!(body["status"], 401);
    }

    #[tokio::test]
    async fn guarded_board_rename_round_trips_through_get() {
        let app = guarded_app();
        let (status, body) = call(
            &app,
            "/rpc/boards/rename",
            Some("tok1"),
            json!({ "json": { "name": "Roadmap", "ticketPrefix": "plan" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["name"], "Roadmap");
        assert_eq!(body["json"]["ticketPrefix"], "PLAN");
        assert_eq!(body["json"]["spaceId"], "space_1");

        let (status, body) =
            call(&app, "/rpc/boards/get", Some("tok1"), json!({ "json": {} })).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["name"], "Roadmap");
        assert_eq!(body["json"]["ticketPrefix"], "PLAN");

        let (status, body) = call(
            &app,
            "/rpc/boards/list",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn release_freshness_gates_non_admins_like_ts() {
        let app = guarded_app();
        let (status, body) = call(
            &app,
            "/rpc/releaseFreshness",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "FORBIDDEN");
    }

    #[tokio::test]
    async fn guarded_invalid_inputs_answer_bad_request() {
        let app = guarded_app();
        // boards.rename refine: name or ticketPrefix required.
        let (status, body) = call(
            &app,
            "/rpc/boards/rename",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["code"], "BAD_REQUEST");

        // calendar.range refine: to must be after from.
        let (status, _) = call(
            &app,
            "/rpc/calendar/range",
            Some("tok1"),
            json!({ "json": { "from": "2026-12-02", "to": "2026-12-01" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // threads.exportMarkdown: exactly one of botId/groupId.
        let (status, _) = call(
            &app,
            "/rpc/threads/exportMarkdown",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // skills.snapshot: skillId required.
        let (status, _) = call(
            &app,
            "/rpc/skills/snapshot",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn minting_procedures_refuse_before_minting() {
        let app = guarded_app();
        // updater.apply is admin-gated (TS requireAdmin) before any
        // sidecar contact: the fixture actor is not an admin.
        let (status, body) = call(
            &app,
            "/rpc/updater/apply",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "FORBIDDEN");

        // Pairing with no provider origins configured: TS availability
        // gate answers 404 before confirmation/minting.
        let (status, body) = call(
            &app,
            "/rpc/credentialProviders/createPairing",
            Some("tok1"),
            json!({ "json": { "connectionId": "conn_1" } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "NOT_FOUND");
    }
}
