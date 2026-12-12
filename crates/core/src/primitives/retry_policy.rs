//! TS source: ~/projects/rakazo/packages/core/src/primitives/retry-policy.ts
//!
//! Pure retry policy: whether a failure may be retried, how long to wait
//! (server `Retry-After` wins, otherwise jittered backoff), and how a live
//! stream reconnect spreads out. No IO; the caller supplies the random draw
//! (TS `() => number` in `[0, 1)`) so behavior is deterministic in tests.

/// Longest a server's Retry-After may park a client loop (TS `MAX_RETRY_AFTER_MS`).
pub const MAX_RETRY_AFTER_MS: i64 = 5 * 60_000;

/// Longest a client waits to reopen a live stream that ended after it was open
/// (TS `RECONNECT_SPREAD_MS`).
pub const RECONNECT_SPREAD_MS: i64 = 15_000;

/// The HTTP-shaped facts a failed request/stream carries. `None` status models
/// a failure without a response (network down, timeout, dropped stream).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RetryFailure {
    pub status: Option<i64>,
    pub retry_after_ms: Option<i64>,
}

impl RetryFailure {
    pub const fn network() -> Self {
        Self {
            status: None,
            retry_after_ms: None,
        }
    }
    pub const fn with_status(status: i64) -> Self {
        Self {
            status: Some(status),
            retry_after_ms: None,
        }
    }
    pub const fn with_retry_after(status: i64, retry_after_ms: i64) -> Self {
        Self {
            status: Some(status),
            retry_after_ms: Some(retry_after_ms),
        }
    }
}

/// The HTTP status a failed request carried, if it got a response at all
/// (TS `errorStatus`; statuses are integers by construction here).
pub fn error_status(error: Option<&RetryFailure>) -> Option<i64> {
    error.and_then(|e| e.status)
}

/// Whether asking again can succeed. A failure without a response can, as can
/// 5xx, 429, and 408. Any other status is the server's answer — retrying only
/// polls the server (TS `isRetryableError`).
pub fn is_retryable_error(error: Option<&RetryFailure>) -> bool {
    match error_status(error) {
        None => true,
        Some(status) if status < 400 => true,
        Some(status) => status >= 500 || status == 429 || status == 408,
    }
}

/// Between half of `ms` and all of it, so clients that failed together retry
/// apart (TS `jitterMs`; `random` is a draw in `[0, 1]`).
pub fn jitter_ms(ms: i64, random: f64) -> i64 {
    (ms as f64 - (random * ms as f64) / 2.0).round() as i64
}

/// Wait the server asked for (an error's `retryAfterMs`), otherwise the
/// caller's backoff, jittered after a failure. Without a failure the caller's
/// own interval stands (TS `retryDelayMs`).
pub fn retry_delay_ms(error: Option<&RetryFailure>, backoff_ms: i64, random: f64) -> i64 {
    if let Some(asked) = error.and_then(|e| e.retry_after_ms).filter(|a| *a >= 0) {
        return asked.max(backoff_ms).min(MAX_RETRY_AFTER_MS);
    }
    match error {
        None => backoff_ms,
        Some(_) => jitter_ms(backoff_ms, random),
    }
}

/// Wait before reopening a live stream that ended after it was open. A deploy
/// ends every client's stream at once, so each picks its own moment within a
/// few seconds instead of all returning together. A wait the server asked for
/// still stands (TS `reconnectDelayMs`).
pub fn reconnect_delay_ms(error: Option<&RetryFailure>, random: f64) -> i64 {
    retry_delay_ms(error, 0, random).max((random * RECONNECT_SPREAD_MS as f64).round() as i64)
}

/// Retry-After as delta-seconds or an HTTP date, in milliseconds from `now_ms`,
/// clamped to `[0, MAX_RETRY_AFTER_MS]` (TS `parseRetryAfter`).
///
/// Delta-seconds and IMF-fixdate (`Thu, 22 Oct 2026 10:00:05 GMT`) are parsed;
/// other date spellings TS `Date.parse` accepts fall back to `None` here.
pub fn parse_retry_after(value: Option<&str>, now_ms: i64) -> Option<i64> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let ms = if trimmed.bytes().all(|b| b.is_ascii_digit()) {
        trimmed.parse::<i64>().ok()?.checked_mul(1000)?
    } else {
        parse_http_date_ms(trimmed)? - now_ms
    };
    Some(ms.clamp(0, MAX_RETRY_AFTER_MS))
}

