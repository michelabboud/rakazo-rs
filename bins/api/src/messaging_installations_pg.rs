//! `messaging/installations/*` on PostgreSQL (MSG-2)
//! and the Slack install callback. TS sources:
//! `apps/api/src/routes/messaging.ts` (workspace mode,
//! error mapping) and
//! `packages/adapters/src/messaging/messaging-installations.ts`.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use rakazo_adapters::slack_install::{
    ExchangeError, SlackInstallClient, SlackInstallConfig, install_state_digest,
};
use rakazo_auth::secret_seal::seal_secret;
use rakazo_contracts::ids::Id;
use rakazo_contracts::integrations::{
    MessagingBotChoice, MessagingCompleteInput, MessagingInstallationRefInput,
    MessagingInstallationSummary, MessagingInstallationsStatus, MessagingStartInput,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;

const PROVIDER: &str = "slack";
const INSTALL_SESSION_MINUTES: i64 = 15;

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// Everything the Postgres installations routes need.
pub struct InstallPgDeps {
    pool: PgPool,
    slack: Option<SlackInstallClient>,
    encryption_key: Option<String>,
    web_origin: String,
}

impl InstallPgDeps {
    pub fn new(
        pool: PgPool,
        slack: Option<SlackInstallClient>,
        encryption_key: Option<String>,
        web_origin: String,
    ) -> Self {
        Self {
            pool,
            slack,
            encryption_key,
            web_origin,
        }
    }

    /// Workspace mode is on only with the full Slack app
    /// registration (composition.ts): client id, client
    /// secret, and signing secret from the environment.
    pub fn from_env(pool: PgPool) -> Self {
        let slack = match (
            env_nonempty("SLACK_CLIENT_ID"),
            env_nonempty("SLACK_CLIENT_SECRET"),
            env_nonempty("SLACK_SIGNING_SECRET"),
        ) {
            (Some(client_id), Some(client_secret), Some(_signing)) => {
                let api_url =
                    env_nonempty("API_URL").unwrap_or_else(|| "http://127.0.0.1:3100".to_owned());
                let mut config = SlackInstallConfig::new(client_id, client_secret);
                config.redirect_uri = format!(
                    "{}/api/v1/messaging/install/slack/callback",
                    api_url.trim_end_matches('/')
                );
                Some(SlackInstallClient::new(config))
            }
            _ => None,
        };
        let web_origin = env_nonempty("WEB_ORIGIN")
            .or_else(|| env_nonempty("RAKAZO_WEB_ORIGIN"))
            .unwrap_or_else(|| crate::auth_guard::origins::DEFAULT_WEB_ORIGIN.to_owned());
        Self {
            pool,
            slack,
            encryption_key: env_nonempty("ENCRYPTION_KEY"),
            web_origin,
        }
    }
}

/// The app's messaging mount: in Postgres mode the PG
/// installations router replaces the memory store's five
/// installation routes; in memory mode the memory router
/// answers everything as before.
pub fn messaging_router(pool: &Option<PgPool>) -> Router {
    match pool {
        Some(pool) => crate::rpc_messaging2::router_without_installations_and_accounts()
            .merge(router(Arc::new(InstallPgDeps::from_env(pool.clone()))))
            .merge(crate::messaging_accounts_pg::router(pool.clone())),
        None => crate::rpc_messaging2::router(),
    }
}

/// The five procedures and the Slack callback.
pub fn router(deps: Arc<InstallPgDeps>) -> Router {
    Router::new()
        .route(
            "/rpc/messaging/installations/list",
            post(installations_list),
        )
        .route(
            "/rpc/messaging/installations/start",
            post(installations_start),
        )
        .route(
            "/rpc/messaging/installations/complete",
            post(installations_complete),
        )
        .route(
            "/rpc/messaging/installations/remove",
            post(installations_remove),
        )
        .route(
            "/rpc/messaging/installations/setBot",
            post(installations_set_bot),
        )
        .route(
            "/api/v1/messaging/install/slack/callback",
            get(slack_callback),
        )
        .with_state(deps)
}

fn success(value: Value) -> Response {
    axum::Json(json!({ "json": value })).into_response()
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        axum::Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// The one refusal shape (I11): BAD_REQUEST, "Bad Request".
fn refused() -> RpcError {
    RpcError::bad_request("Bad Request")
}

/// Workspace mode off (I1): BAD_REQUEST without a message.
fn unavailable() -> RpcError {
    RpcError::bad_request("")
}

fn internal() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal server error".to_owned(),
        status: 500,
    }
}

