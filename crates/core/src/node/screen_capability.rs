//! Sealed screen capabilities (TS `packages/core/src/node/screen-capability.ts`):
//! a screen address is sealed into the web server's path with
//! AES-256-GCM (SHA-256 of the secret as key, `policy:expiry` as
//! additional data, content = address, scope, headers, tunnel).
//! The web proxy opens the seal at `POST /api/internal/screen-target`
//! and never logs a sealed path or a provider address.

use std::collections::BTreeMap;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use rakazo_contracts::network_host::{
    ip_version, is_localhost_or_loopback_ip, is_private_network_address,
};

pub const SCREEN_PROXY_TTL_MS: i64 = 60 * 60_000;
pub const SCREEN_TARGET_ENDPOINT: &str = "/api/internal/screen-target";
pub const SCREEN_RECHECK_MS: i64 = 1_000;
/// An open screen rides out an authority it can't reach for at
/// most this long after the last check that said yes was sent. A
/// refusal still ends it at once.
pub const SCREEN_UNCONFIRMED_MAX_MS: i64 = 6_000;
/// Remote seals stay the same until this much life remains. A
/// public hop (E2B) can still be presenting the capability it
/// started with; a new one on every poll aborts that handshake.
pub const REMOTE_SCREEN_CAPABILITY_MIN_REMAINING_MS: i64 = 10 * 60_000;

const AES_GCM_NONCE_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const REMOTE_SCREEN_SEAL_WINDOW_MS: i64 =
    SCREEN_PROXY_TTL_MS - REMOTE_SCREEN_CAPABILITY_MIN_REMAINING_MS;
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// Why a seal could not be made (TS throws `Error` with these texts).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ScreenSealError {
    #[error("Invalid screen authentication headers")]
    InvalidHeaders,
    #[error("Invalid screen tunnel")]
    InvalidTunnel,
    #[error("Invalid screen protocol")]
    InvalidProtocol,
    #[error("Invalid URL")]
    InvalidUrl,
}

/// Who a sealed screen belongs to (TS `ScreenCapabilityScope`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScreenCapabilityScope {
    #[serde(rename = "botId")]
    pub bot_id: String,
    #[serde(rename = "computerId")]
    pub computer_id: String,
    #[serde(rename = "botGeneration")]
    pub bot_generation: i64,
    #[serde(rename = "computerGeneration")]
    pub computer_generation: i64,
    #[serde(rename = "controlLeaseId")]
    pub control_lease_id: Option<String>,
}

/// Where the proxy reaches a screen (TS `ScreenProxyTarget`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ScreenProxyTarget {
    pub protocol: String,
    pub hostname: String,
    pub port: u32,
    pub path: String,
    pub interactive: bool,
    /// Sealed provider authentication; only the server proxy
    /// receives it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<BTreeMap<String, String>>,
    /// The `wss:` tunnel the proxy reaches the screen through;
    /// `headers` then authenticate it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<String>,
}

/// What an opened capability carries (TS return of `openScreenCapability`).
#[derive(Clone, Debug, PartialEq)]
pub struct OpenedScreenCapability {
    pub scope: ScreenCapabilityScope,
    pub expires_at: i64,
    pub target: ScreenProxyTarget,
}

pub fn is_screen_proxy_target(value: &Value) -> bool {
    let Some(target) = value.as_object() else {
        return false;
    };
    let protocol_ok = matches!(
        target.get("protocol").and_then(Value::as_str),
        Some("http:") | Some("https:")
    );
    let hostname_ok = target
        .get("hostname")
        .and_then(Value::as_str)
        .is_some_and(|h| !h.is_empty() && !h.chars().any(|c| c.is_whitespace() || c == '/'));
    let port_ok = target
        .get("port")
        .and_then(Value::as_u64)
        .is_some_and(|p| (1..=65535).contains(&p));
    let headers_ok = is_screen_proxy_headers(target.get("headers"));
    let tunnel_ok = match target.get("tunnel") {
        None => true,
        Some(tunnel) => tunnel.as_str().is_some_and(is_screen_tunnel),
    };
    let path_ok = target
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|p| p.starts_with('/') && !p.contains(['\r', '\n']));
    let interactive_ok = target.get("interactive").is_some_and(Value::is_boolean);
    protocol_ok && hostname_ok && port_ok && headers_ok && tunnel_ok && path_ok && interactive_ok
}

