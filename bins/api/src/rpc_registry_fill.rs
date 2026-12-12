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
//! Posture mirrors `rpc_bts`: every procedure is `signedIn` in TS, so
//! without an actor extension handlers answer a typed 401; with
//! [`router_with_guard`] the guard resolves the actor first. Inputs are
//! serde-parsed against the TS required fields (named `rakazo-contracts`
//! input structs where they exist) and answered with the typed 400 on
//! mismatch; successes return minimal schema-shaped fixture outputs
//! (empty lists / `{ok}` / empty entities), like the other in-memory
//! wave modules. Two procedures that would mint or start real work
//! answer a typed 503 instead of fabricating success:
//! `credentialProviders.createPairing` (mints a pairing secret) and
//! `updater.apply` (starts a server update).

// Input structs are validated by deserialization; several fields are
// checked for presence/type only and never read afterwards.
#![allow(dead_code)]

use axum::{
    Json, Router,
    body::Bytes,
    extract::Extension,
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use rakazo_contracts::{
    artifacts::{Board, PageDraftOutput, RenameBoardInput},
    bots::AgentSecretInput,
    bots_credentials::{
        CredentialProviderConnection, CredentialProviderConnectionInput, CredentialProvidersStatus,
        ProviderLogin, ProviderLoginInput,
    },
    bots_template::BotTemplateSharing,
    integrations::{IntegrationSetupState, PluginPreview, PluginPreviewFormat},
    skills::{
        SkillIdInput, SkillPlaybook, TaughtSkill, TaughtSkillStatus, TeachRecording,
        TeachRecordingEvent,
    },
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

/// Router without the auth guard: handlers see no actor extension and
/// answer typed 401 (the unguarded legacy mount posture, as `rpc_bts`).
pub fn router() -> Router {
    build_router(None)
}

/// Router with the `signedIn` guard layered over these procedures.
pub fn router_with_guard(guard: SignedInGuard) -> Router {
    build_router(Some(guard))
}

fn build_router(guard: Option<SignedInGuard>) -> Router {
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
        .route("/rpc/deployment/get", post(deployment_get))
        .route("/rpc/deployment/update", post(deployment_update))
        .route("/rpc/devices/grant", post(devices_grant))
        .route(
            "/rpc/externalConversations/asks",
            post(external_conversations_asks),
        )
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
        .route("/rpc/threads/exportMarkdown", post(threads_export_markdown))
        .route(
            "/rpc/threads/confirmCallAnswer",
            post(threads_confirm_call_answer),
        )
        .route(
            "/rpc/threads/releaseCallAnswer",
            post(threads_release_call_answer),
        )
        .route("/rpc/threads/declineCall", post(threads_decline_call))
        .route("/rpc/updater/status", post(updater_status))
        .route("/rpc/updater/check", post(updater_check))
        .route("/rpc/updater/apply", post(updater_apply));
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
struct BotSecretPutInputLocal {
    bot_id: String,
    destination: Value,
    value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct BotSecretRemoveInput {
    bot_id: String,
    name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportSetupStateInputLocal {
    bot_id: String,
    providers: Vec<String>,
    server_ids: Vec<String>,
    routine_ids: Vec<String>,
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

fn fixture_ts() -> String {
    "2026-12-11T00:00:00.000Z".into()
}

fn fid(value: &str) -> rakazo_contracts::ids::Id {
    rakazo_contracts::ids::Id::new(value)
        .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("fixture").expect("static id"))
}

fn fixture_board(name: &str, ticket_prefix: &str) -> Board {
    Board {
        id: fid("board_fixture"),
        space_id: fid("space_fixture"),
        name: name.into(),
        ticket_prefix: ticket_prefix.into(),
        created_at: fixture_ts(),
        updated_at: fixture_ts(),
    }
}

fn fixture_taught_skill(skill_id: &str) -> TaughtSkill {
    TaughtSkill {
        id: fid(skill_id),
        bot_id: fid("bot_fixture"),
        name: String::new(),
        goal: String::new(),
        status: TaughtSkillStatus::Draft,
        playbook: SkillPlaybook {
            when_to_use: String::new(),
            inputs: Vec::new(),
            steps: Vec::new(),
            how_to_check: String::new(),
            what_to_return: String::new(),
            approval_boundaries: String::new(),
            failure_handling: String::new(),
        },
        recording: TeachRecording {
            events: Vec::new(),
            snapshots: Vec::new(),
            control_lease_id: None,
        },
        started_at: None,
        expires_at: None,
        stopped_at: None,
        created_at: fixture_ts(),
        updated_at: fixture_ts(),
    }
}

fn fixture_connection(
    connection_id: &str,
    label: &str,
    origin: &str,
) -> CredentialProviderConnection {
    CredentialProviderConnection {
        id: connection_id.into(),
        label: label.into(),
        origin: origin.into(),
        paired: false,
        allowed: false,
        created_at: fixture_ts(),
        synced_at: None,
        items: Vec::new(),
    }
}

fn deployment_settings(input: &DeploymentUpdateInput) -> Value {
    json!({
        "ownerUserId": null,
        "signupsEnabled": input.signups_enabled.unwrap_or(false),
        "signupAllowlist": input.signup_allowlist.clone().unwrap_or_default(),
        "hasDeploymentModelCredential": false,
        "defaultProvider": null,
        "defaultModel": null,
        "computerHost": input.computer_host.clone().unwrap_or_default(),
        "canChooseHostComputer": false,
        "sandboxProvider": "",
    })
}

// -- account ----------------------------------------------------------------

/// TS `releaseFreshness`: `oc.output(z.object({...}).nullable())` at 1 segment.
async fn release_freshness(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(Value::Null)
    })
    .await
}

async fn security_events(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: SecurityEventsInput = parse(&body, "security.events")?;
        respond(json!([]))
    })
    .await
}

// -- bots / secrets / vault ---------------------------------------------------

async fn agent_secrets_list(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!([]))
    })
    .await
}

