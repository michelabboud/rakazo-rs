//! How late a recurring routine run started (MEM-19 L1/L3).
//! TS sources: `routine-lateness.ts` (`lateRoutineRunDueAt`, the
//! halving search over `nextRoutineRunDateAcross`) and
//! `routine-lateness.prompt.ts` (`lateRoutineRunInstruction`, with
//! `localDateTime` from `current-time.prompt.ts`).

use super::next_routine_run_date_across_with_offset;

/// A recurring run starting this long after its most recent scheduled
/// occurrence is late (TS `LATE_ROUTINE_RUN_MS`).
pub const LATE_ROUTINE_RUN_MS: i64 = 15 * 60_000;

/// The scheduled occurrence in `client_nonce` (TS
/// `routineTimerScheduledFor` in `routine-coalescing.ts`): the instant
/// after the `routine-timer:<id>:` prefix, if it parses as a date.
pub fn routine_timer_scheduled_for(routine_id: &str, client_nonce: Option<&str>) -> Option<i64> {
    let nonce = client_nonce?;
    let rest = nonce.strip_prefix(&format!("routine-timer:{routine_id}:"))?;
    let stamp: jiff::Timestamp = rest.parse().ok()?;
    Some(stamp.as_millisecond())
}

fn zone_offset_ms(timezone: &str, instant_ms: i64) -> i64 {
    // Mirrors the db layer's zone offset reading: the named zone at
    // the instant, its UTC fallback at the epoch when that fails.
    let offset_at = |ms: i64| -> i64 {
        let Ok(zone) = jiff::tz::TimeZone::get(timezone) else {
            return 0;
        };
        let Ok(stamp) = jiff::Timestamp::from_millisecond(ms) else {
            return 0;
        };
        i64::from(zone.to_offset(stamp).seconds()) * 1000
    };
    let primary = offset_at(instant_ms);
    if primary != 0 || instant_ms == 0 {
        // A genuine zero offset and the fallback agree at 0; only a
        // failed named-zone read at a nonzero instant falls through
        // to the epoch reading (also 0 for an unknown zone).
        return primary;
    }
    offset_at(0)
}

/// The occurrence a recurring timer run was due at when it started
/// materially late (TS `lateRoutineRunDueAt` in
/// `routine-lateness.ts`). `None` for on-time runs and for any run
/// that is not a recurring timer tick.
pub fn late_routine_run_due_at(
    routine_id: Option<&str>,
    client_nonce: Option<&str>,
    crons: &[&str],
    timezone: &str,
    now_ms: i64,
) -> Option<i64> {
    let routine_id = routine_id?;
    let scheduled_for = routine_timer_scheduled_for(routine_id, client_nonce)?;
    if now_ms - scheduled_for < LATE_ROUTINE_RUN_MS {
        return None;
    }
    let next_after = |from_ms: i64| -> i64 {
        let offset = |ms: i64| zone_offset_ms(timezone, ms);
        next_routine_run_date_across_with_offset(crons, scheduled_for, from_ms, &offset)
            .unwrap_or(i64::MAX)
    };
    // Occurrences only move forward, so binary search for the most
    // recent one due by `now`: the earliest instant whose next
    // occurrence is after `now`. The step count grows only with the
    // logarithm of the outage length.
    let mut latest = scheduled_for;
    if next_after(latest) <= now_ms {
        let mut after = now_ms;
        while after - latest > 1 {
            let middle = latest + (after - latest) / 2;
            if next_after(middle) <= now_ms {
                latest = middle;
            } else {
                after = middle;
            }
        }
        latest = after;
    }
    if now_ms - latest < LATE_ROUTINE_RUN_MS {
        return None;
    }
    Some(latest)
}

fn offset_label(total_seconds: i32) -> String {
    let sign = if total_seconds < 0 { '-' } else { '+' };
    let abs = total_seconds.unsigned_abs();
    format!("UTC{sign}{:02}:{:02}", abs / 3600, (abs % 3600) / 60)
}

/// TS `localDateTime` (`current-time.prompt.ts`): weekday, date and
/// clock in the zone with its UTC offset, or `None` for an unusable
/// zone name.
fn local_date_time(instant_ms: i64, timezone: &str) -> Option<String> {
    let zone = jiff::tz::TimeZone::get(timezone).ok()?;
    let stamp = jiff::Timestamp::from_millisecond(instant_ms).ok()?;
    let zoned = stamp.to_zoned_datetime(zone);
    let dt = zoned.datetime();
    let weekday = match zoned.weekday() {
        jiff::civil::Weekday::Monday => "Monday",
        jiff::civil::Weekday::Tuesday => "Tuesday",
        jiff::civil::Weekday::Wednesday => "Wednesday",
        jiff::civil::Weekday::Thursday => "Thursday",
        jiff::civil::Weekday::Friday => "Friday",
        jiff::civil::Weekday::Saturday => "Saturday",
        jiff::civil::Weekday::Sunday => "Sunday",
    };
    Some(format!(
        "{weekday}, {:04}-{:02}-{:02} {:02}:{:02} ({})",
        dt.year(),
        dt.month(),
        dt.day(),
        dt.hour(),
        dt.minute(),
        offset_label(zoned.offset().seconds()),
    ))
}

