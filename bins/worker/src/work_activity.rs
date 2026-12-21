//! Live status card follower (MSG-23): keeps each phone's
//! card in step with its owner's bots. TS source:
//! `work-activity.ts` (`WorkActivities`). One task follows the
//! database signals (`thread:<id>` commits and the
//! `work-activity:<userId>` topic the api publishes on
//! register/session changes) so api changes are seen too;
//! pending windows, retries and due starts live in this
//! task's memory, keyed by person. Without an APNs provider
//! (MTG-15 has not landed) the follower never starts and the
//! feature stays off, as in TS without APNs settings.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_adapters::AbortSignal;
use rakazo_adapters::apns_activity::ActivityPush;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::work_activity::{ActivityPushResult, WorkActivityPush, WorkActivityState};
use rakazo_db::work_activity::{
    CardRow, StartRow, StepCache, WorkSnapshot, claim_start, concerned_users, delete_card,
    delete_start, live_sessions, load_cards, load_starts, open_card_token, open_start_token,
    record_card_update, release_start, state_digest, work_snapshot,
};
use serde_json::Value;
use sqlx::PgPool;
use sqlx::postgres::PgListener;

/// Work this new may be a message the phone just sent, which
/// starts its own card a moment later (TS `START_GRACE_MS`).
const START_GRACE_MS: i64 = 10_000;
/// A busy thread or user is looked at most this often; the
/// last change always goes out (TS `UPDATE_WINDOW_MS`).
const UPDATE_WINDOW_MS: u64 = 3_000;
/// A push that did not go through is tried again this much
/// later, doubling, a few times (TS `RETRY_MS`/`MAX_RETRIES`).
const RETRY_MS: i64 = 30_000;
const MAX_RETRIES: u32 = 4;

type RunFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
type RunFn = Arc<dyn Fn() -> RunFuture + Send + Sync>;

/// Builds the APNs provider when configured. MTG-15 owns the
/// HTTP/2 client; until it lands there is none and the
/// follower stays off (MSG-23 open point).
pub fn activity_push_provider() -> Option<Arc<dyn ActivityPush>> {
    None
}

/// The follower: throttles, retries and starts-due windows
/// in memory, keyed by person.
pub struct WorkFollower {
    pool: PgPool,
    encryption_key: String,
    ring: Option<Arc<ContentKeyRing>>,
    provider: Arc<dyn ActivityPush>,
    window: Duration,
    clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    steps: tokio::sync::Mutex<StepCache>,
    pending: Mutex<HashMap<String, bool>>,
    retries: Mutex<HashMap<String, u32>>,
    starts_due: Mutex<HashSet<String>>,
}

impl WorkFollower {
    pub fn new(
        pool: PgPool,
        encryption_key: String,
        ring: Option<Arc<ContentKeyRing>>,
        provider: Arc<dyn ActivityPush>,
    ) -> Self {
        Self::with_parts(
            pool,
            encryption_key,
            ring,
            provider,
            Duration::from_millis(UPDATE_WINDOW_MS),
            Arc::new(Utc::now),
        )
    }