fn bot_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Bot not found".to_owned(),
        status: 404,
    }
}

fn workspace_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Workspace not found".to_owned(),
        status: 404,
    }
}

fn parse_input<T: DeserializeOwned>(body: &Bytes) -> Result<T, RpcError> {
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body).map_err(|_| refused())?
    };
    let input = value.get("json").cloned().unwrap_or(value);
    serde_json::from_value(input).map_err(|_| refused())
}

fn require_actor(actor: Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .map(|Extension(ctx)| ctx)
        .ok_or_else(RpcError::unauthorized)
}

fn db_error(error: rakazo_db::error::DbError) -> RpcError {
    tracing::error!(%error, "messaging installations query failed");
    internal()
}

fn bot_choice(bot: &rakazo_db::messaging_installations::OwnBot) -> MessagingBotChoice {
    MessagingBotChoice {
        id: Id::new(bot.id.clone()).expect("bot id from the database"),
        name: bot.name.clone(),
        space_name: Some(bot.space_name.clone()),
    }
}

/// `messaging/installations/list` (I16/I17/I18): mode off
/// answers the empty available-false status.
async fn installations_list(
    State(deps): State<Arc<InstallPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    if deps.slack.is_none() {
        return success(
            serde_json::to_value(MessagingInstallationsStatus {
                available: false,
                personal_link_available: Some(false),
                installations: Vec::new(),
                bots: None,
            })
            .expect("static status serializes"),
        );
    }
    let user_id = ctx.actor.user_id.as_str();
    let listed =
        match rakazo_db::messaging_installations::list_installations(&deps.pool, user_id, PROVIDER)
            .await
        {
            Ok(listed) => listed,
            Err(err) => return error_response(db_error(err)),
        };
    let mut bots = match rakazo_db::messaging_installations::own_bots(&deps.pool, user_id).await {
        Ok(bots) => bots,
        Err(err) => return error_response(db_error(err)),
    };
    // Current bots first, then by space name (I16); the
    // stable sort keeps name order within each group.
    let current: std::collections::HashSet<&str> =
        listed.iter().map(|row| row.bot_id.as_str()).collect();
    bots.sort_by(|a, b| {
        match (
            current.contains(a.id.as_str()),
            current.contains(b.id.as_str()),
        ) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            _ => a
                .space_name
                .to_lowercase()
                .cmp(&b.space_name.to_lowercase()),
        }
    });
    let personal = match rakazo_db::messaging_installations::can_link_personal(
        &deps.pool,
        user_id,
        ctx.actor.space_id.as_str(),
        PROVIDER,
    )
    .await
    {
        Ok(personal) => personal,
        Err(err) => return error_response(db_error(err)),
    };
    let installations = listed
        .iter()
        .map(|row| MessagingInstallationSummary {
            id: Id::new(row.id.clone()).expect("installation id from the database"),
            provider: row.provider.clone(),
            workspace_name: row.workspace_name.clone(),
            bot_id: Id::new(row.bot_id.clone()).expect("bot id from the database"),
            bot_name: row.bot_name.clone(),
            bots: Some(
                bots.iter()
                    .filter(|bot| bot.space_id == row.space_id)
                    .map(bot_choice)
                    .collect(),
            ),
        })
        .collect();
    success(
        serde_json::to_value(MessagingInstallationsStatus {
            available: true,
            personal_link_available: Some(personal),
            installations,
            bots: Some(bots.iter().map(bot_choice).collect()),
        })
        .expect("static status serializes"),
    )
}

