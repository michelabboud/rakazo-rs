//! The messaging webhook frame (TS
//! `mountMessagingWebhookRoutes` over the deployment,
//! installed and chat-SDK surfaces): one route per
//! provider, provider resolution before the body is
//! read, the 256 KiB body frame, then decode and route.
//! Answers wait for the sink (W8); a sink failure answers
//! 500 so the platform retries in full (W9).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::StreamExt;
use sqlx::PgPool;
use tokio::sync::Notify;

use crate::messaging_groups::MessagingGroupsState;
use crate::messaging_webhook_registry::{EnvWebhookRegistry, SlackBotIds, TelegramBotIdentities};
use rakazo_adapters::messaging_receive::{
    AlbumCollector, DecodeCtx, Decoded, InboundSink, Installation, NameLookup, PlatformConfig,
    PlatformFamily, Refused, SinkFailure, SlackInstallations, decode,
};
use rakazo_adapters::messaging_twa::{
    MessagingInboundEvent, MessagingInboundMessage, MessagingOutboundStatus,
};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_auth::content_rows::ContentKeyRing;

/// Bodies over this are refused before any read (W2).
pub const MAX_WEBHOOK_BODY_BYTES: usize = 256 * 1024;

/// How a provider resolved (TS deployment surface):
/// unknown, paused, or mounted with its facts.
pub enum ResolvedPlatform {
    Paused,
    Platform(Box<PlatformConfig>),
}

/// Mounted platforms by provider id (TS
/// `DeploymentMessagingSurface` + fallback registry).
pub trait WebhookRegistry: Send + Sync {
    fn resolve<'a>(
        &'a self,
        provider: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedPlatform>, SinkFailure>>;
}

/// The channel's bot for a team-chat event (W14).
pub trait ChannelBotResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        workspace_id: &'a str,
        conversation_key: &'a str,
        installation_bot_id: &'a str,
    ) -> BoxFuture<'a, Result<String, SinkFailure>>;
}

/// Wires the frame: registry, sink, album state,
/// installations, name lookups and the W14 resolver.
pub struct MessagingWebhookState {
    registry: Arc<dyn WebhookRegistry>,
    sink: Arc<dyn InboundSink>,
    albums: AlbumCollector,
    lark: rakazo_adapters::messaging_receive::lark::LarkState,
    whatsapp: rakazo_adapters::messaging_receive::whatsapp::WhatsAppState,
    teams: rakazo_adapters::messaging_receive::teams::TeamsState,
    installations: Arc<dyn SlackInstallations>,
    names: Arc<dyn NameLookup>,
    channel_bots: Arc<dyn ChannelBotResolver>,
    team_chat_bot_id: Option<String>,
    now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl MessagingWebhookState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        registry: Arc<dyn WebhookRegistry>,
        sink: Arc<dyn InboundSink>,
        installations: Arc<dyn SlackInstallations>,
        names: Arc<dyn NameLookup>,
        channel_bots: Arc<dyn ChannelBotResolver>,
        team_chat_bot_id: Option<String>,
        now: Arc<dyn Fn() -> i64 + Send + Sync>,
    ) -> Self {
        Self {
            registry,
            sink,
            albums: AlbumCollector::new(),
            lark: rakazo_adapters::messaging_receive::lark::LarkState::new(),
            whatsapp: rakazo_adapters::messaging_receive::whatsapp::WhatsAppState::new(),
            teams: rakazo_adapters::messaging_receive::teams::TeamsState::new(),
            installations,
            names,
            channel_bots,
            team_chat_bot_id,
            now,
        }
    }
}

/// Production wiring from the deployment environment.
pub fn router(
    pool: Option<PgPool>,
    ring: Option<Arc<ContentKeyRing>>,
    supervisor: Option<Arc<dyn crate::rpc_computer2::ComputerSupervisor>>,
) -> Router {
    router_with_state(state_from_env(pool, ring, supervisor))
}

/// The webhook routes over an explicit state (tests).
pub fn router_with_state(state: MessagingWebhookState) -> Router {
    let state = Arc::new(state);
    // MSG-13 polling delivers through this state (first wins).
    crate::telegram_polling::register_polling_state(state.clone());
    Router::new()
        .route("/api/v1/messaging/webhook/{provider}", any(webhook_h))
        .route("/api/v1/phone/webhook", axum::routing::post(sendblue_h))
        .with_state(state)
}

