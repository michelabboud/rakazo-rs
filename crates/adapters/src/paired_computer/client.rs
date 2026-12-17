//! `PairedComputers` (ACC-14): reaches the requesting person's
//! connected computer from any API or worker process — directly
//! when this process holds the socket, otherwise forwarded over
//! internal HTTP to the process that does. A request is never
//! repeated after a lost response.
//! TS source: packages/adapters/src/computers/host/
//! user-device-gateway.ts (UserDevices, framesToValues).

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use chrono::NaiveDateTime;
use futures_util::Stream;
use serde_json::Value;

use rakazo_contracts::devices::UserDeviceSummary;

use super::forward::{DesktopForwarder, ForwardStream, forward_secret};
use super::hub::{
    ABORTED_MESSAGE, DISCONNECTED_MESSAGE, DeviceHub, DeviceStore, FrameStream, FramesError,
    OFFLINE_MESSAGE, ReleaseRow, UserDeviceRoute,
};
use super::protocol::{
    FrameKind, HostComputerRequest, MAX_BYTES, RevokeReason, classify_frame,
    deadline as request_deadline,
};

/// Why a computer request failed: the computer is offline (its own
/// error type in TS), or a message for the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClientError {
    Offline,
    Message(String),
}

impl ClientError {
    pub fn message(&self) -> &str {
        match self {
            Self::Offline => OFFLINE_MESSAGE,
            Self::Message(text) => text,
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ClientError {}

impl From<FramesError> for ClientError {
    fn from(error: FramesError) -> Self {
        match error {
            FramesError::Offline => Self::Offline,
            FramesError::Message(text) => Self::Message(text),
        }
    }
}

/// The connected computer behind a route (`UserDevice`).
#[derive(Clone, Debug)]
pub struct ConnectedDevice {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    /// Screen control only, no shell (TS `screenOnly`); paired
    /// desktops are never screen-only.
    pub screen_only: bool,
}

/// One paired computer as the tools see it (TS
/// `UserComputerSummary`): the wire summary plus
/// screen-only-ness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSummary {
    pub device_id: String,
    pub name: String,
    pub platform: Option<String>,
    pub connected: bool,
    pub bound: Option<bool>,
    pub screen_only: bool,
}

/// The gateway the run tools reach paired computers through
/// (TS `UserDeviceGateway`). `PairedComputers` is the
/// production implementation; tests substitute a fake.
/// One computer request's frame stream.
pub type RequestStream = Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>>;

/// The future producing a request stream.
pub type RequestFuture<'a> =
    Pin<Box<dyn std::future::Future<Output = Result<RequestStream, ClientError>> + Send + 'a>>;

pub trait UserDeviceGateway: Send + Sync {
    fn connected<'a>(
        &'a self,
        user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<ConnectedDevice>, String>> + Send + 'a>>;

    fn list<'a>(
        &'a self,
        user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<DeviceSummary>, String>> + Send + 'a>>;

    fn paired_since<'a>(
        &'a self,
        user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<NaiveDateTime>, String>> + Send + 'a>>;

    fn request<'a>(
        &'a self,
        user_id: &'a str,
        request: HostComputerRequest,
        device_id: Option<&'a str>,
    ) -> RequestFuture<'a>;
}

enum RawSource {
    Direct(FrameStream),
    Forward(ForwardStream),
}

/// The values of one request (`framesToValues`): heartbeats are
/// skipped, `done` ends the stream, an error frame is the error,
/// anything unreadable is an invalid response, and an end without
/// `done` is the disconnected text. The deadline is TS's linked
/// abort signal.
pub struct ValueStream {
    source: Option<RawSource>,
    finished: bool,
    sleeper: Option<Pin<Box<tokio::time::Sleep>>>,
}

fn map_frame(finished: &mut bool, frame: &Value) -> Poll<Option<Result<Value, ClientError>>> {
    match classify_frame(frame) {
        FrameKind::Error(text) => {
            *finished = true;
            Poll::Ready(Some(Err(ClientError::Message(text.to_string()))))
        }
        FrameKind::Heartbeat => Poll::Pending,
        FrameKind::Done => {
            *finished = true;
            Poll::Ready(None)
        }
        FrameKind::Value(value) => Poll::Ready(Some(Ok(value.clone()))),
        FrameKind::Invalid => {
            *finished = true;
            Poll::Ready(Some(Err(ClientError::Message(
                "Your computer sent an invalid response".to_string(),
            ))))
        }
    }
}

impl Stream for ValueStream {
    type Item = Result<Value, ClientError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        loop {
            let expired = match self.sleeper.as_mut() {
                Some(sleeper) => sleeper.as_mut().poll(cx).is_ready(),
                None => false,
            };
            if expired {
                self.finished = true;
                self.source = None;
                return Poll::Ready(Some(Err(ClientError::Message(ABORTED_MESSAGE.to_string()))));
            }
            let Some(source) = self.source.as_mut() else {
                self.finished = true;
                return Poll::Ready(None);
            };
            let polled = match source {
                RawSource::Direct(frames) => match Pin::new(frames).poll_next(cx) {
                    Poll::Ready(Some(Ok(frame))) => Some(map_frame(&mut self.finished, &frame)),
                    Poll::Ready(Some(Err(message))) => {
                        self.finished = true;
                        Some(Poll::Ready(Some(Err(ClientError::Message(message)))))
                    }
                    Poll::Ready(None) => {
                        self.finished = true;
                        Some(Poll::Ready(Some(Err(ClientError::Message(
                            DISCONNECTED_MESSAGE.to_string(),
                        )))))
                    }
                    Poll::Pending => None,
                },
                RawSource::Forward(frames) => match Pin::new(frames).poll_next(cx) {
                    Poll::Ready(Some(Ok(frame))) => Some(map_frame(&mut self.finished, &frame)),
                    Poll::Ready(Some(Err(error))) => {
                        self.finished = true;
                        Some(Poll::Ready(Some(Err(error))))
                    }
                    Poll::Ready(None) => {
                        self.finished = true;
                        Some(Poll::Ready(Some(Err(ClientError::Message(
                            DISCONNECTED_MESSAGE.to_string(),
                        )))))
                    }
                    Poll::Pending => None,
                },
            };
            match polled {
                Some(Poll::Pending) => {
                    // A heartbeat frame: read the next one without
                    // yielding, exactly as framesToValues skips it.
                    if self.finished {
                        return Poll::Ready(None);
                    }
                    continue;
                }
                Some(ready) => return ready,
                None => return Poll::Pending,
            }
        }
    }
}

