//! Paired user devices on the HTTP surface (ACC-13): pair, list,
//! connect refusal, tie, and both revokes. The routes authenticate
//! themselves (they are session-exempt in the guard): the browser
//! session for pairing, listing and owner revoke, the device
//! bearer credential for tie and self revoke.
//! TS source: apps/api/src/auth/user-devices.ts.

use std::pin::Pin;
use std::sync::Arc;

use axum::{
    Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;

use rakazo_contracts::devices::{
    PAIRED_DEVICE_KIND_COMPUTER, PAIRED_DEVICE_KIND_MOBILE, PAIRING_KEY_TAKEN,
    UserDevicePairResponse, UserDevicePlatform,
};
use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::error::DbError;
use rakazo_db::paired_devices::{self, PairOutcome, RevokeBy, TieOutcome};
use rakazo_db::security_events::Caller;
use rakazo_db::space_changes;

use crate::auth_guard::{ActorResolver, ProductSessionGuard, RequestAuthShape, TrustedOrigins};
use crate::http_body::{content_length_within, parse_json, read_bounded};

type Result<T> = std::result::Result<T, DbError>;

/// Why a live connection closes (the socket hub's reason words).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RevokeReason {
    SessionEnded,
}

impl RevokeReason {
    /// The hub's reason word; used when ACC-14 wires the sockets.
    #[allow(dead_code)]
    pub(crate) fn wire(self) -> &'static str {
        match self {
            Self::SessionEnded => "session-ended",
        }
    }
}

/// The live device sockets (ACC-14's hub). Until it lands, closing
/// a connection is a no-op and the level is available whenever the
/// routes are mounted (Postgres mode with the flag on): the
/// connection registry in the database is the hub fact ACC-13
/// reads, and `bound`/`connected` come from its rows.
pub(crate) trait LiveDevices: Send + Sync {
    fn close<'a>(
        &'a self,
        device_id: &'a str,
        reason: Option<RevokeReason>,
        background: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>>;

    /// Whether the device level answers at all (D6's seam; the
    /// socket hub owns this from ACC-14).
    fn level_available(&self) -> bool {
        true
    }
}

/// The empty live-devices impl (ACC-13).
pub(crate) struct NoLiveDevices;

impl LiveDevices for NoLiveDevices {
    fn close<'a>(
        &'a self,
        _device_id: &'a str,
        _reason: Option<RevokeReason>,
        _background: bool,
    ) -> Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }
}

/// D1: `USER_DEVICES_ENABLED` — true/false/1/0 (any case, spaces
/// ignored), unset or blank is on, anything else stops startup.
pub(crate) fn user_devices_enabled() -> std::result::Result<bool, String> {
    match std::env::var("USER_DEVICES_ENABLED") {
        Ok(value) => user_devices_enabled_from(Some(&value)),
        Err(std::env::VarError::NotPresent) => Ok(true),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err("USER_DEVICES_ENABLED must be true or false".to_string())
        }
    }
}

fn user_devices_enabled_from(value: Option<&str>) -> std::result::Result<bool, String> {
    let Some(raw) = value else {
        return Ok(true);
    };
    let normalized = raw.trim().to_lowercase();
    match normalized.as_str() {
        "" | "true" | "1" => Ok(true),
        "false" | "0" => Ok(false),
        _ => Err("USER_DEVICES_ENABLED must be true or false".to_string()),
    }
}

fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac key");
    mac.update(message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// P7: the pairing secret — hex HMAC of the fixed domain word
/// under the raw ENCRYPTION_KEY env value.
fn pairing_secret(encryption_key: &str) -> String {
    hmac_sha256_hex(encryption_key.as_bytes(), b"rakazo:user-device-pair:v1")
}

/// P7: a pairing key's deterministic token — HMAC keyed by the
/// secret's hex text over the compact JSON triple.
fn pair_token(pairing_secret_hex: &str, user_id: &str, pairing_key: &str) -> String {
    let message = serde_json::json!(["user-device-pair:v1", user_id, pairing_key]).to_string();
    hmac_sha256_hex(pairing_secret_hex.as_bytes(), message.as_bytes())
}

/// A fresh device credential: 32 random bytes as hex.
fn random_device_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("device token randomness");
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[derive(Clone)]
struct DevicesState {
    pool: PgPool,
    resolver: ActorResolver,
    origins: TrustedOrigins,
    live: Arc<dyn LiveDevices>,
    pair_secret: String,
}

/// The device routes when Postgres, the session guard and the
/// `USER_DEVICES_ENABLED` flag all allow (D1).
pub(crate) fn mounted(pool: &Option<PgPool>, guard: &Option<ProductSessionGuard>) -> Router {
    let enabled = user_devices_enabled().unwrap_or_else(|error| panic!("{error}"));
    let (Some(pool), Some(guard)) = (pool, guard) else {
        return Router::new();
    };
    if !enabled {
        return Router::new();
    }
    let encryption_key = std::env::var("ENCRYPTION_KEY").unwrap_or_default();
    router(
        pool.clone(),
        guard.clone(),
        Arc::new(NoLiveDevices),
        pairing_secret(&encryption_key),
    )
}

pub(crate) fn router(
    pool: PgPool,
    guard: ProductSessionGuard,
    live: Arc<dyn LiveDevices>,
    pair_secret: String,
) -> Router {
    Router::new()
        .route("/api/devices", get(list))
        .route("/api/devices/pair", post(pair))
        .route("/api/devices/connect", get(connect))
        .route("/api/devices/self/session", post(tie))
        .route("/api/devices/self", delete(revoke_self))
        .route("/api/devices/{deviceId}", delete(revoke_by_id))
        .layer(axum::middleware::map_response(no_store))
        .with_state(DevicesState {
            pool,
            resolver: guard.resolver(),
            origins: guard.trusted_origins(),
            live,
            pair_secret,
        })
}

async fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    response
}

