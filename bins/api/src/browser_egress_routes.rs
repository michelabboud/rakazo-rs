//! Browser egress on the HTTP surface (ACC-15): the paired
//! computer's consent routes, the three tunnel WebSocket routes,
//! the database-backed tunnel permission with its change watch,
//! and the `bots.browserEgress` / `bots.clearBrowserEgress`
//! procedures.
//! TS sources: apps/api/src/auth/user-devices.ts (C1-C8),
//! apps/api/src/devices/desktop-forwarding.ts (upgrade refusals
//! as the canvas in device_connect), packages/adapters/src/
//! devices/transport/browser-egress-relay.ts (L1-L8 driving),
//! apps/api/src/routes/bot-details.ts (P1, P2).

use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{Path, Request, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::paired_computer::PairedComputers;
use rakazo_adapters::paired_computer::egress_relay::{
    BrowseBegin, ByteHalves, ByteSocketReader, ByteSocketWriter, EgressAuthorizer, EgressRelay,
};
use rakazo_adapters::paired_computer::egress_ticket::{
    BrowserEgressGrant, MAX_EGRESS_MESSAGE_BYTES,
};
use rakazo_contracts::browser_egress::{
    activation_of, approval_of, consent_proof_of, consent_revision, parse_host, same_activation,
    settings_of,
};
use rakazo_contracts::computers::{BotIdInput, BrowserEgressConsent};
use rakazo_db::browser_egress::{
    SaveOutcome, WithdrawOutcome, bot_for_actor, clear_for_bot, consent_view, save_consent,
    withdraw_consent,
};
use rakazo_db::paired_devices::authenticate;
use rakazo_db::security_events::Caller;

use crate::auth_guard::ProductSessionGuard;
use crate::http_body::{parse_json, read_bounded};
use crate::paired_devices::user_devices_enabled;
use crate::rpc::RpcError;
use crate::rpc_account_pg::AccountPg;
use crate::rpc_account_pg::Call;

/// The consent body cap (C2/C8).
const CONSENT_BODY_MAX: usize = 8_192;

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

fn internal_error() -> Response {
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
}

fn empty_response(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, "close".parse().expect("static header"));
    response
}

/// The configured web origin (AccountPg's reading, shared).
pub(crate) fn web_origin_from_env() -> String {
    std::env::var("WEB_ORIGIN")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("RAKAZO_WEB_ORIGIN")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| crate::auth_guard::origins::DEFAULT_WEB_ORIGIN.to_owned())
}

/// Whether an origin's scheme is https (`URL.parse(...).protocol`).
pub(crate) fn is_https_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    match trimmed.split_once("://") {
        Some((scheme, rest)) => {
            scheme.eq_ignore_ascii_case("https")
                && !rest.is_empty()
                && !rest.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

/// W2: devices enabled and a secure web origin.
pub(crate) fn egress_enabled() -> bool {
    user_devices_enabled().unwrap_or(false) && is_https_origin(&web_origin_from_env())
}

// ---------------------------------------------------------------------------
// The tunnel permission port over Postgres (L3, L4).

/// Runs the permission query and follows space/roster changes.
/// One shared listener feeds every tunnel's watch through a
/// broadcast hub, so tunnels never each hold a pooled
/// connection for their whole life.
pub struct DbEgressAuthorizer {
    pool: PgPool,
    hub: std::sync::OnceLock<tokio::sync::broadcast::Sender<String>>,
}

impl DbEgressAuthorizer {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            hub: std::sync::OnceLock::new(),
        }
    }

    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<String> {
        let sender = self.hub.get_or_init(|| {
            let (sender, _) = tokio::sync::broadcast::channel(64);
            let pool = self.pool.clone();
            let feeder = sender.clone();
            tokio::spawn(async move {
                let mut listener = match sqlx::postgres::PgListener::connect_with(&pool).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        tracing::warn!(%error, "browser egress watch listener failed");
                        return;
                    }
                };
                if let Err(error) = listener.listen("rakazo_events").await {
                    tracing::warn!(%error, "browser egress watch listen failed");
                    return;
                }
                loop {
                    match listener.recv().await {
                        Ok(notification) => {
                            let _ = feeder.send(notification.payload().to_string());
                        }
                        Err(error) => {
                            tracing::warn!(%error, "browser egress watch ended");
                            return;
                        }
                    }
                }
            });
            sender
        });
        sender.subscribe()
    }
}

