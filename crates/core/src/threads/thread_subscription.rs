//! TS source: ~/projects/rakazo/packages/core/src/threads/thread-subscription.ts
//!
//! Pure decision core of `runThreadSubscription`: snapshot -> replay -> live
//! recovery, cursor/effects watermarks, heartbeat swallowing, the 45 s idle
//! bound, and the 250 ms doubling reconnect retries. TS owns the transport,
//! timers, and callbacks; this machine owns every ordering decision, so the
//! caller dispatches each frame's [`FrameDecision`] in callback order
//! (before -> apply -> on) and reconnects from [`SubscriptionMachine::cursor`].
//! No IO.

use crate::primitives::retry_policy::{RetryFailure, is_retryable_error, retry_delay_ms};

/// No frame at all for this long means the stream is half-open; the API beats
/// more than twice in that time (TS `IDLE_TIMEOUT_MS`).
pub const IDLE_TIMEOUT_MS: i64 = 45_000;

/// First head-lookup / snapshot / reconnect retry wait (TS inline `250`).
pub const RETRY_BASE_MS: i64 = 250;

/// Longest of those waits (TS inline cap `5_000`).
pub const RETRY_MAX_MS: i64 = 5_000;

/// A thread and the durable event cursor reached for it (TS `ThreadHead`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadHead {
    pub thread_id: String,
    pub cursor: i64,
}

impl ThreadHead {
    pub fn new(thread_id: impl Into<String>, cursor: i64) -> Self {
        Self {
            thread_id: thread_id.into(),
            cursor,
        }
    }
}

/// Recovery phase (TS `SnapshotRecovery`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotRecovery {
    /// No usable snapshot yet: project nothing, but keep effects immediate.
    Snapshot,
    /// A snapshot committed mid-stream: replay the projection from
    /// `projection_floor`, suppressing effects already delivered through
    /// `suppress_effects_through`.
    Replay {
        projection_floor: i64,
        suppress_effects_through: i64,
    },
    /// Projection caught up (or was current from the start): apply directly.
    Live,
}

/// What one incoming frame means for the caller's callbacks, in TS order:
/// `before_event`, then `apply_event`, then `on_event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameDecision {
    /// Heartbeat: proves liveness only — no state, no cursor advance.
    pub is_heartbeat: bool,
    /// Run the receipt callback (`beforeEvent`).
    pub deliver_before: bool,
    /// Project the event onto the shown snapshot (`applyEvent`).
    pub apply: bool,
    /// Deliver UI effects (`onEvent`) and advance the effects watermark.
    pub deliver_effects: bool,
    /// This frame completed replay catch-up; recovery is now `Live`.
    pub became_live: bool,
}

/// The subscription state machine. Feed it loads, failures, snapshot commits,
/// and frames; act on the decisions it returns.
#[derive(Debug, Clone)]
pub struct SubscriptionMachine {
    head: ThreadHead,
    cursor: i64,
    effects_cursor: i64,
    recovery: SnapshotRecovery,
    generation: u64,
    retry_ms: i64,
    refused: bool,
    last_failure: Option<RetryFailure>,
}

impl SubscriptionMachine {
    /// Start from the durable head. A snapshot already on screen counts as
    /// current only if it reaches the head for the same thread; an older one
    /// would otherwise never receive the events between its cursor and the
    /// head, since the stream starts from the head (TS recovery init).
    pub fn new(head: ThreadHead, shown: Option<&ThreadHead>) -> Self {
        let recovery = match shown {
            Some(s) if s.thread_id == head.thread_id && s.cursor >= head.cursor => {
                SnapshotRecovery::Live
            }
            _ => SnapshotRecovery::Snapshot,
        };
        Self {
            cursor: head.cursor,
            effects_cursor: head.cursor,
            head,
            recovery,
            generation: 0,
            retry_ms: RETRY_BASE_MS,
            refused: false,
            last_failure: None,
        }
    }

