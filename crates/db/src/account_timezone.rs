//! The account time-zone change (ACC-3): one system transaction
//! saves the zone (with the rest of the preference patch), locks
//! the user's routines in the old zone, retimes them in the new
//! zone, and reports the spaces to signal and the routines to wake.
//! TS source: packages/adapters/src/tools/schedule-tools.ts
//! (`changeUserTimezone`), packages/adapters/src/routines/
//! routine-end.ts (`routineEndInZone` via core).

use sqlx::{PgPool, Row};

use rakazo_core::routines::timezone_move::{MovedRoutine, end_in_zone, next_run_after_zone_move};

use crate::{
    account_preferences::{LabsChange, PreferencePatch, apply_patch},
    error::Result,
    pg_row::column,
    pg_timestamp::{from_epoch_millis, optional_utc_timestamp},
    routines::zone_offset_ms,
    system_tx::{Isolation, begin as system_begin},
};

/// What a committed zone move asks the caller to announce (Z10).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ZoneMove {
    /// Spaces with a moved routine, for the `routines` signal.
    pub space_ids: Vec<String>,
    /// `(routine id, next run ms)` wake-ups to enqueue.
    pub wake: Vec<(String, i64)>,
}

struct RoutineRow {
    id: String,
    space_id: String,
    crons: Vec<String>,
    next_run_at_ms: Option<i64>,
    active: bool,
    watch: bool,
    ends_at_ms: Option<i64>,
}

/// Save the zone (with `other` and the labs change, or not at all —
/// P2) and move the routines that took the old account zone (Z1-Z9).
/// Clearing the zone or setting it first moves nothing (Z2).
pub async fn change_timezone(
    pool: &PgPool,
    user_id: &str,
    timezone: Option<&str>,
    other: &PreferencePatch,
    labs_change: &LabsChange,
    now_ms: i64,
) -> Result<ZoneMove> {
    let mut tx = system_begin(
        pool,
        "move the user's routines in all their spaces",
        Isolation::ReadCommitted,
    )
    .await?;
    let locked = sqlx::query(r#"SELECT timezone, labs FROM "user" WHERE id = $1 FOR UPDATE"#)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(locked) = locked else {
        return Ok(ZoneMove::default());
    };
    let old_zone: Option<String> = column(&locked, "timezone")?;
    let current_labs: Vec<String> =
        column::<Option<Vec<String>>>(&locked, "labs")?.unwrap_or_default();
    let next_labs = labs_change.apply(&current_labs);
    if old_zone.as_deref() == timezone && other.is_empty() && next_labs.is_none() {
        return Ok(ZoneMove::default());
    }
    // The zone (and labs) ride the same UPDATE as the other fields.
    sqlx::query(r#"UPDATE "user" SET timezone = $2, "updatedAt" = now() WHERE id = $1"#)
        .bind(user_id)
        .bind(timezone)
        .execute(&mut *tx)
        .await?;
    apply_patch(&mut tx, user_id, other, next_labs.as_deref()).await?;

    let (Some(old_zone), Some(new_zone)) = (old_zone.as_deref(), timezone) else {
        tx.commit().await?;
        return Ok(ZoneMove::default());
    };
    if old_zone == new_zone {
        tx.commit().await?;
        return Ok(ZoneMove::default());
    }

    // Lock the rows about to move, then read them again by id (Z3).
    let locked_ids: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM routines WHERE "userId" = $1 AND timezone = $2
           ORDER BY id FOR UPDATE"#,
    )
    .bind(user_id)
    .bind(old_zone)
    .fetch_all(&mut *tx)
    .await?;
    let routines: Vec<RoutineRow> = if locked_ids.is_empty() {
        Vec::new()
    } else {
        let rows = sqlx::query(
            r#"SELECT id, "spaceId", crons, "nextRunAt", active, watch, "endsAt"
               FROM routines
               WHERE id = ANY($1) AND "userId" = $2 AND timezone = $3
               ORDER BY id"#,
        )
        .bind(&locked_ids)
        .bind(user_id)
        .bind(old_zone)
        .fetch_all(&mut *tx)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            out.push(RoutineRow {
                id: column(row, "id")?,
                space_id: column(row, "spaceId")?,
                crons: column::<Option<Vec<String>>>(row, "crons")?.unwrap_or_default(),
                next_run_at_ms: optional_utc_timestamp(row, "nextRunAt")?
                    .map(|dt| dt.timestamp_millis()),
                active: row.try_get("active").unwrap_or(false),
                watch: column::<Option<serde_json::Value>>(row, "watch")?.is_some(),
                ends_at_ms: optional_utc_timestamp(row, "endsAt")?.map(|dt| dt.timestamp_millis()),
            });
        }
        out
    };

    let old_zone_string = old_zone.to_owned();
    let from_offset = |ms: i64| zone_offset_ms(&old_zone_string, ms);
    let to_offset = |ms: i64| zone_offset_ms(new_zone, ms);
    let mut space_ids: Vec<String> = Vec::new();
    let mut wake: Vec<(String, i64)> = Vec::new();
    // Rows whose instants do not change move their zone label in one
    // statement at the end (Z9); the rest are fenced one by one.
    let mut relabeled: Vec<String> = Vec::new();
    for routine in &routines {
        if !space_ids.contains(&routine.space_id) {
            space_ids.push(routine.space_id.clone());
        }
        let cron_refs: Vec<&str> = routine.crons.iter().map(String::as_str).collect();
        let moved = MovedRoutine {
            crons: &cron_refs,
            next_run_at_ms: routine.next_run_at_ms,
            active: routine.active,
            watch: routine.watch,
            ends_at_ms: routine.ends_at_ms,
        };
        let next = next_run_after_zone_move(&moved, &from_offset, &to_offset, now_ms);
        let ends = end_in_zone(routine.ends_at_ms, &from_offset, &to_offset);
        if next == routine.next_run_at_ms && ends == routine.ends_at_ms {
            relabeled.push(routine.id.clone());
            continue;
        }
        // The zone and the timing it was computed from are part of
        // the write, so a change that slipped through keeps its
        // advance and the routine its old zone (Z9).
        let done = sqlx::query(
            r#"UPDATE routines
               SET timezone = $2, "nextRunAt" = $3, "endsAt" = $4
               WHERE id = $1 AND "userId" = $5 AND timezone = $6
                 AND "nextRunAt" IS NOT DISTINCT FROM $7"#,
        )
        .bind(&routine.id)
        .bind(new_zone)
        .bind(next.map(from_epoch_millis).transpose()?)
        .bind(ends.map(from_epoch_millis).transpose()?)
        .bind(user_id)
        .bind(old_zone)
        .bind(routine.next_run_at_ms.map(from_epoch_millis).transpose()?)
        .execute(&mut *tx)
        .await?;
        if done.rows_affected() == 1 && routine.active && let Some(next_ms) = next {
            wake.push((routine.id.clone(), next_ms));
        }
    }
    if !relabeled.is_empty() {
        sqlx::query(
            r#"UPDATE routines SET timezone = $2
               WHERE id = ANY($1) AND "userId" = $3 AND timezone = $4"#,
        )
        .bind(&relabeled)
        .bind(new_zone)
        .bind(user_id)
        .bind(old_zone)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(ZoneMove { space_ids, wake })
}