    /// Explicit parts (tests move the clock and shrink the
    /// throttle window).
    pub fn with_parts(
        pool: PgPool,
        encryption_key: String,
        ring: Option<Arc<ContentKeyRing>>,
        provider: Arc<dyn ActivityPush>,
        window: Duration,
        clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
    ) -> Self {
        Self {
            pool,
            encryption_key,
            ring,
            provider,
            window,
            clock,
            steps: tokio::sync::Mutex::new(StepCache::new()),
            pending: Mutex::new(HashMap::new()),
            retries: Mutex::new(HashMap::new()),
            starts_due: Mutex::new(HashSet::new()),
        }
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// A thread changed: update the cards of everyone with
    /// work in it, going or just ended (TS `threadChanged`).
    pub fn thread_changed(self: &Arc<Self>, thread_id: &str) {
        let this = Arc::clone(self);
        let thread_id = thread_id.to_owned();
        self.throttle(
            &format!("thread:{thread_id}"),
            Arc::new(move || {
                let this = Arc::clone(&this);
                let thread_id = thread_id.clone();
                Box::pin(async move {
                    let now = this.now();
                    match concerned_users(&this.pool, &thread_id, now).await {
                        Ok(users) => {
                            for user_id in users {
                                this.user_changed(&user_id);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(class = "work_activity", error = %error, "work_activity.thread_users_failed");
                        }
                    }
                })
            }),
        );
    }

    /// One person changed: sync their cards through the
    /// throttle (TS `userChanged`).
    pub fn user_changed(self: &Arc<Self>, user_id: &str) {
        let this = Arc::clone(self);
        let user_id = user_id.to_owned();
        self.throttle(
            &format!("user:{user_id}"),
            Arc::new(move || {
                let this = Arc::clone(&this);
                let user_id = user_id.clone();
                Box::pin(async move {
                    if let Err(error) = this.sync(&user_id).await {
                        tracing::warn!(class = "work_activity", error = %error, "work_activity.sync_failed");
                    }
                })
            }),
        );
    }

    /// Runs now, then at most once per window while changes
    /// keep coming; the last one always runs (TS `throttle`).
    fn throttle(self: &Arc<Self>, key: &str, run: RunFn) {
        {
            let mut pending = self.pending.lock().expect("pending lock");
            if let Some(again) = pending.get_mut(key) {
                *again = true;
                return;
            }
            pending.insert(key.to_owned(), false);
        }
        let this = Arc::clone(self);
        let key = key.to_owned();
        tokio::spawn(async move {
            run().await;
            tokio::time::sleep(this.window).await;
            let again = this
                .pending
                .lock()
                .expect("pending lock")
                .remove(&key)
                .unwrap_or(false);
            if again {
                this.throttle(&key, run);
            }
        });
    }

    /// Bring one person's cards up to date (TS `sync`): read
    /// the time, the cards and phones, which sessions live,
    /// then the state; start due phones; end or update each
    /// card; schedule a retry when anything was unavailable.
    pub async fn sync(self: &Arc<Self>, user_id: &str) -> Result<(), String> {
        let now = self.now();
        // Read before the state, so a later push never
        // carries an older state.
        let at = now.timestamp();
        let cards = load_cards(&self.pool, user_id)
            .await
            .map_err(|error| error.to_string())?;
        let phones = load_starts(&self.pool, user_id)
            .await
            .map_err(|error| error.to_string())?;
        if cards.is_empty() && phones.is_empty() {
            return Ok(());
        }
        let mut session_ids: Vec<String> = Vec::new();
        for id in cards
            .iter()
            .map(|card| &card.session_id)
            .chain(phones.iter().map(|phone| &phone.session_id))
        {
            if !session_ids.contains(id) {
                session_ids.push(id.clone());
            }
        }
        let live = live_sessions(&self.pool, user_id, &session_ids, now)
            .await
            .map_err(|error| error.to_string())?;
        let snapshot = {
            let mut steps = self.steps.lock().await;
            work_snapshot(&self.pool, self.ring.as_deref(), user_id, &mut steps)
                .await
                .map_err(|error| error.to_string())?
        };
        let mut results = self
            .start_cards(user_id, &snapshot, at, &cards, &phones, &live)
            .await;
        // Keyed, so the stored digest reveals nothing about
        // the chat content it stands for.
        let digest = state_digest(&snapshot.state, &self.encryption_key);
        let retried = self
            .retries
            .lock()
            .expect("retries lock")
            .get(user_id)
            .copied()
            .unwrap_or(0);
        for card in &cards {
            // A signed-out, expired or revoked session's card
            // ends, and is sent nothing newer.
            let ended = snapshot.state.count == 0 || !live.contains(&card.session_id);
            if !ended && card.last_state.as_deref() == Some(digest.as_str()) {
                results.push(ActivityPushResult::Sent);
                continue;
            }
            let result = match open_card_token(&self.encryption_key, card) {
                Ok(token) => {
                    self.provider
                        .send(
                            &token,
                            &WorkActivityPush {
                                // An ending card leaves at once,
                                // so it needs no rows.
                                state: if ended {
                                    WorkActivityState::default()
                                } else {
                                    snapshot.state.clone()
                                },
                                ended,
                                urgent: ended
                                    || snapshot.state.waiting > i64::from(card.last_waiting),
                                at,
                            },
                        )
                        .await
                }
                Err(error) => {
                    tracing::warn!(class = "work_activity", error = %error, token_digest = %card.token_digest, "work_activity.card_token_failed");
                    ActivityPushResult::Unavailable
                }
            };
            if result == ActivityPushResult::Invalid
                || (ended && (result == ActivityPushResult::Sent || retried >= MAX_RETRIES))
            {
                delete_card(&self.pool, &card.token_digest, user_id)
                    .await
                    .map_err(|error| error.to_string())?;
            } else if result == ActivityPushResult::Sent {
                record_card_update(
                    &self.pool,
                    &card.token_digest,
                    user_id,
                    &digest,
                    snapshot.state.waiting as i32,
                )
                .await
                .map_err(|error| error.to_string())?;
            }
            results.push(result);
        }
        // Nothing else may change to send it again, so a push
        // that did not go through is retried.
        if !results.contains(&ActivityPushResult::Unavailable) || retried >= MAX_RETRIES {
            self.retries.lock().expect("retries lock").remove(user_id);
            return Ok(());
        }
        self.retries
            .lock()
            .expect("retries lock")
            .insert(user_id.to_owned(), retried + 1);
        let this = Arc::clone(self);
        let user_id = user_id.to_owned();
        let delay_ms = (RETRY_MS << retried).max(0) as u64;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
            this.user_changed(&user_id);
        });
        Ok(())
    }

