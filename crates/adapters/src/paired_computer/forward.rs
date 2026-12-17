//! Between processes (ACC-14): the internal forward secret, the
//! own-address derivation, the sending client, and the NDJSON
//! streaming both ways. Internal paths are not under `/api`, so
//! the public proxy never routes them.
//! TS sources: packages/adapters/src/devices/transport/
//! desktop-forwarding.ts, apps/api/src/env.ts (origin check),
//! apps/api/src/devices/desktop-forwarding.ts (the routes' body).

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_util::Stream;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::Sha256;

use super::client::ClientError;
use super::hub::{FrameStream, UserDeviceRoute};
use super::protocol::{HostComputerRequest, MAX_MESSAGE_BYTES, RevokeReason};

/// `USER_DEVICE_FORWARD_PATH`.
pub const FORWARD_PATH: &str = "/internal/user-devices/request";
/// `USER_DEVICE_DISCONNECT_PATH`.
pub const DISCONNECT_PATH: &str = "/internal/user-devices/disconnect";
/// The offline text when a forward is not held (409).
pub const OFFLINE_MESSAGE: &str = "Your computer is not connected. Open the Rakazo desktop app.";
/// `FORWARD_FAILED_MESSAGE`.
pub const FORWARD_FAILED_MESSAGE: &str =
    "Rakazo could not reach your computer. Check the result before retrying.";
/// The startup refusal for a bad forward origin.
pub const BAD_ORIGIN_MESSAGE: &str =
    "USER_DEVICE_FORWARD_ORIGIN must be an HTTP(S) origin without credentials";

/// `userDeviceForwardSecret`: hex HMAC-SHA256 of the domain word
/// under the encryption key.
pub fn forward_secret(encryption_key: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(encryption_key.as_bytes())
        .expect("hmac accepts any key");
    mac.update(b"rakazo:user-device-forward:v1");
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// `validUserDeviceForwardSecret`: a `Bearer` token compared in
/// constant time after the length.
pub fn valid_forward_secret(expected: &str, header: Option<&str>) -> bool {
    let Some(supplied) = header.and_then(|value| value.strip_prefix("Bearer ")) else {
        return false;
    };
    if supplied.is_empty() {
        return false;
    }
    constant_time_eq(expected.as_bytes(), supplied.as_bytes())
}

/// Validates `USER_DEVICE_FORWARD_ORIGIN` and returns the
/// normalized origin (`url.origin`): an http(s) origin without
/// credentials, path, query or fragment.
pub fn validate_forward_origin(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(configured) = raw.map(str::trim).filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    let invalid = || BAD_ORIGIN_MESSAGE.to_string();
    let (scheme, rest) = configured.split_once("://").ok_or_else(invalid)?;
    let scheme = scheme.to_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(invalid());
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return Err(invalid());
    }
    let authority = match rest.split_once('/') {
        Some((authority, path)) => {
            if !path.is_empty() {
                return Err(invalid());
            }
            authority
        }
        None => rest,
    };
    if authority.is_empty() || authority.contains(' ') || authority.contains('\\') {
        return Err(invalid());
    }
    let (host, port) = split_authority(authority).ok_or_else(invalid)?;
    let host = host.to_lowercase();
    let default_port = if scheme == "http" { 80 } else { 443 };
    let port_suffix = match port {
        Some(port) if port != default_port => format!(":{port}"),
        _ => String::new(),
    };
    let host_display = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Ok(Some(format!("{scheme}://{host_display}{port_suffix}")))
}

fn split_authority(authority: &str) -> Option<(&str, Option<u32>)> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        if host.is_empty() {
            return None;
        }
        return match tail.strip_prefix(':') {
            Some(port) => Some((host, Some(port.parse().ok()?))),
            None if tail.is_empty() => Some((host, None)),
            None => None,
        };
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            if host.is_empty() {
                None
            } else {
                Some((host, Some(port.parse().ok()?)))
            }
        }
        _ => {
            if authority.is_empty() {
                None
            } else {
                Some((authority, None))
            }
        }
    }
}

/// One network interface address, for the own-address derivation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InterfaceAddr {
    pub address: String,
    pub is_ipv4: bool,
    pub internal: bool,
}

