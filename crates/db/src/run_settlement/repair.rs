//! Bounded reconciliation of runs that finished outside paired settlement.

use chrono::{DateTime, Utc};
use rakazo_core::runs::run_state::{
    ACTIVE_RUN_STATUSES, RunStatus, TERMINAL_RUN_STATUSES, is_active, is_terminal, status_name,
};
use sqlx::{PgConnection, PgPool};

use super::maintenance::{
    MaintenanceRun, has_live_delivery, lock_run_for_maintenance, maintenance_lock_busy,
};
use super::{
    LockedRun, clock, finish_attempt, relation_exists, require_settlement_visibility, utc_writes,
    wire_names, write_task,
};
use crate::public_tasks::TASK_FAILURE_MESSAGE;

const REPAIR_BATCH_SIZE: i64 = 100;

/// Repair one batch. Keep the cursor between ticks so busy and faulty rows
/// at the front of the scan cannot indefinitely hide later work.
pub async fn repair_terminal_runs(
    pool: &PgPool,
    cursor: &mut Option<(DateTime<Utc>, String)>,
    safe_failure: fn(&str) -> &str,
) -> Result<usize, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    if !relation_exists(&mut conn, "runs").await? {
        return Ok(0);
    }
    require_settlement_visibility(&mut conn, &["runs", "tasks", "attempts"]).await?;
    let candidates: Vec<(String, i64, DateTime<Utc>)> = sqlx::query_as(
        r#"SELECT w.run_id, w.fence, w.updated_at
           FROM runs r JOIN public.rakazo_runs w ON w.run_id = r.id
           WHERE NOT w.settlement_mismatch
             AND ((r.status = ANY($1) AND w.status = ANY($2))
               OR (r.status = ANY($2) AND w.status = ANY($1)))
             AND ($3::timestamptz IS NULL OR (w.updated_at, w.run_id) > ($3, $4))
           ORDER BY w.updated_at, w.run_id LIMIT $5"#,
    )
    .bind(wire_names(ACTIVE_RUN_STATUSES))
    .bind(wire_names(TERMINAL_RUN_STATUSES))
    .bind(cursor.as_ref().map(|(at, _)| *at))
    .bind(cursor.as_ref().map(|(_, id)| id))
    .bind(REPAIR_BATCH_SIZE)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);
    *cursor = candidates
        .last()
        .filter(|_| candidates.len() as i64 == REPAIR_BATCH_SIZE)
        .map(|(id, _, at)| (*at, id.clone()));

    let mut repaired = 0;
    for (run_id, fence, _) in candidates {
        match repair_one(pool, &run_id, fence, safe_failure).await {
            Ok(changed) => repaired += usize::from(changed),
            Err(error) if maintenance_lock_busy(&error) => {}
            Err(_) => tracing::warn!(
                run_id,
                reason = "repair_storage_error",
                "could not repair run"
            ),
        }
    }
    Ok(repaired)
}

async fn repair_one(
    pool: &PgPool,
    run_id: &str,
    fence: i64,
    safe_failure: fn(&str) -> &str,
) -> Result<bool, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = async {
        match lock_run_for_maintenance(&mut tx, run_id, fence).await? {
            MaintenanceRun::Skipped => Ok((false, None)),
            MaintenanceRun::Mismatched(run, reason) => {
                if is_active(run.status()?) && has_live_delivery(&mut tx, run_id).await? {
                    return Ok((false, None));
                }
                run.mark_mismatched(&mut tx).await?;
                Ok((true, Some(reason)))
            }
            MaintenanceRun::Matched(run) => {
                Ok((repair_pair(&mut tx, &run, safe_failure).await?, None))
            }
        }
    }
    .await;

    match result {
        Ok((changed, reason)) => {
            tx.commit().await?;
            if let Some(reason) = reason {
                tracing::warn!(run_id, reason, "mismatched run copy marked failed");
            }
            Ok(changed)
        }
        Err(error) => {
            tx.rollback().await?;
            Err(error)
        }
    }
}

async fn repair_pair(
    conn: &mut PgConnection,
    run: &LockedRun,
    safe_failure: fn(&str) -> &str,
) -> Result<bool, sqlx::Error> {
    let to = run.status()?;
    if is_active(to) && !has_live_delivery(conn, &run.mirror.run_id).await? {
        return run.follow_canonical_result(conn).await;
    }
    if !is_terminal(to) || !run.has_canonical() || !run.can_settle_abandoned(conn).await? {
        return Ok(false);
    }

    let recorded: Option<String> = if to == RunStatus::Failed {
        sqlx::query_scalar(
            "SELECT e.event->'payload'->>'message' FROM public.rakazo_runs w,
                    jsonb_array_elements(w.events) WITH ORDINALITY AS e(event, ord)
             WHERE w.run_id = $1 AND e.event->>'kind' = 'error' ORDER BY e.ord DESC LIMIT 1",
        )
        .bind(&run.mirror.run_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten()
    } else {
        None
    };
    let failure = recorded
        .as_deref()
        .map_or(TASK_FAILURE_MESSAGE, safe_failure);
    write_historical_result(conn, run, to, Some(failure)).await?;
    Ok(true)
}

/// An explicit stop may discover that this generation already finished.
pub(super) async fn repair_locked(
    conn: &mut PgConnection,
    run: &LockedRun,
) -> Result<bool, sqlx::Error> {
    let to = run.status()?;
    if !is_terminal(to) || !run.has_canonical() || !run.can_settle_abandoned(conn).await? {
        return Ok(false);
    }
    write_historical_result(conn, run, to, None).await?;
    Ok(true)
}

async fn write_historical_result(
    conn: &mut PgConnection,
    run: &LockedRun,
    to: RunStatus,
    failure: Option<&str>,
) -> Result<(), sqlx::Error> {
    utc_writes(conn).await?;
    let now = clock(conn).await?;
    let finished_at = run.mirror.updated_at;
    sqlx::query(
        r#"UPDATE runs SET status = $2, "completedAt" = $3, "updatedAt" = $4,
                  "leaseOwner" = NULL, "leaseExpiresAt" = NULL,
                  error = CASE WHEN $2 = 'failed' THEN COALESCE($5, error, $6)
                               WHEN $2 = 'completed' THEN NULL ELSE error END
           WHERE id = $1"#,
    )
    .bind(&run.mirror.run_id)
    .bind(status_name(to))
    .bind(finished_at)
    .bind(now)
    .bind(failure)
    .bind(TASK_FAILURE_MESSAGE)
    .execute(&mut *conn)
    .await?;
    if let Some(fence) = run.mirror.canonical_lease_fence {
        finish_attempt(
            conn,
            &run.mirror.run_id,
            Some(fence),
            status_name(to),
            (to == RunStatus::Failed).then_some(failure.unwrap_or(TASK_FAILURE_MESSAGE)),
            finished_at,
        )
        .await?;
    }
    write_task(conn, &run.mirror.run_id, to, now, true).await?;
    Ok(())
}
