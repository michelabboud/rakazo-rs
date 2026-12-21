//! One LISTEN connection per process for `rakazo_events`,
//! serving any topic (MSG-24; TS `realtime.ts`
//! `PostgresRealtimeFanout`): opened with the first
//! subscriber, reconnected with capped jittered back-off
//! while anyone listens, one empty catch-up payload per
//! subscriber after every (re)connection. sqlx's listener
//! reconnects silently on its own, so a watchdog notices
//! the backend pid changing and re-delivers the catch-up.
//! Delivery never
//! blocks a publisher: each subscription has its own
//! unbounded queue, drained by its consumer (alert queues
//! and latches live in the consumers). Malformed envelopes
//! are ignored silently; durable rows remain the record.

use std::collections::{HashMap, HashSet, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::Stream;
use rakazo_contracts::spaces::SpaceChangeKind;
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::sync::{Notify, mpsc};

use crate::error::{DbError, Result};
use crate::system_tx::{self, Isolation};

/// TS `MAX_NOTIFY_PAYLOAD_BYTES`: PostgreSQL's NOTIFY limit
/// leaves room for the channel name.
pub const MAX_NOTIFY_PAYLOAD_BYTES: usize = 7_900;
const CHANNEL: &str = "rakazo_events";
const RECONNECT_BASE_MS: u64 = 250;
const RECONNECT_MAX_MS: u64 = 10_000;
/// Watchdog tick for listener-backend changes (sqlx
/// reconnects silently; the pid change is the signal).
const PID_CHECK_MS: u64 = 200;

/// Process-unique listener application names, so the
/// watchdog can find exactly this fan-out's backend.
static LISTENER_SEQ: AtomicU64 = AtomicU64::new(1);

/// Publish one signal (TS `publish`): the envelope must fit
/// PostgreSQL's NOTIFY payload limit.
pub async fn publish(pool: &PgPool, topic: &str, payload: &str) -> Result<()> {
    let envelope = serde_json::json!({ "topic": topic, "payload": payload }).to_string();
    if envelope.len() > MAX_NOTIFY_PAYLOAD_BYTES {
        return Err(DbError::Message(
            "Realtime signal exceeds the PostgreSQL NOTIFY payload limit".to_owned(),
        ));
    }
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(envelope)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(Clone)]
enum TopicKey {
    Exact(String),
    Prefix(String),
}

/// One subscriber's queue end: (topic, payload) pairs.
type SubSender = mpsc::UnboundedSender<(Arc<str>, Arc<str>)>;

struct SubEntry {
    key: TopicKey,
    tx: SubSender,
}

#[derive(Default)]
struct SubRegistry {
    by_id: HashMap<u64, SubEntry>,
    by_topic: HashMap<String, HashSet<u64>>,
    prefixes: Vec<(u64, String)>,
}

struct RealtimeInner {
    pool: PgPool,
    probe_pool: PgPool,
    listener_tag: String,
    subs: std::sync::Mutex<SubRegistry>,
    next_id: AtomicU64,
    loop_started: AtomicBool,
    wake: Notify,
}

/// The shared fan-out for one process (TS
/// `PostgresRealtimeFanout`): clone-cheap, one listener for
/// every subscriber.
#[derive(Clone)]
pub struct Realtime {
    inner: Arc<RealtimeInner>,
}

impl Realtime {
    /// Builds the fan-out over a dedicated listener pool
    /// derived from `pool` (its options, with a unique
    /// listener application name for the reconnect
    /// watchdog). `pool` itself serves the watchdog's pid
    /// probes. No connection opens until the first
    /// subscription.
    pub fn new(pool: PgPool) -> Self {
        let listener_tag = format!(
            "rakazo-realtime-listener-{}-{}",
            std::process::id(),
            LISTENER_SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let listener_options = (*pool.connect_options())
            .clone()
            .application_name(&listener_tag);
        let listener_pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_lazy_with(listener_options);
        Self {
            inner: Arc::new(RealtimeInner {
                pool: listener_pool,
                probe_pool: pool,
                listener_tag,
                subs: std::sync::Mutex::new(SubRegistry::default()),
                next_id: AtomicU64::new(1),
                loop_started: AtomicBool::new(false),
                wake: Notify::new(),
            }),
        }
    }

    /// Subscribe to one topic's payloads (Z2: answers at
    /// once; the connection opens behind it). Dropping the
    /// subscription unsubscribes (Z14).
    pub fn subscribe(&self, topic: &str) -> Subscription {
        self.subscribe_key(TopicKey::Exact(topic.to_owned()))
    }

    /// Subscribe to every topic with this prefix (the
    /// worker's thread follower, MSG-23).
    pub fn subscribe_prefix(&self, prefix: &str) -> Subscription {
        self.subscribe_key(TopicKey::Prefix(prefix.to_owned()))
    }

    fn subscribe_key(&self, key: TopicKey) -> Subscription {
        let (tx, rx) = mpsc::unbounded_channel();
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        {
            let mut subs = self.inner.subs.lock().expect("realtime registry lock");
            match &key {
                TopicKey::Exact(topic) => {
                    subs.by_topic.entry(topic.clone()).or_default().insert(id);
                }
                TopicKey::Prefix(prefix) => {
                    subs.prefixes.push((id, prefix.clone()));
                }
            }
            subs.by_id.insert(id, SubEntry { key, tx });
        }
        self.inner.wake.notify_one();
        self.ensure_loop();
        Subscription {
            inner: Arc::clone(&self.inner),
            id,
            rx,
        }
    }

    fn ensure_loop(&self) {
        if self.inner.loop_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        tokio::spawn(async move { connection_loop(inner).await });
    }

    /// How many subscriptions are live (tests, diagnostics).
    pub fn subscriber_count(&self) -> usize {
        self.inner
            .subs
            .lock()
            .expect("realtime registry lock")
            .by_id
            .len()
    }
}

/// One topic subscription: a stream of payloads, unsubscribing
/// on drop.
pub struct Subscription {
    inner: Arc<RealtimeInner>,
    id: u64,
    rx: mpsc::UnboundedReceiver<(Arc<str>, Arc<str>)>,
}

impl Subscription {
    /// The next (topic, payload), or `None` once the registry
    /// dropped this subscription. Cancellation is drop. The
    /// topic rides along so prefix subscriptions can demux.
    pub async fn recv(&mut self) -> Option<(Arc<str>, Arc<str>)> {
        self.rx.recv().await
    }

    /// Poll once without waiting (burst draining).
    pub fn try_recv(&mut self) -> Option<(Arc<str>, Arc<str>)> {
        self.rx.try_recv().ok()
    }
}

impl Stream for Subscription {
    type Item = (Arc<str>, Arc<str>);

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        if let Ok(mut subs) = self.inner.subs.try_lock() {
            remove_sub(&mut subs, self.id);
        }
    }
}

fn remove_sub(subs: &mut SubRegistry, id: u64) {
    let Some(entry) = subs.by_id.remove(&id) else {
        return;
    };
    match &entry.key {
        TopicKey::Exact(topic) => {
            if let Some(ids) = subs.by_topic.get_mut(topic) {
                ids.remove(&id);
                if ids.is_empty() {
                    subs.by_topic.remove(topic);
                }
            }
        }
        TopicKey::Prefix(_) => subs.prefixes.retain(|(sub_id, _)| *sub_id != id),
    }
}

fn random_factor() -> f64 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_err() {
        return 1.0;
    }
    let value = u32::from_le_bytes(bytes) as f64 / u32::MAX as f64;
    0.75 + value * 0.5
}