/// A provider's tunnel is encrypted; only one on this machine may
/// be plain.
fn is_screen_tunnel(value: &str) -> bool {
    let Ok(tunnel) = url::Url::parse(value) else {
        return false;
    };
    match tunnel.scheme() {
        "wss" => true,
        "ws" => tunnel.host_str().is_some_and(is_localhost_or_loopback_ip),
        _ => false,
    }
}

/// Authentication headers are trusted only after the capability
/// has been decrypted.
fn is_screen_proxy_headers(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return true;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object.iter().all(|(name, header)| {
        is_header_name(name)
            && !matches!(
                name.to_ascii_lowercase().as_str(),
                "host"
                    | "connection"
                    | "upgrade"
                    | "transfer-encoding"
                    | "content-length"
                    | "proxy-authorization"
            )
            && header
                .as_str()
                .is_some_and(|h| h.bytes().all(|b| b == b'\t' || (0x20..=0x7e).contains(&b)))
    })
}

fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

fn seal_key(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// Seal as nonce || tag || ciphertext (TS `sealAesGcm`).
fn seal_aes_gcm(
    plaintext: &[u8],
    key: &[u8; 32],
    aad: &[u8],
    nonce: [u8; AES_GCM_NONCE_BYTES],
) -> Vec<u8> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .expect("aes-gcm encryption does not fail for these inputs");
    let (ciphertext, tag) = encrypted.split_at(encrypted.len() - TAG_BYTES);
    let mut sealed = Vec::with_capacity(AES_GCM_NONCE_BYTES + encrypted.len());
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(tag);
    sealed.extend_from_slice(ciphertext);
    sealed
}

/// Authenticated plaintext, or null for a truncated or
/// unauthenticated envelope (TS `openAesGcm`).
fn open_aes_gcm(sealed: &[u8], key: &[u8; 32], aad: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < AES_GCM_NONCE_BYTES + TAG_BYTES {
        return None;
    }
    let (nonce, rest) = sealed.split_at(AES_GCM_NONCE_BYTES);
    let (tag, ciphertext) = rest.split_at(TAG_BYTES);
    let mut authenticated = Vec::with_capacity(ciphertext.len() + TAG_BYTES);
    authenticated.extend_from_slice(ciphertext);
    authenticated.extend_from_slice(tag);
    Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key))
        .decrypt(
            Nonce::from_slice(nonce),
            Payload {
                msg: &authenticated,
                aad,
            },
        )
        .ok()
}

fn random_nonce() -> [u8; AES_GCM_NONCE_BYTES] {
    let mut nonce = [0u8; AES_GCM_NONCE_BYTES];
    getrandom::fill(&mut nonce).expect("operating system randomness");
    nonce
}

fn scope_json(scope: &ScreenCapabilityScope) -> Value {
    let mut object = Map::new();
    object.insert("botId".to_owned(), Value::String(scope.bot_id.clone()));
    object.insert(
        "computerId".to_owned(),
        Value::String(scope.computer_id.clone()),
    );
    object.insert(
        "botGeneration".to_owned(),
        Value::from(scope.bot_generation),
    );
    object.insert(
        "computerGeneration".to_owned(),
        Value::from(scope.computer_generation),
    );
    object.insert(
        "controlLeaseId".to_owned(),
        match &scope.control_lease_id {
            Some(lease) => Value::String(lease.clone()),
            None => Value::Null,
        },
    );
    Value::Object(object)
}