    pub fn head(&self) -> &ThreadHead {
        &self.head
    }
    /// Reconnect from here: the highest durable event cursor seen.
    pub fn cursor(&self) -> i64 {
        self.cursor
    }
    pub fn effects_cursor(&self) -> i64 {
        self.effects_cursor
    }
    pub fn recovery(&self) -> SnapshotRecovery {
        self.recovery
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Current stream-retry wait (reset to 250 ms by any delivered frame).
    pub fn retry_ms(&self) -> i64 {
        self.retry_ms
    }
    /// True once a non-retryable failure (401/426/other 4xx) refused the loop:
    /// stop; retrying cannot succeed and only polls the server.
    pub fn is_refused(&self) -> bool {
        self.refused
    }

    /// Record a failure the way TS `noteFailure` does: keep whichever failure
    /// asked for the longer wait (a 429's Retry-After), and refuse the loop
    /// when the failure is not retryable. Returns true when now refused.
    pub fn note_failure(&mut self, error: RetryFailure) -> bool {
        let candidate = retry_delay_ms(Some(&error), 0, 0.0);
        let current = self
            .last_failure
            .map(|f| retry_delay_ms(Some(&f), 0, 0.0))
            .unwrap_or(0);
        if candidate >= current {
            self.last_failure = Some(error);
        }
        if !is_retryable_error(Some(&error)) {
            self.refused = true;
        }
        self.refused
    }

    /// The failure whose asked-for wait still stands, if unconsumed.
    pub fn last_failure(&self) -> Option<RetryFailure> {
        self.last_failure
    }

    /// Consume the stored failure for a wait: TS `wait()` reads
    /// `retryDelayMs(lastFailure, ms, random)` then clears it.
    pub fn take_wait_ms(&mut self, backoff_ms: i64, random: f64) -> i64 {
        let delay = retry_delay_ms(self.last_failure.as_ref(), backoff_ms, random);
        self.last_failure = None;
        delay
    }

    /// A snapshot committed while recovering (TS `commitRecovery`). Only the
    /// snapshot captured for this head counts. On commit: enter replay with
    /// the snapshot cursor as projection floor and the effects watermark as
    /// the suppression bound, rewind the stream cursor to the earlier of the
    /// two, and bump the generation so the in-flight attempt is retired
    /// (caller aborts its transport). Returns true when a commit landed.
    pub fn commit_recovery(&mut self, committed: Option<&ThreadHead>) -> bool {
        if self.refused || self.recovery != SnapshotRecovery::Snapshot {
            return false;
        }
        let Some(committed) = committed else {
            return false;
        };
        if committed.thread_id != self.head.thread_id {
            return false;
        }
        self.recovery = SnapshotRecovery::Replay {
            projection_floor: committed.cursor,
            suppress_effects_through: self.effects_cursor,
        };
        self.cursor = committed.cursor.min(self.effects_cursor);
        self.generation += 1;
        true
    }

    /// Begin a stream attempt (TS `++generation` per loop iteration); frames
    /// and failures belonging to older generations are ignored by the caller.
    pub fn begin_attempt(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }

    pub fn is_current_attempt(&self, generation: u64) -> bool {
        self.generation == generation
    }

    /// The reconnect wait after a failed attempt, then double toward the cap
    /// (TS `wait(retryMs)` then `retryMs = min(retryMs * 2, 5_000)`).
    pub fn stream_retry_delay_and_advance(&mut self, random: f64) -> i64 {
        let delay = self.take_wait_ms(self.retry_ms, random);
        self.retry_ms = (self.retry_ms * 2).min(RETRY_MAX_MS);
        delay
    }

    /// Decide one frame (TS per-event block). `snapshot` is what is on screen
    /// right now; `event_thread_id` is the frame's thread. Heartbeats reset
    /// the retry backoff and nothing else.
    pub fn on_frame(
        &mut self,
        seq: i64,
        event_thread_id: &str,
        is_heartbeat: bool,
        snapshot: Option<&ThreadHead>,
    ) -> FrameDecision {
        self.retry_ms = RETRY_BASE_MS;
        if is_heartbeat {
            return FrameDecision {
                is_heartbeat: true,
                deliver_before: false,
                apply: false,
                deliver_effects: false,
                became_live: false,
            };
        }
        self.cursor = self.cursor.max(seq);
        let replay = match self.recovery {
            SnapshotRecovery::Replay {
                projection_floor,
                suppress_effects_through,
            } => Some((projection_floor, suppress_effects_through)),
            _ => None,
        };
        let deliver_effects = match replay {
            None => true,
            Some((_, suppress_through)) => seq > suppress_through,
        };
        if let Some((floor, suppress)) = replay
            && snapshot.is_some_and(|s| s.thread_id == self.head.thread_id) {
                let floor = floor.max(snapshot.map(|s| s.cursor).unwrap_or(floor));
                self.recovery = SnapshotRecovery::Replay {
                    projection_floor: floor,
                    suppress_effects_through: suppress,
                };
            }
        let (projection_floor, suppress_through) = match self.recovery {
            SnapshotRecovery::Replay {
                projection_floor,
                suppress_effects_through,
            } => (Some(projection_floor), Some(suppress_effects_through)),
            _ => (None, None),
        };
        let apply = self.recovery != SnapshotRecovery::Snapshot
            && snapshot.is_some_and(|s| s.thread_id == event_thread_id)
            && match projection_floor {
                None => true,
                Some(floor) => seq > floor,
            };
        if deliver_effects {
            self.effects_cursor = self.effects_cursor.max(seq);
        }
        let mut became_live = false;
        if let (Some(floor), Some(suppress)) = (projection_floor, suppress_through)
            && seq >= floor.max(suppress) {
                self.recovery = SnapshotRecovery::Live;
                became_live = true;
            }
        FrameDecision {
            is_heartbeat: false,
            deliver_before: deliver_effects,
            apply,
            deliver_effects,
            became_live,
        }
    }
}

/// Head-lookup retries: TS waits `head_retry_ms`, doubling 250 ms -> 5 s,
/// from `loadInitial` returning nothing until a head exists.
pub fn head_retry_delay(current_ms: i64) -> i64 {
    current_ms.min(RETRY_MAX_MS)
}

/// Advance a head/snapshot retry counter after a failed round (TS
/// `Math.min(ms * 2, 5_000)`).
pub fn advance_retry_ms(current_ms: i64) -> i64 {
    (current_ms * 2).min(RETRY_MAX_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> ThreadHead {
        ThreadHead::new("thread", 10)
    }

    #[test]
    fn idle_timeout_and_retry_bounds_match_ts() {
        assert_eq!(IDLE_TIMEOUT_MS, 45_000);
        assert_eq!(advance_retry_ms(250), 500);
        assert_eq!(advance_retry_ms(5_000), 5_000);
        assert_eq!(head_retry_delay(250), 250);
    }

    #[test]
    fn current_snapshot_at_head_starts_live() {
        let shown = ThreadHead::new("thread", 10);
        let m = SubscriptionMachine::new(head(), Some(&shown));
        assert_eq!(m.recovery(), SnapshotRecovery::Live);
    }

    #[test]
    fn snapshot_replay_then_live_ordering() {
        // TS: "falls back to head with backoff and replays projection after a
        // snapshot commits" — head cursor 10, no snapshot on screen.
        let mut m = SubscriptionMachine::new(head(), None);
        assert_eq!(m.recovery(), SnapshotRecovery::Snapshot);
        let d11 = m.on_frame(11, "thread", false, None);
        let d12 = m.on_frame(12, "thread", false, None);
        assert!(
            !d11.apply && !d12.apply,
            "nothing projects before a snapshot commits"
        );
        assert!(
            d11.deliver_effects && d12.deliver_effects,
            "effects stay immediate"
        );
        assert_eq!(m.effects_cursor(), 12);
        assert_eq!(m.cursor(), 12);

        let committed = ThreadHead::new("thread", 11);
        assert!(m.commit_recovery(Some(&committed)));
        assert_eq!(
            m.recovery(),
            SnapshotRecovery::Replay {
                projection_floor: 11,
                suppress_effects_through: 12
            }
        );
        assert_eq!(m.cursor(), 11, "rewind to the earlier watermark");

        let shown = ThreadHead::new("thread", 11);
        let replay12 = m.on_frame(12, "thread", false, Some(&shown));
        assert!(replay12.apply, "12 is past the projection floor");
        assert!(
            !replay12.deliver_before && !replay12.deliver_effects,
            "effect already delivered"
        );
        assert!(replay12.became_live);
        assert_eq!(m.recovery(), SnapshotRecovery::Live);
    }

    #[test]
    fn older_cached_snapshot_recovers_gap_without_projecting_early() {
        // TS: cached snapshot behind the head (cursor 5 < head 10).
        let cached = ThreadHead::new("thread", 5);
        let mut m = SubscriptionMachine::new(head(), Some(&cached));
        assert_eq!(m.recovery(), SnapshotRecovery::Snapshot);
        let d = m.on_frame(11, "thread", false, Some(&cached));
        assert!(!d.apply, "not applied onto a snapshot missing later state");
        assert!(d.deliver_effects);
        let committed = ThreadHead::new("thread", 10);
        assert!(m.commit_recovery(Some(&committed)));
        assert_eq!(m.cursor(), 10);
        let d = m.on_frame(11, "thread", false, Some(&committed));
        assert!(d.apply);
        assert!(!d.deliver_effects, "11 already delivered as an effect");
    }

    #[test]
    fn snapshot_ahead_of_stream_suppresses_projection_until_caught_up() {
        // TS: "delivers missing effects without reprojecting a snapshot ahead
        // of the stream" — snapshot at 15, effects watermark at 12.
        let mut m = SubscriptionMachine::new(head(), None);
        m.on_frame(11, "thread", false, None);
        m.on_frame(12, "thread", false, None);
        let committed = ThreadHead::new("thread", 15);
        assert!(m.commit_recovery(Some(&committed)));
        assert_eq!(m.cursor(), 12, "stream resumes at the effects watermark");
        for seq in [13, 14, 15] {
            let d = m.on_frame(seq, "thread", false, Some(&committed));
            assert!(!d.apply, "seq {seq} is already inside the snapshot");
            assert!(d.deliver_effects, "seq {seq} effect is still missing");
        }
        let d16 = m.on_frame(16, "thread", false, Some(&committed));
        assert!(d16.deliver_before && d16.apply && d16.deliver_effects);
        assert_eq!(m.recovery(), SnapshotRecovery::Live);
    }

    #[test]
    fn heartbeat_swallowed_without_cursor_advance_but_resets_backoff() {
        let shown = head();
        let mut m = SubscriptionMachine::new(head(), Some(&shown));
        m.stream_retry_delay_and_advance(0.0);
        assert_eq!(m.retry_ms(), 500);
        let d = m.on_frame(0, "thread", true, Some(&shown));
        assert!(d.is_heartbeat && !d.apply && !d.deliver_effects && !d.deliver_before);
        assert_eq!(m.cursor(), 10);
        assert_eq!(m.retry_ms(), RETRY_BASE_MS);
    }

    #[test]
    fn cursor_is_monotonic_under_out_of_order_frames() {
        // TS: reconnects from the highest cursor; 12 then 11 both apply live.
        let shown = head();
        let mut m = SubscriptionMachine::new(head(), Some(&shown));
        assert!(m.on_frame(12, "thread", false, Some(&shown)).apply);
        assert!(m.on_frame(11, "thread", false, Some(&shown)).apply);
        assert_eq!(m.cursor(), 12);
    }

    #[test]
    fn displaced_snapshot_skips_apply_but_keeps_effects() {
        let shown = head();
        let mut m = SubscriptionMachine::new(head(), Some(&shown));
        let replacement = ThreadHead::new("replacement-thread", 0);
        let d = m.on_frame(11, "thread", false, Some(&replacement));
        assert!(!d.apply);
        assert!(d.deliver_effects);
        let d = m.on_frame(12, "thread", false, Some(&shown));
        assert!(d.apply);
    }

    #[test]
    fn refusal_stops_loop_and_keeps_longest_asked_wait() {
        let mut m = SubscriptionMachine::new(head(), None);
        assert!(!m.note_failure(RetryFailure::with_retry_after(429, 10_000)));
        assert!(!m.note_failure(RetryFailure::network()));
        assert_eq!(
            m.take_wait_ms(250, 0.0),
            10_000,
            "429 ask outranks later failures"
        );
        assert!(m.note_failure(RetryFailure::with_status(401)));
        assert!(m.is_refused());
    }

    #[test]
    fn commit_requires_matching_thread_and_snapshot_phase() {
        let mut m = SubscriptionMachine::new(head(), None);
        let other = ThreadHead::new("other-thread", 10);
        assert!(!m.commit_recovery(Some(&other)));
        assert!(!m.commit_recovery(None));
        let committed = head();
        let generation = m.generation();
        assert!(m.commit_recovery(Some(&committed)));
        assert_eq!(
            m.generation(),
            generation + 1,
            "commit retires the in-flight attempt"
        );
        assert!(
            !m.commit_recovery(Some(&committed)),
            "second commit is a no-op"
        );
    }

    #[test]
    fn stream_retry_doubles_to_cap_and_resets_on_frame() {
        let shown = head();
        let mut m = SubscriptionMachine::new(head(), Some(&shown));
        let mut waits = Vec::new();
        for _ in 0..7 {
            waits.push(m.stream_retry_delay_and_advance(0.0));
        }
        assert_eq!(waits, [250, 500, 1_000, 2_000, 4_000, 5_000, 5_000]);
        m.on_frame(11, "thread", false, Some(&shown));
        assert_eq!(m.stream_retry_delay_and_advance(0.0), 250);
    }
}