fn json_error(status: StatusCode, message: &str) -> Response {
    (status, axum::Json(json!({ "error": message }))).into_response()
}

fn storage_failure(context: &str, error: &DbError) -> Response {
    tracing::warn!(error = %error, "{context} failed");
    json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error")
}

fn caller(headers: &HeaderMap) -> Caller {
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let ip = headers
        .get("cf-connecting-ip")
        .or_else(|| headers.get("x-forwarded-for"))
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(',').next().unwrap_or(value).trim().to_string())
        .filter(|value| !value.is_empty());
    Caller { ip, user_agent }
}

struct Session {
    user_id: String,
    session_id: Option<String>,
}

async fn resolve_session(state: &DevicesState, headers: &HeaderMap) -> Option<Session> {
    // The device routes authenticate the bearer credential and the
    // cookie session independently (TS `deps.session` reads the
    // cookie even when Authorization is present), so the resolver
    // sees the cookie without the device bearer.
    let mut cookie_headers = headers.clone();
    cookie_headers.remove(header::AUTHORIZATION);
    let shape = RequestAuthShape::from_headers(&cookie_headers);
    let context = state.resolver.resolve(shape).await.ok().flatten()?;
    Some(Session {
        user_id: context.actor.user_id.as_str().to_string(),
        session_id: context.session_id.or(context.native_session_id),
    })
}

/// P4: release devices whose sign-in ended, then close each live
/// computer connection in the background (E4).
async fn release_signed_out(state: &DevicesState, caller: &Caller, user_id: &str) -> Result<()> {
    let devices = paired_devices::live_devices(&state.pool, user_id).await?;
    let revoked = paired_devices::revoke_signed_out(&state.pool, caller, user_id, &devices).await?;
    for device in &devices {
        if device.kind == PAIRED_DEVICE_KIND_COMPUTER && revoked.contains(&device.id) {
            state
                .live
                .close(&device.id, Some(RevokeReason::SessionEnded), true)
                .await;
        }
    }
    Ok(())
}

/// R3's after-effects (shared by the routes and session_end):
/// close the connection, then signal browser routing in every
/// space whose bots route through the device.
pub(crate) async fn after_revoke(
    pool: &PgPool,
    live: &dyn LiveDevices,
    device_id: &str,
    user_id: &str,
    by: RevokeBy,
    background: bool,
) {
    let reason = (by == RevokeBy::Session).then_some(RevokeReason::SessionEnded);
    live.close(device_id, reason, background).await;
    match paired_devices::browser_routing_spaces(pool, user_id, device_id).await {
        Ok(spaces) => {
            for space in spaces {
                space_changes::publish(pool, &space, SpaceChangeKind::BrowserRouting).await;
            }
        }
        Err(error) => {
            tracing::warn!(error = %error, "signal browser routing changes failed");
        }
    }
}

fn platform_wire(platform: UserDevicePlatform) -> &'static str {
    match platform {
        UserDevicePlatform::Darwin => "darwin",
        UserDevicePlatform::Win32 => "win32",
        UserDevicePlatform::Linux => "linux",
        UserDevicePlatform::Android => "android",
    }
}

struct PairInput {
    name: String,
    platform: UserDevicePlatform,
    pairing_key: Option<String>,
}

