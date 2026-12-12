//! TS source: ~/projects/rakazo/apps/api/src/routes/threads.ts
//! (`subscribe`, lines 266-302), ~/projects/rakazo/apps/api/src/routes/
//! shared.ts (`withHeartbeats`, lines 246-310; `HEARTBEAT_MS` 20s and
//! `SESSION_RECHECK_MS` 10s at lines 226-229), and
//! ~/projects/rakazo/packages/db/src/threads/event-stream.ts
//! (`followThreadEvents`: replay `seq > cursor` in batches, then live
//! catch-up re-reads). Contract: `packages/contracts/src/threads/
//! threads-rpc.ts:97-99` (`threads.subscribe` input
//! `threadTarget + cursor >= -1`, output `eventIterator(ProductEvent)`).
//! Sister template: hermes-agent-rs `hermes-daemon`
//! `dashboard_api_chat.rs` Axum `Sse` + unfold + `: heartbeat` comment
//! shape (adapted; Rakazo heartbeat is a data frame, see below).
//!
//! Wire trace (oRPC eventIterator over fetch): the TS generator yields one
//! `ProductEvent` JSON object per step — stored events from
//! `events.follow`, plus a synthetic heartbeat event after 20s of silence
//! (`id: "heartbeat"`, `seq: 0`, `type: "heartbeat"`, `payload: {}`,
//! `createdAt: now`, bot id = target bot, or the thread id for groups).
//! Heartbeats are liveness only: never persisted, never advance the
//! cursor. Before any frame (event or heartbeat) is yielded, the session
//! is re-checked when 10s have passed; a revoked session ends the stream
//! with UNAUTHORIZED. Dropped frames (peer/background classification in
//! TS) still re-check the session but do not restart the silence window.
//!
//! This port serves the same frames as Axum SSE (`data:` lines of
//! `{"json": <ProductEvent>}`, the oRPC eventIterator envelope the TS
//! clients parse) at `POST /rpc/threads/subscribe` (GET with query
//! params also accepted):
//! heartbeat frames carry an SSE `: heartbeat` comment line as well, and
//! non-heartbeat frames carry `id: <seq>`. Cursor comes from the body,
//! then `?cursor=`, then `Last-Event-ID`, defaulting to -1 (replay all).
//! Events come from [`InMemoryEventSource`]; the Postgres follow and the
//! run classifier are evidence-named TODOs for the integrator (TS
//! `followThreadEvents` + `createThreadRunClassifier`).

use std::{
    collections::{HashMap, VecDeque},
    fmt,
    future::Future,
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::post,
};
use futures_util::stream;
use rakazo_contracts::threads_events::{ProductEvent, ProductEventType};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast};

/// Silence longer than this on a thread stream is indistinguishable from a
/// dead socket (TS `HEARTBEAT_MS`).
pub const HEARTBEAT_MS: u64 = 20_000;
/// A thread stream re-checks its session at least this often while it
/// delivers (TS `SESSION_RECHECK_MS`).
pub const SESSION_RECHECK_MS: u64 = 10_000;

/// Route mounted by [`threads_subscribe_router`].
pub const THREADS_SUBSCRIBE_PATH: &str = "/rpc/threads/subscribe";

/// Live broadcast capacity per thread before subscribers resync from the
/// stored replay (TS batch size is 200 per catch-up read).
pub const LIVE_CHANNEL_CAPACITY: usize = 1024;

/// Typed refusal before the stream opens (oRPC/ClientError wire shape).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SubscribeError {
    BadRequest(String),
    /// TS `resolveThreadTarget` isolation miss -> NOT_FOUND.
    ThreadNotFound,
}

impl fmt::Display for SubscribeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadRequest(message) => write!(f, "{message}"),
            Self::ThreadNotFound => write!(f, "Thread not found"),
        }
    }
}

impl SubscribeError {
    pub fn status(&self) -> StatusCode {
        match self {
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::ThreadNotFound => StatusCode::NOT_FOUND,
        }
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::BadRequest(_) => "BAD_REQUEST",
            Self::ThreadNotFound => "NOT_FOUND",
        }
    }
}

#[derive(Serialize)]
struct SubscribeErrorBody<'a> {
    code: &'a str,
    message: String,
    status: u16,
}

impl IntoResponse for SubscribeError {
    fn into_response(self) -> Response {
        let status = self.status();
        (
            status,
            Json(SubscribeErrorBody {
                code: self.code(),
                message: self.to_string(),
                status: status.as_u16(),
            }),
        )
            .into_response()
    }
}

/// In-memory `ProductEvent` store + live fanout, the scripted twin of
/// `followThreadEvents`: `publish` appends and broadcasts, subscribers
/// replay `seq > cursor` first and then follow live.
#[derive(Default)]
pub struct InMemoryEventSource {
    state: Mutex<SourceState>,
}

