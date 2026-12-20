//! The ten account procedures on PostgreSQL (MSG-3):
//! `messaging/status`, `messaging/link/start`,
//! `messaging/identities/{setBot,unlink}`,
//! `messaging/channels/{list,respond,leave}` and
//! `messaging/connections/{list,respond,revoke}`. TS
//! source: `apps/api/src/routes/messaging.ts`; the
//! repository half is `crates/db/src/messaging_accounts.rs`
//! and `crates/db/src/messaging_connections_agents.rs`.
//! In memory mode `rpc_messaging2` answers the same paths.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::MessagingMountOptions;
use rakazo_contracts::ids::Id;
use rakazo_contracts::integrations::{
    MessagingAgentConnection, MessagingChannelBot, MessagingChannelMembership,
    MessagingChannelMembershipStatus, MessagingChannelRespondInput,
    MessagingConnectionRespondInput, MessagingLinkStartOutput, MessagingLinkedIdentity,
    MessagingSetBotInput, MessagingStatus, MessagingStatusInput,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::auth_guard::ActorContext;
use crate::rpc::RpcError;

/// Everything the Postgres account routes need.
pub struct AccountsPgDeps {
    pool: PgPool,
    encryption_key: Option<String>,
}

impl AccountsPgDeps {
    pub fn new(pool: PgPool, encryption_key: Option<String>) -> Self {
        Self {
            pool,
            encryption_key,
        }
    }

    pub fn from_env(pool: PgPool) -> Self {
        Self::new(
            pool,
            std::env::var("ENCRYPTION_KEY")
                .ok()
                .filter(|v| !v.trim().is_empty()),
        )
    }

    /// The live platform registry (TS `resolveProviders` /
    /// `resolveAddresses`): rebuilt per call from the
    /// process environment and the deployment-connections
    /// store, as the worker builds it at startup.
    fn registry(&self) -> Result<MessagingRegistry, RpcError> {
        let source: BTreeMap<String, String> = std::env::vars().collect();
        MessagingRegistry::new(
            &source,
            MessagingMountOptions::default(),
            Arc::new(
                rakazo_db::messaging_connections::PgMessagingConnections::new(
                    self.pool.clone(),
                    self.encryption_key.clone().unwrap_or_default(),
                ),
            ),
        )
        .map_err(|_| internal())
    }
}

/// The ten procedures (MSG-3). Merged over the memory
/// router with those paths removed in PostgreSQL mode.
pub fn router(pool: PgPool) -> Router {
    Router::new()
        .route("/rpc/messaging/status", post(status))
        .route("/rpc/messaging/link/start", post(link_start))
        .route("/rpc/messaging/identities/setBot", post(identities_set_bot))
        .route("/rpc/messaging/identities/unlink", post(identities_unlink))
        .route("/rpc/messaging/channels/list", post(channels_list))
        .route("/rpc/messaging/channels/respond", post(channels_respond))
        .route("/rpc/messaging/channels/leave", post(channels_leave))
        .route("/rpc/messaging/connections/list", post(connections_list))
        .route(
            "/rpc/messaging/connections/respond",
            post(connections_respond),
        )
        .route(
            "/rpc/messaging/connections/revoke",
            post(connections_revoke),
        )
        .with_state(Arc::new(AccountsPgDeps::from_env(pool)))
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

fn internal() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal server error".to_owned(),
        status: 500,
    }
}

fn not_found(what: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{what} not found"),
        status: 404,
    }
}

fn refused() -> RpcError {
    RpcError::bad_request("Bad Request")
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
    tracing::error!(%error, "messaging accounts query failed");
    internal()
}

fn env_nonempty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

fn to_id(value: &str) -> Id {
    Id::new(value.to_owned()).expect("id from the database")
}

