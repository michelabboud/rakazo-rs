//! MSG-11: direct-message intake around the MSG-10
//! prepare (TS `messaging/intake/direct-intake.ts`,
//! `sender-queue.ts`, `settle-job.ts`, `limits.ts`,
//! `download-budget.ts`): one sender's messages reach
//! the bot in arrival order, downloads start at once,
//! a backup settle job is recorded before the webhook
//! answers, followers wait behind queued jobs, a stop
//! quiets still-settling messages, and a shutdown hands
//! the rest to their jobs inside the grace.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};

use rakazo_adapters::messaging_receive::SinkFailure;

use rakazo_adapters::messaging_twa::MessagingInboundMessage;
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_contracts::threads::SendArtifactRef;
use rakazo_core::inbound_files::{
    DOWNLOAD_BUDGET_FILES, DownloadBudget, settle_job_key, settle_queue,
};
use rakazo_db::Job;

use rakazo_db::messaging_turns::TurnError;

use crate::messaging_direct::DeliverIds;

/// Platform bot tokens for file downloads, by provider
/// and Slack installation when the event carries one.
pub trait InboundFileTokens: Send + Sync {
    fn token<'a>(
        &'a self,
        provider: &'a str,
        installation_id: Option<&'a str>,
    ) -> BoxFuture<'a, Option<String>>;
}

/// No tokens: every download fails as unavailable (the
/// pre-MSG-11 default for tests and unconfigured mounts).
pub struct NoInboundFileTokens;

impl InboundFileTokens for NoInboundFileTokens {
    fn token<'a>(
        &'a self,
        _provider: &'a str,
        _installation_id: Option<&'a str>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// One sender's work, one task at a time and in the
/// order it arrived, in this process (TS
/// `createSenderQueue`). A task that fails does not hold
/// up the next; the queue only waits for it to settle.
#[derive(Default)]
pub struct SenderQueue {
    entries: Mutex<HashMap<String, SenderEntry>>,
}

struct SenderEntry {
    tail: Arc<Mutex<()>>,
    queued: usize,
}

impl SenderQueue {
    /// Whether this sender has work queued or running here.
    pub async fn busy(&self, key: &str) -> bool {
        self.entries
            .lock()
            .await
            .get(key)
            .is_some_and(|e| e.queued > 0)
    }

    pub async fn run<T>(&self, key: &str, task: impl std::future::Future<Output = T>) -> T {
        let tail = {
            let mut entries = self.entries.lock().await;
            let entry = entries
                .entry(key.to_owned())
                .or_insert_with(|| SenderEntry {
                    tail: Arc::new(Mutex::new(())),
                    queued: 0,
                });
            entry.queued += 1;
            Arc::clone(&entry.tail)
        };
        let _guard = tail.lock().await;
        let output = task.await;
        let mut entries = self.entries.lock().await;
        if let Some(entry) = entries.get_mut(key) {
            entry.queued = entry.queued.saturating_sub(1);
            if entry.queued == 0 {
                entries.remove(key);
            }
        }
        output
    }
}

/// One file of a settle payload (TS `attachments` items).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettleAttachment {
    pub name: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
}

/// The backup settle job's payload (TS
/// `messaging.inbound_settle`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettlePayload {
    pub provider: String,
    pub handle: String,
    #[serde(rename = "identityId")]
    pub identity_id: String,
    #[serde(rename = "spaceId")]
    pub space_id: String,
    #[serde(rename = "botId")]
    pub bot_id: String,
    #[serde(rename = "receivedAt")]
    pub received_at: i64,
    pub text: String,
    #[serde(default)]
    pub attachments: Vec<SettleAttachment>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follower: Option<bool>,
}

/// A message's backup job as last written, and when due.
#[derive(Clone)]
pub(crate) struct SettleJobRec {
    pub(crate) payload: SettlePayload,
    pub(crate) due_ms: i64,
}

/// How a message's downloads ended, kept until its turn
/// in the queue comes to post it (TS `MediaOutcome`).
#[derive(Clone, Default)]
pub(crate) struct StoredMedia {
    pub(crate) refs: Vec<SendArtifactRef>,
    pub(crate) unavailable: Vec<String>,
}

pub(crate) struct MediaSlot {
    tx: watch::Sender<Option<Result<Arc<StoredMedia>, String>>>,
}

impl MediaSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            tx: watch::channel(None).0,
        })
    }

    pub(crate) fn set(&self, outcome: Result<StoredMedia, String>) {
        // send_modify: a plain send is lost when nobody
        // has subscribed yet, and waiters would hang.
        self.tx.send_modify(|slot| *slot = Some(outcome.map(Arc::new)));
    }

    pub(crate) async fn wait(&self) -> Result<Arc<StoredMedia>, String> {
        let mut rx = self.tx.subscribe();
        match rx.wait_for(|value| value.is_some()).await {
            Ok(value) => value.clone().expect("waited for some"),
            Err(_) => Err("media slot closed".into()),
        }
    }
}