#[derive(Default)]
struct SourceState {
    events: HashMap<String, Vec<ProductEvent>>,
    senders: HashMap<String, broadcast::Sender<ProductEvent>>,
}

impl InMemoryEventSource {
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `event` under its thread id and wakes live subscribers.
    /// Stored order is publish order; replay re-sorts by `seq`.
    pub async fn publish(&self, event: ProductEvent) {
        let mut state = self.state.lock().await;
        let sender = state
            .senders
            .entry(event.thread_id.clone())
            .or_insert_with(|| broadcast::channel(LIVE_CHANNEL_CAPACITY).0)
            .clone();
        state
            .events
            .entry(event.thread_id.clone())
            .or_default()
            .push(event.clone());
        // No subscribers yet is fine: replay serves stored events.
        let _ = sender.send(event);
    }

    /// Stored events with `seq > cursor`, ascending by `seq`
    /// (TS `eventsAfter`: `seq: { gt: cursor }`, order asc).
    pub async fn events_after(&self, thread_id: &str, cursor: i64) -> Vec<ProductEvent> {
        let state = self.state.lock().await;
        events_after(
            state.events.get(thread_id).cloned().unwrap_or_default(),
            cursor,
        )
    }

    /// Replay snapshot plus a live receiver. The receiver is created
    /// before the snapshot is read under the same lock acquisition order
    /// as `publish`, so no committed event is skipped between the two.
    pub async fn subscribe(
        &self,
        thread_id: &str,
        cursor: i64,
    ) -> (Vec<ProductEvent>, broadcast::Receiver<ProductEvent>) {
        let mut state = self.state.lock().await;
        let sender = state
            .senders
            .entry(thread_id.to_owned())
            .or_insert_with(|| broadcast::channel(LIVE_CHANNEL_CAPACITY).0);
        let receiver = sender.subscribe();
        let replay = events_after(
            state.events.get(thread_id).cloned().unwrap_or_default(),
            cursor,
        );
        (replay, receiver)
    }

    /// First thread id published for a bot (in-memory target resolution).
    pub async fn thread_for_bot(&self, bot_id: &str) -> Option<String> {
        let state = self.state.lock().await;
        state
            .events
            .values()
            .flatten()
            .find(|event| event.bot_id == bot_id)
            .map(|event| event.thread_id.clone())
    }

    pub async fn has_thread(&self, thread_id: &str) -> bool {
        let state = self.state.lock().await;
        state.events.contains_key(thread_id)
    }
}

/// Pure replay filter, kept separate for the cursor tests.
pub fn events_after(mut events: Vec<ProductEvent>, cursor: i64) -> Vec<ProductEvent> {
    events.retain(|event| event.seq > cursor);
    events.sort_by_key(|event| event.seq);
    events
}

/// Live wakeup feed behind [`EventSource::subscribe`]: the in-memory
/// source forwards events directly; the Postgres source forwards only
/// NOTIFY wakeups and the follow loop re-queries `events_after` (TS
/// `followThreadEvents` re-read semantics — notifications never carry
/// the deliverable payload, only the cursor hint).
pub enum SubscribeFeed {
    Broadcast(broadcast::Receiver<ProductEvent>),
    Wake(broadcast::Receiver<()>),
}

type SourceFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Event log behind `threads.subscribe` (H8 split): the in-memory source
/// for memory stores/tests, [`PgEventSource`] for Postgres wiring.
pub trait EventSource: Send + Sync {
    /// Stored events with `seq > cursor`, ascending.
    fn events_after<'a>(&'a self, thread_id: &'a str, cursor: i64) -> SourceFuture<'a, Vec<ProductEvent>>;

    /// Replay snapshot plus a live feed. Registration happens before
    /// the snapshot read, so no committed event is skipped between the
    /// two (TS subscriber-before-query ordering).
    fn subscribe<'a>(
        &'a self,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, (Vec<ProductEvent>, SubscribeFeed)>;

    /// Default target resolution for sources without a thread table:
    /// direct thread/group ids resolve to themselves (bot ids need the
    /// store-backed resolver live wiring installs).
    fn resolve_target<'a>(
        &'a self,
        target: &'a SubscribeTarget,
    ) -> SourceFuture<'a, Option<ResolvedThread>> {
        Box::pin(async move {
            let thread_id = target.thread_id.clone().or_else(|| target.group_id.clone())?;
            let events = self.events_after(&thread_id, -1).await;
            let (space_id, bot_id) = match events.first() {
                Some(first) => (
                    first.space_id.clone(),
                    target
                        .bot_id
                        .clone()
                        .unwrap_or_else(|| thread_id.clone()),
                ),
                None => (thread_id.clone(), thread_id.clone()),
            };
            Some(ResolvedThread {
                thread_id,
                bot_id,
                space_id,
            })
        })
    }
}

