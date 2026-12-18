//! The account area mount (ACC-1): a middleware that answers the
//! account procedures that need Postgres (`security/events` today)
//! and passes everything else down the chain untouched. Area
//! dispatches sit inside the signed-in guard, so the actor context
//! is present; the area runs without a transaction of its own — each
//! handler opens what it needs through `rakazo-db`.
//! TS source: apps/api/src/routes/account.ts (security.events).

use std::sync::Arc;

use axum::{
    Json,
    body::Body,
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::security_events::Caller;

use crate::app::MAX_RPC_REQUEST_BYTES;
use crate::auth_guard::ActorContext;
use crate::auth_routes::AuthStore;
use crate::client_ip::ClientIp;
use crate::rpc::RpcError;

/// Procedures this area answers; anything else passes through.
pub(crate) const PROCEDURES: &[&str] = &[
    "security/events",
    "apiKeys/create",
    "apiKeys/list",
    "apiKeys/revoke",
    "apiKeys/settingsPage",
    "approvalRules/effective",
    "approvalRules/list",
    "approvalRules/set",
    "approvalRules/remove",
    "autoReview/get",
    "autoReview/set",
    "me",
    "bootstrap",
    "preferences/update",
    "preferences/adoptTimezone",
    "spaceSettings/overrides",
    "spaceSettings/setOverride",
    "spacePolicy/get",
    "spacePolicy/save",
    "audit/events",
    "aiConsent/status",
    "aiConsent/allow",
    "aiConsent/decline",
    "aiConsent/revoke",
    "onboarding/firstBot",
    "onboarding/start",
    "onboarding/promptFocus",
    "onboarding/choose",
    "onboarding/dismissFocus",
    "onboarding/appConnected",
    "onboarding/checklist",
    "onboarding/signupSurvey",
    "analytics/screen",
    "analytics/modelSignInStep",
    "devices/phone",
    "devices/grant",
    "devices/claim",
    "devices/result",
    "bots/browserEgress",
    "bots/clearBrowserEgress",
    "botSections/list",
    "botSections/create",
    "botSections/update",
    "botSections/remove",
    "botAvatars/generation",
    "botAvatars/createDesigner",
    "search/query",
    "export/bot",
    "export/accountToken",
    "export/accountPage",
];

/// State the area handlers need (ACC-1 step 5).
/// State for the account procedures (ACC-2+ helpers read these
/// fields; ACC-1 itself only needs the pool).
#[derive(Clone)]
#[allow(dead_code)]
pub(crate) struct AccountPg {
    pub pool: PgPool,
    pub auth: AuthStore,
    pub keys: Option<Arc<ContentKeyRing>>,
    pub web_origin: String,
    /// `MAX_API_KEYS_PER_ACCOUNT`, read once here (ACC-4 K3); a bad
    /// value refuses startup in `max_api_keys_from_env`.
    pub api_key_limit: i64,
    /// Whether a model can check actions (ACC-5 G3); the env-only
    /// implementation until the models area replaces it.
    pub reviewer: Arc<dyn crate::rpc_approvals_pg::ReviewerAvailability>,
    /// Deployment env settings for the account area (ACC-3),
    /// read once here; a bad value refuses startup.
    pub account: Arc<crate::account_settings::AccountSettings>,
    /// Connected-app catalogs for onboarding (ACC-8 C4/A4); the
    /// empty implementation until a connections package replaces it.
    pub catalogs: Arc<dyn crate::rpc_onboarding_pg::AppCatalogs>,
    /// The catalog ask budget (ACC-8 C4/A4: 15 s in all).
    pub catalog_timeout: std::time::Duration,
    /// Whether a model is set up (ACC-8 G1), env-only until the
    /// models area replaces it.
    pub model: Arc<dyn crate::rpc_me_pg::ModelSummary + Send + Sync>,
    /// The product analytics sender (ACC-9); env-built at startup.
    pub events: rakazo_adapters::product_events::ProductEvents,
    /// Pending model sign-ins for step analytics (ACC-9 W2); the
    /// models area supplies the real lookup.
    pub pending_signins: Arc<dyn crate::rpc_onboarding_progress_pg::PendingSignIns>,
    /// Whether the person has a picture source (ACC-10 A2); the
    /// models area supplies the real answer.
    pub picture_source: Arc<dyn crate::rpc_bot_sections_pg::PictureSource>,
    /// The live device sockets (ACC-13); the computers area
    /// supplies the real hub.
    pub live_devices: Arc<dyn crate::paired_devices::LiveDevices>,
    /// W2 (ACC-15): user devices enabled over a secure web origin.
    pub browser_egress_enabled: bool,
    /// Bot-home files for exports (ACC-17/18 over TOOL-40):
    /// the process-wide local home store.
    pub workspace: Arc<dyn crate::account_export_routes::WorkspaceFiles>,
}

impl AccountPg {
    pub(crate) fn new(pool: PgPool, auth: AuthStore) -> Self {
        let keys = ContentKeyRing::from_process_env().map(Arc::new);
        let web_origin = std::env::var("WEB_ORIGIN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                std::env::var("RAKAZO_WEB_ORIGIN")
                    .ok()
                    .filter(|value| !value.trim().is_empty())
            })
            .unwrap_or_else(|| crate::auth_guard::origins::DEFAULT_WEB_ORIGIN.to_owned());
        let account = Arc::new(crate::account_settings::read_account_settings());
        let api_key_limit = crate::rpc_api_keys_pg::max_api_keys_from_env();
        Self {
            pool,
            auth,
            keys,
            web_origin,
            api_key_limit,
            reviewer: crate::rpc_approvals_pg::env_reviewer(),
            account,
            catalogs: Arc::new(crate::rpc_onboarding_pg::EmptyAppCatalogs),
            events: rakazo_adapters::product_events::ProductEvents::from_env(|name| {
                std::env::var(name).ok()
            }),
            pending_signins: Arc::new(crate::rpc_onboarding_progress_pg::NoPendingSignIns),
            picture_source: crate::rpc_bot_sections_pg::no_picture_source(),
            live_devices: Arc::new(crate::paired_devices::NoLiveDevices),
            browser_egress_enabled: crate::browser_egress_routes::egress_enabled(),
            workspace: Arc::new(crate::home_store_adapters::LocalWorkspaceFiles::new(
                crate::home_store_adapters::shared_home_store(),
            )),
            catalog_timeout: std::time::Duration::from_secs(15),
            model: Arc::new(crate::rpc_me_pg::EnvModelSummary),
        }
    }

    /// The live device sockets (ACC-14's hub) replacing the empty
    /// default, when this process holds them.
    pub(crate) fn with_live_devices(
        mut self,
        live: Arc<dyn crate::paired_devices::LiveDevices>,
    ) -> Self {
        self.live_devices = live;
        self
    }
}

