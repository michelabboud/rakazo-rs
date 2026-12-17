//! The live connection hub of one API process (ACC-14): holds the
//! paired-computer sockets, records their connection rows through
//! a store port, streams request frames, and closes connections
//! on revocation, replacement, missed pings, or shutdown. The
//! socket halves sit behind traits so tests need no network.
//! TS source: packages/adapters/src/computers/host/
//! user-device-gateway.ts (UserDeviceHub, FrameQueue).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::task::{Context, Poll};
use std::time::Duration;

use chrono::NaiveDateTime;
use futures_util::Stream;
use serde_json::Value;
use tokio::sync::mpsc;

use super::protocol::{
    FrameKind, HostComputerRequest, MAX_MESSAGE_BYTES, RevokeReason, ServerMessage, classify_frame,
    client_frame, deadline as request_deadline, frame_is_terminal,
};

/// `USER_DEVICE_OFFLINE_MESSAGE`.
pub const OFFLINE_MESSAGE: &str = "Your computer is not connected. Open the Rakazo desktop app.";
/// `DISCONNECTED_MESSAGE`: the connection went while a request ran.
pub const DISCONNECTED_MESSAGE: &str =
    "Your computer disconnected. Check the result before retrying.";
/// The revocation text a running request fails with.
pub const REVOKED_MESSAGE: &str = "This computer was disconnected from Rakazo.";
/// What an aborted or timed-out request surfaces.
pub const ABORTED_MESSAGE: &str = "This operation was aborted";
/// `PING_INTERVAL_MS`.
pub const PING_INTERVAL: Duration = Duration::from_secs(25);

/// Raised when no live connection is held for a route.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OfflineError;

impl std::fmt::Display for OfflineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(OFFLINE_MESSAGE)
    }
}

impl std::error::Error for OfflineError {}

/// Why a frame stream could not start: offline, or the socket
/// send itself failed (surfaced as the disconnected text).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FramesError {
    Offline,
    Message(String),
}