/// One direct message from its arrival here (TS
/// `Arrival`).
pub struct Arrival {
    pub(crate) sender: String,
    pub(crate) wall_arrived: Instant,
    pub(crate) received_at_ms: AtomicI64,
    pub(crate) delivering: AtomicBool,
    pub(crate) job: Mutex<Option<SettleJobRec>>,
    pub(crate) writes: Mutex<()>,
    media: Mutex<Option<Arc<MediaSlot>>>,
    record_turn_from: watch::Sender<bool>,
    pub(crate) recorded_tx: watch::Sender<bool>,
    turn_done_tx: watch::Sender<bool>,
    turn_outcome: Mutex<Option<Result<(), SinkFailure>>>,
}

impl Arrival {
    fn new(sender: String, previous: Option<&Arc<Arrival>>) -> Arc<Self> {
        let record_turn_from = match previous {
            Some(previous) => previous.recorded_tx.clone(),
            None => watch::channel(true).0,
        };
        Arc::new(Self {
            sender,
            wall_arrived: Instant::now(),
            received_at_ms: AtomicI64::new(0),
            delivering: AtomicBool::new(false),
            job: Mutex::new(None),
            writes: Mutex::new(()),
            media: Mutex::new(None),
            record_turn_from,
            recorded_tx: watch::channel(false).0,
            turn_done_tx: watch::channel(false).0,
            turn_outcome: Mutex::new(None),
        })
    }

    /// Over once this arrival's own record turn ended:
    /// its job is recorded, or it records none.
    pub(crate) fn end_record_turn(&self) {
        self.recorded_tx.send_modify(|done| *done = true);
    }

    /// Waits until every earlier arrival here recorded
    /// its backup job or decided to record none.
    pub(crate) async fn wait_record_turn(&self) {
        let mut rx = self.record_turn_from.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }

    pub(crate) fn set_received_at(&self, at_ms: i64) {
        self.received_at_ms.store(at_ms, Ordering::SeqCst);
    }

    pub(crate) async fn set_media(&self, slot: Arc<MediaSlot>) {
        self.media.lock().await.replace(slot);
    }

    pub(crate) async fn media_slot(&self) -> Option<Arc<MediaSlot>> {
        self.media.lock().await.clone()
    }

    pub(crate) async fn finish_turn(&self, outcome: Result<(), SinkFailure>) {
        *self.turn_outcome.lock().await = Some(outcome);
        self.turn_done_tx.send_modify(|done| *done = true);
    }

    pub(crate) async fn wait_turn_done(&self) {
        let mut rx = self.turn_done_tx.subscribe();
        let _ = rx.wait_for(|done| *done).await;
    }

    pub(crate) async fn turn_outcome(&self) -> Option<Result<(), SinkFailure>> {
        self.turn_outcome.lock().await.clone()
    }
}

/// A shutdown's hand-off: its messages, and when their
/// jobs are due at the latest meanwhile (TS `Shutdown`).
pub(crate) struct Shutdown {
    pub(crate) arrivals: Vec<Arc<Arrival>>,
    pub(crate) grace_ends: Instant,
    pub(crate) due_by_ms: i64,
    pub(crate) last: Mutex<HashMap<String, i64>>,
    pub(crate) recorded_tx: watch::Sender<bool>,
}

/// The direct messages this process is still settling
/// (TS `DirectIntake`).
pub struct DirectIntake {
    pub senders: SenderQueue,
    pub budget: Arc<DownloadBudget>,
    settling: Mutex<HashMap<String, Arc<Arrival>>>,
    pub(crate) handed_off: Mutex<HashMap<String, i64>>,
    pending: Mutex<HashMap<String, Vec<Arc<Arrival>>>>,
    pub(crate) closing: AtomicBool,
    pub(crate) shutdown: Mutex<Option<Arc<Shutdown>>>,
    pub(crate) handing_off: Mutex<Option<Arc<Shutdown>>>,
}

impl DirectIntake {
    pub fn new(max_upload_bytes: usize) -> Self {
        Self {
            senders: SenderQueue::default(),
            budget: DownloadBudget::new(DOWNLOAD_BUDGET_FILES * max_upload_bytes),
            settling: Mutex::new(HashMap::new()),
            handed_off: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            closing: AtomicBool::new(false),
            shutdown: Mutex::new(None),
            handing_off: Mutex::new(None),
        }
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.closing.load(Ordering::SeqCst)
    }

    pub(crate) async fn handed_off_get(&self, sender: &str) -> Option<i64> {
        self.handed_off.lock().await.get(sender).copied()
    }

