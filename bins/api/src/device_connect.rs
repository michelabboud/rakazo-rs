//! The live paired-computer connection on the HTTP surface
//! (ACC-14): the socket upgrade a paired computer dials, the two
//! internal forwarding routes other processes use, the real
//! `LiveDevices` over the hub client, and the startup builder.
//! TS sources: apps/api/src/auth/user-devices.ts (connect mount),
//! apps/api/src/devices/desktop-forwarding.ts (internal routes),
//! apps/api/src/devices/app-user-devices.ts (startup wiring).

use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    extract::{FromRequestParts, Request, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use serde_json::json;
use sqlx::PgPool;

use rakazo_adapters::paired_computer::forward::{
    DISCONNECT_PATH, FORWARD_PATH, forward_secret, internal_address, ndjson_lines,
    route_source_address, system_interfaces, valid_forward_secret, validate_forward_origin,
};
use rakazo_adapters::paired_computer::hub::{
    AuthenticatedDevice, DeviceHub, PING_INTERVAL, SocketEvent, SocketReader, SocketWriter,
    UserDeviceRoute,
};
use rakazo_adapters::paired_computer::protocol::{
    MAX_MESSAGE_BYTES, REVOKED_HEADER, RevokeReason as WireReason,
};
use rakazo_adapters::paired_computer::{DisconnectBody, ForwardBody, FramesError, PairedComputers};
use rakazo_db::device_connections::{ConnectAuth, PgDeviceStore, authenticate_connect};
use rakazo_db::security_events::Caller;

use crate::http_body::{parse_json, read_bounded};
use crate::paired_devices::{LiveDevices, RevokeReason};

/// `/internal/user-devices/request` body cap (I2).
const FORWARD_BODY_MAX: usize = 13 * 1024 * 1024;
/// `/internal/user-devices/disconnect` body cap (I3).
const DISCONNECT_BODY_MAX: usize = 1024;

// ---------------------------------------------------------------------------
// The axum socket halves behind the hub's socket traits.

struct AxumWriter {
    sink: Option<
        futures_util::stream::SplitSink<axum::extract::ws::WebSocket, axum::extract::ws::Message>,
    >,
}

impl SocketWriter for AxumWriter {
    fn send_text(
        &mut self,
        text: String,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            match self.sink.as_mut() {
                Some(sink) => sink
                    .send(axum::extract::ws::Message::Text(text.into()))
                    .await
                    .map_err(|error| error.to_string()),
                None => Err("socket closed".to_string()),
            }
        })
    }

    fn ping(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            match self.sink.as_mut() {
                Some(sink) => sink
                    .send(axum::extract::ws::Message::Ping(vec![].into()))
                    .await
                    .map_err(|error| error.to_string()),
                None => Err("socket closed".to_string()),
            }
        })
    }

    fn close(
        &mut self,
        code: u16,
        reason: &str,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let reason = reason.to_string();
        Box::pin(async move {
            if let Some(mut sink) = self.sink.take() {
                let frame =
                    axum::extract::ws::Message::Close(Some(axum::extract::ws::CloseFrame {
                        code,
                        reason: reason.into(),
                    }));
                let _ = sink.send(frame).await;
                let _ = sink.close().await;
            }
        })
    }

    fn terminate(&mut self) {
        // Abrupt on purpose (TS `terminate`): hand the sink to a
        // finisher that drops the transport without a close frame
        // handshake beyond best effort.
        if let Some(mut sink) = self.sink.take() {
            tokio::spawn(async move {
                let _ = sink.close().await;
            });
        }
    }
}

struct AxumReader {
    stream: futures_util::stream::SplitStream<axum::extract::ws::WebSocket>,
}

impl SocketReader for AxumReader {
    fn next_event(
        &mut self,
    ) -> Pin<Box<dyn std::future::Future<Output = Option<Result<SocketEvent, String>>> + Send + '_>>
    {
        Box::pin(async move {
            match self.stream.next().await {
                None => None,
                Some(Err(error)) => Some(Err(error.to_string())),
                Some(Ok(axum::extract::ws::Message::Text(text))) => {
                    Some(Ok(SocketEvent::Message(text.to_string())))
                }
                Some(Ok(axum::extract::ws::Message::Binary(bytes))) => Some(Ok(
                    SocketEvent::Message(String::from_utf8_lossy(&bytes).into_owned()),
                )),
                Some(Ok(axum::extract::ws::Message::Pong(_))) => Some(Ok(SocketEvent::Pong)),
                Some(Ok(axum::extract::ws::Message::Ping(_))) => Some(Ok(SocketEvent::Pong)),
                Some(Ok(axum::extract::ws::Message::Close(_))) => None,
            }
        })
    }
}

// ---------------------------------------------------------------------------
// The connect upgrade (C1-C9).

#[derive(Clone)]
struct ConnectState {
    hub: Arc<DeviceHub>,
    pool: PgPool,
}