/// One area call: the signed-in context, the network caller and the
/// parsed input (envelope unwrapped).
#[allow(dead_code)]
pub(crate) struct Call<'a> {
    pub context: &'a ActorContext,
    pub caller: &'a Caller,
    pub input: &'a Value,
}

fn bad_input(field: &str) -> RpcError {
    RpcError::bad_request(format!("security.events input is invalid: {field}"))
}

/// The bot-export deps the procedures share (ACC-18); the
/// session resolver is only read by the HTTP POST route,
/// which mounts its own deps in `app.rs`.
fn bot_export_deps(pg: &AccountPg) -> crate::bot_export_pg::BotExportDeps {
    crate::bot_export_pg::BotExportDeps {
        pool: pg.pool.clone(),
        auth: pg.auth.clone(),
        ring: pg.keys.clone(),
        workspace: pg.workspace.clone(),
        session_actor: Arc::new(crate::home_store_adapters::PgSessionActor::new(
            crate::auth_guard::ActorResolver::none(),
        )),
    }
}

/// `export/bot`: one bot's manifest (ACC-18).
async fn export_bot(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let Some(bot_id) = call.input.get("botId").and_then(Value::as_str) else {
        return Err(RpcError::bad_request(
            "export.bot input is invalid: botId",
        ));
    };
    crate::bot_export_pg::export_bot(&bot_export_deps(pg), &call.context.actor, bot_id).await
}

/// `export/accountToken`: identity-confirmed, then a
/// one-time token (ACC-17); without a browser session
/// there is no confirmation to read.
async fn export_account_token(pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    let Some(session_id) = call.context.session_id.as_deref() else {
        return Err(RpcError {
            code: "IDENTITY_CONFIRMATION_REQUIRED",
            message: "Confirm it's you".to_owned(),
            status: 403,
        });
    };
    crate::account_export_routes::issue_account_token(
        &pg.auth,
        session_id,
        call.context.actor.user_id.as_str(),
    )
    .await
}

/// `export/accountPage`: the export and import page URLs
/// under the web origin (ACC-17).
fn export_account_page(pg: &AccountPg) -> Value {
    serde_json::to_value(rakazo_contracts::account::ExportAccountPageOutput {
        url: format!("{}/account-data/export", pg.web_origin),
        import_url: Some(format!("{}/account-data/import", pg.web_origin)),
    })
    .expect("static output serializes")
}

