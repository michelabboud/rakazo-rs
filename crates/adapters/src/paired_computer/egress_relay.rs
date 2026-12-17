//! The browser-egress tunnel relay (ACC-15 L1-L8): verifies run
//! tickets, asks the paired computer to join, bridges the
//! browser socket to the computer socket byte for byte, and
//! rechecks the run's permission on a 60-second clock so a
//! revoked consent or an ended lease closes live tunnels.
//! Sockets sit behind byte traits; the permission source and
//! the clock are injected ports.
//! TS source: packages/adapters/src/devices/transport/
//! browser-egress-relay.ts.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Notify, oneshot};

use super::client::PairedComputers;
use super::egress_ticket::{
    BrowserEgressGrant, BrowserEgressTicket, DesktopEgressTicket, MAX_EGRESS_MESSAGE_BYTES, Tickets,
};
use super::hub::uuid_v4;
use super::protocol::{BaseFields, ConsentProof, HostComputerRequest};

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The writing half of a tunnel socket.
pub trait ByteSocketWriter: Send {
    fn send_bytes<'a>(&'a mut self, data: Vec<u8>) -> BoxFuture<'a, Result<(), String>>;
    /// Destroy the socket without a close handshake.
    fn close_abrupt(&mut self);
}

/// The reading half of a tunnel socket: `None` is ended.
pub trait ByteSocketReader: Send {
    fn next_bytes<'a>(&'a mut self) -> BoxFuture<'a, Option<Result<Vec<u8>, String>>>;
}

/// One socket's two halves.
pub type ByteHalves = (Box<dyn ByteSocketWriter>, Box<dyn ByteSocketReader>);

/// The run-permission port (L3/L4): lease deadlines as epoch
/// milliseconds, and change watching.
pub trait EgressAuthorizer: Send + Sync {
    fn authorize<'a>(
        &'a self,
        grant: &'a BrowserEgressTicket,
        host: &'a str,
    ) -> BoxFuture<'a, Option<i64>>;
    fn watch<'a>(
        &'a self,
        grant: &'a BrowserEgressTicket,
        changed: Arc<dyn Fn() + Send + Sync>,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// The clock port: lease arithmetic runs on it, so tests advance
/// it instead of waiting.
pub trait EgressClock: Send + Sync {
    fn now_ms(&self) -> i64;
}

/// The process clock.
pub struct SystemClock;

impl EgressClock for SystemClock {
    fn now_ms(&self) -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0)
    }
}

/// `SETUP_TIMEOUT_MS`: desktop join plus browser accept.
const SETUP_TIMEOUT: Duration = Duration::from_secs(12);
/// Recheck this long before the deadline.
const RECHECK_MARGIN_MS: i64 = 10_000;
/// The shortest recheck delay.
const MIN_RECHECK_MS: i64 = 1_000;
/// `MAX_TUNNELS_PER_RUN`.
const MAX_TUNNELS_PER_RUN: usize = 32;
/// `AUTHORIZATION_MAX_AGE_MS`: one check holds at most this long.
const AUTHORIZATION_MAX_AGE_MS: i64 = 60_000;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub struct TunnelState {
    grant: BrowserEgressTicket,
    host: String,
    authorized_until: Mutex<i64>,
    checking: Mutex<bool>,
    changed_during: Mutex<bool>,
    joined: AtomicBool,
    aborted: AtomicBool,
    abort_notify: Notify,
    changed_notify: Notify,
}

impl TunnelState {
    fn abort(&self) {
        if !self.aborted.swap(true, Ordering::SeqCst) {
            self.abort_notify.notify_waiters();
        }
    }