async fn identity_dto(
    pool: &PgPool,
    identity: &rakazo_db::messaging_accounts::MessagingIdentity,
) -> Result<MessagingLinkedIdentity, RpcError> {
    let bot_name: Option<String> = sqlx::query_scalar(r#"SELECT name FROM bots WHERE id = $1"#)
        .bind(&identity.bot_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| db_error(rakazo_db::error::DbError::from(e)))?;
    Ok(MessagingLinkedIdentity {
        id: to_id(&identity.id),
        provider: identity.provider.clone(),
        address: identity.address.clone(),
        display_name: identity
            .display_name
            .clone()
            .filter(|name| !name.is_empty()),
        bot_id: to_id(&identity.bot_id),
        bot_name: bot_name.unwrap_or_default(),
        workspace_space_id: identity
            .installation_id
            .as_ref()
            .map(|_| to_id(&identity.space_id)),
    })
}

/// `messaging/status` (A1-A6).
async fn status(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingStatusInput = if body.is_empty() {
        MessagingStatusInput {
            include_linkable_bots: None,
        }
    } else {
        match parse_input::<MessagingStatusInput>(&body) {
            Ok(input) => input,
            Err(err) => return error_response(err),
        }
    };
    let pool = &deps.pool;
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let space_id = ctx.actor.space_id.as_str().to_owned();

    let identities =
        match rakazo_db::messaging_account_procedures::list_identities_for_user(pool, &user_id)
            .await
        {
            Ok(rows) => rows,
            Err(err) => return error_response(db_error(err)),
        };
    let identity_dtos: Vec<MessagingLinkedIdentity> = identities
        .iter()
        .map(|row| MessagingLinkedIdentity {
            id: to_id(&row.id),
            provider: row.provider.clone(),
            address: row.address.clone(),
            display_name: row.display_name.clone().filter(|name| !name.is_empty()),
            bot_id: to_id(&row.bot_id),
            bot_name: row.bot_name.clone(),
            workspace_space_id: row.installation_id.as_ref().map(|_| to_id(&row.space_id)),
        })
        .collect();

    let registry = match deps.registry() {
        Ok(registry) => registry,
        Err(err) => return error_response(err),
    };
    let providers: Vec<String> = registry
        .platforms()
        .await
        .into_iter()
        .map(|platform| platform.provider)
        .collect();
    let addresses = registry.addresses().await;
    let workspace_provider = slack_workspace_provider();
    let enabled = !providers.is_empty() || workspace_provider.is_some();
    let open_signup = std::env::var("MESSAGING_OPEN_SIGNUP").is_ok_and(|v| v == "true");

    let (linkable_bots, has_workspace_bot) = if input.include_linkable_bots == Some(true) {
        let bots = match rakazo_db::messaging_account_procedures::list_linkable_bots(pool, &user_id)
            .await
        {
            Ok(bots) => bots,
            Err(err) => return error_response(db_error(err)),
        };
        let has_workspace_bot = bots
            .iter()
            .any(|bot| bot.space_id == space_id && bot.user_id == user_id);
        let linked: HashSet<&str> = identities.iter().map(|row| row.bot_id.as_str()).collect();
        let list = bots
            .iter()
            .filter(|bot| !linked.contains(bot.id.as_str()))
            .map(|bot| rakazo_contracts::integrations::MessagingLinkableBot {
                id: to_id(&bot.id),
                name: bot.name.clone(),
                space_id: to_id(&bot.space_id),
                space_name: bot.space_name.clone(),
            })
            .collect();
        (Some(list), Some(has_workspace_bot))
    } else {
        (None, None)
    };

    let channel_bots = match channel_bots_for_status(
        pool,
        &user_id,
        &space_id,
        &providers,
        workspace_provider.as_deref(),
    )
    .await
    {
        Ok(bots) => bots,
        Err(err) => return error_response(db_error(err)),
    };

    let value = match serde_json::to_value(MessagingStatus {
        enabled,
        providers,
        addresses: Some(addresses),
        open_signup,
        identities: identity_dtos,
        linkable_bots,
        has_workspace_bot,
        channel_bots: (!channel_bots.is_empty()).then_some(channel_bots),
        workspace_providers: workspace_provider.map(|provider| vec![provider]),
    }) {
        Ok(value) => value,
        Err(_) => return error_response(internal()),
    };
    success(value)
}

/// The workspace provider when the Slack app registration
/// is configured (TS `messagingInstallations` presence).
fn slack_workspace_provider() -> Option<String> {
    match (
        env_nonempty("SLACK_CLIENT_ID"),
        env_nonempty("SLACK_CLIENT_SECRET"),
        env_nonempty("SLACK_SIGNING_SECRET"),
        env_nonempty("API_URL"),
    ) {
        (Some(_), Some(_), Some(_), Some(_)) => Some("slack".to_owned()),
        _ => None,
    }
}

/// A5/A6: the configured channel bot's pairs first, then
/// the current space's external-conversation rooms.
async fn channel_bots_for_status(
    pool: &PgPool,
    user_id: &str,
    space_id: &str,
    providers: &[String],
    workspace_provider: Option<&str>,
) -> Result<Vec<MessagingChannelBot>, rakazo_db::error::DbError> {
    let mut pairs: Vec<MessagingChannelBot> = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    let configured_bot =
        env_nonempty("TEAM_CHAT_BOT_ID").or_else(|| env_nonempty("SLACK_RAKAZO_BOT_ID"));
    if let Some(bot_id) = configured_bot {
        let owns: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM bots
               WHERE id = $1 AND "userId" = $2 AND "archivedAt" IS NULL)"#,
        )
        .bind(&bot_id)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
        if owns {
            for provider in providers {
                // `carries`: the team-chat surface predicate
                // over a non-direct event (slack/emulator).
                let carries = provider == "slack" || provider == "teamchat-emulator";
                if Some(provider.as_str()) == workspace_provider || !carries {
                    continue;
                }
                if seen.insert((bot_id.clone(), provider.clone())) {
                    pairs.push(MessagingChannelBot {
                        bot_id: to_id(&bot_id),
                        provider: provider.clone(),
                    });
                }
            }
        }
    }
    let rooms: Vec<(String, String)> = match workspace_provider {
        Some(workspace) => {
            sqlx::query_as(
                r#"SELECT DISTINCT ec."botId", ec.provider
               FROM external_conversations ec
               JOIN bots b ON b.id = ec."botId"
               WHERE ec."spaceId" = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
                 AND (ec.provider <> $3
                      OR EXISTS (SELECT 1 FROM messaging_installations mi
                                 WHERE mi."spaceId" = $1 AND mi.provider = $3
                                   AND mi."workspaceId" = ec."workspaceId"
                                   AND ec."externalKey" LIKE mi.id || ':%'))
               ORDER BY ec."botId" ASC, ec.provider ASC"#,
            )
            .bind(space_id)
            .bind(user_id)
            .bind(workspace)
            .fetch_all(pool)
            .await?
        }
        None => {
            sqlx::query_as(
                r#"SELECT DISTINCT ec."botId", ec.provider
               FROM external_conversations ec
               JOIN bots b ON b.id = ec."botId"
               WHERE ec."spaceId" = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
               ORDER BY ec."botId" ASC, ec.provider ASC"#,
            )
            .bind(space_id)
            .bind(user_id)
            .fetch_all(pool)
            .await?
        }
    };
    for (bot_id, provider) in rooms {
        if !providers.contains(&provider) {
            continue;
        }
        if seen.insert((bot_id.clone(), provider.clone())) {
            pairs.push(MessagingChannelBot {
                bot_id: to_id(&bot_id),
                provider,
            });
        }
    }
    Ok(pairs)
}