async fn agent_secrets_put(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: AgentSecretInput = parse(&body, "agentSecrets.put")?;
        respond(json!({
            "id": "agent_secret_fixture",
            "name": input.name,
            "createdAt": fixture_ts(),
            "updatedAt": fixture_ts(),
        }))
    })
    .await
}

async fn agent_secrets_remove(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: IdInput = parse(&body, "agentSecrets.remove")?;
        ok()
    })
    .await
}

async fn bot_secrets_list(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: BotIdInputLocal = parse(&body, "botSecrets.list")?;
        respond(json!([]))
    })
    .await
}

async fn bot_secrets_put(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: BotSecretPutInputLocal = parse(&body, "botSecrets.put")?;
        respond(json!({
            "name": "",
            "origin": "",
            "auth": null,
            "title": "",
            "note": "",
            "createdAt": fixture_ts(),
            "updatedAt": fixture_ts(),
        }))
    })
    .await
}

async fn bot_secrets_remove(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: BotSecretRemoveInput = parse(&body, "botSecrets.remove")?;
        respond(json!({ "ok": true, "removed": false }))
    })
    .await
}

async fn bot_sections_list(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!([]))
    })
    .await
}

async fn bots_import_setup_state(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: ImportSetupStateInputLocal = parse(&body, "bots.importSetupState")?;
        respond(json!({ "providers": {}, "serverIds": {}, "routineIds": {} }))
    })
    .await
}

async fn bots_template_sharing(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: BotIdInputLocal = parse(&body, "bots.templateSharing")?;
        respond(BotTemplateSharing {
            fingerprint: String::new(),
            latest: None,
            listed: false,
        })
    })
    .await
}

async fn bots_templates(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!([]))
    })
    .await
}

// -- boards / calendar / pages ------------------------------------------------

async fn boards_list(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!([]))
    })
    .await
}

async fn boards_get(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(fixture_board("", ""))
    })
    .await
}

async fn boards_rename(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: RenameBoardInput = parse(&body, "boards.rename")?;
        // TS refine: at least one of name / ticketPrefix.
        if input.name.is_none() && input.ticket_prefix.is_none() {
            return Err(RpcError::bad_request(
                "boards.rename input is invalid: Provide a name or ticketPrefix",
            ));
        }
        respond(fixture_board(
            input.name.as_deref().unwrap_or_default(),
            input.ticket_prefix.as_deref().unwrap_or_default(),
        ))
    })
    .await
}

async fn calendar_range(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: CalendarRangeInputLocal = parse(&body, "calendar.range")?;
        // TS refine: positive span (ISO strings compare lexicographically).
        if input.to <= input.from {
            return Err(RpcError::bad_request(
                "calendar.range input is invalid: Calendar range must be positive and at most 186 days",
            ));
        }
        respond(json!([]))
    })
    .await
}