async fn sendblue_h(
    state: State<Arc<MessagingWebhookState>>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    handle_webhook(state, "sendblue", BTreeMap::new(), headers, req).await
}

async fn webhook_h(
    state: State<Arc<MessagingWebhookState>>,
    Path(provider): Path<String>,
    Query(query): Query<BTreeMap<String, String>>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    handle_webhook(state, &provider, query, headers, req).await
}

fn json_error(status: u16, message: &str) -> Response {
    (
        StatusCode::from_u16(status).expect("valid status"),
        axum::Json(serde_json::json!({ "error": message })),
    )
        .into_response()
}

fn text_response(status: u16, text: &str) -> Response {
    (
        StatusCode::from_u16(status).expect("valid status"),
        text.to_owned(),
    )
        .into_response()
}

fn failed() -> Response {
    text_response(500, "Inbound processing failed")
}

async fn handle_webhook(
    state: State<Arc<MessagingWebhookState>>,
    provider: &str,
    query: BTreeMap<String, String>,
    headers: HeaderMap,
    req: Request<Body>,
) -> Response {
    // Resolution before the body is read: unknown and
    // paused providers answer without consuming it (W1).
    let config = match state.registry.resolve(provider).await {
        Ok(Some(ResolvedPlatform::Paused)) => {
            return json_error(404, "Messaging provider paused");
        }
        Ok(Some(ResolvedPlatform::Platform(config))) => config,
        Ok(None) => return json_error(404, "Unknown provider"),
        Err(_) => return failed(),
    };

    // WhatsApp subscription verification (V1): a GET with
    // hub.mode=subscribe and the configured verify token
    // answers the challenge as text; anything else is 403.
    // Runs before the body frame: GET callbacks carry none.
    if req.method() == axum::http::Method::GET && config.family == PlatformFamily::WhatsApp {
        let expected = config
            .options
            .get("whatsappVerifyToken")
            .map(String::as_str)
            .unwrap_or_default();
        return match rakazo_adapters::messaging_rest::whatsapp_verify_challenge(&query, expected) {
            Some(challenge) => text_response(200, &challenge),
            None => text_response(403, "Forbidden"),
        };
    }

    // The body frame (W2): a declared length over the cap
    // answers before reading; the read itself is capped.
    if let Some(declared) = headers
        .get(axum::http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        && declared > MAX_WEBHOOK_BODY_BYTES
    {
        return text_response(413, "Payload too large");
    }
    let body = match read_capped(req.into_body(), MAX_WEBHOOK_BODY_BYTES).await {
        Ok(body) => body,
        Err(()) => return text_response(413, "Payload too large"),
    };
    let headers_map: BTreeMap<String, String> = headers
        .iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();

    let mut ctx = DecodeCtx {
        albums: &state.albums,
        installations: state.installations.as_ref(),
        names: state.names.as_ref(),
        budget: Default::default(),
        lark: &state.lark,
        whatsapp: &state.whatsapp,
        teams: &state.teams,
    };
    match decode(&config, &headers_map, &body, (state.now)(), &mut ctx).await {
        Decoded::Refused(Refused { status, text }) => text_response(status, &text),
        Decoded::Challenge(value) => axum::Json(value).into_response(),
        Decoded::Ignore => StatusCode::OK.into_response(),
        Decoded::NoContent => StatusCode::NO_CONTENT.into_response(),
        Decoded::Uninstalled { workspace_id } => {
            match state.installations.remove(&workspace_id).await {
                Ok(()) => StatusCode::OK.into_response(),
                Err(_) => failed(),
            }
        }
        Decoded::Events(events) => {
            match crate::telegram_polling::route_events(&state, events).await {
                Ok(()) => StatusCode::OK.into_response(),
                Err(_) => failed(),
            }
        }
    }
}

async fn read_capped(body: Body, cap: usize) -> Result<Vec<u8>, ()> {
    let mut stream = body.into_data_stream();
    let mut bytes = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|_| ())?;
        if bytes.len() + chunk.len() > cap {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

impl MessagingWebhookState {
    /// One polled Telegram update through the same decode
    /// and sink as a webhook (MSG-13 Y5): the configured
    /// secret header is presented by this process itself,
    /// since the update arrived over the bot-token API.
    /// A refusal or sink failure is an error so the poller
    /// keeps the update for its retry.
    pub(crate) async fn deliver_telegram_update(
        &self,
        config: &PlatformConfig,
        body: &[u8],
    ) -> Result<(), SinkFailure> {
        let mut headers_map: BTreeMap<String, String> = BTreeMap::new();
        if let Some(secret) = &config.webhook_secret {
            headers_map.insert("x-telegram-bot-api-secret-token".to_owned(), secret.clone());
        }
        let mut ctx = DecodeCtx {
            albums: &self.albums,
            installations: self.installations.as_ref(),
            names: self.names.as_ref(),
            budget: Default::default(),
            lark: &self.lark,
            whatsapp: &self.whatsapp,
            teams: &self.teams,
        };
        match decode(config, &headers_map, body, (self.now)(), &mut ctx).await {
            Decoded::Refused(Refused { text, .. }) => Err(SinkFailure(text)),
            Decoded::Challenge(_)
            | Decoded::Ignore
            | Decoded::NoContent
            | Decoded::Uninstalled { .. } => Ok(()),
            Decoded::Events(events) => crate::telegram_polling::route_events(self, events).await,
        }
    }
}

/// W13 routing: status events and the team-chat branches
/// first, then direct versus group.
pub(crate) async fn route_event(
    state: &MessagingWebhookState,
    event: MessagingInboundEvent,
) -> Result<(), SinkFailure> {
    match event {
        MessagingInboundEvent::Status(status) => state.sink.status(status).await,
        MessagingInboundEvent::Message(mut message) => {
            // TS surface: a label equal to the sender id is
            // no label at all.
            if message.from_label.as_deref() == Some(message.from.as_str()) {
                message.from_label = None;
            }
            if message.installation_bot_id.is_some() && !message.is_direct {
                let Some(installation_id) = message.installation_id.clone() else {
                    return Ok(());
                };
                let Some(workspace_id) = message.workspace_id.clone() else {
                    return Ok(());
                };
                let conversation_key = message
                    .conversation_key
                    .clone()
                    .unwrap_or_else(|| message.thread_id.clone());
                let installation_bot_id =
                    message.installation_bot_id.clone().expect("checked above");
                let _ = installation_id;
                let bot_id = state
                    .channel_bots
                    .resolve(&workspace_id, &conversation_key, &installation_bot_id)
                    .await?;
                return state.sink.team_chat(message, bot_id).await;
            }
            if message.installation_bot_id.is_none()
                && state.team_chat_bot_id.is_some()
                && !message.is_direct
                && (message.provider == "slack" || message.workspace_id.is_some())
            {
                let bot_id = state.team_chat_bot_id.clone().expect("checked above");
                return state.sink.team_chat(message, bot_id).await;
            }
            if message.is_direct {
                state.sink.direct(message).await
            } else {
                state.sink.group(message).await
            }
        }
    }
}

/// Concurrent deliveries of one message (an album's
/// parts, a platform retry racing itself) share one
/// sink execution and its outcome; a later delivery
/// runs again (W8/W9, W20).
pub struct SharedSink {
    inner: Arc<dyn InboundSink>,
    inflight: StdMutex<HashMap<String, Arc<InflightCall>>>,
}

struct InflightCall {
    done: Notify,
    result: StdMutex<Option<Result<(), SinkFailure>>>,
}

impl SharedSink {
    pub fn new(inner: Arc<dyn InboundSink>) -> Self {
        Self {
            inner,
            inflight: StdMutex::new(HashMap::new()),
        }
    }

    async fn shared<Fut>(&self, key: String, fut: Fut) -> Result<(), SinkFailure>
    where
        Fut: std::future::Future<Output = Result<(), SinkFailure>> + Send,
    {
        let (entry, owner) = {
            let mut inflight = self.inflight.lock().expect("inflight sink lock");
            match inflight.get(&key) {
                Some(entry) => (entry.clone(), false),
                None => {
                    let entry = Arc::new(InflightCall {
                        done: Notify::new(),
                        result: StdMutex::new(None),
                    });
                    inflight.insert(key.clone(), entry.clone());
                    (entry, true)
                }
            }
        };
        if owner {
            let result = fut.await;
            *entry.result.lock().expect("inflight result lock") = Some(result.clone());
            entry.done.notify_waiters();
            // Album parts and racing retries wake together
            // but reach the sink one by one; keep the
            // finished entry shareable briefly so every
            // twin reads this one execution and its outcome
            // (W20). A redelivery arrives after this answer,
            // when the entry is gone, and runs again (W9).
            tokio::time::sleep(std::time::Duration::from_millis(75)).await;
            let mut inflight = self.inflight.lock().expect("inflight sink lock");
            if inflight
                .get(&key)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                inflight.remove(&key);
            }
            result
        } else {
            let notified = entry.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            loop {
                let settled = entry.result.lock().expect("inflight result lock").clone();
                if let Some(result) = settled {
                    return result;
                }
                notified.as_mut().await;
            }
        }
    }
}

impl InboundSink for SharedSink {
    fn direct<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let key = format!("{}:{}", event.provider, event.handle);
            let fut = self.inner.direct(event);
            self.shared(key, fut).await
        })
    }

    fn group<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let key = format!("{}:{}", event.provider, event.handle);
            let fut = self.inner.group(event);
            self.shared(key, fut).await
        })
    }

    fn team_chat<'a>(
        &'a self,
        event: MessagingInboundMessage,
        bot_id: String,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let key = format!("{}:{}:{bot_id}", event.provider, event.handle);
            let fut = self.inner.team_chat(event, bot_id);
            self.shared(key, fut).await
        })
    }

    fn status<'a>(
        &'a self,
        event: MessagingOutboundStatus,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        self.inner.status(event)
    }
}