fn empty_response(status: StatusCode) -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(header::CONNECTION, "close".parse().expect("static header"));
    response
}

/// An upgrade request, or none: a plain request to the connect
/// path is the 426 refusal, not an extractor rejection.
struct MaybeUpgrade(Option<WebSocketUpgrade>);

impl<S> FromRequestParts<S> for MaybeUpgrade
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            WebSocketUpgrade::from_request_parts(parts, state)
                .await
                .ok(),
        ))
    }
}

async fn connect(
    State(state): State<ConnectState>,
    headers: HeaderMap,
    MaybeUpgrade(upgrade): MaybeUpgrade,
) -> Response {
    let Some(upgrade) = upgrade else {
        // Not an upgrade request: the plain GET answer (426).
        return (
            StatusCode::UPGRADE_REQUIRED,
            axum::Json(json!({ "error": "Upgrade required" })),
        )
            .into_response();
    };
    if state.hub.is_closed() {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let caller = Caller::default();
    match authenticate_connect(&state.pool, &caller, authorization.as_deref()).await {
        Err(error) => {
            tracing::error!(%error, "user device upgrade failed");
            empty_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
        Ok(ConnectAuth::Anonymous) => empty_response(StatusCode::UNAUTHORIZED),
        Ok(ConnectAuth::Refused(reason)) => {
            let mut response = empty_response(StatusCode::UNAUTHORIZED);
            if let Some(reason) = reason {
                response.headers_mut().insert(
                    REVOKED_HEADER,
                    reason.wire().parse().expect("static header"),
                );
            }
            response
        }
        Ok(ConnectAuth::Device(device)) => {
            let hub = state.hub.clone();
            let adapted = AuthenticatedDevice {
                id: device.id.clone(),
                user_id: device.user_id.clone(),
                name: device.name,
                platform: device.platform,
            };
            upgrade
                .max_message_size(MAX_MESSAGE_BYTES)
                .on_upgrade(move |socket| async move {
                    let (sink, stream) = socket.split();
                    let writer = AxumWriter { sink: Some(sink) };
                    let reader = AxumReader { stream };
                    if let Err(error) = hub
                        .attach(adapted, Box::new(writer), Box::new(reader))
                        .await
                    {
                        tracing::error!(%error, "user device attach failed");
                        hub.close_connection(&device.id, 1011, "Unavailable").await;
                    }
                })
                .into_response()
        }
    }
}

// ---------------------------------------------------------------------------
// The internal forwarding routes (I1-I3).

#[derive(Clone)]
struct ForwardState {
    hub: Arc<DeviceHub>,
    secret: String,
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

fn authorized(state: &ForwardState, headers: &HeaderMap) -> bool {
    let header = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    valid_forward_secret(&state.secret, header)
}

async fn forward_request(
    State(state): State<ForwardState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if !authorized(&state, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let Some(bytes) = read_bounded(request.into_body(), FORWARD_BODY_MAX).await else {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let Some(value) = parse_json(&bytes) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid request");
    };
    let Ok(body) = serde_json::from_value::<ForwardBody>(value) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid request");
    };
    let route = UserDeviceRoute {
        device_id: body.device_id,
        user_id: body.user_id,
        connection_id: body.connection_id,
    };
    if !state.hub.holds(&route) {
        return empty_response(StatusCode::CONFLICT);
    }
    match state.hub.frames(&route, &body.request).await {
        Ok(frames) => {
            let mut response = Body::from_stream(ndjson_lines(frames)).into_response();
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                "application/x-ndjson".parse().expect("static header"),
            );
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                "no-store".parse().expect("static header"),
            );
            response
        }
        Err(FramesError::Offline) => empty_response(StatusCode::CONFLICT),
        Err(FramesError::Message(message)) => {
            let line = format!("{}\n", json!({ "error": message }));
            let mut response = Body::from(line).into_response();
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                "application/x-ndjson".parse().expect("static header"),
            );
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                "no-store".parse().expect("static header"),
            );
            response
        }
    }
}

async fn forward_disconnect(
    State(state): State<ForwardState>,
    headers: HeaderMap,
    request: Request,
) -> Response {
    if !authorized(&state, &headers) {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    }
    let bytes = read_bounded(request.into_body(), DISCONNECT_BODY_MAX).await;
    let parsed = bytes
        .as_deref()
        .and_then(parse_json)
        .and_then(|value| serde_json::from_value::<DisconnectBody>(value).ok());
    let Some(body) = parsed else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid request");
    };
    match state.hub.disconnect(&body.device_id, body.reason).await {
        Some(_) => empty_response(StatusCode::NO_CONTENT),
        None => empty_response(StatusCode::CONFLICT),
    }
}