async fn page_apps_remove(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: AppIdInput = parse(&body, "pageApps.remove")?;
        ok()
    })
    .await
}

async fn page_reviews_list(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: CursorInput = parse(&body, "pageReviews.list")?;
        respond(json!({ "items": [], "nextCursor": null }))
    })
    .await
}

async fn page_reviews_comments(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: PageAccessInputLocal = parse(&body, "pageReviews.comments")?;
        respond(json!({ "items": [], "nextCursor": null }))
    })
    .await
}

async fn page_reviews_draft(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: PageDraftInput = parse(&body, "pageReviews.draft")?;
        respond(PageDraftOutput {
            code: String::new(),
            images: Default::default(),
        })
    })
    .await
}

// -- integrations -------------------------------------------------------------

async fn capabilities_plugin_preview(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: PluginPreviewInput = parse(&body, "capabilities.pluginPreview")?;
        respond(PluginPreview {
            format: PluginPreviewFormat::AgentPlugins,
            name: String::new(),
            version: None,
            description: String::new(),
            author: None,
            homepage: None,
            repository: None,
            license: None,
            keywords: Vec::new(),
            resolved_sha: String::new(),
            pinned_source: None,
            installed_source: None,
            digest: String::new(),
            skills: Vec::new(),
            mcp_servers: Vec::new(),
            skipped: Vec::new(),
            builtin_names: None,
        })
    })
    .await
}

async fn connections_begin_for_org(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: BeginForOrganizationInput = parse(&body, "connections.beginForOrganization")?;
        respond(json!({
            "connectionId": "connection_fixture",
            "authorizationUrl": null,
        }))
    })
    .await
}

async fn integration_setup_get(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(IntegrationSetupState {
            can_configure: false,
            needs_setup: true,
            web_url: String::new(),
            providers: Vec::new(),
        })
    })
    .await
}

async fn integration_setup_save(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: IntegrationSetupSaveInput = parse(&body, "integrationSetup.save")?;
        ok()
    })
    .await
}

async fn marketplace_catalog(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: MarketplaceCatalogInput = parse(&body, "marketplace.catalog")?;
        respond(json!({
            "entries": [],
            "unavailableRegistries": [],
            "skippedEntries": 0,
        }))
    })
    .await
}

async fn marketplace_skill_directory_search(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: SkillDirectorySearchInput =
            parse(&body, "marketplace.skillDirectorySearch")?;
        if input.query.trim().chars().count() < 2 {
            return Err(RpcError::bad_request(
                "marketplace.skillDirectorySearch input is invalid: query must be at least 2 characters",
            ));
        }
        respond(json!({ "results": [] }))
    })
    .await
}

async fn mcp_assignments_replace(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: AssignmentReplaceInput = parse(&body, "mcp.assignments.replace")?;
        respond(json!([]))
    })
    .await
}

// -- credential providers -------------------------------------------------------

async fn credential_providers_status(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(CredentialProvidersStatus {
            available: false,
            origins: Vec::new(),
            connections: Vec::new(),
        })
    })
    .await
}

async fn credential_providers_connect(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: LabelOriginInput = parse(&body, "credentialProviders.connect")?;
        respond(fixture_connection("", &input.label, &input.origin))
    })
    .await
}

async fn credential_providers_create_pairing(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: CredentialProviderConnectionInput =
            parse(&body, "credentialProviders.createPairing")?;
        Err(service_unavailable(
            "credentialProviders.createPairing is not available in the Rust port yet",
        ))
    })
    .await
}

async fn credential_providers_sync(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: CredentialProviderConnectionInput = parse(&body, "credentialProviders.sync")?;
        respond(fixture_connection(&input.connection_id, "", ""))
    })
    .await
}

async fn credential_providers_disconnect(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: CredentialProviderConnectionInput =
            parse(&body, "credentialProviders.disconnect")?;
        ok()
    })
    .await
}

async fn credential_providers_logins(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        // TS input: settingsScopeInput.optional() (null or {scope?}).
        let input = envelope_input(&body)?;
        if !input.is_null() && !input.is_object() {
            return Err(RpcError::bad_request(
                "credentialProviders.logins input is invalid: expected an object or null",
            ));
        }
        respond(json!([]))
    })
    .await
}