/// The production sink: group events to MSG-12's handler,
/// direct events to MSG-10's intake, team-chat events to
/// the MSG-14 bridge (one per bot and workspace).
pub struct MessagingWebhookSink {
    groups: Option<MessagingGroupsState>,
    direct: Option<Arc<crate::messaging_direct::MessagingDirectState>>,
    pool: Option<PgPool>,
    bridges: StdMutex<HashMap<String, Arc<crate::team_chat::TeamChatBridge>>>,
}

impl MessagingWebhookSink {
    pub fn new(
        groups: Option<MessagingGroupsState>,
        direct: Option<Arc<crate::messaging_direct::MessagingDirectState>>,
    ) -> Self {
        Self {
            groups,
            direct,
            pool: None,
            bridges: StdMutex::new(HashMap::new()),
        }
    }

    /// Production construction with the pool the delivery-status
    /// reports apply against (MSG-4 Q15/Q16).
    pub fn with_pool(
        groups: Option<MessagingGroupsState>,
        direct: Option<Arc<crate::messaging_direct::MessagingDirectState>>,
        pool: Option<PgPool>,
    ) -> Self {
        Self {
            groups,
            direct,
            pool,
            bridges: StdMutex::new(HashMap::new()),
        }
    }

    /// The bridge for one bot and connected workspace,
    /// created once (TS `bridgeFor`): a static bridge
    /// answers as the configured bot, an installation
    /// bridge checks its installation stays active.
    fn bridge_for(
        &self,
        direct: &Arc<crate::messaging_direct::MessagingDirectState>,
        event: &MessagingInboundMessage,
        bot_id: &str,
    ) -> Arc<crate::team_chat::TeamChatBridge> {
        let key = match &event.installation_id {
            Some(installation_id) => format!("{installation_id}:{bot_id}"),
            None => format!("static:{bot_id}"),
        };
        let mut bridges = self.bridges.lock().expect("bridge cache lock");
        bridges
            .entry(key)
            .or_insert_with(|| {
                let repo = match &direct.ring {
                    Some(ring) => rakazo_db::team_chat::TeamChatRepository::with_keyring(
                        direct.pool.clone(),
                        Some(ring.clone()),
                    ),
                    None => {
                        rakazo_db::team_chat::TeamChatRepository::new(direct.pool.clone())
                    }
                };
                Arc::new(crate::team_chat::TeamChatBridge::new(
                    Arc::new(repo),
                    direct.clone(),
                    bot_id.to_owned(),
                    event.installation_id.as_ref().map(|_| {
                        event.workspace_id.clone().unwrap_or_default()
                    }),
                    event.installation_id.clone(),
                ))
            })
            .clone()
    }
}

