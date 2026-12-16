//! Moving a routine's schedule when the account time zone changes
//! (ACC-3): an active repeating routine keeps its local time in the
//! new zone; anything else keeps its pending instant. Pure; zone
//! offsets arrive as closures like the neighbouring schedule fns.
//! TS sources: packages/adapters/src/tools/schedule-tools.ts
//! (`nextRunAtAfterTimezoneMove`, `carriedRunAtForTimezone`),
//! packages/adapters/src/routines/routine-end.ts
//! (`routineEndInZone`, `routineEnded`).

use crate::primitives::time::{ZoneOffsetFn, instant_of_wall_time, wall_time};
use crate::routines::schedule::{
    CronUnit, is_one_shot_routine_crons, next_cron_date_across_with_offset,
    next_cron_date_with_offset, uneven_interval,
};

/// The routine fields a zone move reads.
pub struct MovedRoutine<'a> {
    pub crons: &'a [&'a str],
    pub next_run_at_ms: Option<i64>,
    pub active: bool,
    /// A watch routine (`watch != null` in TS).
    pub watch: bool,
    pub ends_at_ms: Option<i64>,
}

/// TS `routineEnded`: ended, active, nothing pending, and repeating.
fn routine_ended(routine: &MovedRoutine<'_>) -> bool {
    routine.ends_at_ms.is_some()
        && routine.active
        && routine.next_run_at_ms.is_none()
        && (routine.watch
            || (!routine.crons.is_empty() && !is_one_shot_routine_crons(routine.crons)))
}

/// TS `nextRunAtAfterTimezoneMove`: the next run after the routine's
/// zone moves from the zone `from_offset` reads to the zone
/// `to_offset` reads. `None` only when nothing was due and no cron
/// gives a next time (callers then keep the stored value).
pub fn next_run_after_zone_move(
    routine: &MovedRoutine<'_>,
    from_offset: ZoneOffsetFn<'_>,
    to_offset: ZoneOffsetFn<'_>,
    now_ms: i64,
) -> Option<i64> {
    if !routine.active
        || routine_ended(routine)
        || routine.watch
        || is_one_shot_routine_crons(routine.crons)
        || routine.crons.is_empty()
    {
        return routine.next_run_at_ms;
    }
    let due = routine.next_run_at_ms;
    if routine.crons.len() == 1 {
        let cron = routine.crons[0];
        if let Some(due_ms) = due.filter(|due| *due > now_ms) {
            // TS `carriedRunAtForTimezone`.
            let local = instant_of_wall_time(wall_time(due_ms, from_offset), to_offset);
            let step = uneven_interval(cron);
            if step.as_ref().is_some_and(|preset| preset.unit != CronUnit::Days) {
                return Some(due_ms);
            }
            if step.is_some() || local <= due_ms {
                if local > now_ms {
                    return Some(local);
                }
            } else {
                // The carried local time is past the due instant:
                // the first match at or after the due time, in the
                // new zone (TS resolveScheduleTiming with startAt).
                return next_cron_date_with_offset(cron, due_ms - 1, to_offset)
                    .ok()
                    .or(routine.next_run_at_ms);
            }
        }
        // Nothing carried: the next match from now (TS
        // resolveScheduleTiming with no startAt).
        return next_cron_date_with_offset(cron, now_ms, to_offset)
            .ok()
            .or(routine.next_run_at_ms);
    }
    // Several crons keep plain cron matches (their interval anchors
    // are unknown), so the pending occurrence's local time is
    // carried the same way (TS multi-cron branch).
    if let Some(due_ms) = due.filter(|due| *due > now_ms) {
        let local = instant_of_wall_time(wall_time(due_ms, from_offset), to_offset);
        if local <= due_ms {
            if local > now_ms {
                return Some(local);
            }
            return next_cron_date_across_with_offset(routine.crons, now_ms, to_offset)
                .or(routine.next_run_at_ms);
        }
        return next_cron_date_across_with_offset(routine.crons, due_ms - 1, to_offset)
            .or(routine.next_run_at_ms);
    }
    next_cron_date_across_with_offset(routine.crons, now_ms, to_offset).or(routine.next_run_at_ms)
}

