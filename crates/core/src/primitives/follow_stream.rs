//! TS source: ~/projects/rakazo/packages/core/src/primitives/follow-stream.ts
//!
//! Pure open/backoff decisions behind `followStream`. TS owns the timers and
//! the stream; this module owns the arithmetic: failed opens back off
//! 1 s doubling to a 30 s cap (server-asked waits win), an opened stream
//! starts the count over and reopens after a jittered spread, and a refusal
//! (non-retryable failure) stops the loop. No IO, no timers.

use super::retry_policy::{RetryFailure, is_retryable_error, reconnect_delay_ms, retry_delay_ms};

/// The first wait between failed stream opens, doubling per consecutive
/// failure (TS `OPEN_RETRY_BASE_MS`).
pub const OPEN_RETRY_BASE_MS: i64 = 1_000;

/// Longest a stream loop waits between failed opens (TS `OPEN_RETRY_MAX_MS`).
pub const OPEN_RETRY_MAX_MS: i64 = 30_000;

/// The wait before another stream open after `consecutive_failures` opens
/// failed in a row: the wait the server asked for when it did, otherwise the
/// jittered backoff (TS `streamOpenRetryMs`).
pub fn stream_open_retry_ms(
    error: Option<&RetryFailure>,
    consecutive_failures: u32,
    random: f64,
) -> i64 {
    let backoff = OPEN_RETRY_BASE_MS
        .saturating_mul(2i64.saturating_pow(consecutive_failures.min(30)))
        .min(OPEN_RETRY_MAX_MS);
    retry_delay_ms(error, backoff, random)
}

/// What the follow loop does after one open attempt settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FollowOutcome {
    /// Wait this many milliseconds, then open again.
    Wait(i64),
    /// The server refused (e.g. 401/403): stop; caller runs its refused hook once.
    Refused,
}

/// State of one `followStream` loop: the count of consecutive failed opens.
#[derive(Debug, Clone, Default)]
pub struct FollowStream {
    open_failures: u32,
}

impl FollowStream {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_failures(&self) -> u32 {
        self.open_failures
    }

    /// Record how an open attempt settled and decide the next step.
    ///
    /// `opened` is true when the stream opened (even if it then ended or
    /// errored). `error` is the failure, if any. Mirrors TS `followStream`:
    /// a non-retryable failure refuses; otherwise opens back off while they
    /// keep failing and an opened stream resets the count.
    pub fn on_attempt_settled(
        &mut self,
        opened: bool,
        error: Option<&RetryFailure>,
        random: f64,
    ) -> FollowOutcome {
        if error.is_some_and(|failure| !is_retryable_error(Some(failure))) {
            return FollowOutcome::Refused;
        }
        let wait = if opened {
            reconnect_delay_ms(error, random)
        } else {
            stream_open_retry_ms(error, self.open_failures, random)
        };
        self.open_failures = if opened { 0 } else { self.open_failures + 1 };
        FollowOutcome::Wait(wait)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::primitives::retry_policy::RetryFailure;

    #[test]
    fn backs_off_exponentially_while_opens_keep_failing_up_to_cap() {
        let mut follow = FollowStream::new();
        let down = RetryFailure::network();
        let mut waits = Vec::new();
        for _ in 0..8 {
            match follow.on_attempt_settled(false, Some(&down), 0.0) {
                FollowOutcome::Wait(ms) => waits.push(ms),
                FollowOutcome::Refused => panic!("retryable failure must not refuse"),
            }
        }
        assert_eq!(
            waits,
            [1_000, 2_000, 4_000, 8_000, 16_000, 30_000, 30_000, 30_000]
        );
    }

    #[test]
    fn waits_as_long_as_failed_open_asked_past_the_cap() {
        let mut follow = FollowStream::new();
        let slow = RetryFailure::with_retry_after(503, 45_000);
        assert_eq!(
            follow.on_attempt_settled(false, Some(&slow), 0.0),
            FollowOutcome::Wait(45_000)
        );
    }

    #[test]
    fn starts_backoff_over_after_a_stream_opened_and_dropped() {
        let mut follow = FollowStream::new();
        let down = RetryFailure::network();
        assert_eq!(
            follow.on_attempt_settled(false, Some(&down), 0.0),
            FollowOutcome::Wait(1_000)
        );
        assert_eq!(
            follow.on_attempt_settled(false, Some(&down), 0.0),
            FollowOutcome::Wait(2_000)
        );
        // Stream opens then ends cleanly: reopen follows the spread (0 with random 0).
        assert_eq!(
            follow.on_attempt_settled(true, None, 0.0),
            FollowOutcome::Wait(0)
        );
        assert_eq!(follow.open_failures(), 0);
        // The outage starts from the first wait again.
        assert_eq!(
            follow.on_attempt_settled(false, Some(&down), 0.0),
            FollowOutcome::Wait(1_000)
        );
    }

    #[test]
    fn gives_up_on_refusal_without_reopening() {
        let mut follow = FollowStream::new();
        let forbidden = RetryFailure::with_status(403);
        assert_eq!(
            follow.on_attempt_settled(false, Some(&forbidden), 0.0),
            FollowOutcome::Refused
        );
    }

    #[test]
    fn retries_server_error_instead_of_giving_up() {
        let mut follow = FollowStream::new();
        let unavailable = RetryFailure::with_status(500);
        assert!(matches!(
            follow.on_attempt_settled(false, Some(&unavailable), 0.0),
            FollowOutcome::Wait(_)
        ));
    }

    #[test]
    fn opened_stream_reconnect_spreads_with_random_draw() {
        let mut follow = FollowStream::new();
        let closed = RetryFailure::network();
        assert_eq!(
            follow.on_attempt_settled(true, Some(&closed), 0.5),
            FollowOutcome::Wait(7_500)
        );
    }
}