impl EgressAuthorizer for DbEgressAuthorizer {
    fn authorize<'a>(
        &'a self,
        grant: &'a rakazo_adapters::paired_computer::BrowserEgressTicket,
        host: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<i64>> + Send + 'a>> {
        Box::pin(async move {
            match rakazo_db::browser_egress::run_permission(&self.pool, grant, host).await {
                Ok(lease) => lease,
                Err(error) => {
                    tracing::warn!(%error, "browser egress permission read failed");
                    None
                }
            }
        })
    }

    fn watch<'a>(
        &'a self,
        grant: &'a rakazo_adapters::paired_computer::BrowserEgressTicket,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'a>> {
        let mut receiver = self.subscribe();
        let space_topic = format!("space-changes:{}", grant.space_id);
        let roster_space = format!("roster-space:{}", grant.space_id);
        let roster_user = format!("roster-user:{}", grant.user_id);
        Box::pin(async move {
            loop {
                let payload = match receiver.recv().await {
                    Ok(payload) => payload,
                    // A skipped stretch may hide a relevant
                    // change; recheck conservatively.
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        changed();
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        return Err("browser egress watch closed".to_string());
                    }
                };
                let Ok(envelope) = serde_json::from_str::<Value>(&payload) else {
                    continue;
                };
                let topic = envelope["topic"].as_str().unwrap_or("");
                let kind = envelope["payload"].as_str().unwrap_or("");
                if (topic == space_topic && (kind == "runs" || kind == "browserRouting"))
                    || topic == roster_space
                    || topic == roster_user
                {
                    changed();
                }
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Axum socket halves behind the relay's byte traits.

struct AxumByteWriter {
    sink: Option<
        futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    >,
}

impl ByteSocketWriter for AxumByteWriter {
    fn send_bytes<'a>(
        &'a mut self,
        data: Vec<u8>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            match self.sink.as_mut() {
                Some(sink) => sink
                    .send(axum::extract::ws::Message::Binary(data.into()))
                    .await
                    .map_err(|error| error.to_string()),
                None => Err("socket closed".to_string()),
            }
        })
    }

    fn close_abrupt(&mut self) {
        if let Some(mut sink) = self.sink.take() {
            tokio::spawn(async move {
                let _ = sink.close().await;
            });
        }
    }
}

struct AxumByteReader {
    stream: futures_util::stream::SplitStream<axum::extract::ws::WebSocket>,
}

impl ByteSocketReader for AxumByteReader {
    fn next_bytes<'a>(
        &'a mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<Result<Vec<u8>, String>>> + Send + '_>>
    {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    None => return None,
                    Some(Err(error)) => return Some(Err(error.to_string())),
                    Some(Ok(axum::extract::ws::Message::Binary(bytes))) => {
                        return Some(Ok(bytes.to_vec()));
                    }
                    Some(Ok(axum::extract::ws::Message::Text(text))) => {
                        return Some(Ok(text.as_bytes().to_vec()));
                    }
                    Some(Ok(axum::extract::ws::Message::Close(_))) => return None,
                    Some(Ok(_)) => continue,
                }
            }
        })
    }
}

fn axum_halves(socket: axum::extract::ws::WebSocket) -> ByteHalves {
    let (sink, stream) = socket.split();
    (
        Box::new(AxumByteWriter { sink: Some(sink) }),
        Box::new(AxumByteReader { stream }),
    )
}

// ---------------------------------------------------------------------------
// Shared state and consent authentication (C1-C8).

#[derive(Clone)]
struct EgressState {
    pool: PgPool,
    resolver: crate::auth_guard::ActorResolver,
    computers: Arc<PairedComputers>,
    relay: Arc<EgressRelay>,
    enabled: bool,
}

struct Session {
    user_id: String,
}

async fn resolve_session(state: &EgressState, headers: &HeaderMap) -> Option<Session> {
    // Independent cookie session, as in paired_devices: the
    // resolver must not see the device bearer.
    let mut cookie_headers = headers.clone();
    cookie_headers.remove(header::AUTHORIZATION);
    let shape = crate::auth_guard::RequestAuthShape::from_headers(&cookie_headers);
    let context = state.resolver.resolve(shape).await.ok().flatten()?;
    Some(Session {
        user_id: context.actor.user_id.as_str().to_string(),
    })
}