/// `messaging/installations/start` (I3/I4/I5): resolve
/// the bot, store the session by digest, answer the
/// authorize address.
async fn installations_start(
    State(deps): State<Arc<InstallPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let Some(slack) = &deps.slack else {
        return error_response(unavailable());
    };
    let parsed: MessagingStartInput = match parse_input(&body) {
        Ok(parsed) => parsed,
        Err(err) => return error_response(err),
    };
    let user_id = ctx.actor.user_id.as_str();
    let resolved = match &parsed.bot_id {
        Some(bot_id) => {
            rakazo_db::messaging_installations::resolve_chosen_bot(
                &deps.pool,
                user_id,
                bot_id.as_str(),
            )
            .await
        }
        None => {
            rakazo_db::messaging_installations::resolve_default_bot(
                &deps.pool,
                user_id,
                ctx.actor.space_id.as_str(),
            )
            .await
        }
    };
    let (bot_row, space_id) = match resolved {
        Ok(Some(row)) => row,
        Ok(None) => return error_response(bot_not_found()),
        Err(err) => return error_response(db_error(err)),
    };
    let state = random_hex(32);
    let digest = install_state_digest(&state);
    let expires_at = chrono::Utc::now() + chrono::Duration::minutes(INSTALL_SESSION_MINUTES);
    if let Err(err) = rakazo_db::messaging_installations::create_session(
        &deps.pool, &digest, PROVIDER, &space_id, user_id, &bot_row, expires_at,
    )
    .await
    {
        return error_response(db_error(err));
    }
    success(json!({ "url": slack.authorize_url(&state) }))
}

/// `remove` input (TS `IdInput` shape).
#[derive(Clone, Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstallationIdInput {
    id: Id,
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("system random source unavailable");
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `messaging/installations/complete` (I6): claim the
/// session, recheck the bot, exchange the code, then
/// seal and write. Refusals carry no detail (I11).
async fn installations_complete(
    State(deps): State<Arc<InstallPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let Some(slack) = &deps.slack else {
        return error_response(unavailable());
    };
    let parsed: MessagingCompleteInput = match parse_input(&body) {
        Ok(parsed) => parsed,
        Err(err) => return error_response(err),
    };
    if parsed.state.trim().is_empty()
        || parsed.state.len() > 64
        || parsed.code.trim().is_empty()
        || parsed.code.len() > 4096
    {
        return error_response(refused());
    }
    let user_id = ctx.actor.user_id.as_str();
    let digest = install_state_digest(&parsed.state);
    let claimed = match rakazo_db::messaging_installations::claim_session(
        &deps.pool, &digest, user_id, PROVIDER,
    )
    .await
    {
        Ok(claimed) => claimed,
        Err(err) => return error_response(db_error(err)),
    };
    let Some((space_id, bot_id)) = claimed else {
        return error_response(refused());
    };
    let available = match rakazo_db::messaging_installations::bot_still_available(
        &deps.pool, user_id, &space_id, &bot_id,
    )
    .await
    {
        Ok(available) => available,
        Err(err) => return error_response(db_error(err)),
    };
    if !available {
        return error_response(refused());
    }
    let installed = match slack.exchange(&parsed.code).await {
        Ok(installed) => installed,
        Err(ExchangeError::Refused) => return error_response(refused()),
        Err(ExchangeError::Fault(message)) => {
            return error_response(RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message,
                status: 500,
            });
        }
    };
    let existing = match rakazo_db::messaging_installations::find_by_workspace(
        &deps.pool,
        PROVIDER,
        &installed.team_id,
    )
    .await
    {
        Ok(existing) => existing,
        Err(err) => return error_response(db_error(err)),
    };
    if let Some(row) = &existing
        && (row.space_id != space_id || row.user_id != user_id)
    {
        return error_response(refused());
    }
    let installation_id = existing
        .as_ref()
        .map(|row| row.id.clone())
        .unwrap_or_else(|| format!("installation_{}", random_hex(10)));
    let ciphertext = match &deps.encryption_key {
        Some(key) => seal_secret(key, &installation_id, &installed.bot_token),
        None => installed.bot_token.clone(),
    };
    let new = rakazo_db::messaging_installations::NewInstallation {
        id: installation_id,
        provider: PROVIDER.to_owned(),
        workspace_id: installed.team_id.clone(),
        workspace_name: installed.team_name.clone(),
        ciphertext,
        space_id: space_id.clone(),
        user_id: user_id.to_owned(),
        bot_id: bot_id.clone(),
        owner_address: installed.user_id,
    };
    match rakazo_db::messaging_installations::write_completed_installation(
        &deps.pool,
        &new,
        existing.as_ref(),
    )
    .await
    {
        Ok(rakazo_db::messaging_installations::CompleteWrite::Done) => {
            success(json!({ "ok": true }))
        }
        // Changed or raced into existence: refused (I14/I15).
        Ok(_) => error_response(refused()),
        Err(err) => error_response(db_error(err)),
    }
}