    /// Starts a card on each phone that has none, once per
    /// stretch of work: a card the user dismissed stays gone
    /// until their bots are next at work (TS `startCards`).
    /// Claims first, so two followers never start one card
    /// twice; one phone's failure does not touch the others.
    async fn start_cards(
        self: &Arc<Self>,
        user_id: &str,
        snapshot: &WorkSnapshot,
        at: i64,
        cards: &[CardRow],
        phones: &[StartRow],
        live: &HashSet<String>,
    ) -> Vec<ActivityPushResult> {
        let (Some(since), Some(newest)) = (snapshot.since, snapshot.newest) else {
            return Vec::new();
        };
        if snapshot.state.count == 0 {
            return Vec::new();
        }
        let shown: HashSet<&str> = cards.iter().map(|card| card.session_id.as_str()).collect();
        let now = self.now();
        let due: Vec<&StartRow> = phones
            .iter()
            .filter(|phone| {
                live.contains(&phone.session_id)
                    && !shown.contains(phone.session_id.as_str())
                    && phone.started_at.is_none_or(|started_at| started_at < since)
            })
            .collect();
        if due.is_empty() {
            return Vec::new();
        }
        // The newest work may be a message the phone just
        // sent, which starts its own card a moment later; a
        // phone is started a card only once that would have
        // happened.
        let wait_ms =
            (newest + chrono::Duration::milliseconds(START_GRACE_MS) - now).num_milliseconds();
        if wait_ms > 0 {
            let mut starts_due = self.starts_due.lock().expect("starts_due lock");
            if starts_due.insert(user_id.to_owned()) {
                drop(starts_due);
                let this = Arc::clone(self);
                let user_id = user_id.to_owned();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(wait_ms as u64)).await;
                    this.starts_due
                        .lock()
                        .expect("starts_due lock")
                        .remove(&user_id);
                    this.user_changed(&user_id);
                });
            }
            return Vec::new();
        }
        let mut results = Vec::with_capacity(due.len());
        for phone in due {
            // Claimed before sending: only one follower
            // starts the card. A phone signed out meanwhile
            // has no row left to claim.
            let claimed = match claim_start(
                &self.pool,
                &phone.token_digest,
                user_id,
                &phone.session_id,
                phone.started_at,
                now,
            )
            .await
            {
                Ok(claimed) => claimed,
                Err(error) => {
                    tracing::warn!(class = "work_activity", error = %error, "work_activity.claim_failed");
                    results.push(ActivityPushResult::Unavailable);
                    continue;
                }
            };
            let Some(claimed_at) = claimed else {
                // Somebody else started it; counts as sent so
                // no retry is scheduled for this phone.
                results.push(ActivityPushResult::Sent);
                continue;
            };
            let result = match open_start_token(&self.encryption_key, phone) {
                Ok(token) => {
                    self.provider
                        .start(
                            &token,
                            &WorkActivityPush {
                                state: snapshot.state.clone(),
                                ended: false,
                                urgent: true,
                                at,
                            },
                        )
                        .await
                }
                Err(error) => {
                    // One phone's failure never holds back
                    // the user's other cards.
                    tracing::warn!(class = "work_activity", error = %error, "work_activity.start_failed");
                    ActivityPushResult::Unavailable
                }
            };
            if result == ActivityPushResult::Invalid {
                if let Err(error) =
                    delete_start(&self.pool, &phone.token_digest, user_id, &phone.session_id).await
                {
                    tracing::warn!(class = "work_activity", error = %error, "work_activity.start_delete_failed");
                }
            } else if result == ActivityPushResult::Unavailable {
                // Not started after all: the retry may claim
                // it again, only if the row still holds the
                // claimed value.
                if let Err(error) = release_start(
                    &self.pool,
                    &phone.token_digest,
                    user_id,
                    &phone.session_id,
                    claimed_at,
                    phone.started_at,
                )
                .await
                {
                    tracing::warn!(class = "work_activity", error = %error, "work_activity.start_release_failed");
                }
            }
            results.push(result);
        }
        results
    }

    /// Ends these cards on their phones at once and forgets
    /// them (TS `endCards`, used when an account is deleted).
    pub async fn end_cards(&self, cards: &[CardRow]) {
        let at = self.now().timestamp();
        for card in cards {
            if let Ok(token) = open_card_token(&self.encryption_key, card) {
                self.provider
                    .send(
                        &token,
                        &WorkActivityPush {
                            state: WorkActivityState::default(),
                            ended: true,
                            urgent: true,
                            at,
                        },
                    )
                    .await;
            }
            if let Err(error) = delete_card(&self.pool, &card.token_digest, &card.user_id).await {
                tracing::warn!(class = "work_activity", error = %error, "work_activity.end_delete_failed");
            }
        }
    }
}