fn iso_seconds(instant_ms: i64) -> String {
    match jiff::Timestamp::from_millisecond(instant_ms) {
        Ok(stamp) => stamp
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%SZ")
            .to_string(),
        Err(_) => String::new(),
    }
}

/// Tells a run that started late when it was due and when it started,
/// in the routine's timezone (TS `lateRoutineRunInstruction`).
pub fn instruction(due_at_ms: i64, now_ms: i64, timezone: &str) -> String {
    let zoned = local_date_time(now_ms, timezone).is_some();
    let format = |instant_ms: i64| -> String {
        if zoned {
            match local_date_time(instant_ms, timezone) {
                Some(text) => format!("{text} ({timezone})"),
                None => format!("{} (UTC)", iso_seconds(instant_ms)),
            }
        } else {
            format!("{} (UTC)", iso_seconds(instant_ms))
        }
    };
    format!(
        "This scheduled run started late: it was due {} and started {}. Adapt anything that depends on the time of day to the actual time, skip steps that no longer make sense, and mention the delay when it matters to the user.",
        format(due_at_ms),
        format(now_ms)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-01-01T00:00:00Z in epoch milliseconds.
    const T0: i64 = 1_767_225_600_000;
    const MIN: i64 = 60_000;

    fn nonce(routine: &str, ms: i64) -> String {
        let stamp = jiff::Timestamp::from_millisecond(ms).unwrap();
        let iso = stamp
            .to_zoned_datetime(jiff::tz::TimeZone::UTC)
            .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        format!("routine-timer:{routine}:{iso}")
    }

    #[test]
    fn on_time_and_non_timer_runs_are_not_late() {
        let now = T0 + 14 * MIN + 59_000;
        assert_eq!(
            late_routine_run_due_at(
                Some("r1"),
                Some(&nonce("r1", T0)),
                &["*/10 * * * *"],
                "UTC",
                now,
            ),
            None
        );
        assert_eq!(
            late_routine_run_due_at(Some("r1"), Some("manual-1"), &["*/10 * * * *"], "UTC", now),
            None
        );
        assert_eq!(
            late_routine_run_due_at(None, Some(&nonce("r1", T0)), &["*/10 * * * *"], "UTC", now),
            None
        );
    }

    #[test]
    fn fifteen_minutes_late_is_late() {
        let now = T0 + 15 * MIN;
        assert_eq!(
            late_routine_run_due_at(
                Some("r1"),
                Some(&nonce("r1", T0)),
                &["0 * * * *"],
                "UTC",
                now,
            ),
            Some(T0)
        );
    }

    #[test]
    fn due_is_the_most_recent_occurrence_not_the_scheduled_one() {
        // Hourly routine due at T0, started at T0+76m: the most
        // recent occurrence (T0+60m) is only 16m past due.
        let now = T0 + 76 * MIN;
        assert_eq!(
            late_routine_run_due_at(
                Some("r1"),
                Some(&nonce("r1", T0)),
                &["0 * * * *"],
                "UTC",
                now,
            ),
            Some(T0 + 60 * MIN)
        );
        // Started 14m after the T0+60m occurrence: not late.
        assert_eq!(
            late_routine_run_due_at(
                Some("r1"),
                Some(&nonce("r1", T0)),
                &["0 * * * *"],
                "UTC",
                T0 + 74 * MIN,
            ),
            None
        );
    }

    #[test]
    fn a_year_of_every_minute_ticks_stays_fast() {
        let year_ms = 365 * 24 * 60 * MIN;
        let now = T0 + year_ms + 8 * MIN + 30_000;
        let started = std::time::Instant::now();
        let due = late_routine_run_due_at(
            Some("r1"),
            Some(&nonce("r1", T0)),
            &["* * * * *"],
            "UTC",
            now,
        );
        assert!(started.elapsed().as_millis() < 100, "L1 search budget");
        // The latest occurrence is the current minute, under the
        // threshold, so the run is not late.
        assert_eq!(due, None);
    }

    #[test]
    fn instruction_uses_the_routine_zone() {
        let text = instruction(T0, T0 + 20 * MIN, "Europe/Paris");
        assert_eq!(
            text,
            "This scheduled run started late: it was due Thursday, 2026-01-01 01:00 (UTC+01:00) (Europe/Paris) and started Thursday, 2026-01-01 01:20 (UTC+01:00) (Europe/Paris). Adapt anything that depends on the time of day to the actual time, skip steps that no longer make sense, and mention the delay when it matters to the user."
        );
    }

    #[test]
    fn instruction_falls_back_to_utc_for_an_unknown_zone() {
        let text = instruction(T0, T0 + 20 * MIN, "Not/AZone");
        assert!(
            text.contains(
                "it was due 2026-01-01T00:00:00Z (UTC) and started 2026-01-01T00:20:00Z (UTC)."
            ),
            "{text}"
        );
    }

    #[test]
    fn timer_scheduled_for_parses_the_nonce_suffix() {
        assert_eq!(
            routine_timer_scheduled_for("r1", Some(&nonce("r1", T0))),
            Some(T0)
        );
        assert_eq!(
            routine_timer_scheduled_for("r1", Some("routine-timer:r2:x")),
            None
        );
        assert_eq!(routine_timer_scheduled_for("r1", None), None);
    }
}