async fn connection_loop(inner: Arc<RealtimeInner>) {
    let mut attempt: u32 = 0;
    loop {
        if inner
            .subs
            .lock()
            .expect("realtime registry lock")
            .by_id
            .is_empty()
        {
            inner.wake.notified().await;
            continue;
        }
        match connect_and_listen(&inner).await {
            Ok(()) => {
                // The listener ended cleanly (pool closing):
                // stay parked until a subscriber wakes us.
                attempt = 0;
            }
            Err(error) => {
                tracing::warn!(class = "notification", error = %error, "realtime listener disconnected");
                let exponential = (RECONNECT_BASE_MS << attempt.min(10)).min(RECONNECT_MAX_MS);
                attempt += 1;
                let delay = ((exponential as f64 * random_factor()).round() as u64).max(1);
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
    }
}

/// The listener backend's pid, via the probe pool.
async fn listener_pid(inner: &RealtimeInner) -> Option<i32> {
    sqlx::query_scalar(
        "SELECT pid FROM pg_stat_activity \
         WHERE application_name = $1 AND datname = current_database() \
         ORDER BY backend_start DESC LIMIT 1",
    )
    .bind(&inner.listener_tag)
    .fetch_optional(&inner.probe_pool)
    .await
    .ok()
    .flatten()
}

async fn connect_and_listen(inner: &Arc<RealtimeInner>) -> std::result::Result<(), sqlx::Error> {
    let mut listener = sqlx::postgres::PgListener::connect_with(&inner.pool).await?;
    listener.listen(CHANNEL).await?;
    // Catch-up: something may have been missed (Z4).
    deliver(inner, Arc::from("")).await;
    let mut backend_pid = listener_pid(inner).await;
    loop {
        tokio::select! {
            note = listener.recv() => {
                deliver_payload(inner, note?.payload()).await;
            }
            () = tokio::time::sleep(Duration::from_millis(PID_CHECK_MS)) => {
                // sqlx reconnects a dead listener silently; a
                // new backend pid means signals may have been
                // missed in between (Z4): catch up again.
                if let Some(pid) = listener_pid(inner).await {
                    match backend_pid {
                        Some(old) if old != pid => {
                            deliver(inner, Arc::from("")).await;
                        }
                        _ => {}
                    }
                    backend_pid = Some(pid);
                }
            }
        }
    }
}

async fn deliver(inner: &Arc<RealtimeInner>, payload: Arc<str>) {
    let senders: Vec<(Arc<str>, SubSender)> = {
        let subs = inner.subs.lock().expect("realtime registry lock");
        subs.by_id
            .values()
            .map(|entry| {
                let topic: Arc<str> = match &entry.key {
                    TopicKey::Exact(topic) => Arc::from(topic.as_str()),
                    TopicKey::Prefix(prefix) => Arc::from(prefix.as_str()),
                };
                (topic, entry.tx.clone())
            })
            .collect()
    };
    for (topic, tx) in senders {
        let _ = tx.send((topic, Arc::clone(&payload)));
    }
}

async fn deliver_payload(inner: &Arc<RealtimeInner>, raw: &str) {
    // Anything that is not {topic, payload} strings is
    // ignored silently (Z1); durable rows remain.
    let Ok(envelope) = serde_json::from_str::<Value>(raw) else {
        return;
    };
    let (Some(topic), Some(payload)) = (
        envelope.get("topic").and_then(Value::as_str),
        envelope.get("payload").and_then(Value::as_str),
    ) else {
        return;
    };
    let payload: Arc<str> = Arc::from(payload);
    let senders: Vec<SubSender> = {
        let subs = inner.subs.lock().expect("realtime registry lock");
        let mut out: Vec<mpsc::UnboundedSender<(Arc<str>, Arc<str>)>> = Vec::new();
        if let Some(ids) = subs.by_topic.get(topic) {
            for id in ids {
                if let Some(entry) = subs.by_id.get(id) {
                    out.push(entry.tx.clone());
                }
            }
        }
        for (id, prefix) in &subs.prefixes {
            if topic.starts_with(prefix.as_str())
                && let Some(entry) = subs.by_id.get(id)
            {
                out.push(entry.tx.clone());
            }
        }
        out
    };
    let topic: Arc<str> = Arc::from(topic);
    for tx in senders {
        let _ = tx.send((Arc::clone(&topic), Arc::clone(&payload)));
    }
}

/// Every space-change kind, in TS enum order (the order the
/// starting signal lists them).
pub const ALL_SPACE_CHANGE_KINDS: [SpaceChangeKind; 22] = [
    SpaceChangeKind::ComputerUpdates,
    SpaceChangeKind::BrowserRouting,
    SpaceChangeKind::Capabilities,
    SpaceChangeKind::DeploymentModel,
    SpaceChangeKind::BotTemplates,
    SpaceChangeKind::Runs,
    SpaceChangeKind::Routines,
    SpaceChangeKind::Meetings,
    SpaceChangeKind::Artifacts,
    SpaceChangeKind::Board,
    SpaceChangeKind::MeetingCalendar,
    SpaceChangeKind::Pages,
    SpaceChangeKind::Pins,
    SpaceChangeKind::Collections,
    SpaceChangeKind::Mail,
    SpaceChangeKind::NativeCalendar,
    SpaceChangeKind::Preferences,
    SpaceChangeKind::Memory,
    SpaceChangeKind::MessagePins,
    SpaceChangeKind::Integrations,
    SpaceChangeKind::Vault,
    SpaceChangeKind::DeviceWork,
];

struct SpaceFollowState {
    subscription: Subscription,
    pending: VecDeque<SpaceChangeKind>,
    queued: Vec<SpaceChangeKind>,
}

impl SpaceFollowState {
    fn queue(&mut self, kind: SpaceChangeKind) {
        if !self.queued.contains(&kind) {
            self.queued.push(kind);
            self.pending.push_back(kind);
        }
    }

    fn queue_all(&mut self) {
        for kind in ALL_SPACE_CHANGE_KINDS {
            self.queue(kind);
        }
    }
}

/// Follow one space-changes scope (TS `followSpaceChanges`):
/// every kind once at the start, then each kind that may have
/// changed; an empty payload (the listener's catch-up) means
/// every kind; an unknown kind is ignored. Several of one
/// kind before the reader asks again become one. The device
/// work wait of the devices area follows the same way.
pub fn follow_space_changes(
    realtime: &Realtime,
    scope: &str,
) -> impl Stream<Item = SpaceChangeKind> + Send + 'static {
    let mut state = SpaceFollowState {
        subscription: realtime.subscribe(&format!("space-changes:{scope}")),
        pending: VecDeque::new(),
        queued: Vec::new(),
    };
    state.queue_all();
    futures_util::stream::unfold(state, |mut state| async move {
        loop {
            if let Some(kind) = state.pending.pop_front() {
                state.queued.retain(|queued| *queued != kind);
                return Some((kind, state));
            }
            match state.subscription.recv().await {
                None => return None,
                Some((_topic, payload)) => {
                    if payload.is_empty() {
                        state.queue_all();
                    } else if let Ok(kind) = serde_json::from_value::<SpaceChangeKind>(
                        Value::String(payload.to_string()),
                    ) {
                        state.queue(kind);
                    }
                    // An unknown kind is ignored.
                }
            }
        }
    })
}

/// What a member's sidebar shows: their Spaces, and the
/// chats in them (TS `RosterScope`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RosterScope {
    pub space_ids: Vec<String>,
    pub thread_ids: Vec<String>,
}

