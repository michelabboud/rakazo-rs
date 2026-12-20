//! MSG-13: Telegram polling for servers without a public
//! HTTPS address. Only this API process polls (Y1); per bot
//! a `getUpdates` loop feeds each update through the same
//! decode and sink as a webhook (Y5). TS sources: the
//! pinned library's `pollingLoop`/`resolveRuntimeMode` in
//! `@chat-adapter/telegram` 4.44.0 and
//! `apps/api/src/messaging/messaging-runtime.ts` start/stop.
//!
//! The plan's bookkeeping replaces the library's persisted
//! checkpoint: the offset never advances past the oldest
//! failing update, finished ids are skipped when Telegram
//! returns the batch again, and an update failing for ten
//! minutes is given up with an error log (plan
//! Transactions). Delays read a monotonic clock.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::sync::{Mutex as TokioMutex, watch};

use rakazo_adapters::messaging_receive::PlatformConfig;
use rakazo_adapters::object_storage::BoxFuture;

use rakazo_adapters::messaging_receive::SinkFailure;
use rakazo_adapters::messaging_twa::MessagingInboundEvent;

use crate::messaging_webhook_registry::EnvWebhookRegistry;
use crate::messaging_webhooks::{MessagingWebhookState, route_event};

const ALLOWED_UPDATES: [&str; 5] = [
    "message",
    "edited_message",
    "channel_post",
    "edited_channel_post",
    "callback_query",
];
const DEFAULT_API_BASE: &str = "https://api.telegram.org";
const GIVE_UP_AFTER: Duration = Duration::from_secs(600);
/// How long an album waits for late parts before it is
/// processed (LIB `TELEGRAM_INCOMING_MEDIA_GROUP_SETTLE_MS`).
const ALBUM_SETTLE: Duration = Duration::from_secs(1);
const MAX_REQUEST_FAILURES_BACKOFF_MS: u64 = 30_000;

/// One update's retry state (Y7).
#[derive(Clone, Copy)]
struct FailEntry {
    attempts: u32,
    next_try: Instant,
    first_failed: Instant,
}

/// The offset and retry bookkeeping (plan build step 2):
/// `offset` is what the next request asks for; it never
/// passes the oldest failing update, and `done` ids are
/// skipped when the same batch comes back.
#[derive(Default)]
pub struct PollBookkeeping {
    offset: Option<i64>,
    done: HashSet<i64>,
    failing: BTreeMap<i64, FailEntry>,
    max_seen: Option<i64>,
    /// Album parts waiting out their settle window (LIB
    /// pending entries): held in memory, their ids keep
    /// the offset behind them until processed.
    pending_albums: Vec<(i64, Value, Instant)>,
}

fn retry_delay(attempts: u32, retry_after: Option<Duration>) -> Duration {
    let shift = attempts.saturating_sub(1).min(30);
    let base = Duration::from_millis((1000u64 << shift).min(MAX_REQUEST_FAILURES_BACKOFF_MS));
    retry_after.map_or(base, |retry_after| retry_after.max(base))
}

impl PollBookkeeping {
    pub fn offset(&self) -> Option<i64> {
        self.offset
    }

    pub fn note_seen(&mut self, id: i64) {
        self.max_seen = Some(self.max_seen.map_or(id, |max| max.max(id)));
    }

    pub fn is_done(&self, id: i64) -> bool {
        self.done.contains(&id)
    }

    pub fn record_success(&mut self, id: i64) {
        self.done.insert(id);
        self.failing.remove(&id);
    }

    pub fn record_failure(&mut self, id: i64, now: Instant, retry_after: Option<Duration>) {
        let entry = self.failing.entry(id).or_insert(FailEntry {
            attempts: 0,
            next_try: now,
            first_failed: now,
        });
        entry.attempts += 1;
        entry.next_try = now + retry_delay(entry.attempts, retry_after);
    }

    pub fn next_failing_wake(&self) -> Option<Instant> {
        self.failing.values().map(|entry| entry.next_try).min()
    }

