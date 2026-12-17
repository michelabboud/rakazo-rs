//! TS source: ~/projects/rakazo/packages/core/src/primitives/
//! Pure primitives ported for this assignment: retry policy, follow-stream
//! backoff decisions, and wall-clock helpers. No IO.

pub mod follow_stream;
pub mod retry_policy;
pub mod time;

pub use follow_stream::{
    FollowOutcome, FollowStream, OPEN_RETRY_BASE_MS, OPEN_RETRY_MAX_MS, stream_open_retry_ms,
};
pub use retry_policy::{
    MAX_RETRY_AFTER_MS, RECONNECT_SPREAD_MS, RetryFailure, error_status, is_retryable_error,
    jitter_ms, parse_retry_after, reconnect_delay_ms, retry_delay_ms,
};
pub use time::{
    DAY_MS, ZoneOffsetFn, civil_from_days, days_from_civil, instant_of_wall_time,
    is_valid_iana_timezone, valid_timezone_or_utc, wall_time, weekday_from_days,
};