impl std::fmt::Display for FramesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => OfflineError.fmt(f),
            Self::Message(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for FramesError {}

pub(crate) fn uuid_v4() -> String {
    use std::sync::atomic::AtomicU64;
    static FALLBACK_COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let tick = FALLBACK_COUNTER.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
        bytes = (nanos ^ tick)
            .to_le_bytes()
            .repeat(2)
            .try_into()
            .unwrap_or([0u8; 16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// A computer authenticated by bearer credential.
#[derive(Clone, Debug)]
pub struct AuthenticatedDevice {
    pub id: String,
    pub user_id: String,
    pub name: String,
    pub platform: String,
}

/// The device fields the signed-out release reads.
#[derive(Clone, Debug)]
pub struct DeviceRef {
    pub id: String,
    pub user_id: String,
    pub session_id: Option<String>,
}

/// One device row as the hub reads it back after a write.
#[derive(Clone, Debug)]
pub struct DeviceSession {
    pub id: String,
    pub user_id: String,
    pub revoked_at: Option<NaiveDateTime>,
    pub revoked_by: Option<String>,
    pub session_id: Option<String>,
}

impl DeviceSession {
    pub fn as_ref(&self) -> DeviceRef {
        DeviceRef {
            id: self.id.clone(),
            user_id: self.user_id.clone(),
            session_id: self.session_id.clone(),
        }
    }
}

/// The stored reason word for a `revokedBy` value.
pub fn revoke_reason_of(revoked_by: Option<&str>) -> Option<RevokeReason> {
    match revoked_by {
        Some("session") => Some(RevokeReason::SessionEnded),
        _ => None,
    }
}

/// Where a request for a person goes (`UserDeviceRoute`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserDeviceRoute {
    pub device_id: String,
    pub user_id: String,
    pub connection_id: String,
}

/// A connection row naming another process.
#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub device_id: String,
    pub connection_id: String,
    pub address: String,
}

/// A routed connection with its device's display fields.
#[derive(Clone, Debug)]
pub struct RouteRow {
    pub device_id: String,
    pub connection_id: String,
    pub address: String,
    pub name: String,
    pub platform: String,
}

/// One not-revoked computer with its live-connection state.
#[derive(Clone, Debug)]
pub struct LiveComputerRow {
    pub device_id: String,
    pub name: String,
    pub platform: String,
    pub connected: bool,
}

/// A device the signed-out release must consider, kind included.
#[derive(Clone, Debug)]
pub struct ReleaseRow {
    pub device: DeviceRef,
    pub kind: String,
}

type StoreFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

/// The persistence port (`paired-device-socket-records` plus the
/// gateway reads). The Postgres implementation lives in rakazo-db.
pub trait DeviceStore: Send + Sync {
    /// C5: upsert the connection row and touch `lastSeenAt`.
    fn record_connection<'a>(
        &'a self,
        device_id: &'a str,
        connection_id: &'a str,
        address: &'a str,
    ) -> StoreFuture<'a, ()>;
    /// C9: forget one connection, by connection id.
    fn forget_connection<'a>(&'a self, connection_id: &'a str) -> StoreFuture<'a, ()>;
    /// Shutdown: forget several connections at once.
    fn forget_connections<'a>(&'a self, connection_ids: &'a [String]) -> StoreFuture<'a, ()>;
    /// C7: stamp heartbeats and `lastSeenAt`, then read the devices.
    fn refresh_connections<'a>(
        &'a self,
        live: &'a [(String, String)],
    ) -> StoreFuture<'a, Vec<DeviceSession>>;
    /// C6: read one device back after its row was written.
    fn connection_session<'a>(
        &'a self,
        device_id: &'a str,
    ) -> StoreFuture<'a, Option<DeviceSession>>;
    /// Revoke the devices whose sign-in ended; returns their ids.
    fn revoke_signed_out<'a>(&'a self, devices: &'a [DeviceRef]) -> StoreFuture<'a, Vec<String>>;
    /// N1: the routed connection for a person (and device).
    fn route<'a>(
        &'a self,
        user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> StoreFuture<'a, Option<RouteRow>>;
    /// The connection row of one device, whichever process holds it.
    fn connection_for<'a>(&'a self, device_id: &'a str) -> StoreFuture<'a, Option<ConnectionRow>>;
    /// N2 list rows: not-revoked computers, connected by fresh heartbeat.
    fn live_computers<'a>(&'a self, user_id: &'a str) -> StoreFuture<'a, Vec<LiveComputerRow>>;
    /// N2: when the oldest still-paired computer was paired.
    fn paired_since<'a>(&'a self, user_id: &'a str) -> StoreFuture<'a, Option<NaiveDateTime>>;
    /// Every not-revoked device of a person, for the signed-out release.
    fn unrevoked_devices<'a>(&'a self, user_id: &'a str) -> StoreFuture<'a, Vec<ReleaseRow>>;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the reader half of a socket reports.
pub enum SocketEvent {
    Message(String),
    Pong,
}

/// The writing half of a device socket.
pub trait SocketWriter: Send {
    fn send_text(
        &mut self,
        text: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn ping(&mut self) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
    fn close(&mut self, code: u16, reason: &str) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
    fn terminate(&mut self);
}

/// One reader poll: the next event, or `None` when closed.
pub type NextEventFuture<'a> =
    Pin<Box<dyn Future<Output = Option<Result<SocketEvent, String>>> + Send + 'a>>;

/// The reading half of a device socket: `None` is closed, `Err` is
/// a socket error (oversize or malformed input lands here too).
pub trait SocketReader: Send {
    fn next_event(&mut self) -> NextEventFuture<'_>;
}

/// Buffers one request's frames until its consumer reads them
/// (`FrameQueue`): unread bytes may reach twice the largest
/// message, then the request fails as too large.
struct FrameQueue {
    sender: Mutex<Option<mpsc::UnboundedSender<(Value, usize)>>>,
    bytes: AtomicUsize,
    failure: Mutex<Option<String>>,
    lost: AtomicBool,
}

impl FrameQueue {
    fn new() -> (Arc<Self>, mpsc::UnboundedReceiver<(Value, usize)>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (
            Arc::new(Self {
                sender: Mutex::new(Some(sender)),
                bytes: AtomicUsize::new(0),
                failure: Mutex::new(None),
                lost: AtomicBool::new(false),
            }),
            receiver,
        )
    }