impl InboundSink for MessagingWebhookSink {
    fn direct<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let Some(direct) = &self.direct else {
                return Err(SinkFailure("direct messaging is not wired yet".into()));
            };
            direct.handle_direct(&event).await
        })
    }

    fn group<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let Some(groups) = &self.groups else {
                return Err(SinkFailure("group messaging is not wired yet".into()));
            };
            groups
                .handle_channel_event(&event)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            Ok(())
        })
    }

    fn team_chat<'a>(
        &'a self,
        event: MessagingInboundMessage,
        bot_id: String,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let Some(direct) = &self.direct else {
                return Err(SinkFailure("team chat is not wired yet".into()));
            };
            let bridge = self.bridge_for(direct, &event, &bot_id);
            match crate::team_chat::handle_team_chat_inbound(&bridge, &event).await? {
                true => Ok(()),
                // The mapping dropped the message: the
                // ordinary inbound path takes it (TS).
                false if event.is_direct => self.direct(event).await,
                false => self.group(event).await,
            }
        })
    }

    fn status<'a>(
        &'a self,
        event: MessagingOutboundStatus,
    ) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            // Signed delivery-status reports (MSG-4 Q15/Q16);
            // Slack and Telegram report none, so this is inert
            // for them. A database failure answers 500 so the
            // platform retries the report.
            if let Some(pool) = &self.pool {
                rakazo_db::messaging_delivery_status::apply_status(
                    pool,
                    &rakazo_db::messaging_delivery_status::DeliveryStatusEvent {
                        provider: event.provider,
                        handle: event.handle,
                        status: event.status,
                        transport: event.transport,
                        error_code: event.error_code,
                    },
                )
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            }
            Ok(())
        })
    }
}