fn security_events_input(input: &Value) -> Result<(), RpcError> {
    if let Some(object) = input.as_object() {
        if let Some(value) = object.get("type")
            && !value.is_string()
        {
            return Err(bad_input("type"));
        }
        for (field, max) in [("ip", 64usize), ("userId", 128), ("cursor", 128)] {
            if let Some(value) = object.get(field)
                && !value.as_str().is_some_and(|s| s.chars().count() <= max)
            {
                return Err(bad_input(field));
            }
        }
        if let Some(value) = object.get("limit")
            && !value.as_u64().is_some_and(|n| (1..=500).contains(&n))
        {
            return Err(bad_input("limit"));
        }
    }
    Ok(())
}

/// `security/events`: the signed-in caller is always refused; the
/// endpoint exists so the client learns that before it asks for rows
/// (TS always-FORBIDDEN handler, ACC-1 A7).
async fn security_events(_pg: &AccountPg, call: &Call<'_>) -> Result<Value, RpcError> {
    security_events_input(call.input)?;
    Err(RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".into(),
        status: 403,
    })
}

/// Dispatch one area procedure; `None` means not this area's.
pub(crate) async fn dispatch(
    pg: &AccountPg,
    name: &str,
    call: &Call<'_>,
) -> Option<Result<Value, RpcError>> {
    match name {
        "security/events" => Some(security_events(pg, call).await),
        "apiKeys/create" => Some(crate::rpc_api_keys_pg::create(pg, call).await),
        "apiKeys/list" => Some(crate::rpc_api_keys_pg::list(pg, call).await),
        "apiKeys/revoke" => Some(crate::rpc_api_keys_pg::revoke(pg, call).await),
        "apiKeys/settingsPage" => Some(crate::rpc_api_keys_pg::settings_page(pg, call).await),
        "approvalRules/effective" => Some(crate::rpc_approvals_pg::effective(pg, call).await),
        "approvalRules/list" => Some(crate::rpc_approvals_pg::list(pg, call).await),
        "approvalRules/set" => Some(crate::rpc_approvals_pg::set(pg, call).await),
        "approvalRules/remove" => Some(crate::rpc_approvals_pg::remove(pg, call).await),
        "autoReview/get" => Some(crate::rpc_approvals_pg::auto_review_get(pg, call).await),
        "autoReview/set" => Some(crate::rpc_approvals_pg::auto_review_set(pg, call).await),
        "me" => match crate::rpc_me_pg::me(pg, call.context).await {
            Ok(value) => Some(
                serde_json::to_value(value).map_err(|_| crate::rpc::RpcError {
                    code: "INTERNAL_SERVER_ERROR",
                    message: "Account storage failed".into(),
                    status: 500,
                }),
            ),
            Err(error) => Some(Err(error)),
        },
        "bootstrap" => Some(crate::rpc_bootstrap_pg::bootstrap(pg, call).await),
        "preferences/update" => Some(crate::rpc_me_pg::update(pg, call).await),
        "preferences/adoptTimezone" => Some(crate::rpc_me_pg::adopt(pg, call).await),
        "spaceSettings/overrides" => Some(crate::rpc_space_settings_pg::overrides(pg, call).await),
        "spaceSettings/setOverride" => {
            Some(crate::rpc_space_settings_pg::set_override(pg, call).await)
        }
        "spacePolicy/get" => Some(crate::rpc_space_settings_pg::policy_get(pg, call).await),
        "spacePolicy/save" => Some(crate::rpc_space_settings_pg::policy_save(pg, call).await),
        "audit/events" => Some(crate::rpc_audit_pg::events(pg, call).await),
        "aiConsent/status" => Some(crate::rpc_ai_consent_pg::status(pg, call).await),
        "aiConsent/allow" => Some(crate::rpc_ai_consent_pg::allow(pg, call).await),
        "aiConsent/decline" => Some(crate::rpc_ai_consent_pg::decline(pg, call).await),
        "aiConsent/revoke" => Some(crate::rpc_ai_consent_pg::revoke(pg, call).await),
        "onboarding/firstBot" => Some(crate::first_bot::first_bot(pg, call).await),
        "onboarding/start" => Some(crate::rpc_onboarding_pg::start(pg, call).await),
        "onboarding/promptFocus" => Some(crate::rpc_onboarding_pg::prompt_focus(pg, call).await),
        "onboarding/choose" => Some(crate::rpc_onboarding_pg::choose(pg, call).await),
        "onboarding/dismissFocus" => Some(crate::rpc_onboarding_pg::dismiss_focus(pg, call).await),
        "onboarding/appConnected" => Some(crate::rpc_onboarding_pg::app_connected(pg, call).await),
        "onboarding/checklist" => {
            Some(crate::rpc_onboarding_progress_pg::checklist(pg, call).await)
        }
        "onboarding/signupSurvey" => {
            Some(crate::rpc_onboarding_progress_pg::signup_survey(pg, call).await)
        }
        "analytics/screen" => Some(crate::rpc_onboarding_progress_pg::screen(pg, call).await),
        "analytics/modelSignInStep" => {
            Some(crate::rpc_onboarding_progress_pg::model_sign_in_step(pg, call).await)
        }
        "devices/phone" => Some(crate::rpc_devices_pg::phone_procedure(pg, call).await),
        "devices/grant" => Some(crate::rpc_devices_pg::grant_procedure(pg, call).await),
        "devices/claim" => Some(crate::rpc_devices_pg::claim_procedure(pg, call).await),
        "devices/result" => Some(crate::rpc_devices_pg::result_procedure(pg, call).await),
        "bots/browserEgress" => {
            Some(crate::browser_egress_routes::browser_egress_procedure(pg, call).await)
        }
        "bots/clearBrowserEgress" => Some(
            crate::browser_egress_routes::clear_browser_egress_procedure(pg, call).await,
        ),
        "botSections/list" => Some(crate::rpc_bot_sections_pg::list(pg, call).await),
        "botSections/create" => Some(crate::rpc_bot_sections_pg::create(pg, call).await),
        "botSections/update" => Some(crate::rpc_bot_sections_pg::update(pg, call).await),
        "botSections/remove" => Some(crate::rpc_bot_sections_pg::remove(pg, call).await),
        "botAvatars/generation" => Some(crate::rpc_bot_sections_pg::generation(pg, call).await),
        "botAvatars/createDesigner" => {
            Some(crate::rpc_bot_sections_pg::create_designer(pg, call).await)
        }
        "search/query" => Some(crate::rpc_search_pg::query(pg, call).await),
        "export/bot" => Some(export_bot(pg, call).await),
        "export/accountToken" => Some(export_account_token(pg, call).await),
        "export/accountPage" => Some(Ok(export_account_page(pg))),
        _ => None,
    }
}