    fn push(&self, frame: Value, size: usize) {
        if lock(&self.failure).is_some() {
            return;
        }
        let total = self.bytes.fetch_add(size, Ordering::SeqCst) + size;
        if total > 2 * MAX_MESSAGE_BYTES {
            self.fail(
                "Response from your computer is too large".to_string(),
                false,
            );
            return;
        }
        if let Some(sender) = lock(&self.sender).as_ref() {
            let _ = sender.send((frame, size));
        }
    }

    fn fail(&self, message: String, lost: bool) {
        {
            let mut failure = lock(&self.failure);
            if failure.is_none() {
                *failure = Some(message);
            }
        }
        if lost {
            self.lost.store(true, Ordering::SeqCst);
        }
        let _ = lock(&self.sender).take();
    }

    fn failure(&self) -> Option<String> {
        lock(&self.failure).clone()
    }
}

struct LiveDevice {
    device: AuthenticatedDevice,
    connection_id: String,
    writer: Arc<tokio::sync::Mutex<Box<dyn SocketWriter>>>,
    pending: Mutex<HashMap<String, Arc<FrameQueue>>>,
    alive: AtomicBool,
    recorded: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct HubInner {
    store: Arc<dyn DeviceStore>,
    address: String,
    live: Mutex<HashMap<String, Arc<LiveDevice>>>,
    upsert_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    cleanups: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    closed: AtomicBool,
}

impl HubInner {
    fn is_current(&self, device_id: &str, entry: &Arc<LiveDevice>) -> bool {
        match lock(&self.live).get(device_id) {
            Some(current) => Arc::ptr_eq(current, entry),
            None => false,
        }
    }

    fn holds(&self, route: &UserDeviceRoute) -> bool {
        match lock(&self.live).get(&route.device_id) {
            Some(entry) => {
                entry.connection_id == route.connection_id && entry.device.user_id == route.user_id
            }
            None => false,
        }
    }

    fn writer_of(&self, device_id: &str) -> Option<Arc<tokio::sync::Mutex<Box<dyn SocketWriter>>>> {
        self.live
            .lock()
            .expect("live lock")
            .get(device_id)
            .map(|entry| entry.writer.clone())
    }

    fn receive(&self, entry: &Arc<LiveDevice>, text: &str) {
        let Ok(parsed) = serde_json::from_str::<Value>(text) else {
            return;
        };
        let Some((id, frame)) = client_frame(&parsed) else {
            return;
        };
        let queue = {
            let pending = lock(&entry.pending);
            pending.get(&id).cloned()
        };
        if let Some(queue) = queue {
            queue.push(frame, text.len());
        }
    }