/// Reaches a person's paired computers from any process.
pub struct PairedComputers {
    store: Arc<dyn DeviceStore>,
    hub: Option<Arc<DeviceHub>>,
    forwarder: DesktopForwarder,
    secret: String,
    http: reqwest::Client,
    relay: std::sync::OnceLock<Arc<super::egress_relay::EgressRelay>>,
}

impl PairedComputers {
    /// `hub` is present in API processes, which hold sockets; the
    /// worker passes none.
    pub fn new(
        store: Arc<dyn DeviceStore>,
        hub: Option<Arc<DeviceHub>>,
        encryption_key: &str,
        http: reqwest::Client,
    ) -> Self {
        let secret = forward_secret(encryption_key);
        Self {
            store,
            hub,
            forwarder: DesktopForwarder::new(secret.clone(), http.clone()),
            secret,
            http,
            relay: std::sync::OnceLock::new(),
        }
    }

    /// The egress relay of this process, once built (ACC-15):
    /// the relay forwards through this client, so the client
    /// carries it back for the routes to find.
    pub fn set_relay(&self, relay: Arc<super::egress_relay::EgressRelay>) {
        let _ = self.relay.set(relay);
    }

    pub fn relay(&self) -> Option<Arc<super::egress_relay::EgressRelay>> {
        self.relay.get().cloned()
    }

    /// The route a person’s request goes to, if any computer is
    /// connected (N1): freshest-heartbeat rows only, pairing order.
    pub async fn connected(
        &self,
        user_id: &str,
        device_id: Option<&str>,
    ) -> Result<Option<ConnectedDevice>, String> {
        let route = self.store.route(user_id, device_id).await?;
        Ok(route.map(|row| ConnectedDevice {
            device_id: row.device_id,
            name: row.name,
            platform: row.platform,
            screen_only: false,
        }))
    }

    /// The person's paired computers (N2): not revoked, newest
    /// first, each with its live state and the routed one bound.
    pub async fn list(&self, user_id: &str) -> Result<Vec<UserDeviceSummary>, String> {
        let bound = self.connected(user_id, None).await?;
        let rows = self.store.live_computers(user_id).await?;
        Ok(rows
            .into_iter()
            .map(|row| UserDeviceSummary {
                bound: Some(bound.as_ref().is_some_and(|d| d.device_id == row.device_id)),
                connected: row.connected,
                device_id: row.device_id,
                name: row.name,
                platform: Some(row.platform),
            })
            .collect())
    }

    /// When the oldest still-paired computer was paired.
    pub async fn paired_since(&self, user_id: &str) -> Result<Option<NaiveDateTime>, String> {
        self.store.paired_since(user_id).await
    }

    /// Revokes the person's devices whose pairing sign-in ended
    /// while they were offline, closing connected computers.
    pub async fn release_signed_out(&self, user_id: &str) -> Result<(), String> {
        let rows: Vec<ReleaseRow> = self.store.unrevoked_devices(user_id).await?;
        let computers: std::collections::HashSet<&str> = rows
            .iter()
            .filter(|row| row.kind == "computer")
            .map(|row| row.device.id.as_str())
            .collect();
        let refs: Vec<_> = rows.iter().map(|row| row.device.clone()).collect();
        let revoked = self.store.revoke_signed_out(&refs).await?;
        for id in revoked {
            if computers.contains(id.as_str()) {
                self.disconnect(&id, Some(RevokeReason::SessionEnded), true)
                    .await?;
            }
        }
        Ok(())
    }