/// Production state from the process environment.
pub fn state_from_env(
    pool: Option<PgPool>,
    ring: Option<Arc<ContentKeyRing>>,
    supervisor: Option<Arc<dyn crate::rpc_computer2::ComputerSupervisor>>,
) -> MessagingWebhookState {
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let secret_key = env
        .get("BETTER_AUTH_SECRET")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let slack_bots = Arc::new(SlackBotIds::new());
    let registry = Arc::new(EnvWebhookRegistry {
        env: env.clone(),
        pool: pool.clone(),
        secret_key: secret_key.clone(),
        slack_bots: slack_bots.clone(),
        telegram_bots: Arc::new(TelegramBotIdentities::new()),
    });
    let groups = pool.clone().map(|pool| match ring.clone() {
        Some(ring) => MessagingGroupsState::with_keyring(pool, ring),
        None => MessagingGroupsState::new(pool),
    });
    let direct = pool.clone().map(|pool| {
        let mut telegram_tokens: HashMap<String, String> = HashMap::new();
        if let Some(token) = env.get("TELEGRAM_BOT_TOKEN").map(|v| v.trim())
            && !token.is_empty()
        {
            telegram_tokens.insert("telegram".to_owned(), token.to_owned());
        }
        for bot in rakazo_adapters::messaging_rest::telegram_bots_from_env(&env) {
            telegram_tokens.insert(format!("telegram-{}", bot.name), bot.bot_token);
        }
        let slack_token = env
            .get("SLACK_BOT_TOKEN")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty());
        let receipts = Arc::new(crate::messaging_receipts::MessagingReceipts::new(Arc::new(
            crate::messaging_receipts::RestReceiptSender::new(
                slack_token.clone(),
                telegram_tokens.clone(),
            ),
        )));
        let open_signup = env
            .get("RAKAZO_MESSAGING_OPEN_SIGNUP")
            .is_some_and(|value| value.trim() == "true");
        let state = Arc::new(
            crate::messaging_direct::MessagingDirectState::new(
                pool.clone(),
                ring.clone(),
                receipts,
                supervisor.clone(),
                open_signup,
            )
            .with_file_tokens(Arc::new(EnvInboundFileTokens {
                telegram_tokens,
                slack_token,
                pool: Some(pool),
                secret_key: secret_key.clone(),
            })),
        );
        // One direct intake per process: the shutdown
        // path reaches it from here (MSG-11 F12).
        let _ = DIRECT_FOR_SHUTDOWN.set(Arc::clone(&state));
        state
    });
    let sink: Arc<dyn InboundSink> = Arc::new(SharedSink::new(Arc::new(
        MessagingWebhookSink::with_pool(groups, direct, pool.clone()),
    )));
    let installations: Arc<dyn SlackInstallations> = Arc::new(DbSlackInstallations {
        pool: pool.clone(),
        secret_key,
        bot_ids: slack_bots,
    });
    let team_chat_bot_id = env
        .get("TEAM_CHAT_BOT_ID")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .or_else(|| {
            env.get("SLACK_RAKAZO_BOT_ID")
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        });
    MessagingWebhookState::new(
        registry,
        sink,
        installations,
        Arc::new(SlackNameLookup::new()),
        Arc::new(crate::team_chat::DbChannelBotResolver { pool }),
        team_chat_bot_id,
        Arc::new(|| chrono::Utc::now().timestamp()),
    )
}