    pub fn next_wake(&self) -> Option<Instant> {
        let failing = self.failing.values().map(|entry| entry.next_try).min();
        let albums = self
            .pending_albums
            .iter()
            .map(|(_, _, received_at)| *received_at + ALBUM_SETTLE)
            .min();
        match (failing, albums) {
            (Some(failing), Some(albums)) => Some(failing.min(albums)),
            (Some(wake), None) | (None, Some(wake)) => Some(wake),
            (None, None) => None,
        }
    }

    pub fn has_failing(&self) -> bool {
        !self.failing.is_empty()
    }

    pub fn has_pending_albums(&self) -> bool {
        !self.pending_albums.is_empty()
    }

    pub fn is_failing(&self, id: i64) -> bool {
        self.failing.contains_key(&id)
    }

    pub fn add_pending_album(&mut self, id: i64, update: Value, now: Instant) {
        if !self
            .pending_albums
            .iter()
            .any(|(pending_id, _, _)| *pending_id == id)
        {
            self.pending_albums.push((id, update, now));
        }
    }

    /// Album groups whose settle window has passed (every
    /// part's deadline reached), removed from pending.
    pub fn take_due_albums(&mut self, now: Instant) -> Vec<Value> {
        let mut due_keys: HashSet<String> = HashSet::new();
        let mut groups: HashMap<String, Vec<Instant>> = HashMap::new();
        for (_, update, received_at) in &self.pending_albums {
            groups
                .entry(album_key(update))
                .or_default()
                .push(*received_at + ALBUM_SETTLE);
        }
        for (key, deadlines) in &groups {
            if deadlines.iter().all(|deadline| *deadline <= now) {
                due_keys.insert(key.clone());
            }
        }
        let mut taken = Vec::new();
        self.pending_albums.retain(|(_, update, _)| {
            if due_keys.contains(&album_key(update)) {
                taken.push(update.clone());
                false
            } else {
                true
            }
        });
        taken
    }

    fn oldest_pending_id(&self) -> Option<i64> {
        self.pending_albums.iter().map(|(id, _, _)| *id).min()
    }

    /// Updates failing for ten minutes or more are given up
    /// (plan Transactions): dropped here, the offset moves
    /// past them in `advance`.
    pub fn give_up_expired(&mut self, now: Instant) -> Vec<i64> {
        let expired: Vec<i64> = self
            .failing
            .iter()
            .filter(|(_, entry)| now.duration_since(entry.first_failed) >= GIVE_UP_AFTER)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.failing.remove(id);
        }
        expired
    }

    pub fn advance(&mut self) {
        let candidate = match (
            self.failing.keys().next().copied(),
            self.oldest_pending_id(),
        ) {
            (Some(failing), Some(pending)) => Some(failing.min(pending)),
            (Some(failing), None) => Some(failing),
            (None, Some(pending)) => Some(pending),
            (None, None) => self.max_seen.map(|max| max + 1),
        };
        if let Some(candidate) = candidate {
            self.offset = Some(candidate);
        }
        if let Some(offset) = self.offset {
            self.done.retain(|id| *id >= offset);
        }
    }
}

/// Why a Telegram call failed, classified for the loop
/// (Y8). Carries no request address or token (Y10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PollRequestError {
    /// Another process holds this bot's getUpdates slot.
    Conflict,
    /// Telegram asked for a wait (`retry_after`).
    RetryAfter(Duration),
    /// Anything else (transport, other statuses).
    Other,
}

/// The Telegram calls the loop needs, injected for tests.
pub trait TelegramPollClient: Send + Sync {
    /// `Ok(true)` when a webhook url is registered.
    fn webhook_info(&self) -> BoxFuture<'_, Result<bool, PollRequestError>>;
    fn get_updates(
        &self,
        offset: Option<i64>,
        limit: u32,
        timeout_secs: u32,
    ) -> BoxFuture<'_, Result<Vec<Value>, PollRequestError>>;
}

/// Where one polled update goes: the webhook frame's sink.
pub trait PollSink: Send + Sync {
    fn deliver<'a>(
        &'a self,
        platform: &'a PlatformConfig,
        body: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// The production sink: the webhook state's own delivery.
struct WebhookPollSink {
    state: Arc<MessagingWebhookState>,
}

impl PollSink for WebhookPollSink {
    fn deliver<'a>(
        &'a self,
        platform: &'a PlatformConfig,
        body: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.state
                .deliver_telegram_update(platform, body)
                .await
                .map_err(|error| error.0)
        })
    }
}