    /// Streams one request's values. Dropping the stream cancels
    /// the work on the computer; the deadline follows N3.
    pub async fn request(
        &self,
        user_id: &str,
        request: &HostComputerRequest,
        device_id: Option<&str>,
    ) -> Result<ValueStream, ClientError> {
        let body = serde_json::to_string(request).expect("request encodes");
        if body.len() > MAX_BYTES {
            return Err(ClientError::Message(
                "Request to your computer is too large".to_string(),
            ));
        }
        let route = self
            .store
            .route(user_id, device_id)
            .await
            .map_err(ClientError::Message)?
            .ok_or(ClientError::Offline)?;
        let target = UserDeviceRoute {
            device_id: route.device_id.clone(),
            user_id: user_id.to_string(),
            connection_id: route.connection_id.clone(),
        };
        let deadline_at = request_deadline(request).map(|span| tokio::time::Instant::now() + span);
        let source = match self.hub.as_ref().filter(|hub| hub.holds(&target)) {
            Some(hub) => RawSource::Direct(hub.frames(&target, request).await?),
            None => RawSource::Forward(
                self.forwarder
                    .frames(&route.address, &target, request)
                    .await?,
            ),
        };
        Ok(ValueStream {
            source: Some(source),
            finished: false,
            sleeper: deadline_at.map(|at| Box::pin(tokio::time::sleep_until(at))),
        })
    }

    /// C5: whether the desktop app answers that it holds the
    /// approval for these hosts (three seconds, failures are
    /// simply "not approved").
    pub async fn desktop_has_browser_approval(
        &self,
        user_id: &str,
        bot_id: &str,
        device_id: &str,
        hosts: &[String],
        consent: &rakazo_contracts::computers::BrowserEgressConsentProof,
    ) -> bool {
        use super::protocol::{BaseFields, ConsentProof};
        let request = HostComputerRequest::BrowserEgressStatus {
            base: BaseFields {
                bot_id: bot_id.to_string(),
                run_id: None,
            },
            approved_hosts: hosts.to_vec(),
            consent: ConsentProof {
                expected_revision: consent.expected_revision.clone(),
                nonce: consent.nonce.clone(),
            },
        };
        let ask = async {
            let mut stream = self.request(user_id, &request, Some(device_id)).await?;
            match futures_util::StreamExt::next(&mut stream).await {
                Some(Ok(value)) => Ok(value),
                _ => Err(ClientError::Message("unconfirmed".to_string())),
            }
        };
        match tokio::time::timeout(std::time::Duration::from_secs(3), ask).await {
            Ok(Ok(value)) => match rakazo_contracts::browser_egress::parse_hosts(&value) {
                Some(approved) => {
                    rakazo_contracts::browser_egress::desktop_covers(&approved, hosts)
                }
                None => false,
            },
            _ => false,
        }
    }

    /// Closes the local socket at once and forwards a
    /// device-level revocation when another process holds it (I5).
    pub async fn disconnect(
        &self,
        device_id: &str,
        reason: Option<RevokeReason>,
        background: bool,
    ) -> Result<(), String> {
        let closed = match self.hub.as_ref() {
            Some(hub) => hub.disconnect(device_id, reason).await,
            None => None,
        };
        let connection = self.store.connection_for(device_id).await?;
        let Some(connection) = connection else {
            return Ok(());
        };
        if Some(connection.connection_id.as_str()) == closed.as_deref() {
            return Ok(());
        }
        if background {
            let address = connection.address.clone();
            let device_id = device_id.to_string();
            let forwarder = DesktopForwarder::new(self.secret.clone(), self.http.clone());
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    forwarder.disconnect(&address, &device_id, reason).await;
                });
            }
        } else {
            self.forwarder
                .disconnect(&connection.address, device_id, reason)
                .await;
        }
        Ok(())
    }
}

impl UserDeviceGateway for PairedComputers {
    fn connected<'a>(
        &'a self,
        user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<ConnectedDevice>, String>> + Send + 'a>>
    {
        Box::pin(async move { self.connected(user_id, device_id).await })
    }

    fn list<'a>(
        &'a self,
        user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<DeviceSummary>, String>> + Send + 'a>>
    {
        Box::pin(async move {
            Ok(self
                .list(user_id)
                .await?
                .into_iter()
                .map(|row| DeviceSummary {
                    device_id: row.device_id,
                    name: row.name,
                    platform: row.platform,
                    connected: row.connected,
                    bound: row.bound,
                    screen_only: false,
                })
                .collect())
        })
    }

    fn paired_since<'a>(
        &'a self,
        user_id: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Option<NaiveDateTime>, String>> + Send + 'a>>
    {
        Box::pin(async move { self.paired_since(user_id).await })
    }

    fn request<'a>(
        &'a self,
        user_id: &'a str,
        request: HostComputerRequest,
        device_id: Option<&'a str>,
    ) -> Pin<Box<dyn std::future::Future<
        Output = Result<Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>>, ClientError>,
    > + Send + 'a>> {
        Box::pin(async move {
            let stream = self.request(user_id, &request, device_id).await?;
            Ok(Box::pin(stream) as Pin<Box<dyn Stream<Item = Result<Value, ClientError>> + Send>>)
        })
    }
}