    fn fail(&self, stage: &str) {
        if self.joined.load(Ordering::SeqCst) {
            tracing::warn!(stage, "browser egress tunnel ended");
        }
        self.abort();
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

/// What a browser upgrade attempt decided.
pub enum BrowseBegin {
    Tunnel(TunnelStart),
    /// Refuse before any upgrade: 403 (no lease) or 429 (count).
    Refuse(u16),
}

/// A tunnel whose invite stands, waiting for its desktop socket.
pub struct TunnelStart {
    state: Arc<TunnelState>,
    invite_id: String,
    invite_rx: Mutex<Option<oneshot::Receiver<ByteHalves>>>,
    setup_deadline: tokio::time::Instant,
}

/// Bridges browser sockets to paired-computer sockets.
pub struct EgressRelay {
    tickets: Tickets,
    address: String,
    devices: Arc<PairedComputers>,
    authorizer: Arc<dyn EgressAuthorizer>,
    clock: Arc<dyn EgressClock>,
    invites: Mutex<HashMap<String, oneshot::Sender<ByteHalves>>>,
    active: Mutex<HashMap<String, usize>>,
    tunnels: Mutex<Vec<Arc<TunnelState>>>,
    closed: AtomicBool,
}

impl EgressRelay {
    pub fn new(
        forward_secret_hex: &str,
        address: String,
        devices: Arc<PairedComputers>,
        authorizer: Arc<dyn EgressAuthorizer>,
        clock: Arc<dyn EgressClock>,
    ) -> Arc<Self> {
        Arc::new(Self {
            tickets: Tickets::new(forward_secret_hex),
            address,
            devices,
            authorizer,
            clock,
            invites: Mutex::new(HashMap::new()),
            active: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(Vec::new()),
            closed: AtomicBool::new(false),
        })
    }

    /// This process's internal address (desktop tickets name it).
    pub fn address(&self) -> &str {
        &self.address
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    /// L1: a verified ticket, or nothing (closed servers verify
    /// nothing).
    pub fn verify(&self, header: Option<&str>) -> Option<BrowserEgressGrant> {
        if self.is_closed() {
            return None;
        }
        self.tickets.verify(header, self.clock.now_ms())
    }

    pub fn has_invite(&self, id: &str) -> bool {
        lock(&self.invites).contains_key(id)
    }

    /// L5 first half: authorize, stand the invite, ask the
    /// computer to join. The browser upgrade is accepted later
    /// (by the caller's handler once this returns the tunnel).
    pub async fn browse_begin(
        self: &Arc<Self>,
        grant: BrowserEgressTicket,
        host: String,
    ) -> BrowseBegin {
        {
            let active = lock(&self.active);
            if active.get(&grant.run_id).copied().unwrap_or(0) >= MAX_TUNNELS_PER_RUN {
                return BrowseBegin::Refuse(429);
            }
        }
        let setup_deadline = tokio::time::Instant::now() + SETUP_TIMEOUT;
        let checked_at = self.clock.now_ms();
        let lease =
            tokio::time::timeout_at(setup_deadline, self.authorizer.authorize(&grant, &host))
                .await
                .ok()
                .flatten()
                .filter(|lease| *lease > checked_at);
        let Some(lease) = lease else {
            return BrowseBegin::Refuse(403);
        };
        let lease = lease.min(checked_at + AUTHORIZATION_MAX_AGE_MS);
        let state = Arc::new(TunnelState {
            grant,
            host,
            authorized_until: Mutex::new(lease),
            checking: Mutex::new(false),
            changed_during: Mutex::new(false),
            joined: AtomicBool::new(false),
            aborted: AtomicBool::new(false),
            abort_notify: Notify::new(),
            changed_notify: Notify::new(),
        });
        let invite_id = uuid_v4();
        let (tx, rx) = oneshot::channel();
        lock(&self.invites).insert(invite_id.clone(), tx);
        {
            let mut active = lock(&self.active);
            *active.entry(state.grant.run_id.clone()).or_insert(0) += 1;
        }
        lock(&self.tunnels).push(state.clone());
        self.spawn_watch(state.clone());
        self.spawn_recheck(state.clone());
        self.spawn_control(state.clone(), invite_id.clone());
        BrowseBegin::Tunnel(TunnelStart {
            state,
            invite_id,
            invite_rx: Mutex::new(Some(rx)),
            setup_deadline,
        })
    }

    fn spawn_watch(&self, state: Arc<TunnelState>) {
        let authorizer = self.authorizer.clone();
        let watch_state = state.clone();
        tokio::spawn(async move {
            let closure_state = watch_state.clone();
            let changed: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                if closure_state.joined.load(Ordering::SeqCst) {
                    if *lock(&closure_state.checking) {
                        *lock(&closure_state.changed_during) = true;
                    }
                    closure_state.changed_notify.notify_waiters();
                }
            });
            let watched = tokio::select! {
                biased;
                _ = watch_state.abort_notify.notified() => Ok(()),
                result = authorizer.watch(&watch_state.grant, changed) => result,
            };
            if let Err(error) = watched {
                tracing::warn!(%error, "browser egress approval watching failed");
                watch_state.fail("approval updates");
            }
        });
    }

    fn spawn_recheck(self: &Arc<Self>, state: Arc<TunnelState>) {
        let relay = self.clone();
        tokio::spawn(async move {
            loop {
                if state.is_aborted() || relay.is_closed() {
                    break;
                }
                let until = *lock(&state.authorized_until);
                let now = relay.clock.now_ms();
                let recheck_in = (until - RECHECK_MARGIN_MS - now).max(MIN_RECHECK_MS);
                let hard_in = (until - now).max(0);
                tokio::select! {
                    biased;
                    _ = state.abort_notify.notified() => break,
                    _ = tokio::time::sleep(Duration::from_millis(recheck_in as u64)) => {
                        if !relay.recheck_once(&state).await {
                            state.fail("reauthorization");
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(hard_in as u64)) => {
                        if *lock(&state.authorized_until) == until {
                            state.fail("reauthorization");
                            break;
                        }
                    }
                    _ = state.changed_notify.notified() => {
                        if !relay.recheck_once(&state).await {
                            state.fail("reauthorization");
                            break;
                        }
                    }
                }
            }
        });
    }

    /// One recheck (L4): false when the tunnel must end.
    async fn recheck_once(&self, state: &Arc<TunnelState>) -> bool {
        {
            let mut checking = lock(&state.checking);
            if *checking {
                *lock(&state.changed_during) = true;
                return true;
            }
            *checking = true;
        }
        *lock(&state.changed_during) = false;
        let checked_at = self.clock.now_ms();
        let lease = self.authorizer.authorize(&state.grant, &state.host).await;
        *lock(&state.checking) = false;
        let Some(lease) = lease else {
            return false;
        };
        if lease.min(*lock(&state.authorized_until)) <= self.clock.now_ms() {
            return false;
        }
        if *lock(&state.changed_during) {
            return Box::pin(self.recheck_once(state)).await;
        }
        *lock(&state.authorized_until) = lease.min(checked_at + AUTHORIZATION_MAX_AGE_MS);
        true
    }

    fn spawn_control(&self, state: Arc<TunnelState>, invite_id: String) {
        let devices = self.devices.clone();
        let ticket = self.tickets.desktop(&DesktopEgressTicket {
            id: invite_id,
            address: self.address.clone(),
            expires_at_ms: self.clock.now_ms() + SETUP_TIMEOUT.as_millis() as i64,
        });
        let request = HostComputerRequest::BrowserEgress {
            base: BaseFields {
                bot_id: state.grant.bot_id.clone(),
                run_id: Some(state.grant.run_id.clone()),
            },
            host: state.host.clone(),
            approved_hosts: state.grant.hosts.clone(),
            consent: ConsentProof {
                expected_revision: state.grant.consent.expected_revision.clone(),
                nonce: state.grant.consent.nonce.clone(),
            },
            ticket,
        };
        let user_id = state.grant.user_id.clone();
        let device_id = state.grant.device_id.clone();
        tokio::spawn(async move {
            let outcome = devices.request(&user_id, &request, Some(&device_id)).await;
            match outcome {
                Err(_) => state.fail("desktop request"),
                Ok(mut stream) => {
                    loop {
                        tokio::select! {
                            biased;
                            _ = state.abort_notify.notified() => return,
                            item = futures_util::StreamExt::next(&mut stream) => {
                                match item {
                                    Some(Ok(_)) => {}
                                    _ => break,
                                }
                            }
                        }
                    }
                    state.fail("desktop request");
                }
            }
        });
    }

    /// L5 second half: wait for the desktop socket (inside the
    /// setup deadline), then bridge. Always cleans the tunnel up.
    pub async fn browse_bridge(self: &Arc<Self>, start: TunnelStart, mut browser: ByteHalves) {
        let invite_id = start.invite_id.clone();
        let rx = lock(&start.invite_rx).take();
        let desktop = match rx {
            Some(rx) => {
                let state = start.state.clone();
                tokio::select! {
                    biased;
                    _ = state.abort_notify.notified() => None,
                    arrived = tokio::time::timeout_at(start.setup_deadline, rx) => {
                        match arrived {
                            Ok(Ok(halves)) => Some(halves),
                            _ => None,
                        }
                    }
                }
            }
            None => None,
        };
        match desktop {
            Some(desktop) => {
                start.state.joined.store(true, Ordering::SeqCst);
                self.bridge(browser, desktop, Some(&start.state)).await;
            }
            None => {
                browser.0.close_abrupt();
            }
        }
        start.state.abort();
        lock(&self.invites).remove(&invite_id);
        {
            let mut active = lock(&self.active);
            let run_id = start.state.grant.run_id.clone();
            if let Some(count) = active.get_mut(&run_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    active.remove(&run_id);
                }
            }
        }
        let mut tunnels = lock(&self.tunnels);
        tunnels.retain(|candidate| !std::sync::Arc::ptr_eq(candidate, &start.state));
    }

    /// L6 local join: hands the desktop socket to the waiting
    /// browse, once. False when no invite stands.
    pub fn join_deliver(&self, ticket: &DesktopEgressTicket, halves: ByteHalves) -> bool {
        let sender = lock(&self.invites).remove(&ticket.id);
        match sender {
            Some(sender) => sender.send(halves).is_ok(),
            None => false,
        }
    }

    /// L6 forwarded join: opens the socket to the holding
    /// process's internal path and bridges through it.
    pub async fn join_forward(&self, ticket: &DesktopEgressTicket) -> Result<ByteHalves, String> {
        let bearer = self.tickets.desktop(ticket);
        open_ws_client(&ticket.address, &bearer).await
    }

    /// Whether this process is the ticket's address holder.
    pub fn is_local_address(&self, address: &str) -> bool {
        self.address == address
    }

    /// Copies bytes both ways until either side ends or the
    /// tunnel aborts; both sockets are destroyed at the end.
    pub async fn bridge(
        &self,
        mut a: ByteHalves,
        mut b: ByteHalves,
        state: Option<&Arc<TunnelState>>,
    ) {
        loop {
            enum Step {
                Abort,
                FromA(Option<Result<Vec<u8>, String>>),
                FromB(Option<Result<Vec<u8>, String>>),
            }
            let step = {
                let mut a_next = a.1.next_bytes();
                let mut b_next = b.1.next_bytes();
                tokio::select! {
                    biased;
                    _ = async {
                        match state {
                            Some(state) => state.abort_notify.notified().await,
                            None => std::future::pending::<()>().await,
                        }
                    } => Step::Abort,
                    item = &mut a_next => Step::FromA(item),
                    item = &mut b_next => Step::FromB(item),
                }
            };
            match step {
                Step::Abort => break,
                Step::FromA(Some(Ok(bytes))) => {
                    if b.0.send_bytes(bytes).await.is_err() {
                        break;
                    }
                }
                Step::FromB(Some(Ok(bytes))) => {
                    if a.0.send_bytes(bytes).await.is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        a.0.close_abrupt();
        b.0.close_abrupt();
    }

    /// Shutdown (C8): every tunnel aborts; new tickets verify
    /// nothing.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        lock(&self.invites).clear();
        for state in lock(&self.tunnels).iter() {
            state.abort();
        }
    }
}

/// The internal join path (`USER_DEVICE_BROWSER_EGRESS_INTERNAL_PATH`).
pub const INTERNAL_PATH: &str = "/internal/user-devices/browser-egress";

fn ws_config() -> tokio_tungstenite::tungstenite::protocol::WebSocketConfig {
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(MAX_EGRESS_MESSAGE_BYTES);
    config.max_frame_size = Some(MAX_EGRESS_MESSAGE_BYTES);
    config.accept_unmasked_frames = false;
    config
}

/// Opens a client socket to a holder process's internal path
/// (L6): http becomes ws, https becomes wss, the ticket rides
/// the Authorization header, frames are capped.
async fn open_ws_client(address: &str, bearer: &str) -> Result<ByteHalves, String> {
    use tokio_tungstenite::tungstenite::http;
    let (scheme, rest) = address
        .split_once("://")
        .ok_or_else(|| "bad holder address".to_string())?;
    let authority = rest.split('/').next().unwrap_or(rest);
    let (host, port, tls) = parse_authority(authority, scheme)?;
    let request = http::Request::builder()
        .uri(format!(
            "{}://{}{}",
            if tls { "wss" } else { "ws" },
            authority,
            INTERNAL_PATH
        ))
        .header("host", authority)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        )
        .header("authorization", format!("Bearer {bearer}"))
        .body(())
        .map_err(|error| error.to_string())?;
    let config = ws_config();
    let stream = tokio::net::TcpStream::connect((host.as_str(), port))
        .await
        .map_err(|error| error.to_string())?;
    if tls {
        let tls_stream = tls_connect(stream, &host).await?;
        let socket = tokio_tungstenite::client_async_with_config(request, tls_stream, Some(config))
            .await
            .map_err(|error| error.to_string())?
            .0;
        Ok(tungstenite_halves(socket))
    } else {
        let socket = tokio_tungstenite::client_async_with_config(request, stream, Some(config))
            .await
            .map_err(|error| error.to_string())?
            .0;
        Ok(tungstenite_halves(socket))
    }
}

type TlsStream = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

async fn tls_connect(stream: tokio::net::TcpStream, host: &str) -> Result<TlsStream, String> {
    use rustls::pki_types::ServerName;
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|error| error.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let name = ServerName::try_from(host.to_string()).map_err(|error| error.to_string())?;
    connector
        .connect(name, stream)
        .await
        .map_err(|error| error.to_string())
}

fn parse_authority(authority: &str, scheme: &str) -> Result<(String, u16, bool), String> {
    let tls = match scheme {
        "http" => false,
        "https" => true,
        _ => return Err("bad holder address scheme".to_string()),
    };
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or("bad holder authority")?;
        let port = match tail.strip_prefix(':') {
            Some(port) => port.parse().map_err(|_| "bad holder port".to_string())?,
            None if tail.is_empty() => {
                if tls {
                    443
                } else {
                    80
                }
            }
            _ => return Err("bad holder authority".to_string()),
        };
        return Ok((host.to_string(), port, tls));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) && !port.is_empty() => Ok((
            host.to_string(),
            port.parse().map_err(|_| "bad holder port".to_string())?,
            tls,
        )),
        _ => Ok((authority.to_string(), if tls { 443 } else { 80 }, tls)),
    }
}