/// `messaging/link/start` (A7-A10).
async fn link_start(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingLinkStartInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let pool = &deps.pool;
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let bot = match rakazo_db::messaging_account_procedures::find_linkable_bot(
        pool,
        input.bot_id.as_str(),
        &user_id,
    )
    .await
    {
        Ok(bot) => bot,
        Err(err) => return error_response(db_error(err)),
    };
    let Some((bot_space_id, conversation_mode)) = bot else {
        return error_response(not_found("Bot"));
    };
    let private = conversation_mode == "private";
    let linked = match rakazo_db::messaging_account_procedures::bot_has_identity(
        pool,
        input.bot_id.as_str(),
        private.then_some(user_id.as_str()),
    )
    .await
    {
        Ok(linked) => linked,
        Err(err) => return error_response(db_error(err)),
    };
    if linked {
        return error_response(RpcError::bad_request(
            "That bot is already linked to a chat app; unlink it first.",
        ));
    }
    let (code, expires_at) = match rakazo_db::messaging_account_procedures::issue_link_code(
        pool,
        &user_id,
        &bot_space_id,
        input.bot_id.as_str(),
    )
    .await
    {
        Ok(issued) => issued,
        Err(err) => return error_response(db_error(err)),
    };
    let shared = !private
        && match rakazo_db::messaging_account_procedures::space_is_shared(pool, &bot_space_id).await
        {
            Ok(shared) => shared,
            Err(err) => return error_response(db_error(err)),
        };
    let output = MessagingLinkStartOutput {
        code: rakazo_db::messaging_account_procedures::format_link_code(&code),
        expires_at: expires_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        shared: shared.then_some(true),
    };
    match serde_json::to_value(output) {
        Ok(value) => success(value),
        Err(_) => error_response(internal()),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagingLinkStartInput {
    bot_id: Id,
}

/// `messaging/identities/setBot` (A15).
async fn identities_set_bot(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingSetBotInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let pool = &deps.pool;
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let space_id = ctx.actor.space_id.as_str().to_owned();
    let identity = match rakazo_db::messaging_account_procedures::load_own_identity(
        pool,
        input.identity_id.as_str(),
        &user_id,
    )
    .await
    {
        Ok(identity) => identity,
        Err(err) => return error_response(db_error(err)),
    };
    let Some(identity) = identity else {
        return error_response(not_found("Identity"));
    };
    if identity.installation_id.is_some() && identity.space_id != space_id {
        return error_response(RpcError::bad_request(
            "Pick a bot in the space this Slack workspace is connected to.",
        ));
    }
    let linkable = match rakazo_db::messaging_account_procedures::bot_linkable_in_space(
        pool,
        input.bot_id.as_str(),
        &space_id,
        &user_id,
    )
    .await
    {
        Ok(linkable) => linkable,
        Err(err) => return error_response(db_error(err)),
    };
    if !linkable {
        return error_response(not_found("Bot"));
    }
    let outcome = match rakazo_db::messaging_account_procedures::link_identity_to_bot(
        pool,
        input.identity_id.as_str(),
        input.bot_id.as_str(),
        &space_id,
        &user_id,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return error_response(db_error(err)),
    };
    use rakazo_db::messaging_account_procedures::SetBotOutcome;
    match outcome {
        SetBotOutcome::Updated(updated) => match identity_dto(pool, &updated).await {
            Ok(dto) => match serde_json::to_value(dto) {
                Ok(value) => success(value),
                Err(_) => error_response(internal()),
            },
            Err(err) => error_response(err),
        },
        SetBotOutcome::NotLinkable => error_response(not_found("Bot")),
        SetBotOutcome::AlreadyLinked => error_response(RpcError::bad_request(
            "That bot is already linked to a chat app.",
        )),
    }
}

/// `messaging/identities/unlink` (A16).
async fn identities_unlink(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: IdentityRefInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let user_id = ctx.actor.user_id.as_str().to_owned();
    match rakazo_db::messaging_account_procedures::unlink_identity(
        &deps.pool,
        input.identity_id.as_str(),
        &user_id,
    )
    .await
    {
        Ok(true) => success(json!({ "ok": true })),
        Ok(false) => error_response(not_found("Identity")),
        Err(err) => error_response(db_error(err)),
    }
}

fn channel_dto(
    row: rakazo_db::messaging_account_procedures::ChannelMembershipRow,
) -> Result<MessagingChannelMembership, RpcError> {
    let status = match row.status.as_str() {
        "invited" => MessagingChannelMembershipStatus::Invited,
        "approved" => MessagingChannelMembershipStatus::Approved,
        "declined" => MessagingChannelMembershipStatus::Declined,
        "left" => MessagingChannelMembershipStatus::Left,
        _ => return Err(internal()),
    };
    Ok(MessagingChannelMembership {
        id: to_id(&row.id),
        channel_id: to_id(&row.channel_id),
        identity_id: to_id(&row.identity_id),
        provider: row.provider,
        name: row.name,
        status,
        member_count: row.member_count,
    })
}

async fn user_identity_ids(pool: &PgPool, user_id: &str) -> Result<Vec<String>, RpcError> {
    sqlx::query_scalar(r#"SELECT id FROM messaging_identities WHERE "userId" = $1"#)
        .bind(user_id)
        .fetch_all(pool)
        .await
        .map_err(|e| db_error(rakazo_db::error::DbError::from(e)))
}

/// `messaging/channels/list` (A17).
async fn channels_list(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let rows = match rakazo_db::messaging_account_procedures::list_channel_memberships(
        &deps.pool, &user_id,
    )
    .await
    {
        Ok(rows) => rows,
        Err(err) => return error_response(db_error(err)),
    };
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        match channel_dto(row) {
            Ok(dto) => out.push(dto),
            Err(err) => return error_response(err),
        }
    }
    match serde_json::to_value(out) {
        Ok(value) => success(value),
        Err(_) => error_response(internal()),
    }
}

/// `messaging/channels/respond` (A18).
async fn channels_respond(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingChannelRespondInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let ids = match user_identity_ids(&deps.pool, &user_id).await {
        Ok(ids) => ids,
        Err(err) => return error_response(err),
    };
    let row = match rakazo_db::messaging_account_procedures::respond_channel(
        &deps.pool,
        input.membership_id.as_str(),
        &ids,
        input.accept,
    )
    .await
    {
        Ok(row) => row,
        Err(err) => return error_response(db_error(err)),
    };
    let Some(row) = row else {
        return error_response(not_found("Membership"));
    };
    match channel_dto(row) {
        Ok(dto) => match serde_json::to_value(dto) {
            Ok(value) => success(value),
            Err(_) => error_response(internal()),
        },
        Err(err) => error_response(err),
    }
}

/// `messaging/channels/leave` (A18).
async fn channels_leave(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingChannelMembershipRefInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let user_id = ctx.actor.user_id.as_str().to_owned();
    let ids = match user_identity_ids(&deps.pool, &user_id).await {
        Ok(ids) => ids,
        Err(err) => return error_response(err),
    };
    match rakazo_db::messaging_account_procedures::leave_channel(
        &deps.pool,
        input.membership_id.as_str(),
        &ids,
    )
    .await
    {
        Ok(true) => success(json!({ "ok": true })),
        Ok(false) => error_response(not_found("Membership")),
        Err(err) => error_response(db_error(err)),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityRefInput {
    identity_id: Id,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct MessagingChannelMembershipRefInput {
    membership_id: Id,
}

async fn connection_dto(
    pool: &PgPool,
    owned: &HashSet<String>,
    row: &rakazo_db::messaging_connections_agents::AgentConnectionRow,
) -> Result<MessagingAgentConnection, RpcError> {
    use rakazo_contracts::integrations::MessagingAgentConnectionStatus;
    let status = match row.status.as_str() {
        "pending" => MessagingAgentConnectionStatus::Pending,
        "approved" => MessagingAgentConnectionStatus::Approved,
        "declined" => MessagingAgentConnectionStatus::Declined,
        "revoked" => MessagingAgentConnectionStatus::Revoked,
        _ => return Err(internal()),
    };
    let incoming = owned.contains(&row.target_bot_id);
    let bot_id = if incoming {
        &row.target_bot_id
    } else {
        &row.requester_bot_id
    };
    if !incoming && row.status != "approved" {
        return Ok(MessagingAgentConnection {
            id: to_id(&row.id),
            bot_id: to_id(bot_id),
            peer_bot_name: "agent".to_owned(),
            peer_owner_label: "owner".to_owned(),
            status,
            incoming,
        });
    }
    let peer_bot_id = if incoming {
        &row.requester_bot_id
    } else {
        &row.target_bot_id
    };
    let peer_bot_name: Option<String> =
        sqlx::query_scalar(r#"SELECT name FROM bots WHERE id = $1"#)
            .bind(peer_bot_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| db_error(rakazo_db::error::DbError::from(e)))?;
    let peer_identity =
        rakazo_db::messaging_accounts::shared_bot_messaging_identity(pool, peer_bot_id)
            .await
            .map_err(db_error)?;
    let owner_name: Option<String> = match &peer_identity {
        Some(identity) => sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
            .bind(&identity.user_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| db_error(rakazo_db::error::DbError::from(e)))?,
        None => None,
    };
    let label = rakazo_core::search_text::display_name(owner_name.as_deref().unwrap_or(""), "");
    let first = label.split_whitespace().next().unwrap_or("").to_owned();
    Ok(MessagingAgentConnection {
        id: to_id(&row.id),
        bot_id: to_id(bot_id),
        peer_bot_name: peer_bot_name.unwrap_or_default(),
        peer_owner_label: first,
        status,
        incoming,
    })
}

async fn owned_bots(deps: &AccountsPgDeps, user_id: &str) -> Result<HashSet<String>, RpcError> {
    rakazo_db::messaging_connections_agents::own_linked_bot_ids(&deps.pool, user_id)
        .await
        .map(|ids| ids.into_iter().collect())
        .map_err(db_error)
}

/// `messaging/connections/list` (A19/A20).
async fn connections_list(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    _body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let owned = match owned_bots(&deps, ctx.actor.user_id.as_str()).await {
        Ok(owned) => owned,
        Err(err) => return error_response(err),
    };
    if owned.is_empty() {
        return success(json!([]));
    }
    let owned_vec: Vec<String> = owned.iter().cloned().collect();
    let rows =
        match rakazo_db::messaging_connections_agents::list_connections(&deps.pool, &owned_vec)
            .await
        {
            Ok(rows) => rows,
            Err(err) => return error_response(db_error(err)),
        };
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        match connection_dto(&deps.pool, &owned, row).await {
            Ok(dto) => out.push(dto),
            Err(err) => return error_response(err),
        }
    }
    match serde_json::to_value(out) {
        Ok(value) => success(value),
        Err(_) => error_response(internal()),
    }
}

/// `messaging/connections/respond` (A21/A22). The
/// confirmation row's send job is queued by `record_in`
/// in the same transaction; the worker drains it.
async fn connections_respond(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: MessagingConnectionRespondInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let owned = match owned_bots(&deps, ctx.actor.user_id.as_str()).await {
        Ok(owned) => owned,
        Err(err) => return error_response(err),
    };
    let owned_vec: Vec<String> = owned.iter().cloned().collect();
    let connection = match rakazo_db::messaging_connections_agents::load_pending_incoming(
        &deps.pool,
        input.connection_id.as_str(),
        &owned_vec,
    )
    .await
    {
        Ok(connection) => connection,
        Err(err) => return error_response(db_error(err)),
    };
    let Some(connection) = connection else {
        return error_response(not_found("Connection"));
    };
    // Reply-only eligibility resolves before the
    // transaction (TS preload), from the live registry.
    let reply_only: HashSet<String> = match deps.registry() {
        Ok(registry) => registry
            .platforms()
            .await
            .into_iter()
            .filter(|platform| platform.capabilities.reply_only)
            .map(|platform| platform.provider)
            .collect(),
        Err(err) => return error_response(err),
    };
    let outcome = match rakazo_db::messaging_connections_agents::respond_connection(
        &deps.pool,
        &connection,
        input.accept,
        &reply_only,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(err) => return error_response(db_error(err)),
    };
    use rakazo_db::messaging_connections_agents::RespondOutcome;
    match outcome {
        RespondOutcome::Updated(updated, _) => {
            match connection_dto(&deps.pool, &owned, &updated).await {
                Ok(dto) => match serde_json::to_value(dto) {
                    Ok(value) => success(value),
                    Err(_) => error_response(internal()),
                },
                Err(err) => error_response(err),
            }
        }
        RespondOutcome::NotFound => error_response(not_found("Connection")),
        RespondOutcome::Forbidden => error_response(RpcError {
            code: "FORBIDDEN",
            message: "Forbidden".to_owned(),
            status: 403,
        }),
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnectionRefInput {
    connection_id: Id,
}

/// `messaging/connections/revoke` (A23).
async fn connections_revoke(
    State(deps): State<Arc<AccountsPgDeps>>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    let ctx = match require_actor(actor) {
        Ok(ctx) => ctx,
        Err(err) => return error_response(err),
    };
    let input: ConnectionRefInput = match parse_input(&body) {
        Ok(input) => input,
        Err(err) => return error_response(err),
    };
    let owned = match owned_bots(&deps, ctx.actor.user_id.as_str()).await {
        Ok(owned) => owned,
        Err(err) => return error_response(err),
    };
    let owned_vec: Vec<String> = owned.iter().cloned().collect();
    let connection = match rakazo_db::messaging_connections_agents::load_revocable(
        &deps.pool,
        input.connection_id.as_str(),
        &owned_vec,
    )
    .await
    {
        Ok(connection) => connection,
        Err(err) => return error_response(db_error(err)),
    };
    let Some(connection) = connection else {
        return error_response(not_found("Connection"));
    };
    match rakazo_db::messaging_connections_agents::revoke_connection(&deps.pool, &connection).await
    {
        Ok(true) => success(json!({ "ok": true })),
        Ok(false) => error_response(not_found("Connection")),
        Err(err) => error_response(db_error(err)),
    }
}