    /// Forgets a connection and fails its requests; with a close
    /// code the socket is closed gracefully, without it is
    /// terminated. The row forget runs after this connection's own
    /// record write finished, and only ever by its connection id.
    async fn drop_entry(
        &self,
        entry: &Arc<LiveDevice>,
        fail_message: &str,
        close: Option<(u16, &'static str)>,
    ) {
        {
            let mut live = lock(&self.live);
            if matches!(live.get(&entry.device.id), Some(current) if Arc::ptr_eq(current, entry)) {
                live.remove(&entry.device.id);
            }
        }
        {
            let pending: Vec<Arc<FrameQueue>> = {
                let mut pending = lock(&entry.pending);
                pending.drain().map(|(_, queue)| queue).collect()
            };
            for queue in pending {
                queue.fail(fail_message.to_string(), true);
            }
        }
        {
            let mut writer = entry.writer.lock().await;
            match close {
                Some((code, reason)) => writer.close(code, reason).await,
                None => writer.terminate(),
            }
        }
        let recorded = lock(&entry.recorded).take();
        let store = self.store.clone();
        let connection_id = entry.connection_id.clone();
        let handle = tokio::spawn(async move {
            if let Some(recorded) = recorded {
                let _ = recorded.await;
            }
            if let Err(error) = store.forget_connection(&connection_id).await {
                tracing::warn!(%error, "user device connection cleanup failed");
            }
        });
        let mut cleanups = lock(&self.cleanups);
        cleanups.retain(|open| !open.is_finished());
        cleanups.push(handle);
    }

    async fn disconnect(&self, device_id: &str, reason: Option<RevokeReason>) -> Option<String> {
        let entry = {
            let live = lock(&self.live);
            live.get(device_id).cloned()?
        };
        let text = serde_json::to_string(&ServerMessage::Revoked { reason })
            .expect("revoked message encodes");
        {
            let mut writer = entry.writer.lock().await;
            let _ = writer.send_text(text).await;
        }
        let connection_id = entry.connection_id.clone();
        self.drop_entry(&entry, REVOKED_MESSAGE, Some((4001, "Revoked")))
            .await;
        Some(connection_id)
    }

    async fn heartbeat(&self) {
        let entries: Vec<Arc<LiveDevice>> = self
            .live
            .lock()
            .expect("live lock")
            .values()
            .cloned()
            .collect();
        for entry in &entries {
            if !entry.alive.swap(false, Ordering::SeqCst) {
                self.drop_entry(entry, DISCONNECTED_MESSAGE, None).await;
                continue;
            }
            let ping = {
                let mut writer = entry.writer.lock().await;
                writer.ping().await
            };
            if ping.is_err() {
                self.drop_entry(entry, DISCONNECTED_MESSAGE, None).await;
            }
        }
        let live: Vec<Arc<LiveDevice>> = self
            .live
            .lock()
            .expect("live lock")
            .values()
            .cloned()
            .collect();
        if live.is_empty() {
            return;
        }
        let pairs: Vec<(String, String)> = live
            .iter()
            .map(|entry| (entry.device.id.clone(), entry.connection_id.clone()))
            .collect();
        let refresh = async {
            let devices = self.store.refresh_connections(&pairs).await?;
            // Account deletion can remove the device row before the
            // next heartbeat observes revocation.
            let present: HashSet<&str> = devices.iter().map(|device| device.id.as_str()).collect();
            for entry in &live {
                if !present.contains(entry.device.id.as_str())
                    && self.is_current(&entry.device.id, entry)
                {
                    self.disconnect(&entry.device.id, Some(RevokeReason::SessionEnded))
                        .await;
                }
            }
            for device in devices.iter().filter(|device| device.revoked_at.is_some()) {
                self.disconnect(&device.id, revoke_reason_of(device.revoked_by.as_deref()))
                    .await;
            }
            let kept: Vec<DeviceRef> = devices
                .iter()
                .filter(|device| device.revoked_at.is_none())
                .map(DeviceSession::as_ref)
                .collect();
            let signed_out = self.store.revoke_signed_out(&kept).await?;
            for id in signed_out {
                self.disconnect(&id, Some(RevokeReason::SessionEnded)).await;
            }
            Ok::<(), String>(())
        };
        if let Err(error) = refresh.await {
            tracing::warn!(%error, "user device heartbeat failed");
        }
    }
}

/// Holds the live device sockets of one API process.
pub struct DeviceHub {
    inner: Arc<HubInner>,
    heartbeat_abort: tokio::task::AbortHandle,
}

impl DeviceHub {
    /// Creates the hub and starts its ping loop (25 s unless the
    /// caller injects a shorter interval, as tests do).
    pub fn new(store: Arc<dyn DeviceStore>, address: String, ping_interval: Duration) -> Arc<Self> {
        let inner = Arc::new(HubInner {
            store,
            address,
            live: Mutex::new(HashMap::new()),
            upsert_locks: Mutex::new(HashMap::new()),
            cleanups: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        });
        let task_inner = inner.clone();
        let spawn = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(ping_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                task_inner.heartbeat().await;
            }
        });
        let heartbeat_abort = spawn.abort_handle();
        Arc::new(Self {
            inner,
            heartbeat_abort,
        })
    }