/// P13: the pair request shape — name 1..=128 UTF-16 units, a known
/// platform, and a 64-lowercase-hex pairing key when present.
fn parse_pair_input(value: Option<Value>) -> Option<PairInput> {
    let value = value?;
    let object = value.as_object()?;
    let name = object.get("name")?.as_str()?;
    let name_units = name.encode_utf16().count();
    if name_units == 0 || name_units > 128 {
        return None;
    }
    let platform = match object.get("platform")?.as_str()? {
        "darwin" => UserDevicePlatform::Darwin,
        "win32" => UserDevicePlatform::Win32,
        "linux" => UserDevicePlatform::Linux,
        "android" => UserDevicePlatform::Android,
        _ => return None,
    };
    let pairing_key = match object.get("pairingKey") {
        None => None,
        Some(Value::String(key)) => {
            if key.len() == 64
                && key
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            {
                Some(key.clone())
            } else {
                return None;
            }
        }
        Some(_) => return None,
    };
    Some(PairInput {
        name: name.to_string(),
        platform,
        pairing_key,
    })
}

/// `POST /api/devices/pair` (P3, P7-P13).
async fn pair(State(state): State<DevicesState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let headers = &parts.headers;
    if headers.contains_key(header::ORIGIN) && state.origins.refuses_origin(headers) {
        return json_error(StatusCode::FORBIDDEN, "Forbidden");
    }
    let content_type_ok = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !content_type_ok {
        return json_error(StatusCode::UNSUPPORTED_MEDIA_TYPE, "Expected JSON");
    }
    let Some(session) = resolve_session(&state, headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let caller = caller(headers);
    if let Err(error) = release_signed_out(&state, &caller, &session.user_id).await {
        return storage_failure("release signed-out devices", &error);
    }
    let length_ok = content_length_within(
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()),
        4096,
    );
    if !length_ok {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    }
    let Some(bytes) = read_bounded(body, 4096).await else {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large");
    };
    let Some(input) = parse_pair_input(parse_json(&bytes)) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid device");
    };
    let Some(session_id) = session.session_id.as_deref() else {
        // A session without an id in this build cannot be the live
        // session the pairing records; treat it as unauthenticated.
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let token = match &input.pairing_key {
        Some(key) => pair_token(&state.pair_secret, &session.user_id, key),
        None => random_device_token(),
    };
    let token_hash = paired_devices::hash_device_token(&token);
    let kind = if input.platform == UserDevicePlatform::Android {
        PAIRED_DEVICE_KIND_MOBILE
    } else {
        PAIRED_DEVICE_KIND_COMPUTER
    };
    let outcome = match paired_devices::pair(
        &state.pool,
        &caller,
        &session.user_id,
        session_id,
        &input.name,
        platform_wire(input.platform),
        kind,
        &token_hash,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return storage_failure("pair a user device", &error),
    };
    match outcome {
        PairOutcome::SessionGone => json_error(StatusCode::UNAUTHORIZED, "Unauthorized"),
        PairOutcome::Refused => json_error(
            StatusCode::CONFLICT,
            if kind == PAIRED_DEVICE_KIND_MOBILE {
                "Remove a phone before adding another"
            } else {
                "Remove a computer before adding another"
            },
        ),
        PairOutcome::KeyTaken => {
            if kind == PAIRED_DEVICE_KIND_MOBILE {
                (
                    StatusCode::CONFLICT,
                    axum::Json(json!({ "error": "Pair again", "code": PAIRING_KEY_TAKEN })),
                )
                    .into_response()
            } else {
                json_error(StatusCode::UNAUTHORIZED, "Unauthorized")
            }
        }
        PairOutcome::Created { device_id } | PairOutcome::Reused { device_id } => {
            let body = UserDevicePairResponse {
                device_id,
                user_id: session.user_id.clone(),
                token,
            };
            (StatusCode::CREATED, axum::Json(body)).into_response()
        }
    }
}