/// The tungstenite halves behind the byte traits, for client
/// sockets (the server side wraps axum's socket the same way).
pub fn tungstenite_halves<S>(socket: tokio_tungstenite::WebSocketStream<S>) -> ByteHalves
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (sink, stream) = socket.split();
    (
        Box::new(TungsteniteWriter { sink: Some(sink) }),
        Box::new(TungsteniteReader { stream }),
    )
}

struct TungsteniteWriter<S> {
    sink: Option<
        futures_util::stream::SplitSink<
            tokio_tungstenite::WebSocketStream<S>,
            tokio_tungstenite::tungstenite::Message,
        >,
    >,
}

impl<S> ByteSocketWriter for TungsteniteWriter<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    fn send_bytes<'a>(&'a mut self, data: Vec<u8>) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            match self.sink.as_mut() {
                Some(sink) => sink
                    .send(tokio_tungstenite::tungstenite::Message::Binary(data.into()))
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

struct TungsteniteReader<S> {
    stream: futures_util::stream::SplitStream<tokio_tungstenite::WebSocketStream<S>>,
}

impl<S> ByteSocketReader for TungsteniteReader<S>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    fn next_bytes<'a>(&'a mut self) -> BoxFuture<'a, Option<Result<Vec<u8>, String>>> {
        Box::pin(async move {
            loop {
                match self.stream.next().await {
                    None => return None,
                    Some(Err(error)) => return Some(Err(error.to_string())),
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Binary(bytes))) => {
                        return Some(Ok(bytes.to_vec()));
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                        return Some(Ok(text.as_bytes().to_vec()));
                    }
                    Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_))) => return None,
                    Some(Ok(_)) => continue,
                }
            }
        })
    }
}