    /// This process's forward address (recorded on connection rows).
    pub fn address(&self) -> &str {
        &self.inner.address
    }

    /// Whether the hub has shut down (new upgrades are refused).
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub fn holds(&self, route: &UserDeviceRoute) -> bool {
        self.inner.holds(route)
    }

    /// Registers a connected device socket; a newer socket for the
    /// same device replaces the older (closed with 4000
    /// `Replaced`, its open requests failing).
    pub async fn attach(
        &self,
        device: AuthenticatedDevice,
        writer: Box<dyn SocketWriter>,
        mut reader: Box<dyn SocketReader>,
    ) -> Result<String, String> {
        let connection_id = uuid_v4();
        let entry = Arc::new(LiveDevice {
            device,
            connection_id: connection_id.clone(),
            writer: Arc::new(tokio::sync::Mutex::new(writer)),
            pending: Mutex::new(HashMap::new()),
            alive: AtomicBool::new(true),
            recorded: Mutex::new(None),
        });
        let previous = {
            let mut live = lock(&self.inner.live);
            live.insert(entry.device.id.clone(), entry.clone())
        };
        // The record write runs serialized per device and only
        // while this connection is still the current one.
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<Result<(), String>>();
        {
            let device_lock = {
                let mut locks = lock(&self.inner.upsert_locks);
                locks
                    .entry(entry.device.id.clone())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
                    .clone()
            };
            let inner = self.inner.clone();
            let record_entry = entry.clone();
            let record_store = self.inner.store.clone();
            let record_address = self.inner.address.clone();
            let record_device_id = entry.device.id.clone();
            let record_connection_id = connection_id.clone();
            let handle = tokio::spawn(async move {
                let outcome = {
                    let _guard = device_lock.lock().await;
                    let still_current = !inner.closed.load(Ordering::SeqCst)
                        && inner.is_current(&record_device_id, &record_entry);
                    if still_current {
                        record_store
                            .record_connection(
                                &record_device_id,
                                &record_connection_id,
                                &record_address,
                            )
                            .await
                    } else {
                        Ok(())
                    }
                };
                {
                    let mut locks = lock(&inner.upsert_locks);
                    let stale = matches!(
                        locks.get(&record_device_id),
                        Some(existing) if Arc::ptr_eq(existing, &device_lock)
                    );
                    if stale {
                        locks.remove(&record_device_id);
                    }
                }
                let _ = done_tx.send(outcome);
            });
            *lock(&entry.recorded) = Some(handle);
        }
        // The reader half: pongs keep the connection alive,
        // messages feed request queues, errors end the connection.
        {
            let inner = self.inner.clone();
            let reader_entry = entry.clone();
            let reader_device_id = entry.device.id.clone();
            tokio::spawn(async move {
                loop {
                    match reader.next_event().await {
                        None => {
                            if inner.is_current(&reader_device_id, &reader_entry) {
                                inner
                                    .drop_entry(&reader_entry, DISCONNECTED_MESSAGE, None)
                                    .await;
                            }
                            break;
                        }
                        Some(Err(error)) => {
                            tracing::warn!(%error, "user device socket error");
                            {
                                let mut writer = reader_entry.writer.lock().await;
                                writer.terminate();
                            }
                            if inner.is_current(&reader_device_id, &reader_entry) {
                                inner
                                    .drop_entry(&reader_entry, DISCONNECTED_MESSAGE, None)
                                    .await;
                            }
                            break;
                        }
                        Some(Ok(SocketEvent::Pong)) => {
                            reader_entry.alive.store(true, Ordering::SeqCst);
                        }
                        Some(Ok(SocketEvent::Message(text))) => {
                            inner.receive(&reader_entry, &text);
                        }
                    }
                }
            });
        }
        if let Some(previous) = previous {
            self.inner
                .drop_entry(&previous, DISCONNECTED_MESSAGE, Some((4000, "Replaced")))
                .await;
        }
        match done_rx.await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err("connection record task ended".to_string()),
        }
        if self.inner.closed.load(Ordering::SeqCst)
            || !self.inner.is_current(&entry.device.id, &entry)
        {
            return Ok(connection_id);
        }
        // A sign-out that revoked this device while it was
        // connecting found no socket to close.
        let current = self
            .inner
            .store
            .connection_session(&entry.device.id)
            .await?;
        if self.inner.closed.load(Ordering::SeqCst)
            || !self.inner.is_current(&entry.device.id, &entry)
        {
            return Ok(connection_id);
        }
        match current {
            Some(session) if session.revoked_at.is_some() => {
                let reason = revoke_reason_of(session.revoked_by.as_deref());
                self.inner.disconnect(&entry.device.id, reason).await;
            }
            Some(session) => {
                let released = self
                    .inner
                    .store
                    .revoke_signed_out(std::slice::from_ref(&session.as_ref()))
                    .await?;
                if !released.is_empty() {
                    self.inner
                        .disconnect(&entry.device.id, Some(RevokeReason::SessionEnded))
                        .await;
                }
            }
            None => {}
        }
        Ok(connection_id)
    }

