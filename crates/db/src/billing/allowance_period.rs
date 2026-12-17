//! Monthly allowance periods (BIL-10, A3/A4): the
//! calendar math behind the sandbox, speech, and media
//! allowances. TS root:
//! `packages/db/src/billing/sandbox-allowance.ts`
//! (`allowancePeriod`, `monthlyAnniversary`,
//! `latestMonthlyAnniversary`, `monthsBetween`).

use chrono::{DateTime, Datelike, NaiveDate, TimeZone, Utc};

/// Months between two UTC calendar months, without
/// rounding partial months.
pub fn months_between(start: DateTime<Utc>, end: DateTime<Utc>) -> i64 {
    (i64::from(end.year()) - i64::from(start.year())) * 12
        + i64::from(end.month()) - i64::from(start.month())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let first = NaiveDate::from_ymd_opt(year, month, 1).expect("valid month start");
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let next = NaiveDate::from_ymd_opt(next_year, next_month, 1).expect("valid next month");
    (next - first).num_days() as u32
}

/// Shift by whole months from the original anchor, so a
/// shortened February does not move a January 31
/// renewal: the day becomes the target month's last day
/// when the month lacks it.
pub fn monthly_anniversary(start: DateTime<Utc>, months: i64) -> DateTime<Utc> {
    let total = i64::from(start.year()) * 12 + i64::from(start.month() - 1) + months;
    let year = total.div_euclid(12) as i32;
    let month = (total.rem_euclid(12) + 1) as u32;
    let day = start.day().min(days_in_month(year, month));
    let date = NaiveDate::from_ymd_opt(year, month, day).expect("valid anniversary date");
    Utc.from_utc_datetime(&chrono::NaiveDateTime::new(date, start.time()))
}

/// The latest monthly anniversary of `start` at or
/// before `now`.
pub fn latest_monthly_anniversary(start: DateTime<Utc>, now: DateTime<Utc>) -> DateTime<Utc> {
    let months = months_between(start, now);
    let anniversary = monthly_anniversary(start, months);
    if anniversary <= now {
        anniversary
    } else {
        monthly_anniversary(start, months - 1)
    }
}

/// The first moment of `now`'s UTC calendar month.
pub fn month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .unwrap()
}

/// The first moment of the month after `now`'s.
pub fn next_month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    monthly_anniversary(month_start(now), 1)
}

/// A3: the allowance period. With access and a period
/// start at or before now, the period began there (a
/// yearly plan renews monthly, on its anniversary day);
/// otherwise at the first of the current UTC month.
pub fn allowance_period(
    live: bool,
    period_start: Option<DateTime<Utc>>,
    yearly: bool,
    now: DateTime<Utc>,
) -> (Option<DateTime<Utc>>, DateTime<Utc>) {
    let period_start = match period_start {
        Some(start) if live && start <= now => Some(start),
        _ => None,
    };
    let since = match period_start {
        Some(start) if yearly => latest_monthly_anniversary(start, now),
        Some(start) => start,
        None => month_start(now),
    };
    (period_start, since)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(text: &str) -> DateTime<Utc> {
        chrono::DateTime::parse_from_rfc3339(text).unwrap().with_timezone(&Utc)
    }

    fn day(year: i32, month: u32, d: u32) -> DateTime<Utc> {
        NaiveDate::from_ymd_opt(year, month, d)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
    }

    // Case 2 (A4): anniversaries anchor on the original
    // start; a short month lends its last day only once.
    #[test]
    fn anniversary_table() {
        let jan31 = at("2025-01-31T10:30:00Z");
        assert_eq!(monthly_anniversary(jan31, 0), jan31);
        assert_eq!(monthly_anniversary(jan31, 1).date_naive(), day(2025, 2, 28).date_naive());
        assert_eq!(monthly_anniversary(jan31, 2).date_naive(), day(2025, 3, 31).date_naive());
        assert_eq!(monthly_anniversary(jan31, 13).date_naive(), day(2026, 2, 28).date_naive());
        let jan30 = day(2025, 1, 30);
        assert_eq!(monthly_anniversary(jan30, 1).date_naive(), day(2025, 2, 28).date_naive());
        assert_eq!(monthly_anniversary(jan30, 2).date_naive(), day(2025, 3, 30).date_naive());
        let leap = day(2024, 1, 31);
        assert_eq!(monthly_anniversary(leap, 1).date_naive(), day(2024, 2, 29).date_naive());
        let aug31 = day(2025, 8, 31);
        assert_eq!(monthly_anniversary(aug31, 6).date_naive(), day(2026, 2, 28).date_naive());
        assert_eq!(monthly_anniversary(aug31, 7).date_naive(), day(2026, 3, 31).date_naive());
        // Time of day survives the shift.
        assert_eq!(monthly_anniversary(jan31, 1).time(), jan31.time());
    }

    #[test]
    fn latest_anniversary_and_periods() {
        let start = at("2025-01-31T00:00:00Z");
        assert_eq!(
            latest_monthly_anniversary(start, at("2025-03-30T00:00:00Z")),
            at("2025-02-28T00:00:00Z")
        );
        assert_eq!(
            latest_monthly_anniversary(start, at("2025-03-31T00:00:00Z")),
            at("2025-03-31T00:00:00Z")
        );
        assert_eq!(months_between(day(2025, 1, 15), day(2026, 3, 1)), 14);
        let now = at("2025-06-15T12:00:00Z");
        assert_eq!(allowance_period(false, Some(day(2025, 1, 1)), false, now).1, day(2025, 6, 1));
        assert_eq!(
            allowance_period(true, Some(day(2025, 8, 1)), false, now).1,
            day(2025, 6, 1)
        );
        let (start_seen, since) = allowance_period(true, Some(start), false, now);
        assert_eq!(start_seen, Some(start));
        assert_eq!(since, start);
        let (_, yearly_since) = allowance_period(true, Some(start), true, now);
        assert_eq!(yearly_since, at("2025-05-31T00:00:00Z"));
        assert_eq!(next_month_start(now), day(2025, 7, 1));
        assert_eq!(next_month_start(at("2025-12-20T00:00:00Z")), day(2026, 1, 1));
    }
}