/// The reqwest client: the token rides in the request
/// address (Y10), so failures are classified into
/// [`PollRequestError`] without the underlying error text.
pub struct ReqwestTelegramClient {
    base: String,
    token: String,
}

impl ReqwestTelegramClient {
    pub fn new(token: String, base: String) -> Self {
        Self {
            base: base.trim_end_matches('/').to_owned(),
            token,
        }
    }

    async fn call(
        &self,
        method: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Value, PollRequestError> {
        let url = format!("{}/bot{}/{method}", self.base, self.token);
        let client = reqwest::Client::new();
        let response = client
            .post(&url)
            .timeout(timeout)
            .json(&body)
            .send()
            .await
            .map_err(|_| PollRequestError::Other)?;
        let status = response.status();
        let payload: Value = response.json().await.unwrap_or(Value::Null);
        if status.as_u16() == 409 || payload.get("error_code").and_then(Value::as_i64) == Some(409)
        {
            return Err(PollRequestError::Conflict);
        }
        if status.as_u16() == 429 {
            let retry_after = payload
                .get("parameters")
                .and_then(|params| params.get("retry_after"))
                .and_then(Value::as_i64)
                .map(|secs| Duration::from_secs(secs.max(0) as u64));
            return Err(match retry_after {
                Some(duration) => PollRequestError::RetryAfter(duration),
                None => PollRequestError::Other,
            });
        }
        if !status.is_success() {
            return Err(PollRequestError::Other);
        }
        match payload.get("ok") {
            Some(Value::Bool(true)) => Ok(payload.get("result").cloned().unwrap_or(Value::Null)),
            _ => Err(PollRequestError::Other),
        }
    }
}

impl TelegramPollClient for ReqwestTelegramClient {
    fn webhook_info(&self) -> BoxFuture<'_, Result<bool, PollRequestError>> {
        Box::pin(async move {
            let info = self
                .call("getWebhookInfo", json!({}), Duration::from_secs(30))
                .await?;
            Ok(info
                .get("url")
                .and_then(Value::as_str)
                .is_some_and(|url| !url.trim().is_empty()))
        })
    }

    fn get_updates(
        &self,
        offset: Option<i64>,
        limit: u32,
        timeout_secs: u32,
    ) -> BoxFuture<'_, Result<Vec<Value>, PollRequestError>> {
        Box::pin(async move {
            let mut body = json!({
                "limit": limit,
                "timeout": timeout_secs,
                "allowed_updates": ALLOWED_UPDATES,
            });
            if let Some(offset) = offset {
                body["offset"] = json!(offset);
            }
            let timeout = Duration::from_secs(u64::from(timeout_secs) + 30);
            let result = self.call("getUpdates", body, timeout).await?;
            Ok(result.as_array().cloned().unwrap_or_default())
        })
    }
}

type NowFn = Arc<dyn Fn() -> Instant + Send + Sync>;
type SleepFn = Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync>;

/// One bot's poller (Y2–Y8). The loop drives the pure
/// bookkeeping; clock and sleep are injected for tests.
pub struct Poller {
    config: PlatformConfig,
    client: Arc<dyn TelegramPollClient>,
    sink: Arc<dyn PollSink>,
    now: NowFn,
    sleep: SleepFn,
    stopped: watch::Receiver<bool>,
}

impl Poller {
    pub fn new(
        config: PlatformConfig,
        client: Arc<dyn TelegramPollClient>,
        sink: Arc<dyn PollSink>,
        now: NowFn,
        sleep: SleepFn,
        stopped: watch::Receiver<bool>,
    ) -> Self {
        Self {
            config,
            client,
            sink,
            now,
            sleep,
            stopped,
        }
    }

    fn production(
        config: PlatformConfig,
        client: Arc<dyn TelegramPollClient>,
        sink: Arc<dyn PollSink>,
        stopped: watch::Receiver<bool>,
    ) -> Self {
        Self::new(
            config,
            client,
            sink,
            Arc::new(Instant::now),
            Arc::new(|duration| Box::pin(tokio::time::sleep(duration))),
            stopped,
        )
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.borrow()
    }

