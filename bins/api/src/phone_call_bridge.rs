//! The phone-call bridge (MTG-17): carries one call's media
//! socket and its AI call agent in this process, hands the
//! call to another process on drain, and ends it if this
//! process stops renewing the call's lease. TS source:
//! `phone-call-bridge.ts`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use chrono::{NaiveDateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value};
use sqlx::PgPool;
use tokio::sync::{Mutex, mpsc, watch};
use axum::extract::ws::{CloseFrame, Message as WsMessage};

use rakazo_core::realtime_voice::RealtimeVoiceProvider;
use rakazo_db::leases::{LeaseError, with_lease};
use rakazo_db::phone_call_service::PhoneCallService;
use rakazo_db::phone_calls as repo;
use rakazo_db::queue::PgJobQueue;

use crate::phone_call_carry::{CarryInput, carry_call};

pub const START_TIMEOUT: Duration = Duration::from_secs(10);
const TAKE_LEASE_ATTEMPTS: usize = 10;
const LEASE_RETRY_DELAY: Duration = Duration::from_millis(500);

/// The call's owner, whose voice connection the agent speaks
/// through.
#[derive(Clone, Debug)]
pub struct PhoneCallOwner {
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
}

/// Opens a realtime session on the owner's voice connection,
/// never the deployment's.
pub type SessionFactory = Arc<
    dyn Fn(
            PhoneCallOwner,
            rakazo_core::realtime_voice::RealtimeSessionRequest,
            rakazo_core::realtime_voice::SessionEvents,
        ) -> rakazo_core::realtime_voice::SessionFuture<
            'static,
            Result<Arc<dyn rakazo_core::realtime_voice::RealtimeVoiceSession>, String>,
        > + Send
        + Sync,
>;

/// Why carrying a call failed. Carries no provider or
/// credential text, so it is safe to log (MTG-17 H26 kin).
#[derive(Debug)]
pub enum BridgeError {
    Storage,
    Lease(LeaseError),
    Message(&'static str),
}

impl From<LeaseError> for BridgeError {
    fn from(error: LeaseError) -> Self {
        Self::Lease(error)
    }
}

impl From<sqlx::Error> for BridgeError {
    fn from(_: sqlx::Error) -> Self {
        Self::Storage
    }
}

impl From<rakazo_db::error::DbError> for BridgeError {
    fn from(_: rakazo_db::error::DbError) -> Self {
        Self::Storage
    }
}

impl From<rakazo_db::phone_call_service::PhoneCallError> for BridgeError {
    fn from(error: rakazo_db::phone_call_service::PhoneCallError) -> Self {
        match error {
            rakazo_db::phone_call_service::PhoneCallError::Storage(_) => Self::Storage,
            rakazo_db::phone_call_service::PhoneCallError::Provider(_) => {
                Self::Message("telephony provider failed")
            }
            rakazo_db::phone_call_service::PhoneCallError::NotFound => {
                Self::Message("call not found")
            }
            rakazo_db::phone_call_service::PhoneCallError::ConflictEnded
            | rakazo_db::phone_call_service::PhoneCallError::ConflictFull => {
                Self::Message("call ended")
            }
        }
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Storage => write!(formatter, "phone call storage failed"),
            Self::Lease(error) => write!(formatter, "phone call lease: {error}"),
            Self::Message(text) => write!(formatter, "{text}"),
        }
    }
}

impl std::error::Error for BridgeError {}

/// Fan-out for `rakazo_events` notifications by topic: one
/// LISTEN connection per process (TS `realtime.subscribe`).
type Subscription = (u64, mpsc::UnboundedSender<()>);

pub struct SignalHub {
    pool: PgPool,
    started: std::sync::atomic::AtomicBool,
    subs: Mutex<HashMap<String, Vec<Subscription>>>,
    next_id: Mutex<u64>,
}

impl SignalHub {
    pub fn new(pool: PgPool) -> Arc<Self> {
        Arc::new(Self {
            pool,
            started: AtomicBool::new(false),
            subs: Mutex::new(HashMap::new()),
            next_id: Mutex::new(1),
        })
    }