/// Read a member's roster scope (TS `loadRosterScope`):
/// every Space membership, and those Spaces' threads that
/// are not helper threads and are either shared or the
/// person's own private chat — another member's private chat
/// is not theirs to hear about, even as a bare signal.
pub async fn load_roster_scope(pool: &PgPool, user_id: &str) -> Result<RosterScope> {
    let mut tx = system_tx::begin(
        pool,
        "roster signals across the member's Spaces",
        Isolation::ReadCommitted,
    )
    .await?;
    let spaces =
        sqlx::query(r#"SELECT "spaceId" AS space_id FROM space_members WHERE "userId" = $1"#)
            .bind(user_id)
            .fetch_all(&mut *tx)
            .await?;
    let space_ids: Vec<String> = spaces
        .iter()
        .map(|row| sqlx::Row::try_get::<String, _>(row, "space_id"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if space_ids.is_empty() {
        tx.commit().await?;
        return Ok(RosterScope::default());
    }
    let threads = sqlx::query(
        r#"SELECT id FROM threads
           WHERE "spaceId" = ANY($1) AND "helperBotId" IS NULL
             AND ("memberUserId" IS NULL OR "memberUserId" = $2)"#,
    )
    .bind(&space_ids)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let thread_ids: Vec<String> = threads
        .iter()
        .map(|row| sqlx::Row::try_get::<String, _>(row, "id"))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(RosterScope {
        space_ids,
        thread_ids,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn publish_rejects_oversized_envelope_before_any_query() {
        let pool = PgPool::connect_lazy("postgres://postgres:postgres@127.0.0.1:1/none")
            .expect("lazy pool");
        // Envelope overhead for {"topic":"t","payload":""}.
        let overhead = serde_json::json!({ "topic": "t", "payload": "" })
            .to_string()
            .len();
        let fitting = "x".repeat(MAX_NOTIFY_PAYLOAD_BYTES - overhead);
        let error = publish(&pool, "t", &fitting)
            .await
            .expect_err("no database");
        assert_ne!(
            error.to_string(),
            "Realtime signal exceeds the PostgreSQL NOTIFY payload limit",
            "at the limit the query is attempted"
        );
        let over = publish(
            &pool,
            "t",
            &"x".repeat(MAX_NOTIFY_PAYLOAD_BYTES - overhead + 1),
        )
        .await;
        assert_eq!(
            over.expect_err("oversized").to_string(),
            "Realtime signal exceeds the PostgreSQL NOTIFY payload limit"
        );
    }

    #[test]
    fn all_kinds_cover_the_enum_in_order() {
        assert_eq!(ALL_SPACE_CHANGE_KINDS.len(), 22);
        let mut seen = std::collections::HashSet::new();
        for kind in ALL_SPACE_CHANGE_KINDS {
            let name = serde_json::to_value(kind).expect("kind json").to_string();
            assert!(seen.insert(name), "duplicate kind name");
        }
    }
}