impl EventSource for InMemoryEventSource {
    fn events_after<'a>(
        &'a self,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, Vec<ProductEvent>> {
        Box::pin(InMemoryEventSource::events_after(self, thread_id, cursor))
    }

    fn subscribe<'a>(
        &'a self,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, (Vec<ProductEvent>, SubscribeFeed)> {
        Box::pin(async move {
            let (replay, receiver) = InMemoryEventSource::subscribe(self, thread_id, cursor).await;
            (replay, SubscribeFeed::Broadcast(receiver))
        })
    }

    fn resolve_target<'a>(
        &'a self,
        target: &'a SubscribeTarget,
    ) -> SourceFuture<'a, Option<ResolvedThread>> {
        Box::pin(async move {
            let thread_id = if let Some(bot_id) = target.bot_id.clone() {
                self.thread_for_bot(&bot_id).await?
            } else if let Some(group_id) = target.group_id.clone() {
                group_id
            } else {
                target.thread_id.clone()?
            };
            let events = self.events_after(&thread_id, -1).await;
            let (space_id, bot_id) = match events.first() {
                Some(first) => (
                    first.space_id.clone(),
                    target
                        .bot_id
                        .clone()
                        .unwrap_or_else(|| thread_id.clone()),
                ),
                None => (thread_id.clone(), thread_id.clone()),
            };
            Some(ResolvedThread {
                thread_id,
                bot_id,
                space_id,
            })
        })
    }
}

/// Postgres `events` replay source (H8; TS `followThreadEvents` +
/// `notifications/realtime.ts`): a dedicated LISTEN connection on
/// `rakazo_events` demultiplexes `{topic:"thread:<id>",payload:"{cursor}"}`
/// notifications into per-thread wakeups; payloads themselves are always
/// re-read from the `events` table in batches of 200, so a lost or
/// duplicated notification can neither lose nor duplicate a frame —
/// the follow loop re-queries from its last delivered seq.
pub struct PgEventSource {
    pool: sqlx::PgPool,
    realtime_pool: sqlx::PgPool,
    ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    wakes: Arc<Mutex<HashMap<String, broadcast::Sender<()>>>>,
    demux_started: std::sync::Once,
    /// Spaces whose `space_keys` rows this ring has already loaded
    /// (opened payloads need the wrapped space keys registered).
    loaded_spaces: Arc<Mutex<std::collections::HashSet<String>>>,
}

/// TS catch-up batch (`eventsAfter` limit in event-stream.ts).
const PG_EVENT_BATCH: i64 = 200;
/// Per-thread wakeup channel capacity; wakes coalesce (a backlog is
/// found by re-query, not by counting pings).
const PG_WAKE_CAPACITY: usize = 64;

impl PgEventSource {
    pub fn new(
        pool: sqlx::PgPool,
        realtime_pool: sqlx::PgPool,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        Self {
            pool,
            realtime_pool,
            ring,
            wakes: Arc::new(Mutex::new(HashMap::new())),
            demux_started: std::sync::Once::new(),
            loaded_spaces: Arc::new(Mutex::new(std::collections::HashSet::new())),
        }
    }

    /// Register one space's wrapped keys into the ring (once per space
    /// per process; key rotation mid-process is picked up on restart —
    /// the same bound the API store's cache has).
    async fn ensure_space_keys(&self, space_id: &str) {
        let Some(ring) = &self.ring else {
            return;
        };
        {
            let loaded = self.loaded_spaces.lock().await;
            if loaded.contains(space_id) {
                return;
            }
        }
        match rakazo_db::load_space_keys(&self.pool, ring, space_id).await {
            Ok(_) => {
                self.loaded_spaces.lock().await.insert(space_id.to_owned());
            }
            Err(error) => {
                tracing::warn!(error = %error, space_id, "space key load failed; payloads stay sealed");
            }
        }
    }