fn parse_http_date_ms(text: &str) -> Option<i64> {
    // IMF-fixdate: <wkday>, DD Mon YYYY HH:MM:SS GMT
    let (_weekday, rest) = text.split_once(", ")?;

    let mut fields = rest.split_whitespace();
    let day: i64 = fields.next()?.parse().ok()?;
    let month_name = fields.next()?;
    let month = month_from_name(month_name)?;
    let year: i64 = fields.next()?.parse().ok()?;
    let time = fields.next()?;
    if fields
        .next()
        .is_some_and(|zone| !zone.eq_ignore_ascii_case("GMT"))
    {
        return None;
    }
    if fields.next().is_some() {
        return None;
    }
    let (hour, minute, second) = parse_hms(time)?;
    let days = super::time::days_from_civil(year, month, u32::try_from(day).ok()?);
    Some((((days * 24 + hour) * 60 + minute) * 60 + second) * 1000)
}

fn parse_hms(text: &str) -> Option<(i64, i64, i64)> {
    let mut it = text.split(':');
    let h = it.next()?.parse().ok()?;
    let m = it.next()?.parse().ok()?;
    let s = it.next()?.parse().ok()?;
    if it.next().is_some()
        || !(0..60).contains(&s)
        || !(0..60).contains(&m)
        || !(0..=23).contains(&h)
    {
        return None;
    }
    Some((h, m, s))
}

fn month_from_name(name: &str) -> Option<u32> {
    Some(match name.to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with_status(status: i64) -> RetryFailure {
        RetryFailure::with_status(status)
    }

    #[test]
    fn retries_failures_without_a_response() {
        assert!(is_retryable_error(Some(&RetryFailure::network())));
        assert!(is_retryable_error(None));
    }

    #[test]
    fn retries_server_errors_rate_limits_and_timeouts() {
        for status in [503, 429, 408] {
            assert!(is_retryable_error(Some(&with_status(status))));
        }
    }

    #[test]
    fn stops_on_every_other_client_error() {
        for status in [401, 404, 426, 403] {
            assert!(!is_retryable_error(Some(&with_status(status))));
        }
    }

    #[test]
    fn reads_only_present_statuses() {
        assert_eq!(error_status(Some(&with_status(404))), Some(404));
        assert_eq!(error_status(Some(&RetryFailure::network())), None);
        assert_eq!(error_status(None), None);
    }

    #[test]
    fn parses_retry_after_seconds_and_dates_bounded() {
        let now = 1_792_663_200_000; // 2026-10-22T10:00:00Z
        assert_eq!(parse_retry_after(Some("30"), now), Some(30_000));
        assert_eq!(
            parse_retry_after(Some("Thu, 22 Oct 2026 10:00:05 GMT"), now),
            Some(5_000)
        );
        assert_eq!(
            parse_retry_after(Some("Thu, 22 Oct 2026 09:00:00 GMT"), now),
            Some(0)
        );
        assert_eq!(
            parse_retry_after(Some("999999"), now),
            Some(MAX_RETRY_AFTER_MS)
        );
        assert_eq!(parse_retry_after(Some("soon"), now), None);
        assert_eq!(parse_retry_after(None, now), None);
        assert_eq!(parse_retry_after(Some("  30  "), now), Some(30_000));
    }

    #[test]
    fn server_ask_wins_but_not_below_backoff_or_above_cap() {
        let r = RetryFailure::with_retry_after(429, 10_000);
        assert_eq!(retry_delay_ms(Some(&r), 250, 0.0), 10_000);
        let r0 = RetryFailure::with_retry_after(429, 0);
        assert_eq!(retry_delay_ms(Some(&r0), 250, 0.0), 250);
        let huge = RetryFailure::with_retry_after(429, 10 * MAX_RETRY_AFTER_MS);
        assert_eq!(retry_delay_ms(Some(&huge), 250, 0.0), MAX_RETRY_AFTER_MS);
    }

    #[test]
    fn jitters_backoff_after_failure_between_half_and_all() {
        let e = RetryFailure::network();
        assert_eq!(retry_delay_ms(Some(&e), 1_000, 0.0), 1_000);
        assert_eq!(retry_delay_ms(Some(&e), 1_000, 0.5), 750);
        assert_eq!(retry_delay_ms(Some(&e), 1_000, 1.0), 500);
    }

    #[test]
    fn keeps_caller_interval_when_nothing_failed() {
        assert_eq!(retry_delay_ms(None, 15_000, 0.0), 15_000);
    }

    #[test]
    fn spreads_reconnect_keeping_server_ask() {
        assert_eq!(reconnect_delay_ms(None, 0.0), 0);
        let e = RetryFailure::network();
        assert_eq!(reconnect_delay_ms(Some(&e), 0.5), RECONNECT_SPREAD_MS / 2);
        assert_eq!(reconnect_delay_ms(None, 1.0), RECONNECT_SPREAD_MS);
        let asked = RetryFailure::with_retry_after(503, 30_000);
        assert_eq!(reconnect_delay_ms(Some(&asked), 1.0), 30_000);
    }
}