/// The host part of a database URL, for the route-source probe.
pub fn database_host(database_url: &str) -> Option<String> {
    let rest = database_url.split_once("://")?.1;
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit('@').next()?;
    if let Some(stripped) = authority.strip_prefix('[') {
        return stripped.split(']').next().map(str::to_string);
    }
    let host = authority.split(':').next()?;
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// `userDeviceInternalAddress`: the configured origin, else the
/// bind address; for a wildcard bind, the address this host sends
/// from to reach the database, then the first IPv4 address, then
/// a non-link-local IPv6 address, then loopback.
pub fn internal_address(
    api_host: &str,
    port: u16,
    forward_origin: Option<&str>,
    database_url: Option<&str>,
    interfaces: &[InterfaceAddr],
    source_address: &dyn Fn(&str) -> Option<String>,
) -> String {
    if let Some(origin) = forward_origin {
        return origin.to_string();
    }
    let mut address = api_host.to_string();
    if address.is_empty() || address == "0.0.0.0" || address == "::" {
        let candidates: Vec<&InterfaceAddr> =
            interfaces.iter().filter(|entry| !entry.internal).collect();
        let to_database = database_url
            .and_then(database_host)
            .and_then(|host| source_address(&host));
        address = candidates
            .iter()
            .find(|entry| Some(entry.address.as_str()) == to_database.as_deref())
            .map(|entry| entry.address.clone())
            .or_else(|| {
                candidates
                    .iter()
                    .find(|entry| entry.is_ipv4)
                    .map(|entry| entry.address.clone())
            })
            .or_else(|| {
                candidates
                    .iter()
                    .find(|entry| !entry.is_ipv4 && !entry.address.starts_with("fe80"))
                    .map(|entry| entry.address.clone())
            })
            .unwrap_or_else(|| "127.0.0.1".to_string());
    }
    if address.contains(':') {
        format!("http://[{address}]:{port}")
    } else {
        format!("http://{address}:{port}")
    }
}

/// The local address this host sends from to reach `host`: a UDP
/// connect only picks the route, nothing is sent. Blocking DNS;
/// call from a blocking pool.
pub fn route_source_address(host: &str) -> Option<String> {
    use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
    let target: SocketAddr = (host, 9u16).to_socket_addrs().ok()?.next()?;
    let bind = if target.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind).ok()?;
    socket.connect(target).ok()?;
    socket.local_addr().ok().map(|addr| addr.ip().to_string())
}

/// This host's interface addresses (`os.networkInterfaces`).
pub fn system_interfaces() -> Vec<InterfaceAddr> {
    #[cfg(unix)]
    {
        system_interfaces_unix()
    }
    #[cfg(not(unix))]
    {
        Vec::new()
    }
}

#[cfg(unix)]
fn system_interfaces_unix() -> Vec<InterfaceAddr> {
    let mut out: Vec<InterfaceAddr> = Vec::new();
    unsafe {
        let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut head) != 0 || head.is_null() {
            return out;
        }
        let mut current = head;
        while !current.is_null() {
            let entry = &*current;
            if !entry.ifa_addr.is_null() {
                let family = (*entry.ifa_addr).sa_family as i32;
                let text = if family == libc::AF_INET {
                    let addr = &*(entry.ifa_addr as *const libc::sockaddr_in);
                    let raw = u32::from_ne_bytes(addr.sin_addr.s_addr.to_ne_bytes());
                    Some(std::net::Ipv4Addr::from(raw.to_be()).to_string())
                } else if family == libc::AF_INET6 {
                    let addr = &*(entry.ifa_addr as *const libc::sockaddr_in6);
                    Some(std::net::Ipv6Addr::from(addr.sin6_addr.s6_addr).to_string())
                } else {
                    None
                };
                if let Some(address) = text {
                    out.push(InterfaceAddr {
                        address,
                        is_ipv4: family == libc::AF_INET,
                        internal: entry.ifa_flags & (libc::IFF_LOOPBACK as u32) != 0,
                    });
                }
            }
            current = entry.ifa_next;
        }
        libc::freeifaddrs(head);
    }
    out
}

fn de_bounded_id<'de, D>(deserializer: D, max: usize) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.is_empty() || value.encode_utf16().count() > max {
        return Err(serde::de::Error::custom("id length"));
    }
    Ok(value)
}

fn de_device_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    de_bounded_id(deserializer, 64)
}

fn de_user_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    de_bounded_id(deserializer, 128)
}

/// Body of `/internal/user-devices/request`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ForwardBody {
    #[serde(rename = "deviceId", deserialize_with = "de_device_id")]
    pub device_id: String,
    #[serde(rename = "userId", deserialize_with = "de_user_id")]
    pub user_id: String,
    #[serde(rename = "connectionId", deserialize_with = "de_device_id")]
    pub connection_id: String,
    pub request: HostComputerRequest,
}

/// Body of `/internal/user-devices/disconnect`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisconnectBody {
    #[serde(rename = "deviceId", deserialize_with = "de_device_id")]
    pub device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<RevokeReason>,
}

/// Sends a request to the process holding a selected connection.
/// Never selects another device and never repeats a request.
pub struct DesktopForwarder {
    secret: String,
    http: reqwest::Client,
}

impl DesktopForwarder {
    pub fn new(secret: String, http: reqwest::Client) -> Self {
        Self { secret, http }
    }