    fn ensure_demux(&self) {
        let wakes = Arc::clone(&self.wakes);
        let realtime_pool = self.realtime_pool.clone();
        self.demux_started.call_once(move || {
            tokio::spawn(async move {
                loop {
                    match Self::demux(&wakes, &realtime_pool).await {
                        Ok(()) => {}
                        Err(error) => {
                            tracing::warn!(error = %error, "realtime LISTEN loop ended; reconnecting");
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            });
        });
    }

    async fn demux(
        wakes: &Arc<Mutex<HashMap<String, broadcast::Sender<()>>>>,
        realtime_pool: &sqlx::PgPool,
    ) -> Result<(), sqlx::Error> {
        let mut listener = sqlx::postgres::PgListener::connect_with(realtime_pool).await?;
        listener.listen("rakazo_events").await?;
        while let Ok(notification) = listener.recv().await {
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(notification.payload())
            else {
                continue;
            };
            let Some(topic) = parsed.get("topic").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(thread_id) = topic.strip_prefix("thread:") else {
                continue;
            };
            let senders = wakes.lock().await;
            if let Some(sender) = senders.get(thread_id) {
                let _ = sender.send(());
            }
        }
        Ok(())
    }

    async fn fetch_after(&self, thread_id: &str, cursor: i64) -> Vec<ProductEvent> {
        use sqlx::Row;
        let mut out: Vec<ProductEvent> = Vec::new();
        let mut after = cursor;
        loop {
            let rows = match sqlx::query(
                r#"SELECT id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt"
                   FROM events WHERE "threadId" = $1 AND seq > $2 ORDER BY seq ASC LIMIT $3"#,
            )
            .bind(thread_id)
            .bind(after as i32)
            .bind(PG_EVENT_BATCH)
            .fetch_all(&self.pool)
            .await
            {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(error = %error, thread_id, "events replay query failed");
                    return out;
                }
            };
            if rows.is_empty() {
                break;
            }
            let exhausted = (rows.len() as i64) < PG_EVENT_BATCH;
            for row in &rows {
                after = i64::from(row.try_get::<i32, _>("seq").unwrap_or_default());
                let type_name: String = row.try_get("type").unwrap_or_default();
                let Some(type_) =
                    serde_json::from_value::<ProductEventType>(serde_json::json!(type_name)).ok()
                else {
                    tracing::warn!(type_name, "skipping event with unknown type");
                    continue;
                };
                let id: String = row.try_get("id").unwrap_or_default();
                let space_id: String = row.try_get("spaceId").unwrap_or_default();
                let payload: serde_json::Value = row.try_get("payload").unwrap_or_default();
                self.ensure_space_keys(&space_id).await;
                let payload = match &self.ring {
                    Some(ring) => rakazo_auth::content_rows::open_json_located(
                        ring,
                        &rakazo_auth::content_crypto::ContentLocation {
                            table: "events".to_string(),
                            column: "payload".to_string(),
                            row_id: id.clone(),
                            owner: thread_id.to_string(),
                        },
                        &space_id,
                        &payload,
                    )
                    .unwrap_or_else(|_| payload.clone()),
                    None => payload.clone(),
                };
                let created_at: String = row
                    .try_get::<chrono::DateTime<chrono::Utc>, _>("createdAt")
                    .map(|dt| {
                        dt.format("%Y-%m-%dT%H:%M:%S%.3fZ")
                            .to_string()
                    })
                    .unwrap_or_default();
                out.push(ProductEvent {
                    id,
                    space_id,
                    thread_id: thread_id.to_string(),
                    bot_id: row.try_get("botId").unwrap_or_default(),
                    seq: after,
                    type_,
                    run_id: row.try_get("runId").ok().flatten(),
                    created_at,
                    payload,
                });
            }
            if exhausted {
                break;
            }
        }
        out
    }
}

impl EventSource for PgEventSource {
    fn events_after<'a>(
        &'a self,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, Vec<ProductEvent>> {
        Box::pin(self.fetch_after(thread_id, cursor))
    }

    fn subscribe<'a>(
        &'a self,
        thread_id: &'a str,
        cursor: i64,
    ) -> SourceFuture<'a, (Vec<ProductEvent>, SubscribeFeed)> {
        Box::pin(async move {
            self.ensure_demux();
            // Register the wakeup receiver BEFORE the snapshot query:
            // a commit racing the query arrives by NOTIFY wakeup and is
            // picked up by the follow loop's re-query.
            let receiver = {
                let mut wakes = self.wakes.lock().await;
                wakes
                    .entry(thread_id.to_owned())
                    .or_insert_with(|| broadcast::channel(PG_WAKE_CAPACITY).0)
                    .subscribe()
            };
            let replay = self.fetch_after(thread_id, cursor).await;
            (replay, SubscribeFeed::Wake(receiver))
        })
    }
}

/// A resolved subscription target: the thread to follow and the bot id
/// stamped on heartbeat frames (TS threads.ts:291-292).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedThread {
    pub thread_id: String,
    pub bot_id: String,
    pub space_id: String,
}

/// The thread target exactly one of `botId`/`groupId` names (TS
/// `threadTarget` superRefine), plus the in-memory direct `threadId`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeTarget {
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
}

