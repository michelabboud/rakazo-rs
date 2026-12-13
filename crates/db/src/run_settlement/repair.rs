//! Bounded reconciliation of runs that finished before dual writes shipped.

use rakazo_core::runs::run_state::{
    ACTIVE_RUN_STATUSES, TERMINAL_RUN_STATUSES, is_active, is_terminal, status_name,
};
use sqlx::{PgConnection, PgPool};

use super::{
    LockedRun, clock, lock_canonical, lock_mirror, lock_thread, relation_exists, utc_writes,
    wire_names, write_task,
};
use crate::public_tasks::TASK_FAILURE_MESSAGE;

const REPAIR_BATCH_SIZE: i64 = 100;

/// Repair one batch at worker startup and on each reconciliation tick.
pub async fn repair_terminal_runs(pool: &PgPool) -> Result<usize, sqlx::Error> {
    repair_batch(pool, REPAIR_BATCH_SIZE).await
}

async fn repair_batch(pool: &PgPool, limit: i64) -> Result<usize, sqlx::Error> {
    let mut conn = pool.acquire().await?;
    if !relation_exists(&mut conn, "runs").await? {
        return Ok(0);
    }
    let candidates: Vec<(String, i64)> = sqlx::query_as(
        r#"SELECT w.run_id, w.fence
           FROM runs r JOIN public.rakazo_runs w ON w.run_id = r.id
             AND w.thread_id = r."threadId" AND w.bot_id = r."botId"
             AND (w.space_id IS NULL OR w.space_id = r."spaceId")
             AND (w.user_id IS NULL OR w.user_id = r."userId")
             AND (w.task_id IS NULL OR w.task_id = r."taskId")
           WHERE r.status = ANY($1) AND w.status = ANY($2)
           ORDER BY r."updatedAt", r.id LIMIT $3"#,
    )
    .bind(wire_names(ACTIVE_RUN_STATUSES))
    .bind(wire_names(TERMINAL_RUN_STATUSES))
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    drop(conn);

    let mut repaired = 0;
    for (run_id, fence) in candidates {
        let mut tx = pool.begin().await?;
        // Canonical runs have a thread. Skip busy conversations until the next tick.
        if lock_thread(&mut tx, &run_id, true).await?.is_none() {
            continue;
        }
        let Some(mirror) = lock_mirror(&mut tx, &run_id, Some(fence), true).await? else {
            continue;
        };
        let canonical = lock_canonical(&mut tx, &mirror, true).await?;
        let run = LockedRun { mirror, canonical };
        if repair_locked(&mut tx, &run).await? {
            repaired += 1;
        }
        tx.commit().await?;
    }
    Ok(repaired)
}

/// Called also by a stop request that finds an older worker already finished.
pub(super) async fn repair_locked(
    conn: &mut PgConnection,
    run: &LockedRun,
) -> Result<bool, sqlx::Error> {
    let to = run.status()?;
    if !is_terminal(to) || !run.canonical.as_ref().is_some_and(|r| is_active(r.status)) {
        return Ok(false);
    }
    utc_writes(conn).await?;
    let now = clock(conn).await?;
    sqlx::query(
        r#"UPDATE runs SET status = $2, "completedAt" = $3, "updatedAt" = $4,
                  "leaseOwner" = NULL, "leaseExpiresAt" = NULL,
                  error = CASE WHEN $2 = 'failed' THEN COALESCE(error, $5)
                               WHEN $2 = 'completed' THEN NULL ELSE error END
           WHERE id = $1"#,
    )
    .bind(&run.mirror.run_id)
    .bind(status_name(to))
    .bind(run.mirror.updated_at)
    .bind(now)
    .bind(TASK_FAILURE_MESSAGE)
    .execute(&mut *conn)
    .await?;
    write_task(conn, &run.mirror.run_id, to, now, true).await?;
    Ok(true)
}