    /// Start the listener task over the hub's pool, once.
    fn ensure_listener(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let pool = self.pool.clone();
        let task_hub = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let mut listener = match sqlx::postgres::PgListener::connect_with(&pool).await {
                    Ok(listener) => listener,
                    Err(error) => {
                        tracing::warn!(%error, "phone call signal listener connect failed");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                };
                if listener.listen("rakazo_events").await.is_err() {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
                loop {
                    match listener.recv().await {
                        Ok(notification) => {
                            let topic = serde_json::from_str::<Value>(notification.payload())
                                .ok()
                                .and_then(|v| v.get("topic").and_then(Value::as_str).map(str::to_owned));
                            if let Some(topic) = topic {
                                task_hub.publish(&topic).await;
                            }
                        }
                        Err(error) => {
                            tracing::warn!(%error, "phone call signal listener failed");
                            break;
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    async fn publish(&self, topic: &str) {
        let mut subs = self.subs.lock().await;
        if let Some(list) = subs.get_mut(topic) {
            list.retain(|(_, sender)| sender.send(()).is_ok());
        }
    }

    /// Subscribe to one topic; the id unsubscribes.
    pub async fn subscribe(self: &Arc<Self>, topic: &str) -> (u64, mpsc::UnboundedReceiver<()>) {
        self.ensure_listener();
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut next = self.next_id.lock().await;
        let id = *next;
        *next += 1;
        drop(next);
        self.subs
            .lock()
            .await
            .entry(topic.to_owned())
            .or_default()
            .push((id, sender));
        (id, receiver)
    }

    pub async fn unsubscribe(&self, topic: &str, id: u64) {
        if let Some(list) = self.subs.lock().await.get_mut(topic) {
            list.retain(|(existing, _)| *existing != id);
        }
    }
}

/// One live call a drain can hand over.
struct LiveCall {
    handing_over: Arc<AtomicBool>,
    done: watch::Sender<bool>,
}

/// The process-wide bridge, for main's shutdown drain.
static CURRENT_BRIDGE: OnceLock<Option<Arc<PhoneCallBridge>>> = OnceLock::new();

/// The bridge built for this process, once
/// [`PhoneCallPgState`](crate::phone_call_http::PhoneCallPgState)
/// has built one.
pub fn current_bridge() -> Option<Arc<PhoneCallBridge>> {
    CURRENT_BRIDGE.get().cloned().flatten()
}

fn set_current_bridge(bridge: Option<Arc<PhoneCallBridge>>) {
    let _ = CURRENT_BRIDGE.set(bridge);
}

/// Carries the media sockets of the calls this process
/// holds. `drain` hands each one to another process before
/// this one stops.
pub struct PhoneCallBridge {
    service: Arc<PhoneCallService>,
    pool: PgPool,
    queue: Arc<PgJobQueue>,
    factory: SessionFactory,
    hub: Arc<SignalHub>,
    live: Mutex<HashMap<String, LiveCall>>,
    running: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    draining: AtomicBool,
}

impl PhoneCallBridge {
    pub fn new(
        service: Arc<PhoneCallService>,
        pool: PgPool,
        queue: Arc<PgJobQueue>,
        factory: SessionFactory,
    ) -> Arc<Self> {
        let hub = SignalHub::new(pool.clone());
        let bridge = Arc::new(Self {
            service,
            pool,
            queue,
            factory,
            hub,
            live: Mutex::new(HashMap::new()),
            running: Mutex::new(Vec::new()),
            draining: AtomicBool::new(false),
        });
        set_current_bridge(Some(Arc::clone(&bridge)));
        bridge
    }

    pub fn service(&self) -> &Arc<PhoneCallService> {
        &self.service
    }

    /// Takes over a provider media socket for its call, until
    /// the call or the socket ends.
    pub async fn accept(self: &Arc<Self>, socket: axum::extract::ws::WebSocket) {
        let bridge = Arc::clone(self);
        let handle = tokio::spawn(async move {
            if let Err(error) = bridge.run_media(socket).await {
                tracing::error!(error = %error, "phone call bridge failed");
            }
        });
        self.running.lock().await.push(handle);
    }

    async fn run_media(self: &Arc<Self>, socket: axum::extract::ws::WebSocket) -> Result<(), BridgeError> {
        let (sink, stream) = socket.split();
        let sink = Arc::new(Mutex::new(sink));
        let socket_closed = Arc::new(AtomicBool::new(false));
        let (media_tx, mut media_rx) = mpsc::unbounded_channel::<rakazo_core::telephony::PhoneMediaEvent>();
        let telephony = Arc::clone(self.service.telephony());
        let reader_closed = Arc::clone(&socket_closed);
        let mut stream = stream;
        tokio::spawn(async move {
            let codec = telephony.media();
            while let Some(frame) = stream.next().await {
                match frame {
                    Ok(WsMessage::Text(text)) => {
                        if let Some(event) = codec.parse(&text)
                            && media_tx.send(event).is_err()
                        {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "phone call media socket error");
                        break;
                    }
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
        });
        // Before the first start the socket is closed after
        // ten seconds; other early events are dropped (TS).
        let start = match tokio::time::timeout(START_TIMEOUT, async {
            loop {
                match media_rx.recv().await {
                    Some(rakazo_core::telephony::PhoneMediaEvent::Start {
                        stream_id,
                        call_external_id,
                        parameters,
                    }) => {
                        return (stream_id, call_external_id, parameters);
                    }
                    Some(_) => continue,
                    None => return ("".to_owned(), "".to_owned(), Vec::new()),
                }
            }
        })
        .await
        {
            Ok((stream_id, external_id, parameters)) if !stream_id.is_empty() || !parameters.is_empty() => {
                (stream_id, external_id, parameters)
            }
            Ok(_) => {
                self.close_socket(&sink, 1008, "unknown call").await;
                return Ok(());
            }
            Err(_) => {
                self.close_socket(&sink, 1008, "no start").await;
                return Ok(());
            }
        };
        let (stream_id, start_external_id, parameters) = start;
        let param = |key: &str| {
            parameters
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
                .unwrap_or_default()
        };
        let call_id = param("callId");
        let token = param("token");
        let Some(mut call) = self.load(&call_id).await? else {
            self.close_socket(&sink, 1008, "unknown call").await;
            return Ok(());
        };
        if !repo::token_matches(&token, &call.stream_token_hash) {
            self.close_socket(&sink, 1008, "unknown call").await;
            return Ok(());
        }
        if call.status == "ended" {
            // Ended, for example by the user, before the far
            // end answered: nobody should stay on.
            self.hang_up(&start_external_id).await;
            self.close_socket(&sink, 1000, "ended").await;
            return Ok(());
        }
        // Media flows once the far end answers, which may be
        // before the placing process has saved the provider's
        // id or heard the answered status.
        if call.external_id.is_none() {
            call.external_id = Some(start_external_id.clone());
            self.service.started(&call.id, &start_external_id).await?;
        }
        if call.status == "dialing" {
            let now = Utc::now().naive_utc();
            call.connected_at = Some(now);
            call.status = "connected".to_owned();
            self.service.answered(&call.id, &call.thread_id, now).await?;
        }
        if socket_closed.load(Ordering::SeqCst) {
            return Ok(());
        }
        // A call deleted with its Space, user or thread gets
        // no signal, so each renewal checks the row exists.
        let removed = Arc::new(AtomicBool::new(false));
        let media_holder = Arc::new(Mutex::new(media_rx));
        let mut hand_over = false;
        let mut attempts = 0usize;
        loop {
            if socket_closed.load(Ordering::SeqCst) {
                break;
            }
            attempts += 1;
            let bridge = self.clone_arc();
            let pool = self.pool.clone();
            let queue = Arc::clone(&self.queue);
            let call_row = call.clone();
            let removed_flag = Arc::clone(&removed);
            let stream_id_owned = stream_id.clone();
            let sink_owned = Arc::clone(&sink);
            let media_rx_holder = Arc::clone(&media_holder);
            let taken = with_lease(
                &pool,
                &repo::lease_key(&call.id),
                Duration::from_millis(rakazo_db::phone_call_service::PHONE_CALL_LEASE_MS as u64),
                {
                    let pool = pool.clone();
                    let queue = Arc::clone(&queue);
                    let id = call.id.clone();
                    let service = Arc::clone(&self.service);
                    let removed = Arc::clone(&removed_flag);
                    move || {
                        let pool = pool.clone();
                        let queue = Arc::clone(&queue);
                        let id = id.clone();
                        let service = Arc::clone(&service);
                        let removed = Arc::clone(&removed);
                        async move {
                            let exists = {
                                let mut conn = pool.acquire().await.map_err(sqlx_of)?;
                                repo::find_by_id(&mut conn, service.ring(), &id)
                                    .await
                                    .map_err(db_of)?
                                    .is_some()
                            };
                            if !exists {
                                removed.store(true, Ordering::SeqCst);
                                return Ok(false);
                            }
                            queue
                                .enqueue(&repo::recover_job(
                                    &id,
                                    rakazo_db::phone_call_service::recover_at(Utc::now()),
                                ))
                                .await
                                .map_err(db_of)?;
                            Ok(true)
                        }
                    }
                },
                |lease| {
                    let bridge = Arc::clone(&bridge);
                    let sink = Arc::clone(&sink_owned);
                    let media_rx = Arc::clone(&media_rx_holder);
                    let socket_closed = Arc::clone(&socket_closed);
                    async move {
                        let mut media_guard = media_rx.lock().await;
                        let input = CarryInput {
                            sink,
                            stream_id: stream_id_owned,
                            call: call_row,
                            lease: lease.clone(),
                            socket_closed,
                        };
                        carry_call(&bridge, input, &mut media_guard).await
                    }
                },
            )
            .await;
            match taken {
                Ok(value) => {
                    hand_over = value;
                    break;
                }
                Err(BridgeError::Lease(LeaseError::Held(_))) if attempts < TAKE_LEASE_ATTEMPTS => {
                    // The process handing the call over may
                    // still be letting go of it.
                    tokio::time::sleep(LEASE_RETRY_DELAY).await;
                    continue;
                }
                Err(BridgeError::Lease(LeaseError::Held(_))) => {
                    break;
                }
                Err(error) => {
                    // The provider hung up mid-call: the
                    // status callback settles it.
                    if socket_closed.load(Ordering::SeqCst) {
                        break;
                    }
                    return Err(error);
                }
            }
        }
        // The lease is released by now, so the process the
        // call moves to can take it.
        if hand_over {
            self.hand_over(&call.id).await;
        } else {
            self.close_socket(&sink, 1000, "done").await;
        }
        if removed.load(Ordering::SeqCst)
            && let Some(external_id) = &call.external_id
        {
            self.hang_up(external_id).await;
        }
        Ok(())
    }

    fn clone_arc(self: &Arc<Self>) -> Arc<Self> {
        Arc::clone(self)
    }

    pub(crate) fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) async fn load(
        &self,
        call_id: &str,
    ) -> Result<Option<repo::PhoneCallRow>, BridgeError> {
        if !is_call_id(call_id) {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await?;
        Ok(repo::find_by_id(&mut conn, self.service.ring(), call_id).await?)
    }

    pub(crate) async fn hang_up(&self, external_id: &str) {
        if let Err(_error) = self
            .service
            .telephony()
            .hang_up(external_id.to_owned(), Duration::from_secs(15))
            .await
        {
            tracing::warn!(external_id = %external_id, "phone call hang up failed");
        }
    }

    async fn hand_over(&self, call_id: &str) {
        let Some(call) = self.load(call_id).await.ok().flatten() else {
            return;
        };
        if call.status == "ended" {
            return;
        }
        if let Some(external_id) = &call.external_id
            && let Err(error) = self.service.redirect(call_id, external_id).await
        {
            tracing::warn!(error = %error, "phone call hand over failed");
        }
    }

    async fn close_socket(
        &self,
        sink: &Arc<
            Mutex<futures_util::stream::SplitSink<axum::extract::ws::WebSocket, WsMessage>>,
        >,
        code: u16,
        reason: &str,
    ) {
        let mut sink = sink.lock().await;
        let _ = sink
            .send(WsMessage::Close(Some(CloseFrame {
                code,
                reason: reason.to_owned().into(),
            })))
            .await;
    }

    /// Registers a live call for drain hand-over.
    pub(crate) async fn register_live(
        &self,
        call_id: &str,
        handing_over: Arc<AtomicBool>,
        done: watch::Sender<bool>,
    ) {
        self.live
            .lock()
            .await
            .insert(call_id.to_owned(), LiveCall { handing_over, done });
    }

    pub(crate) async fn unregister_live(&self, call_id: &str) {
        self.live.lock().await.remove(call_id);
    }

    pub(crate) fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    pub(crate) fn hub(&self) -> &Arc<SignalHub> {
        &self.hub
    }

    pub(crate) fn factory(&self) -> &SessionFactory {
        &self.factory
    }

    /// Before this process stops: send every call it carries
    /// to another process.
    pub async fn drain(&self) {
        self.draining.store(true, Ordering::SeqCst);
        let live: Vec<LiveCall> = {
            let mut map = self.live.lock().await;
            map.drain().map(|(_, value)| value).collect()
        };
        for entry in &live {
            entry.handing_over.store(true, Ordering::SeqCst);
            let _ = entry.done.send(true);
        }
        let mut running = self.running.lock().await;
        for handle in running.drain(..) {
            let _ = handle.await;
        }
    }
}

fn is_call_id(value: &str) -> bool {
    value.len() == 36
        && value
            .bytes()
            .all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn sqlx_of(error: sqlx::Error) -> sqlx::Error {
    error
}

fn db_of(error: rakazo_db::error::DbError) -> sqlx::Error {
    match error {
        rakazo_db::error::DbError::Sqlx(inner) => inner,
        other => sqlx::Error::Io(std::io::Error::other(other.to_string())),
    }
}

/// The owner name a call is greeted with.
pub(crate) async fn owner_name(pool: &PgPool, user_id: &str) -> String {
    let name: Option<Option<String>> =
        sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
            .bind(user_id)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten();
    name.flatten()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "the person I work for".to_owned())
}

/// When the call connected, for transcript timestamps.
pub(crate) fn started_at(call: &repo::PhoneCallRow) -> NaiveDateTime {
    call.connected_at.unwrap_or(call.created_at)
}

/// The production session factory (TS `openPhoneCallRealtime`):
/// the owner's own default voice connection, their consent
/// for the provider in both directions, and their key.
/// Phone calls never use the deployment's voice. A linked
/// model-connection key is used as stored (its resolver is a
/// carried seam, as in the speech paths).
pub fn default_session_factory(
    pool: PgPool,
    secrets: Option<Arc<rakazo_db::secrets::SecretStore>>,
) -> SessionFactory {
    Arc::new(move |owner, mut request, events| {
        let pool = pool.clone();
        let secrets = secrets.clone();
        Box::pin(async move {
            let no_voice = || "No voice connection of the user's own".to_owned();
            let cred =
                rakazo_db::voice_credentials::find_default_voice_credential_pool(
                    &pool,
                    &owner.user_id,
                    &owner.space_id,
                )
                .await
                .map_err(|_| no_voice())?
                .ok_or_else(no_voice)?;
            if request.voice_id.is_none() && !cred.voice_id.is_empty() {
                request.voice_id = Some(cred.voice_id.clone());
            }
            let definition =
                rakazo_adapters::voice_providers::known_voice_provider(&cred.provider)
                    .ok_or_else(|| "The voice provider has no live sessions".to_owned())?;
            if !definition.capabilities.realtime {
                return Err("The voice provider has no live sessions".to_owned());
            }
            if let Some(recipient) =
                rakazo_adapters::ai_recipient::ai_recipient(&cred.provider, "voice", None)
            {
                let mut conn = pool.acquire().await.map_err(|_| no_voice())?;
                for _ in 0..2 {
                    let allowed = rakazo_db::ai_consent::is_allowed(
                        &mut conn,
                        &owner.user_id,
                        &owner.space_id,
                        &recipient.key,
                    )
                    .await
                    .map_err(|_| no_voice())?;
                    if !allowed {
                        return Err("The user has not allowed this voice provider".to_owned());
                    }
                }
            }
            let secrets = secrets.ok_or_else(no_voice)?;
            let mut conn = pool.acquire().await.map_err(|_| no_voice())?;
            let ciphertext =
                rakazo_db::model_connections::rows::secret_ciphertext(
                    &mut conn,
                    &cred.secret_id,
                    &owner.user_id,
                )
                .await
                .map_err(|_| no_voice())?
                .ok_or_else(no_voice)?;
            let plaintext = secrets
                .load(&ciphertext, &cred.secret_id)
                .await
                .map_err(|_| no_voice())?;
            request.api_key = plaintext.into_string();
            let provider =
                rakazo_adapters::voice::openai_realtime::OpenAiRealtimeProvider::default();
            provider.open_realtime_session(request, events).await
        })
    })
}