async fn credential_providers_save_login(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: ProviderLoginInput = parse(&body, "credentialProviders.saveLogin")?;
        respond(ProviderLogin {
            name: input.name.unwrap_or_default(),
            title: String::new(),
            note: String::new(),
            site: String::new(),
            connection_id: input.connection_id.unwrap_or_default(),
            item_id: input.item_id.unwrap_or_default(),
            fields: Vec::new(),
            updated_at: fixture_ts(),
        })
    })
    .await
}

// -- deployment / updater / devices ---------------------------------------------

async fn deployment_get(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(deployment_settings(&DeploymentUpdateInput::default()))
    })
    .await
}

async fn deployment_update(actor: ActorArg, body: Bytes) -> Response {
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
        respond(deployment_settings(&input))
    })
    .await
}

async fn updater_status(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!({
            "available": false,
            "running": false,
            "currentTag": null,
            "previousTag": null,
            "revision": null,
            "lastRun": null,
        }))
    })
    .await
}

async fn updater_check(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        respond(json!({
            "upToDate": true,
            "currentTag": null,
            "targetTag": null,
            "targetCommit": null,
            "reason": "",
        }))
    })
    .await
}

async fn updater_apply(actor: ActorArg, _body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        Err(service_unavailable(
            "updater.apply is not available in the Rust port yet",
        ))
    })
    .await
}

async fn devices_grant(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: DeviceGrantInputLocal = parse(&body, "devices.grant")?;
        respond(json!({ "paired": false, "grants": [] }))
    })
    .await
}

// -- meetings / external conversations / skills / threads -----------------------

async fn meetings_ask(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: MeetingAskInput = parse(&body, "meetings.ask")?;
        respond(json!({ "answer": "" }))
    })
    .await
}

async fn external_conversations_asks(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: ExternalTargetInput = parse(&body, "externalConversations.asks")?;
        respond(json!({ "title": "", "messages": [] }))
    })
    .await
}

async fn skills_append_event(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: AppendEventInputLocal = parse(&body, "skills.appendEvent")?;
        respond(fixture_taught_skill(&input.skill_id))
    })
    .await
}

async fn skills_snapshot(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: SkillIdInput = parse(&body, "skills.snapshot")?;
        respond(fixture_taught_skill(input.skill_id.as_str()))
    })
    .await
}

async fn skills_remove(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: SkillIdInput = parse(&body, "skills.remove")?;
        ok()
    })
    .await
}

async fn threads_export_markdown(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let input: ThreadTargetInput = parse(&body, "threads.exportMarkdown")?;
        // TS threadTarget superRefine: exactly one of botId / groupId.
        if input.bot_id.is_some() == input.group_id.is_some() {
            return Err(RpcError::bad_request(
                "threads.exportMarkdown input is invalid: Provide exactly one of botId or groupId",
            ));
        }
        respond(json!({ "fileName": "", "markdown": "" }))
    })
    .await
}

async fn threads_confirm_call_answer(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: CallAnswerInput = parse(&body, "threads.confirmCallAnswer")?;
        ok()
    })
    .await
}

async fn threads_release_call_answer(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
        let _input: CallAnswerInput = parse(&body, "threads.releaseCallAnswer")?;
        ok()
    })
    .await
}

async fn threads_decline_call(actor: ActorArg, body: Bytes) -> Response {
    run_rpc(|| {
        require_actor(&actor)?;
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
    use rakazo_contracts::ids::{Actor, Id};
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
    async fn guarded_valid_inputs_return_typed_outputs() {
        let app = guarded_app();
        let (status, body) = call(
            &app,
            "/rpc/boards/list",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"], json!([]));

        let (status, body) = call(
            &app,
            "/rpc/boards/rename",
            Some("tok1"),
            json!({ "json": { "name": "Roadmap" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["name"], "Roadmap");
        assert_eq!(body["json"]["spaceId"], "space_fixture");

        let (status, body) = call(
            &app,
            "/rpc/releaseFreshness",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"], Value::Null);

        let (status, body) = call(
            &app,
            "/rpc/credentialProviders/status",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["available"], false);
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
    async fn minting_procedures_answer_service_unavailable() {
        let app = guarded_app();
        let (status, body) = call(
            &app,
            "/rpc/updater/apply",
            Some("tok1"),
            json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "SERVICE_UNAVAILABLE");

        let (status, body) = call(
            &app,
            "/rpc/credentialProviders/createPairing",
            Some("tok1"),
            json!({ "json": { "connectionId": "conn_1" } }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["code"], "SERVICE_UNAVAILABLE");
    }
}