/// The one direct intake of this process, for the
/// shutdown hand-off (MSG-11 F12). Set by
/// `state_from_env`; the first state wins.
static DIRECT_FOR_SHUTDOWN: std::sync::OnceLock<
    Arc<crate::messaging_direct::MessagingDirectState>,
> = std::sync::OnceLock::new();

/// The direct intake to hand off at shutdown, if this
/// process built one.
pub fn direct_for_shutdown() -> Option<Arc<crate::messaging_direct::MessagingDirectState>> {
    DIRECT_FOR_SHUTDOWN.get().cloned()
}

/// Bot tokens for inbound file downloads (MSG-11 F15):
/// Telegram tokens keyed by provider id, the Slack env
/// token for a plain mount, and a workspace installation's
/// sealed credential for an installed one.
pub struct EnvInboundFileTokens {
    telegram_tokens: HashMap<String, String>,
    slack_token: Option<String>,
    pool: Option<PgPool>,
    secret_key: Option<String>,
}

impl crate::messaging_intake::InboundFileTokens for EnvInboundFileTokens {
    fn token<'a>(
        &'a self,
        provider: &'a str,
        installation_id: Option<&'a str>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            if provider == "telegram" || provider.starts_with("telegram-") {
                return self.telegram_tokens.get(provider).cloned();
            }
            if provider != "slack" {
                return None;
            }
            if let Some(installation_id) = installation_id
                && let Some(pool) = &self.pool
            {
                let row: Option<String> = sqlx::query_scalar(
                    r#"SELECT ciphertext FROM messaging_installations WHERE id = $1"#,
                )
                .bind(installation_id)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten();
                if let Some(ciphertext) = row {
                    return open_installation_credential(
                        self.secret_key.as_deref(),
                        installation_id,
                        &ciphertext,
                    );
                }
                return None;
            }
            self.slack_token.clone()
        })
    }
}

/// Opens one sealed installation credential (TS
/// installation store): `plain:` rows predate sealing.
pub(crate) fn open_installation_credential(
    secret_key: Option<&str>,
    row_id: &str,
    ciphertext: &str,
) -> Option<String> {
    if let Some(plain) = ciphertext.strip_prefix("plain:") {
        return Some(plain.to_owned());
    }
    let env_key = std::env::var("BETTER_AUTH_SECRET").ok();
    let key = secret_key
        .filter(|key| !key.trim().is_empty())
        .or(env_key.as_deref())
        .filter(|key| !key.trim().is_empty())?;
    rakazo_auth::secret_seal::open_secret(key, row_id, ciphertext).ok()
}

/// Slack installations from the database: rows sealed
/// with the deployment secret (TS installation store).
pub struct DbSlackInstallations {
    pool: Option<PgPool>,
    secret_key: Option<String>,
    bot_ids: Arc<SlackBotIds>,
}

impl DbSlackInstallations {
    fn open_credential(&self, row_id: &str, ciphertext: &str) -> Result<String, SinkFailure> {
        if let Some(plain) = ciphertext.strip_prefix("plain:") {
            return Ok(plain.to_owned());
        }
        let key = self
            .secret_key
            .clone()
            .or_else(|| std::env::var("BETTER_AUTH_SECRET").ok())
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| SinkFailure("secret store is unavailable".into()))?;
        rakazo_auth::secret_seal::open_secret(&key, row_id, ciphertext)
            .map_err(|_| SinkFailure("installation credential could not be opened".into()))
    }
}

