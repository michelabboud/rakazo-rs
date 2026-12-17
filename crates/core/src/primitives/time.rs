//! TS source: ~/projects/rakazo/packages/core/src/primitives/time.ts
//!
//! Wall-clock helpers the schedule port needs. TS reads zone offsets from
//! `Intl`/`CronDate`; this crate has no tz database, so a zone's offset is
//! supplied by the caller as a function of the instant (milliseconds east of
//! UTC). The public schedule entry points pass a zero offset (UTC), exactly
//! TS `validTimezoneOrUtc`'s fallback for an unknown zone; wiring a real
//! tz database in is recorded as unresolved in the handoff.

/// Milliseconds in a day (TS `DAY_MS`).
pub const DAY_MS: i64 = 86_400_000;

/// A zone offset lookup: instant (epoch ms) -> offset (ms east of UTC).
pub type ZoneOffsetFn<'a> = &'a dyn Fn(i64) -> i64;

/// The zone's wall-clock reading of `instant`, as the UTC timestamp that
/// shows the same fields (TS `wallTime`).
pub fn wall_time(instant: i64, offset_at: ZoneOffsetFn<'_>) -> i64 {
    instant + offset_at(instant)
}

/// The instant `zone` shows a wall-clock reading (as `wall_time` returns it).
/// A reading that clocks going back repeat is its first occurrence; one that
/// clocks going forward skip is the end of the gap, so a schedule in the gap
/// runs once, as soon as the clocks have moved (TS `instantOfWallTime`).
pub fn instant_of_wall_time(wall: i64, offset_at: ZoneOffsetFn<'_>) -> i64 {
    // A day either side is beyond any clock change that could affect this reading.
    let before = wall - offset_at(wall - DAY_MS);
    let after = wall - offset_at(wall + DAY_MS);
    let mut earlier = before.min(after);
    let mut later = before.max(after);
    if wall_time(earlier, offset_at) == wall {
        return earlier;
    }
    if wall_time(later, offset_at) == wall {
        return later;
    }
    let offset_before_gap = offset_at(earlier);
    while later - earlier > 1 {
        let middle = earlier + (later - earlier) / 2;
        if offset_at(middle) == offset_before_gap {
            earlier = middle;
        } else {
            later = middle;
        }
    }
    later
}

/// Whether a name is a time zone the IANA database knows, as TS
/// `isValidTimeZone` decides through `Intl.DateTimeFormat` (which
/// also accepts fixed offsets; callers that must reject those check
/// for a leading `+` or `-` themselves, as the account tool does).
/// Vetted dependency: `docs/reports/dependency-jiff.md`.
pub fn is_valid_iana_timezone(name: &str) -> bool {
    !name.is_empty() && jiff::tz::TimeZone::get(name).is_ok()
}

/// TS resolves the zone through `Intl.DateTimeFormat` and falls back to UTC
/// on failure. Without a tz database this accepts IANA-shaped names
/// (`Area/Location`, `UTC`) and falls back to `"UTC"` for anything else;
/// offset resolution itself is the caller's (`ZoneOffsetFn`).
pub fn valid_timezone_or_utc(timezone: &str) -> &str {
    if is_iana_shaped(timezone) {
        timezone
    } else {
        "UTC"
    }
}

fn is_iana_shaped(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/' || b == b'-' || b == b'+')
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
}

/// Proleptic Gregorian civil date <-> days since 1970-01-01 (Howard Hinnant's
/// algorithms). Pure calendar math; used by the cron matcher and HTTP dates.
pub fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400; // [0, 399]
    let mp = ((month + 9) % 12) as i64; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Inverse of [`days_from_civil`]: (year, month 1-12, day 1-31).
pub fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { y + 1 } else { y }, month, day)
}

/// Day of week for a day count: 0 = Sunday .. 6 = Saturday (1970-01-01 was Thursday).
pub fn weekday_from_days(days: i64) -> u32 {
    (days + 4).rem_euclid(7) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        for (y, m, d) in [
            (1970, 1, 1),
            (2026, 10, 22),
            (2000, 2, 29),
            (2026, 3, 8),
            (1999, 12, 31),
        ] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(weekday_from_days(0), 4); // Thursday
    }

    #[test]
    fn utc_wall_time_is_identity() {
        let zero = |_: i64| 0;
        assert_eq!(wall_time(123_456, &zero), 123_456);
        assert_eq!(instant_of_wall_time(123_456, &zero), 123_456);
    }

    #[test]
    fn repeated_wall_reading_resolves_to_first_occurrence() {
        // US fall-back 2026: offset -4h until 2026-11-01T06:00Z, then -5h.
        let transition = days_from_civil(2026, 11, 1) * DAY_MS + 6 * 3_600_000;
        let offset = |t: i64| {
            if t < transition {
                -4 * 3_600_000
            } else {
                -5 * 3_600_000
            }
        };
        // Wall 01:30 occurs at 05:30Z (first) and 06:30Z (second).
        let wall = days_from_civil(2026, 11, 1) * DAY_MS + 90 * 60_000;
        assert_eq!(instant_of_wall_time(wall, &offset), wall + 4 * 3_600_000);
    }

    #[test]
    fn skipped_wall_reading_resolves_to_end_of_gap() {
        // US spring-forward 2026: offset -5h until 2026-03-08T07:00Z, then -4h.
        let transition = days_from_civil(2026, 3, 8) * DAY_MS + 7 * 3_600_000;
        let offset = |t: i64| {
            if t < transition {
                -5 * 3_600_000
            } else {
                -4 * 3_600_000
            }
        };
        // Wall 02:30 never occurs; the gap ends at wall 03:00 = 07:00Z.
        let wall = days_from_civil(2026, 3, 8) * DAY_MS + 150 * 60_000;
        assert_eq!(instant_of_wall_time(wall, &offset), transition);
    }

    #[test]
    fn timezone_validation_fallback() {
        assert_eq!(
            valid_timezone_or_utc("America/New_York"),
            "America/New_York"
        );
        assert_eq!(valid_timezone_or_utc("UTC"), "UTC");
        assert_eq!(valid_timezone_or_utc("not a zone"), "UTC");
        assert_eq!(valid_timezone_or_utc(""), "UTC");
    }
}