    /// Sleeps, waking at once when the runtime stops.
    /// Answers whether the loop should end.
    async fn sleep_or_stop(&self, duration: Duration) -> bool {
        if self.is_stopped() {
            return true;
        }
        if duration.is_zero() {
            return self.is_stopped();
        }
        let mut stopped = self.stopped.clone();
        tokio::select! {
            _ = (self.sleep)(duration) => self.is_stopped(),
            changed = stopped.changed() => changed.is_err() || *stopped.borrow(),
        }
    }

    /// Y2: a registered webhook (or an unverifiable one)
    /// keeps webhook mode; polling runs only with no url.
    async fn resolve_polling_mode(&self) -> bool {
        match self.client.webhook_info().await {
            Ok(true) => {
                tracing::debug!(
                    provider = %self.config.provider,
                    "telegram webhook registered; polling stays off"
                );
                false
            }
            Ok(false) => true,
            Err(_) => {
                tracing::warn!(
                    provider = %self.config.provider,
                    "could not verify telegram webhook status; keeping webhook mode"
                );
                false
            }
        }
    }

    /// One fetched batch (Y6): album groups wait out their
    /// settle window in pending (a later batch may carry
    /// the rest of the album); everything else is delivered
    /// now. An album with a failing part retries whole.
    async fn process_batch(&self, updates: Vec<Value>, book: &mut PollBookkeeping) {
        let now = (self.now)();
        let mut groups: Vec<Vec<Value>> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for update in updates {
            let Some(id) = update.get("update_id").and_then(Value::as_i64) else {
                continue;
            };
            book.note_seen(id);
            if book.is_done(id) {
                continue;
            }
            let key = album_key(&update);
            match index.get(&key) {
                Some(&position) => groups[position].push(update),
                None => {
                    index.insert(key, groups.len());
                    groups.push(vec![update]);
                }
            }
        }
        let mut deliver: Vec<Value> = Vec::new();
        for group in groups {
            let key = group.first().map_or_else(String::new, album_key);
            let is_album = !key.starts_with("update:");
            let any_failing = group.iter().any(|update| {
                update
                    .get("update_id")
                    .and_then(Value::as_i64)
                    .is_some_and(|id| book.is_failing(id))
            });
            if is_album && !any_failing {
                for update in group {
                    if let Some(id) = update.get("update_id").and_then(Value::as_i64) {
                        book.add_pending_album(id, update, now);
                    }
                }
            } else {
                deliver.extend(group);
            }
        }
        self.deliver_updates(deliver, book).await;
    }

    /// Delivers updates grouped by album unit; a group with
    /// any failure keeps every id of the group failing.
    async fn deliver_updates(&self, updates: Vec<Value>, book: &mut PollBookkeeping) {
        let mut groups: Vec<Vec<Value>> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for update in updates {
            if !update.get("update_id").is_some_and(Value::is_i64) {
                continue;
            }
            let key = album_key(&update);
            match index.get(&key) {
                Some(&position) => groups[position].push(update),
                None => {
                    index.insert(key, groups.len());
                    groups.push(vec![update]);
                }
            }
        }
        let outcomes = join_all(groups.iter().map(|group| {
            let sink = &self.sink;
            let config = &self.config;
            async move {
                join_all(group.iter().map(|update| async move {
                    let body = serde_json::to_string(update).unwrap_or_default();
                    sink.deliver(config, body.as_bytes()).await
                }))
                .await
            }
        }))
        .await;
        let now = (self.now)();
        for (group, results) in groups.iter().zip(outcomes) {
            let first_error = results.iter().find_map(|result| result.as_ref().err());
            let group_ok = first_error.is_none();
            if let Some(error) = first_error {
                let first_id = group
                    .first()
                    .and_then(|update| update.get("update_id"))
                    .and_then(Value::as_i64);
                tracing::warn!(
                    provider = %self.config.provider,
                    update_id = first_id,
                    error = %error,
                    "telegram polling update processing failed"
                );
            }
            for update in group {
                let Some(id) = update.get("update_id").and_then(Value::as_i64) else {
                    continue;
                };
                if group_ok {
                    book.record_success(id);
                } else {
                    book.record_failure(id, now, None);
                }
            }
        }
    }