/// `GET /api/devices` (P11).
async fn list(State(state): State<DevicesState>, headers: HeaderMap) -> Response {
    let Some(session) = resolve_session(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let caller = caller(&headers);
    if let Err(error) = release_signed_out(&state, &caller, &session.user_id).await {
        return storage_failure("release signed-out devices", &error);
    }
    if !state.live.level_available() {
        return json_error(StatusCode::SERVICE_UNAVAILABLE, "User devices unavailable");
    }
    match paired_devices::list_devices(&state.pool, &session.user_id).await {
        Ok(list) => axum::Json(list).into_response(),
        Err(error) => storage_failure("list user devices", &error),
    }
}

/// `GET /api/devices/connect` (R2): the socket upgrade is ACC-14's.
async fn connect() -> Response {
    json_error(StatusCode::UPGRADE_REQUIRED, "Upgrade required")
}

async fn authenticate_device(
    state: &DevicesState,
    headers: &HeaderMap,
) -> std::result::Result<Option<paired_devices::AuthenticatedDevice>, DbError> {
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let caller = caller(headers);
    paired_devices::authenticate(&state.pool, &caller, authorization.as_deref()).await
}

/// R3 in full for one route: revoke, then close and signal.
async fn revoke_flow(
    state: &DevicesState,
    caller: &Caller,
    device_id: &str,
    user_id: &str,
    by: RevokeBy,
    session_condition: Option<Option<&str>>,
) -> Result<bool> {
    let revoked = paired_devices::revoke(
        &state.pool,
        caller,
        device_id,
        user_id,
        by,
        session_condition,
    )
    .await?;
    if revoked {
        after_revoke(
            &state.pool,
            state.live.as_ref(),
            device_id,
            user_id,
            by,
            false,
        )
        .await;
    }
    Ok(revoked)
}

/// `POST /api/devices/self/session` (T1): tie the bearer-authenticated
/// computer to the cookie sign-in, once.
async fn tie(State(state): State<DevicesState>, headers: HeaderMap) -> Response {
    let device = match authenticate_device(&state, &headers).await {
        Ok(device) => device,
        Err(error) => return storage_failure("authenticate a user device", &error),
    };
    let Some(device) = device else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(session) = resolve_session(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if device.user_id != session.user_id {
        return json_error(StatusCode::FORBIDDEN, "Forbidden");
    }
    let Some(session_id) = session.session_id.as_deref() else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let caller = caller(&headers);
    let outcome = match paired_devices::tie_session(
        &state.pool,
        &caller,
        &device.id,
        &device.user_id,
        session_id,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => return storage_failure("tie a user device", &error),
    };
    match outcome {
        TieOutcome::Tied | TieOutcome::NotTied => StatusCode::NO_CONTENT.into_response(),
        TieOutcome::SessionGone => {
            // The tie transaction already revoked and recorded it;
            // close and signal as R3 does.
            after_revoke(
                &state.pool,
                state.live.as_ref(),
                &device.id,
                &device.user_id,
                RevokeBy::Session,
                false,
            )
            .await;
            json_error(StatusCode::UNAUTHORIZED, "Unauthorized")
        }
    }
}

/// `DELETE /api/devices/self` (P8): the device revokes itself.
async fn revoke_self(State(state): State<DevicesState>, headers: HeaderMap) -> Response {
    let device = match authenticate_device(&state, &headers).await {
        Ok(device) => device,
        Err(error) => return storage_failure("authenticate a user device", &error),
    };
    let Some(device) = device else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let caller = caller(&headers);
    match revoke_flow(
        &state,
        &caller,
        &device.id,
        &device.user_id,
        RevokeBy::Device,
        None,
    )
    .await
    {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => storage_failure("revoke a user device", &error),
    }
}

/// `DELETE /api/devices/{deviceId}` (P8): the owner revokes.
async fn revoke_by_id(
    State(state): State<DevicesState>,
    headers: HeaderMap,
    axum::extract::Path(device_id): axum::extract::Path<String>,
) -> Response {
    let Some(session) = resolve_session(&state, &headers).await else {
        return json_error(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let caller = caller(&headers);
    match revoke_flow(
        &state,
        &caller,
        &device_id,
        &session.user_id,
        RevokeBy::Owner,
        None,
    )
    .await
    {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => json_error(StatusCode::NOT_FOUND, "Not found"),
        Err(error) => storage_failure("revoke a user device", &error),
    }
}

/// The flag's words (D1), pinned.
#[test]
fn user_devices_flag_words() {
    assert_eq!(user_devices_enabled_from(None), Ok(true));
    assert_eq!(user_devices_enabled_from(Some("")), Ok(true));
    assert_eq!(user_devices_enabled_from(Some(" TRUE ")), Ok(true));
    assert_eq!(user_devices_enabled_from(Some("1")), Ok(true));
    assert_eq!(user_devices_enabled_from(Some("0")), Ok(false));
    assert_eq!(user_devices_enabled_from(Some("false")), Ok(false));
    assert!(user_devices_enabled_from(Some("yes")).is_err());
}

/// The Node-computed fixture (acceptance 2): with
/// ENCRYPTION_KEY=test-encryption-key-for-device-tests, the secret
/// for user-fixture-1's key "pair-key-fixture" is aa2c1744….
#[test]
fn pairing_token_matches_node_fixture() {
    let secret = pairing_secret("test-encryption-key-for-device-tests");
    assert_eq!(
        secret,
        "3929f9d8d0d109f5b891ce06c2c2a20805dfe80605489990cdfc314825debe11"
    );
    assert_eq!(
        pair_token(&secret, "user-fixture-1", "pair-key-fixture"),
        "aa2c1744fb07d0e78dfc5f36a12ffe9188e693bf1df46eab46d038abad270b44"
    );
}