impl SlackInstallations for DbSlackInstallations {
    fn get<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Installation>, SinkFailure>> {
        Box::pin(async move {
            let Some(pool) = &self.pool else {
                return Err(SinkFailure("installations unavailable".into()));
            };
            let row =
                rakazo_db::messaging_installations::find_by_workspace(pool, "slack", workspace_id)
                    .await
                    .map_err(|error| SinkFailure(error.to_string()))?;
            let Some(row) = row else {
                return Ok(None);
            };
            let credential = self.open_credential(&row.id, &row.ciphertext)?;
            let bot_user_id = self.bot_ids.resolve(&credential).await;
            Ok(Some(Installation {
                id: row.id,
                workspace_id: row.workspace_id,
                space_id: row.space_id,
                bot_id: row.bot_id,
                credential,
                bot_user_id,
            }))
        })
    }

    fn remove<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, Result<(), SinkFailure>> {
        Box::pin(async move {
            let Some(pool) = &self.pool else {
                return Err(SinkFailure("installations unavailable".into()));
            };
            rakazo_db::messaging_installations::remove_workspace(pool, "slack", workspace_id)
                .await
                .map_err(|error| SinkFailure(error.to_string()))?;
            Ok(())
        })
    }
}

/// Slack channel and user names (W17, W19) with the
/// one-hour channel cache the TS adapter keeps. Failed
/// lookups are not cached.
pub struct SlackNameLookup {
    client: reqwest::Client,
    channels: StdMutex<HashMap<String, (Option<String>, std::time::Instant)>>,
    users: StdMutex<HashMap<String, String>>,
}

const CHANNEL_NAME_TTL: Duration = Duration::from_secs(3600);
const USER_NAME_CACHE_MAX: usize = 8192;

impl SlackNameLookup {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            channels: StdMutex::new(HashMap::new()),
            users: StdMutex::new(HashMap::new()),
        }
    }
}

impl Default for SlackNameLookup {
    fn default() -> Self {
        Self::new()
    }
}

impl NameLookup for SlackNameLookup {
    fn channel_name<'a>(
        &'a self,
        token: &'a str,
        channel_id: &'a str,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let cache_key = format!("{token}:{channel_id}");
            {
                let cache = self.channels.lock().expect("channel name cache");
                if let Some((name, at)) = cache.get(&cache_key)
                    && at.elapsed() < CHANNEL_NAME_TTL
                {
                    return name.clone();
                }
            }
            let fetched = match self
                .client
                .get(format!(
                    "https://slack.com/api/conversations.info?channel={channel_id}&limit=1"
                ))
                .bearer_auth(token)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                Ok(response) => response.json::<serde_json::Value>().await,
                Err(error) => Err(error),
            };
            let name = match fetched {
                Ok(body) if body.get("ok").and_then(serde_json::Value::as_bool) == Some(true) => {
                    let channel = body.get("channel");
                    let is_im = channel
                        .and_then(|c| c.get("is_im"))
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false);
                    if is_im {
                        None
                    } else {
                        channel
                            .and_then(|c| c.get("name"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    }
                }
                _ => return None,
            };
            self.channels
                .lock()
                .expect("channel name cache")
                .insert(cache_key, (name.clone(), std::time::Instant::now()));
            name
        })
    }

    fn user_name<'a>(&'a self, token: &'a str, user_id: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let cache_key = format!("{token}:{user_id}");
            if let Some(name) = self.users.lock().expect("user name cache").get(&cache_key) {
                return Some(name.clone());
            }
            let fetched = match self
                .client
                .get(format!("https://slack.com/api/users.info?user={user_id}"))
                .bearer_auth(token)
                .timeout(Duration::from_secs(10))
                .send()
                .await
            {
                Ok(response) => response.json::<serde_json::Value>().await,
                Err(error) => Err(error),
            };
            let Ok(body) = fetched else {
                return None;
            };
            if body.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                return None;
            }
            let user = body.get("user");
            let profile = user.and_then(|u| u.get("profile"));
            let name = profile
                .and_then(|p| p.get("display_name"))
                .and_then(serde_json::Value::as_str)
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    profile
                        .and_then(|p| p.get("real_name"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|name| !name.is_empty())
                })
                .or_else(|| {
                    user.and_then(|u| u.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .filter(|name| !name.is_empty())
                })
                .map(str::to_owned)?;
            let mut cache = self.users.lock().expect("user name cache");
            if cache.len() >= USER_NAME_CACHE_MAX {
                cache.clear();
            }
            cache.insert(cache_key, name.clone());
            Some(name)
        })
    }
}