impl SubscribeTarget {
    /// Exactly one target selector must be present (TS: "Provide exactly
    /// one of botId or groupId"; `threadId` is the direct in-memory form).
    pub fn validate_single(&self) -> Result<(), SubscribeError> {
        let count = [
            self.bot_id.is_some(),
            self.group_id.is_some(),
            self.thread_id.is_some(),
        ]
        .into_iter()
        .filter(|present| *present)
        .count();
        if count != 1 {
            return Err(SubscribeError::BadRequest(
                "Provide exactly one of botId or groupId".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Resolves a target to its thread. The real implementation is the TS
/// `resolveThreadTarget` database read; the default below only knows the
/// in-memory source. Returns `None` for an unknown target (404).
pub type ThreadResolver = Arc<
    dyn Fn(SubscribeTarget) -> Pin<Box<dyn Future<Output = Option<ResolvedThread>> + Send>>
        + Send
        + Sync,
>;

/// Session re-check for live streams: `true` keeps delivering, `false`
/// ends the stream (TS `stillAuthorized` in `withHeartbeats`).
pub type StillAuthorized =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Handler state for [`threads_subscribe_router`].
#[derive(Clone)]
pub struct ThreadsStreamState {
    pub source: Arc<dyn EventSource>,
    pub resolve_thread: ThreadResolver,
    pub heartbeat_interval: Duration,
    pub session_recheck_interval: Duration,
    pub still_authorized: Option<StillAuthorized>,
}

impl ThreadsStreamState {
    /// Defaults: 20s heartbeat, 10s session recheck, target resolution
    /// through the source ([`EventSource::resolve_target`]). Live PG
    /// wiring overrides `resolve_thread` with the store-backed resolver.
    pub fn new(source: Arc<dyn EventSource>) -> Self {
        let resolver_source = Arc::clone(&source);
        let resolve_thread: ThreadResolver = Arc::new(move |target: SubscribeTarget| {
            let source = Arc::clone(&resolver_source);
            Box::pin(async move { source.resolve_target(&target).await })
        });
        Self {
            source,
            resolve_thread,
            heartbeat_interval: Duration::from_millis(HEARTBEAT_MS),
            session_recheck_interval: Duration::from_millis(SESSION_RECHECK_MS),
            still_authorized: None,
        }
    }

    pub fn with_heartbeat_interval(mut self, interval: Duration) -> Self {
        self.heartbeat_interval = interval;
        self
    }

    pub fn with_session_recheck_interval(mut self, interval: Duration) -> Self {
        self.session_recheck_interval = interval;
        self
    }

    pub fn with_still_authorized(mut self, still_authorized: StillAuthorized) -> Self {
        self.still_authorized = Some(still_authorized);
        self
    }
}

/// The synthetic liveness frame (TS threads.ts:287-297): never persisted,
/// always `seq: 0`, id `"heartbeat"`, empty payload.
pub fn heartbeat_event(
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    created_at: String,
) -> ProductEvent {
    ProductEvent {
        id: "heartbeat".to_owned(),
        space_id: space_id.to_owned(),
        thread_id: thread_id.to_owned(),
        bot_id: bot_id.to_owned(),
        seq: 0,
        type_: ProductEventType::Heartbeat,
        run_id: None,
        created_at,
        payload: serde_json::json!({}),
    }
}

/// Renders one frame: `data:` carries the oRPC eventIterator envelope
/// `{"json": <ProductEvent>}` (TS mobile `api-live.ts` `emitFrame` reads
/// only `parsed.json`), `id:` carries `seq` for resume, and heartbeat
/// frames also carry the `: heartbeat` SSE comment line.
pub fn product_event_to_sse(event: &ProductEvent) -> Result<Event, serde_json::Error> {
    #[derive(Serialize)]
    struct JsonEnvelope<'a> {
        json: &'a ProductEvent,
    }
    let data = serde_json::to_string(&JsonEnvelope { json: event })?;
    let mut sse = Event::default().id(event.seq.to_string()).data(data);
    if event.type_ == ProductEventType::Heartbeat {
        sse = sse.comment("heartbeat");
    }
    Ok(sse)
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

struct FollowState {
    source: Arc<dyn EventSource>,
    resolved: ResolvedThread,
    pending: VecDeque<ProductEvent>,
    receiver: SubscribeFeed,
    /// Last seq queued for delivery; live frames at or below it are the
    /// replay/live overlap and are skipped.
    queued_seq: i64,
    heartbeat_interval: Duration,
    heartbeat_due: std::time::Instant,
    session_recheck_interval: Duration,
    authorized_at: std::time::Instant,
    still_authorized: Option<StillAuthorized>,
}

impl FollowState {
    /// TS `withHeartbeats` re-check: once `SESSION_RECHECK_MS` has passed
    /// since the last successful check, re-run it before yielding the
    /// next frame. `false` ends the stream (TS throws UNAUTHORIZED).
    async fn still_authorized_now(&mut self) -> bool {
        let Some(check) = self.still_authorized.clone() else {
            return true;
        };
        if self.authorized_at.elapsed() < self.session_recheck_interval {
            return true;
        }
        if check().await {
            self.authorized_at = std::time::Instant::now();
            true
        } else {
            false
        }
    }
}

fn render(event: &ProductEvent) -> Result<Event, std::convert::Infallible> {
    // A `ProductEvent` of strings, ints, and a JSON value always serializes.
    Ok(product_event_to_sse(event).expect("ProductEvent serializes to JSON"))
}

enum FeedWake {
    Event(ProductEvent),
    Wake,
    Lagged,
    Closed,
}

async fn recv_feed(feed: &mut SubscribeFeed) -> FeedWake {
    match feed {
        SubscribeFeed::Broadcast(receiver) => match receiver.recv().await {
            Ok(event) => FeedWake::Event(event),
            Err(broadcast::error::RecvError::Lagged(_)) => FeedWake::Lagged,
            Err(broadcast::error::RecvError::Closed) => FeedWake::Closed,
        },
        SubscribeFeed::Wake(receiver) => match receiver.recv().await {
            Ok(()) => FeedWake::Wake,
            Err(broadcast::error::RecvError::Lagged(_)) => FeedWake::Wake,
            Err(broadcast::error::RecvError::Closed) => FeedWake::Closed,
        },
    }
}

/// The live follow stream: replay `seq > cursor`, then broadcast events,
/// with a heartbeat frame after `heartbeat_interval` of silence and a
/// session re-check before each frame once due (TS `withHeartbeats`
/// wrapping `followThreadEvents`). A broadcast lag resyncs from the
/// stored replay, mirroring the TS catch-up re-read.
pub async fn follow_stream(
    state: ThreadsStreamState,
    resolved: ResolvedThread,
    cursor: i64,
) -> impl futures_util::Stream<Item = Result<Event, std::convert::Infallible>> {
    let (replay, receiver) = state.source.subscribe(&resolved.thread_id, cursor).await;
    let queued_seq = replay.last().map(|event| event.seq).unwrap_or(cursor);
    let follow = FollowState {
        source: Arc::clone(&state.source),
        resolved,
        pending: replay.into(),
        receiver,
        queued_seq,
        heartbeat_interval: state.heartbeat_interval,
        heartbeat_due: std::time::Instant::now() + state.heartbeat_interval,
        session_recheck_interval: state.session_recheck_interval,
        authorized_at: std::time::Instant::now(),
        still_authorized: state.still_authorized.clone(),
    };
    stream::unfold(follow, |mut follow| async move {
        loop {
            if let Some(event) = follow.pending.pop_front() {
                if !follow.still_authorized_now().await {
                    return None;
                }
                follow.heartbeat_due = std::time::Instant::now() + follow.heartbeat_interval;
                return Some((render(&event), follow));
            }
            tokio::select! {
                received = recv_feed(&mut follow.receiver) => {
                    match received {
                        FeedWake::Event(event) => {
                            if event.seq > follow.queued_seq {
                                follow.queued_seq = event.seq;
                                follow.pending.push_back(event);
                            }
                        }
                        FeedWake::Wake | FeedWake::Lagged => {
                            // PG wakeup (or broadcast lag): re-read the
                            // durable log past the last delivered seq.
                            let missed = follow
                                .source
                                .events_after(&follow.resolved.thread_id, follow.queued_seq)
                                .await;
                            for event in missed {
                                if event.seq > follow.queued_seq {
                                    follow.queued_seq = event.seq;
                                    follow.pending.push_back(event);
                                }
                            }
                        }
                        FeedWake::Closed => return None,
                    }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(
                    follow.heartbeat_due,
                )) => {
                    if !follow.still_authorized_now().await {
                        return None;
                    }
                    follow.heartbeat_due =
                        std::time::Instant::now() + follow.heartbeat_interval;
                    let heartbeat = heartbeat_event(
                        &follow.resolved.space_id,
                        &follow.resolved.thread_id,
                        &follow.resolved.bot_id,
                        now_iso(),
                    );
                    return Some((render(&heartbeat), follow));
                }
            }
        }
    })
}

/// Query form of the subscribe input (`GET ...?botId=..&cursor=..`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeQuery {
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub group_id: Option<String>,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub cursor: Option<i64>,
}

/// Body form of the subscribe input (TS oRPC POST body:
/// `threadTarget + cursor`).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeBody {
    #[serde(flatten)]
    pub target: SubscribeTarget,
    #[serde(default)]
    pub cursor: Option<i64>,
}

impl SubscribeBody {
    fn target(&self) -> SubscribeTarget {
        self.target.clone()
    }
}

fn last_event_id_cursor(headers: &HeaderMap) -> Option<i64> {
    headers
        .get("Last-Event-ID")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<i64>().ok())
}

/// `POST /rpc/threads/subscribe` (also GET): replay then live SSE of
/// `ProductEvent` frames. Cursor precedence: body, query, `Last-Event-ID`
/// header, then -1. Mount behind the `signedIn` guard; an unknown target
/// answers 404 before the stream opens.
pub async fn subscribe(
    State(state): State<ThreadsStreamState>,
    Query(query): Query<SubscribeQuery>,
    headers: HeaderMap,
    body: Option<Json<serde_json::Value>>,
) -> Result<Response, SubscribeError> {
    // The oRPC client posts the shared `{"json": ...}` envelope (and
    // GET form presents bare fields); unwrap it like every other RPC
    // procedure, else a POSTed subscription reads as an empty target.
    let body = body
        .map(|Json(value)| {
            let inner = value.get("json").cloned().unwrap_or(value);
            serde_json::from_value::<SubscribeBody>(inner).unwrap_or_default()
        })
        .unwrap_or_default();
    let body_target = body.target();
    let target = SubscribeTarget {
        bot_id: body_target.bot_id.clone().or(query.bot_id.clone()),
        group_id: body_target.group_id.clone().or(query.group_id.clone()),
        thread_id: body_target.thread_id.clone().or(query.thread_id.clone()),
    };
    target.validate_single()?;
    let cursor = body
        .cursor
        .or(query.cursor)
        .or_else(|| last_event_id_cursor(&headers))
        .unwrap_or(-1);
    if cursor < -1 {
        return Err(SubscribeError::BadRequest(
            "cursor must be an integer >= -1".to_owned(),
        ));
    }
    let resolved = (state.resolve_thread)(target)
        .await
        .ok_or(SubscribeError::ThreadNotFound)?;
    let stream = follow_stream(state, resolved, cursor).await;
    // Manual heartbeat frames carry the liveness signal (TS heartbeat
    // ProductEvent), so Axum's own keep-alive comment timer stays off.
    Ok(Sse::new(stream).into_response())
}

/// Router for the subscribe procedure alone, ready to merge into the API
/// router and layer with the signed-in guard.
pub fn threads_subscribe_router(state: ThreadsStreamState) -> Router {
    Router::new()
        .route(THREADS_SUBSCRIBE_PATH, post(subscribe).get(subscribe))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::net::SocketAddr;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
    };

    fn event(seq: i64, thread_id: &str, bot_id: &str) -> ProductEvent {
        ProductEvent {
            id: format!("evt_{seq}"),
            space_id: "space_1".to_owned(),
            thread_id: thread_id.to_owned(),
            bot_id: bot_id.to_owned(),
            seq,
            type_: ProductEventType::ThreadMessageCreated,
            run_id: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            payload: serde_json::json!({}),
        }
    }

    async fn seeded() -> Arc<InMemoryEventSource> {
        let source = Arc::new(InMemoryEventSource::new());
        for seq in [1, 2, 3] {
            source.publish(event(seq, "thread_1", "bot_1")).await;
        }
        source
    }

    #[test]
    fn cursor_filter_replays_only_after_cursor_in_order() {
        let events = vec![
            event(3, "thread_1", "bot_1"),
            event(1, "thread_1", "bot_1"),
            event(2, "thread_1", "bot_1"),
        ];
        assert_eq!(
            events_after(events.clone(), -1)
                .iter()
                .map(|e| e.seq)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            events_after(events.clone(), 0)
                .iter()
                .map(|e| e.seq)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(
            events_after(events.clone(), 2)
                .iter()
                .map(|e| e.seq)
                .collect::<Vec<_>>(),
            vec![3]
        );
        assert!(events_after(events, 3).is_empty());
    }

    #[test]
    fn heartbeat_event_matches_ts_frame() {
        let heartbeat = heartbeat_event(
            "space_1",
            "thread_1",
            "bot_1",
            "2026-01-01T00:00:00.000Z".into(),
        );
        assert_eq!(heartbeat.id, "heartbeat");
        assert_eq!(heartbeat.seq, 0);
        assert_eq!(heartbeat.type_, ProductEventType::Heartbeat);
        assert_eq!(heartbeat.payload, serde_json::json!({}));
        let json = serde_json::to_string(&heartbeat).unwrap();
        assert!(json.contains("\"type\":\"heartbeat\""), "{json}");
        assert!(json.contains("\"seq\":0"), "{json}");
    }

    #[test]
    fn target_requires_exactly_one_selector() {
        let none = SubscribeTarget::default();
        assert_eq!(
            none.validate_single(),
            Err(SubscribeError::BadRequest(
                "Provide exactly one of botId or groupId".to_owned()
            ))
        );
        let both = SubscribeTarget {
            bot_id: Some("bot_1".into()),
            group_id: Some("group_1".into()),
            thread_id: None,
        };
        assert!(both.validate_single().is_err());
        let bot = SubscribeTarget {
            bot_id: Some("bot_1".into()),
            group_id: None,
            thread_id: None,
        };
        assert_eq!(bot.validate_single(), Ok(()));
    }

    #[test]
    fn production_constants_match_ts() {
        assert_eq!(HEARTBEAT_MS, 20_000);
        assert_eq!(SESSION_RECHECK_MS, 10_000);
        // Two heartbeats must fit inside the client's 45s idle timeout.
        const { assert!(2 * HEARTBEAT_MS < 45_000) }
    }

    async fn spawn(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (addr, handle)
    }

    async fn read_for(addr: SocketAddr, request: &str, wait: Duration) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let deadline = tokio::time::Instant::now() + wait;
        let mut buf = vec![0u8; 8192];
        let mut received = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, stream.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => received.extend_from_slice(&buf[..n]),
            }
        }
        String::from_utf8_lossy(&received).into_owned()
    }

    fn post_request(body: &str) -> String {
        format!(
            "POST /rpc/threads/subscribe HTTP/1.1\r\nhost: localhost\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        )
    }

    #[tokio::test]
    async fn sse_framing_and_cursor_replay_over_http() {
        let source = seeded().await;
        let state =
            ThreadsStreamState::new(source).with_heartbeat_interval(Duration::from_secs(60));
        let (addr, server) = spawn(threads_subscribe_router(state)).await;

        let body = read_for(
            addr,
            &post_request(r#"{"botId":"bot_1","cursor":1}"#),
            Duration::from_millis(400),
        )
        .await;
        assert!(body.contains("text/event-stream"), "{body}");
        assert!(body.contains("id: 2"), "{body}");
        assert!(body.contains(r#""seq":2"#), "{body}");
        assert!(body.contains(r#""seq":3"#), "{body}");
        assert!(!body.contains(r#""seq":1"#), "{body}");
        assert!(
            body.contains(r#""type":"thread.message.created""#),
            "{body}"
        );

        // Query cursor form replays the same tail.
        let get = "GET /rpc/threads/subscribe?botId=bot_1&cursor=2 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
        let body = read_for(addr, get, Duration::from_millis(400)).await;
        assert!(body.contains(r#""seq":3"#), "{body}");
        assert!(!body.contains(r#""seq":2"#), "{body}");

        server.abort();
    }

    #[tokio::test]
    async fn heartbeat_frames_and_live_publish_over_http() {
        let source = seeded().await;
        let live_source = Arc::clone(&source);
        let state =
            ThreadsStreamState::new(source).with_heartbeat_interval(Duration::from_millis(40));
        let (addr, server) = spawn(threads_subscribe_router(state)).await;

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            live_source.publish(event(4, "thread_1", "bot_1")).await;
        });

        let get = "GET /rpc/threads/subscribe?threadId=thread_1&cursor=3 HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
        let body = read_for(addr, get, Duration::from_millis(500)).await;
        // SSE heartbeat comment line plus the TS heartbeat ProductEvent.
        assert!(body.contains(": heartbeat"), "{body}");
        assert!(body.contains(r#""id":"heartbeat""#), "{body}");
        assert!(body.contains(r#""type":"heartbeat""#), "{body}");
        assert!(body.contains(r#""seq":0"#), "{body}");
        // Live publish after connect is delivered past the cursor.
        assert!(body.contains(r#""seq":4"#), "{body}");

        server.abort();
    }

    #[tokio::test]
    async fn unknown_thread_and_bad_cursor_are_refused_before_streaming() {
        let source = seeded().await;
        let state = ThreadsStreamState::new(source);
        let (addr, server) = spawn(threads_subscribe_router(state)).await;

        let body = read_for(
            addr,
            &post_request(r#"{"botId":"bot_missing","cursor":-1}"#),
            Duration::from_millis(300),
        )
        .await;
        assert!(body.contains("404"), "{body}");
        assert!(body.contains("NOT_FOUND"), "{body}");

        let body = read_for(
            addr,
            &post_request(r#"{"botId":"bot_1","cursor":-2}"#),
            Duration::from_millis(300),
        )
        .await;
        assert!(body.contains("400"), "{body}");
        assert!(body.contains("BAD_REQUEST"), "{body}");

        let body = read_for(
            addr,
            &post_request(r#"{"cursor":-1}"#),
            Duration::from_millis(300),
        )
        .await;
        assert!(body.contains("400"), "{body}");

        server.abort();
    }

    #[tokio::test]
    async fn revoked_session_ends_stream_at_recheck() {
        let source = Arc::new(InMemoryEventSource::new());
        let state = ThreadsStreamState::new(
            Arc::clone(&source) as Arc<dyn EventSource>,
        )
        .with_heartbeat_interval(Duration::from_millis(30))
            .with_session_recheck_interval(Duration::from_millis(10))
            .with_still_authorized(Arc::new(|| Box::pin(async { false })));
        let resolved = ResolvedThread {
            thread_id: "thread_1".to_owned(),
            bot_id: "bot_1".to_owned(),
            space_id: "space_1".to_owned(),
        };
        let mut stream = Box::pin(follow_stream(state.clone(), resolved.clone(), -1).await);
        // No frame is yielded once the re-check fails (TS throws
        // UNAUTHORIZED out of withHeartbeats, ending the iteration).
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
        assert!(matches!(first, Ok(None)), "stream ended on revocation");

        // An authorized session instead yields the heartbeat frame.
        let state = ThreadsStreamState::new(source)
            .with_heartbeat_interval(Duration::from_millis(10))
            .with_still_authorized(Arc::new(|| Box::pin(async { true })));
        let mut stream = Box::pin(follow_stream(state.clone(), resolved.clone(), -1).await);
        let first = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
        assert!(matches!(first, Ok(Some(Ok(_)))), "heartbeat frame yielded");
    }
}