#[allow(clippy::too_many_arguments)]
fn seal(
    url: &str,
    secret: &str,
    origin: &str,
    scope: &ScreenCapabilityScope,
    expires_at: i64,
    headers: Option<&BTreeMap<String, String>>,
    repeatable: bool,
    tunnel: Option<&str>,
) -> Result<String, ScreenSealError> {
    if let Some(headers) = headers {
        let as_value: Value = serde_json::to_value(headers).expect("string map");
        if !is_screen_proxy_headers(Some(&as_value)) {
            return Err(ScreenSealError::InvalidHeaders);
        }
    }
    if let Some(tunnel) = tunnel
        && !is_screen_tunnel(tunnel)
    {
        return Err(ScreenSealError::InvalidTunnel);
    }
    let target = url::Url::parse(url).map_err(|_| ScreenSealError::InvalidUrl)?;
    if target.scheme() != "https" && target.scheme() != "http" {
        return Err(ScreenSealError::InvalidProtocol);
    }
    let policy = if target
        .query_pairs()
        .any(|(key, value)| key == "view_only" && value == "false")
    {
        "control"
    } else {
        "view"
    };
    let key = seal_key(secret);
    let aad = format!("{policy}:{expires_at}");
    // Field order is the TS JSON.stringify order; the repeatable
    // nonce derives from these exact bytes.
    let mut payload = Map::new();
    payload.insert("url".to_owned(), Value::String(url.to_owned()));
    payload.insert("scope".to_owned(), scope_json(scope));
    if let Some(headers) = headers {
        payload.insert(
            "headers".to_owned(),
            serde_json::to_value(headers).expect("string map"),
        );
    }
    if let Some(tunnel) = tunnel {
        payload.insert("tunnel".to_owned(), Value::String(tunnel.to_owned()));
    }
    let plaintext = Value::Object(payload).to_string();
    let iv = if repeatable {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&key).expect("hmac key");
        mac.update(format!("{aad}\0{plaintext}").as_bytes());
        let digest = mac.finalize().into_bytes();
        let mut nonce = [0u8; AES_GCM_NONCE_BYTES];
        nonce.copy_from_slice(&digest[..AES_GCM_NONCE_BYTES]);
        nonce
    } else {
        random_nonce()
    };
    let token =
        URL_SAFE_NO_PAD.encode(seal_aes_gcm(plaintext.as_bytes(), &key, aad.as_bytes(), iv));
    let prefix = format!("/novnc/session/{policy}/{expires_at}.{token}");
    let origin_url = url::Url::parse(origin).map_err(|_| ScreenSealError::InvalidUrl)?;
    let origin_text = origin_url.origin().ascii_serialization();
    let pathname = target.path();
    let pathname = if pathname.is_empty() { "/" } else { pathname };
    let joined = format!("{origin_text}{prefix}{pathname}");
    let mut result = url::Url::parse(&joined).map_err(|_| ScreenSealError::InvalidUrl)?;
    let socket_path = if pathname == "/embed.html" {
        "websockify".to_owned()
    } else {
        format!("{prefix}/websockify")
    };
    // noVNC reads these from the browser URL. Keep its socket
    // inside the capability route while the provider's nested
    // socket token stays sealed server-side.
    {
        let mut query = result.query_pairs_mut();
        query.clear();
        query.append_pair("autoconnect", "true");
        query.append_pair("resize", "scale");
        query.append_pair(
            "view_only",
            if policy == "control" { "false" } else { "true" },
        );
        query.append_pair("path", &socket_path);
    }
    Ok(result.to_string())
}

pub fn seal_screen_capability(
    url: &str,
    secret: &str,
    origin: &str,
    scope: &ScreenCapabilityScope,
    now: i64,
    headers: Option<&BTreeMap<String, String>>,
    tunnel: Option<&str>,
) -> Result<String, ScreenSealError> {
    seal(
        url,
        secret,
        origin,
        scope,
        now + SCREEN_PROXY_TTL_MS,
        headers,
        false,
        tunnel,
    )
}

pub fn is_loopback_screen_target(url: &str) -> bool {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_owned))
        .is_some_and(|host| is_localhost_or_loopback_ip(&host))
}