/// Follow database signals until stopped (TS `threadChanged`
/// over the realtime fan-out, plus the api's
/// `work-activity:<userId>` topic): thread commits name their
/// thread; the api names a person directly after register or
/// session changes. Reconnects on listener loss.
pub async fn run_follow_loop(pool: PgPool, follower: Arc<WorkFollower>, stopping: AbortSignal) {
    while !stopping.is_aborted() {
        let mut listener = match PgListener::connect_with(&pool).await {
            Ok(listener) => listener,
            Err(error) => {
                tracing::warn!(class = "work_activity", error = %error, "work activity listener connect failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
        };
        if listener.listen("rakazo_events").await.is_err() {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        loop {
            if stopping.is_aborted() {
                return;
            }
            // A bounded recv so shutdown lands promptly
            // (AbortSignal has no async wait).
            let note = match tokio::time::timeout(Duration::from_millis(500), listener.recv()).await
            {
                Err(_elapsed) => continue,
                Ok(Ok(note)) => note,
                Ok(Err(error)) => {
                    tracing::warn!(class = "work_activity", error = %error, "work activity listener lost");
                    break;
                }
            };
            let Ok(envelope) = serde_json::from_str::<Value>(note.payload()) else {
                continue;
            };
            let Some(topic) = envelope.get("topic").and_then(Value::as_str) else {
                continue;
            };
            if let Some(thread_id) = topic.strip_prefix("thread:") {
                follower.thread_changed(thread_id);
            } else if let Some(user_id) = topic.strip_prefix("work-activity:") {
                follower.user_changed(user_id);
            }
        }
    }
}