/// TS `routineEndInZone`: the same wall-clock time in the new zone,
/// milliseconds kept (TS `wallClock` reads to the second, then the
/// end's milliseconds go back on).
pub fn end_in_zone(
    ends_at_ms: Option<i64>,
    from_offset: ZoneOffsetFn<'_>,
    to_offset: ZoneOffsetFn<'_>,
) -> Option<i64> {
    let ends = ends_at_ms?;
    let wall = wall_time(ends, from_offset);
    let wall_seconds = wall - wall.rem_euclid(1000);
    Some(instant_of_wall_time(wall_seconds, to_offset) + ends.rem_euclid(1000))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixed-offset zones for the hand-computed cases: Berlin +1h,
    // New York -5h, Tokyo +9h (all whole hours, no DST).
    fn berlin(_: i64) -> i64 {
        3_600_000
    }
    fn new_york(_: i64) -> i64 {
        -18_000_000
    }
    fn tokyo(_: i64) -> i64 {
        32_400_000
    }

    const HOUR: i64 = 3_600_000;
    const DAY: i64 = 86_400_000;
    // 2026-01-05T08:00:00Z — 09:00 in Berlin (CET).
    const DUE_BERLIN_9: i64 = 1_767_600_000_000;
    const NOW: i64 = DUE_BERLIN_9 - 2 * DAY;

    fn routine<'a>(crons: &'a [&'a str], next: Option<i64>) -> MovedRoutine<'a> {
        MovedRoutine {
            crons,
            next_run_at_ms: next,
            active: true,
            watch: false,
            ends_at_ms: None,
        }
    }

    #[test]
    fn end_in_zone_keeps_wall_clock_and_milliseconds() {
        // 23:59:59.999 Berlin wall clock moves to the same wall
        // clock in New York: +6h on the instant, .999 kept.
        let ends = DUE_BERLIN_9 + 14 * HOUR + 59 * 60_000 + 59_000 + 999;
        assert_eq!(
            end_in_zone(Some(ends), &berlin, &new_york),
            Some(ends + 6 * HOUR)
        );
        assert_eq!(end_in_zone(None, &berlin, &new_york), None);
    }

    #[test]
    fn keepers_keep_their_instant() {
        let due = Some(DUE_BERLIN_9);
        // Inactive.
        let mut inactive = routine(&["0 9 * * *"], due);
        inactive.active = false;
        assert_eq!(
            next_run_after_zone_move(&inactive, &berlin, &new_york, NOW),
            due
        );
        // Watch.
        let mut watch = routine(&["0 9 * * *"], due);
        watch.watch = true;
        assert_eq!(next_run_after_zone_move(&watch, &berlin, &new_york, NOW), due);
        // One-shot.
        assert_eq!(
            next_run_after_zone_move(&routine(&["@once"], due), &berlin, &new_york, NOW),
            due
        );
        // No crons.
        assert_eq!(
            next_run_after_zone_move(&routine(&[], due), &berlin, &new_york, NOW),
            due
        );
        // Ended: endsAt set, active, nothing pending, repeating.
        let mut ended = routine(&["0 9 * * *"], None);
        ended.ends_at_ms = Some(DUE_BERLIN_9 - DAY);
        assert_eq!(
            next_run_after_zone_move(&ended, &berlin, &new_york, NOW),
            None
        );
    }

    #[test]
    fn daily_carries_the_wall_clock_west() {
        // 09:00 Berlin → 09:00 New York is 6h later in absolute time,
        // past the due instant, so the first 9:00 New York at or
        // after the due time (that same morning there) wins.
        let next = next_run_after_zone_move(
            &routine(&["0 9 * * *"], Some(DUE_BERLIN_9)),
            &berlin,
            &new_york,
            NOW,
        );
        assert_eq!(next, Some(DUE_BERLIN_9 + 6 * HOUR));
    }

    #[test]
    fn daily_carries_the_wall_clock_east() {
        // 09:00 Berlin → 09:00 Tokyo is 8h earlier in absolute time
        // but still ahead of now: carried (local <= due).
        let next = next_run_after_zone_move(
            &routine(&["0 9 * * *"], Some(DUE_BERLIN_9)),
            &berlin,
            &tokyo,
            NOW,
        );
        assert_eq!(next, Some(DUE_BERLIN_9 - 8 * HOUR));
    }

    #[test]
    fn uneven_minutes_keep_the_instant() {
        // `*/7` minutes is an uneven interval: the instant is kept.
        let next = next_run_after_zone_move(
            &routine(&["*/7 * * * *"], Some(DUE_BERLIN_9)),
            &berlin,
            &new_york,
            NOW,
        );
        assert_eq!(next, Some(DUE_BERLIN_9));
    }

    #[test]
    fn several_crons_carry_or_search() {
        // 45 * * * * + 0 9 * * 1: due is the 09:00 Berlin occurrence
        // (2026-01-05 is a Monday). West: the carried 09:00 New York
        // is past due, so the next match from due-1ms in New York —
        // the next :45 there, 03:45 EST = 45 minutes after due.
        let next = next_run_after_zone_move(
            &routine(&["45 * * * *", "0 9 * * 1"], Some(DUE_BERLIN_9)),
            &berlin,
            &new_york,
            NOW,
        );
        assert_eq!(next, Some(DUE_BERLIN_9 + 45 * 60_000));
    }

    #[test]
    fn past_due_searches_from_now() {
        // Due already passed: the next 9:00 New York from now.
        // NOW is 2026-01-03T08:00Z (03:00 New York); the next 09:00
        // there is 14:00Z the same day, six hours later.
        let next = next_run_after_zone_move(
            &routine(&["0 9 * * *"], Some(NOW - HOUR)),
            &berlin,
            &new_york,
            NOW,
        );
        assert_eq!(next, Some(NOW + 6 * HOUR));
    }

    #[test]
    fn clock_change_gap_runs_at_gap_end() {
        // Zone X springs forward at 2026-03-29T01:00Z: +1h before,
        // +2h from then on. A 02:30 wall clock on that day does not
        // exist; the run lands at the end of the gap (03:00 wall).
        // The switch instant: 2026-03-29T01:00:00Z, which is
        // DUE_BERLIN_9 (Jan 5 08:00Z) plus 83 days minus 7 hours.
        const SWITCH: i64 = DUE_BERLIN_9 + 83 * DAY - 7 * HOUR;
        fn spring(instant: i64) -> i64 {
            if instant < SWITCH {
                3_600_000
            } else {
                7_200_000
            }
        }
        // Due: 02:30 wall clock in the +1h zone = 01:30Z.
        let due = SWITCH + 30 * 60_000;
        let next = next_run_after_zone_move(
            &routine(&["30 2 * * *"], Some(due)),
            &berlin,
            &spring,
            due - DAY,
        );
        // 02:30 wall does not exist in the spring zone; the carried
        // local time is the end of the gap, 03:00 wall = 01:00Z.
        assert_eq!(next, Some(SWITCH));
    }
}