    /// Raw frames from the device for one request. Ending the
    /// stream early (or its deadline passing) sends `cancel`.
    pub async fn frames(
        &self,
        route: &UserDeviceRoute,
        request: &HostComputerRequest,
    ) -> Result<FrameStream, FramesError> {
        let entry = {
            let live = lock(&self.inner.live);
            match live.get(&route.device_id) {
                Some(entry) => entry.clone(),
                None => return Err(FramesError::Offline),
            }
        };
        if entry.connection_id != route.connection_id || entry.device.user_id != route.user_id {
            return Err(FramesError::Offline);
        }
        let request_id = uuid_v4();
        let (queue, receiver) = FrameQueue::new();
        entry
            .pending
            .lock()
            .expect("pending lock")
            .insert(request_id.clone(), queue.clone());
        let text = serde_json::to_string(&ServerMessage::Request {
            id: request_id.clone(),
            request: request.clone(),
        })
        .expect("request message encodes");
        let sent = {
            let mut writer = entry.writer.lock().await;
            writer.send_text(text).await
        };
        if sent.is_err() {
            entry
                .pending
                .lock()
                .expect("pending lock")
                .remove(&request_id);
            return Err(FramesError::Message(DISCONNECTED_MESSAGE.to_string()));
        }
        let deadline_at = request_deadline(request).map(|span| tokio::time::Instant::now() + span);
        Ok(FrameStream {
            hub: self.inner.clone(),
            user_id: route.user_id.clone(),
            device_id: route.device_id.clone(),
            connection_id: route.connection_id.clone(),
            request_id,
            queue,
            receiver,
            finished: false,
            sleeper: deadline_at.map(|at| Box::pin(tokio::time::sleep_until(at))),
        })
    }

    /// Drops a device's connection with an explicit close code
    /// and no revocation message (the 1011 answer to a failed
    /// attach). Returns the dropped connection id.
    pub async fn close_connection(
        &self,
        device_id: &str,
        code: u16,
        reason: &'static str,
    ) -> Option<String> {
        let entry = {
            let live = lock(&self.inner.live);
            live.get(device_id).cloned()?
        };
        let connection_id = entry.connection_id.clone();
        self.inner
            .drop_entry(&entry, DISCONNECTED_MESSAGE, Some((code, reason)))
            .await;
        Some(connection_id)
    }