/// `messaging/installations/remove` (I22): an unknown id
/// is already gone.
async fn installations_remove(
    State(deps): State<Arc<InstallPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    if deps.slack.is_none() {
        return error_response(unavailable());
    }
    let parsed: InstallationIdInput = match parse_input(&body) {
        Ok(parsed) => parsed,
        Err(err) => return error_response(err),
    };
    match rakazo_db::messaging_installations::remove_installation(
        &deps.pool,
        ctx.actor.user_id.as_str(),
        parsed.id.as_str(),
    )
    .await
    {
        Ok(rakazo_db::messaging_installations::RemoveOutcome::Changed) => {
            error_response(RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "messaging installation changed during removal".to_owned(),
                status: 500,
            })
        }
        Ok(_) => success(json!({ "ok": true })),
        Err(err) => error_response(db_error(err)),
    }
}

/// `messaging/installations/setBot` (I19): hand the
/// workspace to another of the caller's bots.
async fn installations_set_bot(
    State(deps): State<Arc<InstallPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    if deps.slack.is_none() {
        return error_response(unavailable());
    }
    let parsed: MessagingInstallationRefInput = match parse_input(&body) {
        Ok(parsed) => parsed,
        Err(err) => return error_response(err),
    };
    let Some(bot_id) = &parsed.bot_id else {
        return error_response(refused());
    };
    match rakazo_db::messaging_installations::set_bot(
        &deps.pool,
        ctx.actor.user_id.as_str(),
        parsed.id.as_str(),
        bot_id.as_str(),
    )
    .await
    {
        Ok(rakazo_db::messaging_installations::SetBotOutcome::Done) => {
            success(json!({ "ok": true }))
        }
        Ok(rakazo_db::messaging_installations::SetBotOutcome::WorkspaceNotFound) => {
            error_response(workspace_not_found())
        }
        Ok(rakazo_db::messaging_installations::SetBotOutcome::BotNotFound) => {
            error_response(bot_not_found())
        }
        Ok(rakazo_db::messaging_installations::SetBotOutcome::Changed) => {
            error_response(RpcError {
                code: "INTERNAL_SERVER_ERROR",
                message: "Workspace connection changed; try again".to_owned(),
                status: 500,
            })
        }
        Err(err) => error_response(db_error(err)),
    }
}

/// The Slack callback (I24): see the browser back to the
/// web app's callback page with the query unchanged.
async fn slack_callback(
    State(deps): State<Arc<InstallPgDeps>>,
    RawQuery(query): RawQuery,
) -> Response {
    let base = format!(
        "{}/messaging/slack/callback",
        deps.web_origin.trim_end_matches('/')
    );
    let location = match &query {
        Some(query) if !query.is_empty() => format!("{base}?{query}"),
        _ => base,
    };
    // TS `c.redirect(url)` is a 302; axum's `Redirect::to`
    // is 303, so the status is set explicitly.
    let mut response = Response::new(axum::body::Body::empty());
    *response.status_mut() = StatusCode::FOUND;
    response.headers_mut().insert(
        axum::http::header::LOCATION,
        axum::http::HeaderValue::from_str(&location).expect("location is a valid header value"),
    );
    response
}