    pub async fn run(self: Arc<Self>) {
        if !self.resolve_polling_mode().await {
            return;
        }
        let mut book = PollBookkeeping::default();
        let mut consecutive_failures: u32 = 0;
        loop {
            if self.is_stopped() {
                return;
            }
            let due_albums = book.take_due_albums((self.now)());
            if !due_albums.is_empty() {
                self.deliver_updates(due_albums, &mut book).await;
                book.advance();
                continue;
            }
            // A failing update is retried only when its
            // delay has passed; album deadlines instead let
            // the next fetch collect late parts first.
            if let Some(wake) = book.next_failing_wake()
                && wake > (self.now)()
                && self.sleep_or_stop(wake - (self.now)()).await
            {
                return;
            }
            let timeout_secs = if book.has_failing() || book.has_pending_albums() {
                0
            } else {
                30
            };
            match self
                .client
                .get_updates(book.offset(), 100, timeout_secs)
                .await
            {
                Ok(updates) => {
                    consecutive_failures = 0;
                    let fetched_empty = updates.is_empty();
                    self.process_batch(updates, &mut book).await;
                    if fetched_empty
                        && let Some(wake) = book.next_wake()
                        && wake > (self.now)()
                        && self.sleep_or_stop(wake - (self.now)()).await
                    {
                        return;
                    }
                    for id in book.give_up_expired((self.now)()) {
                        tracing::error!(
                            provider = %self.config.provider,
                            update_id = id,
                            "telegram polling gave up on update after ten minutes"
                        );
                    }
                    book.advance();
                }
                Err(error) => {
                    consecutive_failures += 1;
                    let retry_after = match error {
                        PollRequestError::RetryAfter(duration) => Some(duration),
                        _ => None,
                    };
                    if error == PollRequestError::Conflict {
                        tracing::warn!(
                            provider = %self.config.provider,
                            "telegram polling conflict: another process polls this bot"
                        );
                    } else {
                        tracing::warn!(
                            provider = %self.config.provider,
                            consecutive_failures,
                            "telegram polling request failed"
                        );
                    }
                    if self.is_stopped() {
                        return;
                    }
                    let wait = retry_delay(consecutive_failures, retry_after);
                    if self.sleep_or_stop(wait).await {
                        return;
                    }
                }
            }
        }
    }
}

/// The album unit of a batch (LIB `pollingGroup`): chat,
/// topic and media group of the message-like update.
fn album_key(update: &Value) -> String {
    let message = [
        "message",
        "edited_message",
        "channel_post",
        "edited_channel_post",
        "business_message",
        "edited_business_message",
    ]
    .iter()
    .find_map(|field| update.get(field));
    if let Some(message) = message
        && let Some(group) = message.get("media_group_id").and_then(Value::as_str)
    {
        return json!([
            message.get("chat").and_then(|chat| chat.get("id")),
            message.get("message_thread_id"),
            group,
        ])
        .to_string();
    }
    format!(
        "update:{}",
        update
            .get("update_id")
            .and_then(Value::as_i64)
            .unwrap_or_default()
    )
}

/// The process-wide polling runtime (Y3/Y9): started once
/// after the router serves, stopped before the direct
/// hand-over. A later call of either is a no-op.
pub(crate) struct PollingRuntime {
    stopped: watch::Sender<bool>,
    handles: TokioMutex<Vec<tokio::task::JoinHandle<()>>>,
}

static POLLING: std::sync::OnceLock<Arc<PollingRuntime>> = std::sync::OnceLock::new();

impl PollingRuntime {
    fn new() -> Self {
        let (stopped, _) = watch::channel(false);
        Self {
            stopped,
            handles: TokioMutex::new(Vec::new()),
        }
    }

    fn is_stopped(&self) -> bool {
        *self.stopped.borrow()
    }
}

