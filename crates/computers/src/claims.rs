//! Claim stamps and abandonment rules for a computer
//! start (TOOL-15, T15-1 to T15-3): the row's `updatedAt`
//! is the token of every later write of the same start,
//! and a claim whose stamp was already at least one
//! execution-lease TTL old when first read is abandoned.
//! TS: `computer-lifecycle.ts` claim helpers.

use chrono::{DateTime, Duration, Utc};

use rakazo_db::computer_rows::ComputerRow;

/// How long an execution lease lives; also the age at
/// which a boot claim counts as abandoned (TS
/// `EXECUTION_LEASE_MS` / `BOOT_CLAIM_STALE_MS`).
pub const EXECUTION_LEASE_MS: i64 = 5 * 60_000;

/// Whether the stamp was already at least one TTL old at
/// `now` (TS `isAbandonedLifecycleClaim`; missing stamps
/// fail closed as live).
pub fn is_abandoned_claim(stamp: Option<DateTime<Utc>>, now: DateTime<Utc>) -> bool {
    stamp.is_some_and(|stamp| {
        now.signed_duration_since(stamp).num_milliseconds() >= EXECUTION_LEASE_MS
    })
}

/// Whether the row is a live suspend in progress (TS
/// `isLiveSuspending`).
pub fn is_live_suspending(row: &ComputerRow, now: DateTime<Utc>) -> bool {
    row.state == "suspending" && !is_abandoned_claim(Some(row.updated_at), now)
}

/// Cut a time to whole milliseconds, the database's
/// precision for stamps (the plan's trap: never compare
/// uncut Rust times against stored ones).
pub fn cut_to_ms(time: DateTime<Utc>) -> DateTime<Utc> {
    let millis = time.timestamp_millis();
    DateTime::from_timestamp_millis(millis).unwrap_or(time)
}

/// The stamp a new claim writes: the larger of now and
/// the observed stamp plus 1 ms, so a repeated claim
/// always changes the token (T15-3).
pub fn claim_stamp(observed: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let earliest = cut_to_ms(observed) + Duration::milliseconds(1);
    cut_to_ms(if now > earliest { now } else { earliest })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).expect("millis")
    }

    #[test]
    fn abandoned_only_at_or_past_the_ttl() {
        assert!(!is_abandoned_claim(Some(at(0)), at(EXECUTION_LEASE_MS - 1)));
        assert!(is_abandoned_claim(Some(at(0)), at(EXECUTION_LEASE_MS)));
        assert!(!is_abandoned_claim(None, at(EXECUTION_LEASE_MS + 1)));
    }

    #[test]
    fn claim_stamp_advances_past_the_observed_stamp() {
        assert_eq!(claim_stamp(at(1_000), at(500)), at(1_001));
        assert_eq!(claim_stamp(at(1_000), at(2_000)), at(2_000));
        assert_eq!(claim_stamp(at(1_000), at(1_000)), at(1_001));
    }

    #[test]
    fn cut_to_ms_drops_sub_millisecond_part() {
        let time = at(1_234) + Duration::microseconds(999);
        assert_eq!(cut_to_ms(time), at(1_234));
    }
}