/// Issue a screen capability. Loopback targets get a fresh seal
/// per call. Remote targets get the same seal from every server
/// for the same upstream URL and scope until less than
/// `REMOTE_SCREEN_CAPABILITY_MIN_REMAINING_MS` of it remains, so
/// an in-flight viewer is not raced by token rotation.
pub fn issue_screen_capability(
    url: &str,
    secret: &str,
    origin: &str,
    scope: &ScreenCapabilityScope,
    now: i64,
    headers: Option<&BTreeMap<String, String>>,
    tunnel: Option<&str>,
) -> Result<String, ScreenSealError> {
    if is_loopback_screen_target(url) && tunnel.is_none() {
        return seal_screen_capability(url, secret, origin, scope, now, headers, None);
    }
    let expires_at = (now.div_euclid(REMOTE_SCREEN_SEAL_WINDOW_MS) + 1)
        * REMOTE_SCREEN_SEAL_WINDOW_MS
        + REMOTE_SCREEN_CAPABILITY_MIN_REMAINING_MS;
    seal(
        url, secret, origin, scope, expires_at, headers, true, tunnel,
    )
}

pub fn add_screen_proxy_capability(
    url: &str,
    secret: &str,
    origin: &str,
    scope: &ScreenCapabilityScope,
    now: i64,
    headers: Option<&BTreeMap<String, String>>,
    tunnel: Option<&str>,
) -> Result<String, ScreenSealError> {
    // Local/desktop providers return non-http schemes (e.g.
    // desktop://). Those never traverse the web proxy, so seal
    // only http(s) upstream URLs.
    let parsed = url::Url::parse(url).map_err(|_| ScreenSealError::InvalidUrl)?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return Ok(url.to_owned());
    }
    issue_screen_capability(url, secret, origin, scope, now, headers, tunnel)
}

pub fn screen_policy_path(requested_path: &str, interactive: bool) -> String {
    let base = url::Url::parse("http://screen.invalid").expect("static base");
    let Ok(mut parsed) = base.join(requested_path) else {
        return requested_path.to_owned();
    };
    let pathname = parsed.path().to_owned();
    if pathname == "/embed.html" || pathname == "/vnc.html" {
        let wanted = if interactive { "false" } else { "true" };
        let mut pairs: Vec<(String, String)> = Vec::new();
        let mut replaced = false;
        for (key, value) in parsed.query_pairs() {
            if key == "view_only" {
                if !replaced {
                    pairs.push((key.into_owned(), wanted.to_owned()));
                    replaced = true;
                }
            } else {
                pairs.push((key.into_owned(), value.into_owned()));
            }
        }
        if !replaced {
            pairs.push(("view_only".to_owned(), wanted.to_owned()));
        }
        let mut query = parsed.query_pairs_mut();
        query.clear();
        query.extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    }
    let search = parsed
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    format!("{}{search}", parsed.path())
}

fn remote_target_path(target: &url::Url, requested_path: &str) -> String {
    let base = url::Url::parse("https://screen.invalid").expect("static base");
    let Ok(requested) = base.join(requested_path) else {
        return requested_path.to_owned();
    };
    let requested_pathname = requested.path();
    let target_pathname = target.path();
    let path = if !requested_pathname.is_empty() {
        requested_pathname
    } else if !target_pathname.is_empty() {
        target_pathname
    } else {
        "/"
    };
    let target_search = target
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    let requested_search = requested
        .query()
        .map(|query| format!("?{query}"))
        .unwrap_or_default();
    if path == "/websockify"
        && let Some((_, nested)) = target.query_pairs().find(|(key, _)| key == "path")
        && let Ok(socket) = target.join(&nested)
    {
        let socket_search = socket
            .query()
            .map(|query| format!("?{query}"))
            .unwrap_or_default();
        return format!("{}{socket_search}", socket.path());
    }
    if path == target_pathname || path == "/websockify" {
        return format!("{path}{target_search}");
    }
    format!("{path}{requested_search}")
}

/// Plain-HTTP screens stay on this machine, the private network,
/// or a bot's Compose service.
fn is_allowed_target_name(hostname: &str) -> bool {
    hostname == "localhost"
        || (ip_version(hostname) != 0 && is_private_network_address(hostname))
        || hostname.strip_prefix("rakazo-bot-").is_some_and(|rest| {
            !rest.is_empty()
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
        })
}