    /// Closes this process's socket for a device and fails its
    /// in-flight requests; returns the closed connection id.
    pub async fn disconnect(
        &self,
        device_id: &str,
        reason: Option<RevokeReason>,
    ) -> Option<String> {
        self.inner.disconnect(device_id, reason).await
    }

    /// Stops the ping loop, closes every socket with 1001
    /// `Server restarting`, and deletes the connection rows
    /// before returning.
    pub async fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.heartbeat_abort.abort();
        let entries: Vec<Arc<LiveDevice>> = self
            .inner
            .live
            .lock()
            .expect("live lock")
            .values()
            .cloned()
            .collect();
        for entry in &entries {
            self.inner
                .drop_entry(
                    entry,
                    DISCONNECTED_MESSAGE,
                    Some((1001, "Server restarting")),
                )
                .await;
        }
        let mut handles: Vec<tokio::task::JoinHandle<()>> = {
            let mut cleanups = lock(&self.inner.cleanups);
            std::mem::take(&mut *cleanups)
        };
        for entry in &entries {
            if let Some(handle) = lock(&entry.recorded).take() {
                handles.push(handle);
            }
        }
        for handle in handles {
            let _ = handle.await;
        }
        if !entries.is_empty() {
            let ids: Vec<String> = entries
                .iter()
                .map(|entry| entry.connection_id.clone())
                .collect();
            let _ = self.inner.store.forget_connections(&ids).await;
        }
    }
}

/// The frames of one request: raw values as `Ok`, the failure
/// text as a final `Err`. Dropping it early sends `cancel`.
pub struct FrameStream {
    hub: Arc<HubInner>,
    user_id: String,
    device_id: String,
    connection_id: String,
    request_id: String,
    queue: Arc<FrameQueue>,
    receiver: mpsc::UnboundedReceiver<(Value, usize)>,
    finished: bool,
    sleeper: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl FrameStream {
    fn route(&self) -> UserDeviceRoute {
        UserDeviceRoute {
            device_id: self.device_id.clone(),
            user_id: self.user_id.clone(),
            connection_id: self.connection_id.clone(),
        }
    }

    fn spawn_cancel(&self) {
        if self.queue.lost.load(Ordering::SeqCst) || !self.hub.holds(&self.route()) {
            return;
        }
        let Some(writer) = self.hub.writer_of(&self.device_id) else {
            return;
        };
        let text = serde_json::to_string(&ServerMessage::Cancel {
            id: self.request_id.clone(),
        })
        .expect("cancel message encodes");
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut writer = writer.lock().await;
                let _ = writer.send_text(text).await;
            });
        }
    }
}

impl Stream for FrameStream {
    type Item = Result<Value, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        if let Some(message) = self.queue.failure() {
            self.finished = true;
            return Poll::Ready(Some(Err(message)));
        }
        let expired = match self.sleeper.as_mut() {
            Some(sleeper) => sleeper.as_mut().poll(cx).is_ready(),
            None => false,
        };
        if expired {
            self.finished = true;
            self.spawn_cancel();
            return Poll::Ready(Some(Err(ABORTED_MESSAGE.to_string())));
        }
        match self.receiver.poll_recv(cx) {
            Poll::Ready(Some((frame, size))) => {
                self.queue.bytes.fetch_sub(size, Ordering::SeqCst);
                if frame_is_terminal(&frame)
                    || matches!(classify_frame(&frame), FrameKind::Error(_))
                {
                    self.finished = true;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(None) => {
                self.finished = true;
                match self.queue.failure() {
                    Some(message) => Poll::Ready(Some(Err(message))),
                    None => Poll::Ready(None),
                }
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for FrameStream {
    fn drop(&mut self) {
        if !self.finished {
            self.spawn_cancel();
        }
    }
}

/// Blocks until the hub's ping task next runs; tests use short
/// injected intervals instead (see `DeviceHub::new`).
pub async fn heartbeat_once(hub: &DeviceHub) {
    hub.inner.heartbeat().await;
}

#[cfg(test)]
#[path = "hub_test.rs"]
mod hub_test;