async fn device_auth(
    state: &EgressState,
    headers: &HeaderMap,
) -> Option<rakazo_db::paired_devices::AuthenticatedDevice> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    match authenticate(&state.pool, &Caller::default(), authorization).await {
        Ok(device) => device,
        Err(error) => {
            tracing::error!(%error, "browser egress device authentication failed");
            None
        }
    }
}

async fn publish_browser_routing(pool: &PgPool, space_id: &str) {
    rakazo_db::space_changes::publish(
        pool,
        space_id,
        rakazo_contracts::spaces::SpaceChangeKind::BrowserRouting,
    )
    .await;
}

async fn consent_get(
    State(state): State<EgressState>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(device) = device_auth(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(session) = resolve_session(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if session.user_id != device.user_id {
        return json_error(StatusCode::FORBIDDEN, "Forbidden");
    }
    let view = match consent_view(&state.pool, &device.user_id, &bot_id).await {
        Ok(view) => view,
        Err(error) => {
            tracing::error!(%error, "browser egress consent read failed");
            return internal_error();
        }
    };
    let Some(view) = view else {
        return json_error(StatusCode::NOT_FOUND, "Not Found");
    };
    let stored = view.stored.clone().unwrap_or(Value::Null);
    let approval =
        approval_of(&stored).filter(|approval| approval.settings.device_id.as_str() == device.id);
    let consent = BrowserEgressConsent {
        name: view.name,
        revision: consent_revision(&stored),
        setting: Some(approval),
    };
    (StatusCode::OK, axum::Json(consent)).into_response()
}

async fn consent_post(
    State(state): State<EgressState>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let Some(device) = device_auth(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(session) = resolve_session(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if session.user_id != device.user_id {
        return json_error(StatusCode::FORBIDDEN, "Forbidden");
    }
    if !state.enabled {
        return json_error(StatusCode::BAD_REQUEST, "Browser routing requires HTTPS");
    }
    let Some(bytes) = read_bounded(request.into_body(), CONSENT_BODY_MAX).await else {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let activation = parse_json(&bytes).and_then(|value| activation_of(&value));
    let Some(activation) = activation else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid browser routing approval");
    };
    // Pre-read for the replay verdict and the desktop check.
    let view = match consent_view(&state.pool, &device.user_id, &bot_id).await {
        Ok(view) => view,
        Err(error) => {
            tracing::error!(%error, "browser egress consent read failed");
            return internal_error();
        }
    };
    let Some(view) = view else {
        return json_error(StatusCode::NOT_FOUND, "Not Found");
    };
    let stored = view.stored.clone().unwrap_or(Value::Null);
    let replay = approval_of(&stored)
        .is_some_and(|approval| same_activation(&approval, &device.id, &activation));
    if !replay {
        if consent_revision(&stored) != activation.expected_revision {
            return json_error(StatusCode::CONFLICT, "Browser routing changed. Try again.");
        }
        let approved = state
            .computers
            .desktop_has_browser_approval(
                &device.user_id,
                &bot_id,
                &device.id,
                &activation.hosts,
                &activation.consent(),
            )
            .await;
        if !approved {
            return json_error(
                StatusCode::FORBIDDEN,
                "Confirm browser routing on the paired computer.",
            );
        }
    }
    let aborted = || false;
    match save_consent(
        &state.pool,
        &device.id,
        &device.user_id,
        &bot_id,
        &activation,
        replay,
        &aborted,
    )
    .await
    {
        Ok(SaveOutcome::Saved(space_id)) => {
            publish_browser_routing(&state.pool, &space_id).await;
            empty_response(StatusCode::NO_CONTENT)
        }
        Ok(SaveOutcome::Changed) => {
            json_error(StatusCode::CONFLICT, "Browser routing changed. Try again.")
        }
        Ok(SaveOutcome::NotFound) => json_error(StatusCode::NOT_FOUND, "Not Found"),
        Ok(SaveOutcome::Unconfirmed) => json_error(
            StatusCode::FORBIDDEN,
            "Confirm browser routing on the paired computer.",
        ),
        Err(error) => {
            tracing::error!(%error, "browser egress consent save failed");
            internal_error()
        }
    }
}

async fn consent_delete(
    State(state): State<EgressState>,
    Path(bot_id): Path<String>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    let device = device_auth(&state, &headers).await;
    let session = resolve_session(&state, &headers).await;
    let (Some(device), Some(session)) = (&device, &session) else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if session.user_id != device.user_id {
        return json_error(StatusCode::FORBIDDEN, "Forbidden");
    }
    let Some(bytes) = read_bounded(request.into_body(), CONSENT_BODY_MAX).await else {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let proof = parse_json(&bytes).and_then(|value| consent_proof_of(&value));
    let Some(proof) = proof else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid browser routing approval");
    };
    match withdraw_consent(&state.pool, &device.id, &device.user_id, &bot_id, &proof).await {
        Ok(WithdrawOutcome::Written(space_id)) => {
            publish_browser_routing(&state.pool, &space_id).await;
            empty_response(StatusCode::NO_CONTENT)
        }
        Ok(_) => empty_response(StatusCode::NO_CONTENT),
        Err(error) => {
            tracing::error!(%error, "browser egress consent withdrawal failed");
            internal_error()
        }
    }
}

// ---------------------------------------------------------------------------
// The tunnel WebSocket routes (L1-L6).

fn authorization_of(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string)
}

async fn browse_socket(
    State(state): State<EgressState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let Some(BrowserEgressGrant::Browser(grant)) =
        state.relay.verify(authorization_of(&headers).as_deref())
    else {
        // Wrong kind is 403 in TS; no grant at all is 401. The
        // verify above folds both, so distinguish by re-check:
        return refuse_browse(&state, &headers);
    };
    let host_header = headers
        .get("x-rakazo-egress-host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let Ok(host) = parse_host(host_header) else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    if !grant.hosts.is_empty() && !grant.hosts.iter().any(|allowed| allowed == &host) {
        return empty_response(StatusCode::FORBIDDEN);
    }
    match state.relay.browse_begin(grant, host).await {
        BrowseBegin::Refuse(status) => empty_response(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        ),
        BrowseBegin::Tunnel(start) => {
            let relay = state.relay.clone();
            upgrade
                .max_message_size(MAX_EGRESS_MESSAGE_BYTES)
                .max_frame_size(MAX_EGRESS_MESSAGE_BYTES)
                .on_upgrade(move |socket| async move {
                    relay.browse_bridge(start, axum_halves(socket)).await;
                })
                .into_response()
        }
    }
}

fn refuse_browse(state: &EgressState, headers: &HeaderMap) -> Response {
    // A verified desktop ticket here is the wrong kind (403);
    // anything unverified is 401.
    match state.relay.verify(authorization_of(headers).as_deref()) {
        Some(BrowserEgressGrant::Desktop(_)) => empty_response(StatusCode::FORBIDDEN),
        _ => empty_response(StatusCode::UNAUTHORIZED),
    }
}

async fn join_socket(
    State(state): State<EgressState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
    internal: bool,
) -> Response {
    let grant = match state.relay.verify(authorization_of(&headers).as_deref()) {
        Some(BrowserEgressGrant::Desktop(grant)) => grant,
        Some(BrowserEgressGrant::Browser(_)) => return empty_response(StatusCode::FORBIDDEN),
        None => return empty_response(StatusCode::UNAUTHORIZED),
    };
    if state.relay.is_local_address(&grant.address) {
        if !state.relay.has_invite(&grant.id) {
            return empty_response(StatusCode::GONE);
        }
        let relay = state.relay.clone();
        return upgrade
            .max_message_size(MAX_EGRESS_MESSAGE_BYTES)
            .max_frame_size(MAX_EGRESS_MESSAGE_BYTES)
            .on_upgrade(move |socket| async move {
                let halves = axum_halves(socket);
                if !relay.join_deliver(&grant, halves) {
                    // The invite went away during the upgrade.
                }
            })
            .into_response();
    }
    if internal {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let peer = match state.relay.join_forward(&grant).await {
        Ok(peer) => peer,
        Err(error) => {
            tracing::warn!(%error, "browser egress join forward failed");
            return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
        }
    };
    let relay = state.relay.clone();
    upgrade
        .max_message_size(MAX_EGRESS_MESSAGE_BYTES)
        .max_frame_size(MAX_EGRESS_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            relay.bridge(axum_halves(socket), peer, None).await;
        })
        .into_response()
}

async fn join_public(
    state: State<EgressState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    join_socket(state, headers, upgrade, false).await
}

async fn join_internal(
    state: State<EgressState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    join_socket(state, headers, upgrade, true).await
}

async fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    response
}

/// The consent routes and tunnel sockets when Postgres, the
/// guard, and this process's computers (with relay) stand.
pub(crate) fn mounted(
    pool: &Option<PgPool>,
    guard: &Option<ProductSessionGuard>,
    computers: &Option<Arc<PairedComputers>>,
) -> Router {
    let (Some(pool), Some(guard), Some(computers)) = (pool, guard, computers) else {
        return Router::new();
    };
    let Some(relay) = computers.relay() else {
        return Router::new();
    };
    let state = EgressState {
        pool: pool.clone(),
        resolver: guard.resolver(),
        computers: computers.clone(),
        relay,
        enabled: egress_enabled(),
    };
    Router::new()
        .route(
            "/api/devices/browser-egress/bots/{botId}",
            get(consent_get).post(consent_post).delete(consent_delete),
        )
        .layer(axum::middleware::map_response(no_store))
        .with_state(state.clone())
        .merge(
            Router::new()
                .route("/api/devices/browser-egress", get(browse_socket))
                .route("/api/devices/browser-egress/join", get(join_public))
                .route("/internal/user-devices/browser-egress", get(join_internal))
                .with_state(state),
        )
}

/// The paired-computer check of P1 (device scope).
async fn paired_exists(pool: &PgPool, device_id: &str, user_id: &str) -> bool {
    rakazo_db::browser_egress::paired_computer_exists(pool, device_id, user_id)
        .await
        .unwrap_or(false)
}

fn procedure_input<T: serde::de::DeserializeOwned>(
    call: &Call<'_>,
    procedure: &str,
) -> Result<T, RpcError> {
    serde_json::from_value(call.input.clone())
        .map_err(|error| RpcError::bad_request(format!("{procedure} input is invalid: {error}")))
}

fn storage_error() -> RpcError {
    RpcError::service_unavailable("storage unavailable")
}

/// P1 `bots/browserEgress` (bot-details.ts).
pub(crate) async fn browser_egress_procedure(
    pg: &AccountPg,
    call: &Call<'_>,
) -> Result<Value, RpcError> {
    let input: BotIdInput = procedure_input(call, "bots.browserEgress")?;
    let actor = &call.context.actor;
    let bot_id = input.bot_id.as_str();
    let bot = bot_for_actor(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        bot_id,
    )
    .await
    .map_err(|_| storage_error())?;
    let Some(bot) = bot else {
        return Err(crate::rpc_artifacts2::not_found("Bot not found."));
    };
    if bot.user_id != actor.user_id.as_str() {
        return Ok(json!({ "available": false, "setting": null }));
    }
    let in_scope = consent_view(&pg.pool, actor.user_id.as_str(), bot_id)
        .await
        .map_err(|_| storage_error())?
        .is_some();
    let available = pg.browser_egress_enabled && in_scope;
    let setting = bot.stored.as_ref().and_then(settings_of);
    let setting = match setting {
        Some(setting)
            if paired_exists(&pg.pool, setting.device_id.as_str(), actor.user_id.as_str())
                .await =>
        {
            Some(setting)
        }
        _ => None,
    };
    Ok(json!({ "available": available, "setting": setting }))
}

/// P2 `bots/clearBrowserEgress` (bot-details.ts).
pub(crate) async fn clear_browser_egress_procedure(
    pg: &AccountPg,
    call: &Call<'_>,
) -> Result<Value, RpcError> {
    let input: BotIdInput = procedure_input(call, "bots.clearBrowserEgress")?;
    let actor = &call.context.actor;
    let bot_id = input.bot_id.as_str().to_string();
    let bot = bot_for_actor(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &bot_id,
    )
    .await
    .map_err(|_| storage_error())?;
    let Some(bot) = bot else {
        return Err(crate::rpc_artifacts2::not_found("Bot not found."));
    };
    if bot.user_id != actor.user_id.as_str() {
        return Err(RpcError::forbidden(
            "Only the bot owner can set browser routing.",
        ));
    }
    let count = clear_for_bot(
        &pg.pool,
        actor.space_id.as_str(),
        actor.user_id.as_str(),
        &bot_id,
    )
    .await
    .map_err(|_| storage_error())?;
    if count == 0 {
        return Err(crate::rpc_artifacts2::not_found("Bot not found."));
    }
    publish_browser_routing(&pg.pool, actor.space_id.as_str()).await;
    Ok(Value::Null)
}