    fn post(
        &self,
        address: &str,
        path: &str,
        body: Value,
    ) -> Pin<Box<dyn Future<Output = Result<reqwest::Response, reqwest::Error>> + Send + '_>> {
        let url = format!("{}{}", address.trim_end_matches('/'), path);
        Box::pin(
            self.http
                .post(url)
                .header(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {}", self.secret),
                )
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .json(&body)
                .send(),
        )
    }

    /// Streams the raw frames of one forwarded request.
    pub async fn frames(
        &self,
        address: &str,
        route: &UserDeviceRoute,
        request: &HostComputerRequest,
    ) -> Result<ForwardStream, ClientError> {
        let body = serde_json::json!({
            "deviceId": route.device_id,
            "userId": route.user_id,
            "connectionId": route.connection_id,
            "request": request,
        });
        let response = match self.post(address, FORWARD_PATH, body).await {
            Ok(response) => response,
            Err(error) => {
                tracing::warn!(%error, "user device request forward failed");
                return Err(ClientError::Message(FORWARD_FAILED_MESSAGE.to_string()));
            }
        };
        if !response.status().is_success() {
            let status = response.status();
            if status == reqwest::StatusCode::CONFLICT {
                return Err(ClientError::Offline);
            }
            tracing::warn!(%status, "user device request forward failed");
            return Err(ClientError::Message(FORWARD_FAILED_MESSAGE.to_string()));
        }
        Ok(ForwardStream::new(response.bytes_stream()))
    }

    /// Forwards a device-level disconnect with a five-second limit;
    /// failures are only logged.
    pub async fn disconnect(&self, address: &str, device_id: &str, reason: Option<RevokeReason>) {
        let mut body = serde_json::json!({ "deviceId": device_id });
        if let Some(word) = reason {
            body["reason"] = serde_json::Value::String(word.wire().to_string());
        }
        let url = format!("{}{}", address.trim_end_matches('/'), DISCONNECT_PATH);
        let outcome = self
            .http
            .post(url)
            .header(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {}", self.secret),
            )
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .timeout(Duration::from_secs(5))
            .json(&body)
            .send()
            .await;
        match outcome {
            Ok(response) => {
                if !response.status().is_success() {
                    let status = response.status();
                    tracing::warn!(%status, "user device disconnect forward failed");
                }
            }
            Err(error) => {
                tracing::warn!(%error, "user device disconnect forward failed");
            }
        }
    }
}

/// NDJSON lines of one forwarded response; a line longer than the
/// largest message fails with the too-large text.
pub struct ForwardStream {
    inner: Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>,
    pending: Vec<u8>,
    ended: bool,
}

impl ForwardStream {
    fn new<S>(stream: S) -> Self
    where
        S: Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    {
        Self {
            inner: Box::pin(stream),
            pending: Vec::new(),
            ended: false,
        }
    }
}

fn too_large() -> ClientError {
    ClientError::Message("Response from your computer is too large".to_string())
}

impl Stream for ForwardStream {
    type Item = Result<Value, ClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.ended {
            return Poll::Ready(None);
        }
        loop {
            if let Some(newline) = self.pending.iter().position(|byte| *byte == b'\n') {
                if newline > MAX_MESSAGE_BYTES {
                    self.ended = true;
                    return Poll::Ready(Some(Err(too_large())));
                }
                let line: Vec<u8> = self.pending.drain(..=newline).collect();
                let text = String::from_utf8_lossy(&line[..line.len() - 1]);
                return match serde_json::from_str::<Value>(&text) {
                    Ok(value) => Poll::Ready(Some(Ok(value))),
                    Err(error) => {
                        self.ended = true;
                        Poll::Ready(Some(Err(ClientError::Message(error.to_string()))))
                    }
                };
            }
            if self.pending.len() > MAX_MESSAGE_BYTES {
                self.ended = true;
                return Poll::Ready(Some(Err(too_large())));
            }
            match self.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => self.pending.extend_from_slice(&chunk),
                Poll::Ready(Some(Err(_error))) => {
                    self.ended = true;
                    return Poll::Ready(Some(Err(ClientError::Message(
                        FORWARD_FAILED_MESSAGE.to_string(),
                    ))));
                }
                Poll::Ready(None) => {
                    self.ended = true;
                    if self.pending.is_empty() {
                        return Poll::Ready(None);
                    }
                    let rest = std::mem::take(&mut self.pending);
                    let text = String::from_utf8_lossy(&rest);
                    return match serde_json::from_str::<Value>(text.trim()) {
                        Ok(value) => Poll::Ready(Some(Ok(value))),
                        Err(_) => Poll::Ready(None),
                    };
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

/// The receiving side (`forwardedDesktopStream`): one NDJSON line
/// per frame; a failure becomes a last `{"error": text}` line.
/// Dropping the stream cancels the request it reads.
pub fn ndjson_lines(
    frames: FrameStream,
) -> Pin<Box<dyn Stream<Item = Result<Bytes, std::io::Error>> + Send>> {
    let state = NdjsonState {
        frames,
        failed: false,
    };
    Box::pin(futures_util::stream::unfold(
        state,
        |mut state| async move {
            if state.failed {
                return None;
            }
            match futures_util::StreamExt::next(&mut state.frames).await {
                Some(Ok(frame)) => {
                    let line = format!(
                        "{}\n",
                        serde_json::to_string(&frame).expect("frame encodes")
                    );
                    Some((Ok(Bytes::from(line)), state))
                }
                Some(Err(message)) => {
                    state.failed = true;
                    let line = format!("{}\n", serde_json::json!({ "error": message }));
                    Some((Ok(Bytes::from(line)), state))
                }
                None => None,
            }
        },
    ))
}

struct NdjsonState {
    frames: FrameStream,
    failed: bool,
}

#[cfg(test)]
#[path = "forward_test.rs"]
mod forward_test;