/// Starts polling in the background (Y3): the caller is the
/// serving entry's async context; the init retries at 2 s
/// and 10 s on failure, then logs and gives up.
pub fn start_for_shutdown() {
    let runtime = Arc::new(PollingRuntime::new());
    if POLLING.set(runtime.clone()).is_err() {
        return;
    }
    tokio::spawn(async move {
        let delays = [0u64, 2_000, 10_000];
        for (attempt, delay_ms) in delays.iter().enumerate() {
            if runtime.is_stopped() {
                return;
            }
            if *delay_ms > 0 {
                let mut stopped = runtime.stopped.subscribe();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(*delay_ms)) => {}
                    changed = stopped.changed() => {
                        if changed.is_err() || *stopped.borrow() {
                            return;
                        }
                    }
                }
                if runtime.is_stopped() {
                    return;
                }
            }
            match start_all(&runtime).await {
                Ok(()) => return,
                Err(error) => {
                    if attempt + 1 == delays.len() {
                        tracing::error!("messaging surface initialize failed: {error}");
                    } else {
                        tracing::error!("messaging surface initialize failed; retrying: {error}");
                    }
                }
            }
        }
    });
}

async fn start_all(runtime: &Arc<PollingRuntime>) -> Result<(), String> {
    let Some(state) = webhook_state_for_polling() else {
        return Err("webhook state unavailable".to_owned());
    };
    let env: BTreeMap<String, String> = std::env::vars().collect();
    let registry = EnvWebhookRegistry::new(env, None, None);
    let sink: Arc<dyn PollSink> = Arc::new(WebhookPollSink { state });
    for config in registry.telegram_platforms().await {
        let Some(token) = config.bot_token.clone().filter(|token| !token.is_empty()) else {
            continue;
        };
        let client: Arc<dyn TelegramPollClient> = Arc::new(ReqwestTelegramClient::new(
            token,
            DEFAULT_API_BASE.to_owned(),
        ));
        let poller = Arc::new(Poller::production(
            config,
            client,
            sink.clone(),
            runtime.stopped.subscribe(),
        ));
        let handle = tokio::spawn(async move { poller.run().await });
        runtime.handles.lock().await.push(handle);
    }
    Ok(())
}

/// Stops every loop, including inside a waiting request
/// (Y9): tasks are aborted, so no update is taken after
/// this returns. Safe to call when never started.
pub async fn stop_for_shutdown() {
    let Some(runtime) = POLLING.get().cloned() else {
        return;
    };
    let _ = runtime.stopped.send(true);
    let handles: Vec<_> = runtime.handles.lock().await.drain(..).collect();
    for handle in &handles {
        handle.abort();
    }
    for handle in handles {
        let _ = handle.await;
    }
}

/// Drains every accepted message before any delivery
/// report applies; one sink failure anywhere skips the
/// reports (V18). Reports then apply one after the other.
/// Shared by the webhook frame and polling delivery.
pub(crate) async fn route_events(
    state: &MessagingWebhookState,
    events: Vec<MessagingInboundEvent>,
) -> Result<(), SinkFailure> {
    let (messages, statuses): (Vec<_>, Vec<_>) = events
        .into_iter()
        .partition(|event| matches!(event, MessagingInboundEvent::Message(_)));
    let mut failure: Option<SinkFailure> = None;
    for event in messages {
        if let Err(error) = route_event(state, event).await {
            failure = Some(error);
        }
    }
    if let Some(error) = failure {
        return Err(error);
    }
    for event in statuses {
        route_event(state, event).await?;
    }
    Ok(())
}

static STATE_FOR_POLLING: std::sync::OnceLock<Arc<MessagingWebhookState>> =
    std::sync::OnceLock::new();

/// Registers the webhook state polling delivers through
/// (the first router built in the process wins).
pub(crate) fn register_polling_state(state: Arc<MessagingWebhookState>) {
    let _ = STATE_FOR_POLLING.set(state);
}

/// The webhook state Telegram polling delivers through, if
/// this process built a webhook router (MSG-13).
pub(crate) fn webhook_state_for_polling() -> Option<Arc<MessagingWebhookState>> {
    STATE_FOR_POLLING.get().cloned()
}