/// Announce that one person's preferences changed (ACC-1 step 5):
/// fire-and-forget, exactly like the TS publish.
#[allow(dead_code)]
pub(crate) fn preferences_changed(pg: &AccountPg, user_id: &str) {
    let pool = pg.pool.clone();
    let scope = rakazo_db::space_changes::preferences_scope(user_id);
    tokio::spawn(async move {
        rakazo_db::space_changes::publish(
            &pool,
            &scope,
            rakazo_contracts::spaces::SpaceChangeKind::Preferences,
        )
        .await;
    });
}

fn error_response(error: RpcError) -> Response {
    let status = axum::http::StatusCode::from_u16(error.status)
        .unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({ "code": error.code, "message": error.message })),
    )
        .into_response()
}

/// The area middleware: only `PROCEDURES` are read and answered here;
/// every other request flows down untouched (body unread).
pub(crate) async fn area(State(pg): State<AccountPg>, request: Request, next: Next) -> Response {
    let name = request
        .uri()
        .path()
        .strip_prefix("/rpc/")
        .map(|rest| rest.trim_matches('/').to_owned());
    let Some(name) = name.filter(|name| PROCEDURES.contains(&name.as_str())) else {
        return next.run(request).await;
    };
    let Some(context) = request.extensions().get::<ActorContext>().cloned() else {
        return next.run(request).await;
    };
    let caller = crate::rpc_effects::caller(
        request.headers(),
        request.extensions().get::<ClientIp>().copied(),
    );
    let (parts, body) = request.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_RPC_REQUEST_BYTES)
        .await
        .unwrap_or_default();
    let input: Value = serde_json::from_slice(&bytes)
        .map(|value: Value| value.get("json").cloned().unwrap_or(value))
        .unwrap_or(Value::Null);
    let call = Call {
        context: &context,
        caller: &caller,
        input: &input,
    };
    match dispatch(&pg, &name, &call).await {
        Some(Ok(value)) => Json(json!({ "json": value })).into_response(),
        Some(Err(error)) => error_response(error),
        None => {
            next.run(Request::from_parts(parts, Body::from(bytes)))
                .await
        }
    }
}