/// The connect route and the two internal routes when a hub
/// stands (Postgres mode with devices enabled).
pub fn mounted(pool: &Option<PgPool>, hub: &Option<Arc<DeviceHub>>, secret: String) -> Router {
    let (Some(pool), Some(hub)) = (pool, hub) else {
        return Router::new();
    };
    // TS: every `/api/devices/*` answer carries no-store.
    async fn no_store(mut response: Response) -> Response {
        response.headers_mut().insert(
            header::CACHE_CONTROL,
            "no-store".parse().expect("static header"),
        );
        response
    }
    let connect_router = Router::new()
        .route("/api/devices/connect", get(connect))
        .layer(axum::middleware::map_response(no_store))
        .with_state(ConnectState {
            hub: hub.clone(),
            pool: pool.clone(),
        });
    let forward_router = Router::new()
        .route(FORWARD_PATH, post(forward_request))
        .route(DISCONNECT_PATH, post(forward_disconnect))
        .with_state(ForwardState {
            hub: hub.clone(),
            secret,
        });
    connect_router.merge(forward_router)
}

// ---------------------------------------------------------------------------
// The real LiveDevices (ACC-13 seam, ACC-14 hub).

/// Forwards a close through the client: the local socket at once,
/// and to the holding process when the row names another.
pub struct HubLiveDevices {
    computers: Arc<PairedComputers>,
}

impl HubLiveDevices {
    pub fn new(computers: Arc<PairedComputers>) -> Self {
        Self { computers }
    }
}

impl LiveDevices for HubLiveDevices {
    fn close<'a>(
        &'a self,
        device_id: &'a str,
        reason: Option<RevokeReason>,
        background: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let wire = reason.map(|reason| match reason {
                RevokeReason::SessionEnded => WireReason::SessionEnded,
            });
            if let Err(error) = self.computers.disconnect(device_id, wire, background).await {
                tracing::warn!(%error, device_id, "user device disconnect failed");
            }
        })
    }
}

// ---------------------------------------------------------------------------
// Startup (I6): origin validation, own address, hub + client.

fn forward_http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
}

/// Builds the hub and client for this process: `None` when user
/// devices are disabled. A bad forward origin is the startup
/// refusal, with TS's exact message.
pub async fn build_for_process(
    pool: PgPool,
    api_host: &str,
    port: u16,
    database_url: Option<&str>,
) -> Result<Option<(Arc<DeviceHub>, Arc<PairedComputers>)>, String> {
    if !crate::paired_devices::user_devices_enabled()? {
        return Ok(None);
    }
    let origin =
        validate_forward_origin(std::env::var("USER_DEVICE_FORWARD_ORIGIN").ok().as_deref())?;
    let interfaces = system_interfaces();
    let source_host =
        database_url.and_then(rakazo_adapters::paired_computer::forward::database_host);
    let source = match source_host {
        Some(host) => tokio::task::spawn_blocking(move || route_source_address(&host))
            .await
            .ok()
            .flatten(),
        None => None,
    };
    let address = internal_address(
        api_host,
        port,
        origin.as_deref(),
        database_url,
        &interfaces,
        &|_| source.clone(),
    );
    let encryption_key = std::env::var("ENCRYPTION_KEY").unwrap_or_default();
    let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> =
        Arc::new(PgDeviceStore::new(pool.clone()));
    let hub = DeviceHub::new(store.clone(), address.clone(), PING_INTERVAL);
    let http = forward_http_client()?;
    let computers = Arc::new(PairedComputers::new(
        store,
        Some(hub.clone()),
        &encryption_key,
        http,
    ));
    // ACC-15: the tunnel relay of this process, carried by the
    // client so the routes find it.
    let authorizer: Arc<dyn rakazo_adapters::paired_computer::EgressAuthorizer> =
        Arc::new(crate::browser_egress_routes::DbEgressAuthorizer::new(pool));
    let relay = rakazo_adapters::paired_computer::EgressRelay::new(
        &secret_for(&encryption_key),
        address,
        computers.clone(),
        authorizer,
        Arc::new(rakazo_adapters::paired_computer::SystemClock),
    );
    computers.set_relay(relay);
    Ok(Some((hub, computers)))
}

/// The live-devices face of a process: the hub client when one
/// stands, else the empty ACC-13 impl.
pub(crate) fn live_devices(computers: Option<Arc<PairedComputers>>) -> Arc<dyn LiveDevices> {
    match computers {
        Some(computers) => Arc::new(HubLiveDevices::new(computers)),
        None => Arc::new(crate::paired_devices::NoLiveDevices),
    }
}

/// `mounted` with the process encryption key from the env.
pub fn mounted_env(pool: &Option<PgPool>, hub: &Option<Arc<DeviceHub>>) -> Router {
    mounted(
        pool,
        hub,
        secret_for(&std::env::var("ENCRYPTION_KEY").unwrap_or_default()),
    )
}

/// The forward secret for the given encryption key (the internal
/// routes' shared word).
pub fn secret_for(encryption_key: &str) -> String {
    forward_secret(encryption_key)
}