fn safe_generation(value: Option<&Value>) -> Option<i64> {
    let number = value.and_then(Value::as_i64)?;
    (number.abs() <= MAX_SAFE_INTEGER).then_some(number)
}

pub fn open_screen_capability(
    path: Option<&str>,
    secret: &str,
    now: i64,
) -> Option<OpenedScreenCapability> {
    let path = path?;
    let rest = path.strip_prefix("/novnc/session/")?;
    let (policy, rest) = rest
        .strip_prefix("view/")
        .map(|r| ("view", r))
        .or_else(|| rest.strip_prefix("control/").map(|r| ("control", r)))?;
    let dot = rest.find('.')?;
    let expires_text = &rest[..dot];
    if expires_text.is_empty() || !expires_text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let expires_at: i64 = expires_text.parse().ok()?;
    if !(0..=MAX_SAFE_INTEGER).contains(&expires_at) || expires_at <= now {
        return None;
    }
    let after_dot = &rest[dot + 1..];
    let token_end = after_dot
        .find(['/', '?'])
        .unwrap_or(after_dot.len());
    let token = &after_dot[..token_end];
    if token.is_empty()
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let tail = &after_dot[token_end..];
    let (request_path, request_query) = match tail.find('?') {
        Some(q) => (&tail[..q], &tail[q..]),
        None => (tail, ""),
    };
    let sealed = URL_SAFE_NO_PAD.decode(token).ok()?;
    let key = seal_key(secret);
    let aad = format!("{policy}:{expires_at}");
    let plaintext = open_aes_gcm(&sealed, &key, aad.as_bytes())?;
    let payload: Value = serde_json::from_slice(&plaintext).ok()?;
    if !is_screen_proxy_headers(payload.get("headers")) {
        return None;
    }
    let tunnel = match payload.get("tunnel") {
        None => None,
        Some(Value::String(tunnel)) if is_screen_tunnel(tunnel) => Some(tunnel.clone()),
        Some(_) => return None,
    };
    let scope_value = payload.get("scope")?;
    let scope = ScreenCapabilityScope {
        bot_id: scope_value.get("botId")?.as_str()?.to_owned(),
        computer_id: scope_value.get("computerId")?.as_str()?.to_owned(),
        bot_generation: safe_generation(scope_value.get("botGeneration"))?,
        computer_generation: safe_generation(scope_value.get("computerGeneration"))?,
        control_lease_id: match scope_value.get("controlLeaseId") {
            Some(Value::Null) => None,
            Some(Value::String(lease)) => Some(lease.clone()),
            _ => return None,
        },
    };
    let upstream = payload.get("url")?.as_str()?;
    let target = url::Url::parse(upstream).ok()?;
    if target.scheme() != "https" && target.scheme() != "http" {
        return None;
    }
    let port = target
        .port()
        .unwrap_or(if target.scheme() == "https" { 443 } else { 80 });
    let hostname = target.host_str()?.to_owned();
    if target.scheme() == "http"
        && ((tunnel.is_none() && !is_allowed_target_name(&hostname))
            || !(1024..=65535).contains(&port))
    {
        return None;
    }
    let interactive = policy == "control";
    let requested_path = format!(
        "{}{request_query}",
        if request_path.is_empty() {
            target.path()
        } else {
            request_path
        }
    );
    let headers = match payload.get("headers") {
        None => None,
        Some(Value::Object(object)) => Some(
            object
                .iter()
                .map(|(name, value)| (name.clone(), value.as_str().unwrap_or_default().to_owned()))
                .collect::<BTreeMap<_, _>>(),
        ),
        Some(_) => return None,
    };
    Some(OpenedScreenCapability {
        scope,
        expires_at,
        target: ScreenProxyTarget {
            protocol: format!("{}:", target.scheme()),
            // JS URL hostnames keep IPv6 brackets (as does the
            // url crate); the target is rebuilt into a URL by
            // the proxy.
            hostname: hostname.clone(),
            port: port as u32,
            path: screen_policy_path(&remote_target_path(&target, &requested_path), interactive),
            interactive,
            headers,
            tunnel,
        },
    })
}