    pub(crate) async fn handed_off_note(&self, sender: &str, due_ms: i64) {
        let mut handed = self.handed_off.lock().await;
        let entry = handed.entry(sender.to_owned()).or_insert(0);
        *entry = (*entry).max(due_ms);
    }

    pub(crate) async fn register_arrival(&self, sender: &str) -> Arc<Arrival> {
        let mut pending = self.pending.lock().await;
        let previous = pending.get(sender).and_then(|list| list.last().cloned());
        let arrival = Arrival::new(sender.to_owned(), previous.as_ref());
        pending
            .entry(sender.to_owned())
            .or_default()
            .push(Arc::clone(&arrival));
        arrival
    }

    /// Removes the arrival from its sender's pending
    /// list; nothing pending here any more, so their
    /// next message asks the job queue afresh.
    pub(crate) async fn pending_done(&self, arrival: &Arc<Arrival>) {
        let mut pending = self.pending.lock().await;
        let emptied = match pending.get_mut(&arrival.sender) {
            Some(list) => {
                list.retain(|candidate| !Arc::ptr_eq(candidate, arrival));
                list.is_empty()
            }
            None => false,
        };
        if emptied {
            pending.remove(&arrival.sender);
            self.handed_off.lock().await.remove(&arrival.sender);
        }
    }

    pub(crate) async fn pending_snapshot(&self) -> Vec<Arc<Arrival>> {
        self.pending
            .lock()
            .await
            .values()
            .flat_map(|list| list.iter().cloned())
            .collect()
    }

    pub(crate) async fn settling_contains(&self, message: &str) -> bool {
        self.settling.lock().await.contains_key(message)
    }

    pub(crate) async fn settling_insert(&self, message: String, arrival: &Arc<Arrival>) {
        self.settling
            .lock()
            .await
            .insert(message, Arc::clone(arrival));
    }

    pub(crate) async fn settling_remove(&self, message: &str) {
        self.settling.lock().await.remove(message);
    }
}

/// What a prepared message still owes its sender turn
/// (TS `DirectSettle`): inline work is part of the
/// webhook answer, deferred work starts downloads now
/// and settles in the sender's turn after the answer.
#[derive(Clone)]
pub(crate) enum PreparedAction {
    Inline {
        event: MessagingInboundMessage,
        ids: DeliverIds,
        own_job: bool,
    },
    Deferred {
        event: MessagingInboundMessage,
        ids: DeliverIds,
    },
}

impl PreparedAction {
    pub(crate) fn inline(&self) -> bool {
        matches!(self, Self::Inline { .. })
    }
}

/// The prepared outcome shared by the webhook answer
/// and the sender turn (TS: one promise, two awaiters).
pub(crate) struct PreparedSlot {
    tx: watch::Sender<Option<Result<Option<PreparedAction>, SinkFailure>>>,
}

impl PreparedSlot {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            tx: watch::channel(None).0,
        })
    }

    pub(crate) fn set(&self, outcome: Result<Option<PreparedAction>, SinkFailure>) {
        self.tx.send_modify(|slot| *slot = Some(outcome));
    }

    pub(crate) async fn wait(&self) -> Result<Option<PreparedAction>, SinkFailure> {
        let mut rx = self.tx.subscribe();
        match rx.wait_for(|value| value.is_some()).await {
            Ok(value) => value.clone().expect("waited for some"),
            Err(_) => Err(SinkFailure("direct intake closed".into())),
        }
    }
}

pub(crate) fn wall_now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub(crate) fn turn_error_text(error: TurnError) -> String {
    match error {
        TurnError::SpaceDeleting => "space is paused or being deleted".into(),
        TurnError::ChatMoved => "owner chat moved".into(),
        TurnError::CrossSpaceBlocked => "cross-space sender blocked".into(),
        TurnError::ClaimLost => "team chat claim lost".into(),
        TurnError::Db(error) => error.to_string(),
    }
}

pub(crate) fn best_effort(message: &str, outcome: Result<(), SinkFailure>) {
    if let Err(error) = outcome {
        tracing::warn!(%error, "{message}");
    }
}

/// The settle job for one payload due at `due_ms`
/// (database-clock ms): keyed, named queue, 5 attempts.
pub(crate) fn settle_job(payload: &SettlePayload, due_ms: i64) -> Job {
    Job {
        name: "messaging.inbound_settle".to_owned(),
        payload: serde_json::to_value(payload).unwrap_or_default(),
        queue_name: Some(settle_queue(&payload.identity_id)),
        available_at: DateTime::from_timestamp_millis(due_ms),
        max_attempts: Some(rakazo_core::inbound_files::SETTLE_MAX_ATTEMPTS),
        replace_key: Some(settle_job_key(&payload.provider, &payload.handle)),
    }
}
