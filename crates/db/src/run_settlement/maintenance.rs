//! Shared locking and mismatch handling for the sweep and historical repair.

use rakazo_core::runs::run_state::{RunStatus, is_active};
use sqlx::PgConnection;

use super::{
    LockedRun, RUN_CONTINUE_TASK, clock, failure_event, lock_mirror, lock_thread,
    read_locked_canonical, relation_exists, require_settlement_visibility, write_mirror,
};
use crate::{public_tasks::TASK_FAILURE_MESSAGE, queue::LEASE_SECS};

pub enum MaintenanceRun {
    Skipped,
    Matched(LockedRun),
    Mismatched(LockedRun, &'static str),
}

pub fn maintenance_lock_busy(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| code == "55P03")
}

/// Check the pair before making any canonical writes. The caller logs a
/// mismatch after committing its copy-only failure.
pub async fn lock_run_for_maintenance(
    conn: &mut PgConnection,
    run_id: &str,
    fence: i64,
) -> Result<MaintenanceRun, sqlx::Error> {
    let thread = lock_thread(conn, run_id, true).await?;
    let Some(mirror) = lock_mirror(conn, run_id, Some(fence), true).await? else {
        return Ok(MaintenanceRun::Skipped);
    };
    if mirror.settlement_mismatch {
        return Ok(MaintenanceRun::Skipped);
    }
    if thread.is_none()
        && relation_exists(conn, "threads").await?
        && sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT FROM threads WHERE id = $1
                   AND ($2::text IS NULL OR "spaceId" = $2))"#,
        )
        .bind(&mirror.thread_id)
        .bind(&mirror.space_id)
        .fetch_one(&mut *conn)
        .await?
    {
        return Ok(MaintenanceRun::Skipped);
    }

    let canonical = read_locked_canonical(conn, &mirror, true).await?;
    if canonical.is_none() && mirror.has_canonical_schema {
        require_settlement_visibility(conn, &["runs"]).await?;
    }
    let run = LockedRun { mirror, canonical };
    let reason = if let Some(canonical) = &run.canonical {
        if !canonical.same_scope {
            Some("run_scope_mismatch")
        } else if !lock_matching_task(conn, run_id).await? {
            require_settlement_visibility(conn, &["tasks"]).await?;
            Some("run_task_mismatch")
        } else {
            None
        }
    } else if run.mirror.canonical_lease_fence.is_some() {
        Some("canonical_run_missing")
    } else {
        None
    };
    let Some(reason) = reason else {
        return Ok(MaintenanceRun::Matched(run));
    };
    if run.canonical_lease_live(conn).await? {
        return Ok(MaintenanceRun::Skipped);
    }

    Ok(MaintenanceRun::Mismatched(run, reason))
}

async fn lock_matching_task(conn: &mut PgConnection, run_id: &str) -> Result<bool, sqlx::Error> {
    Ok(sqlx::query_scalar::<_, String>(
        r#"SELECT t.id FROM tasks t JOIN runs r ON t.id = r."taskId"
           WHERE r.id = $1 AND t."spaceId" = r."spaceId" AND t."botId" = r."botId"
             AND t."threadId" = r."threadId" FOR NO KEY UPDATE OF t NOWAIT"#,
    )
    .bind(run_id)
    .fetch_optional(conn)
    .await?
    .is_some())
}

impl LockedRun {
    pub async fn mark_mismatched(self, conn: &mut PgConnection) -> Result<(), sqlx::Error> {
        let event =
            (self.status()? != RunStatus::Failed).then(|| failure_event(TASK_FAILURE_MESSAGE));
        let now = clock(conn).await?;
        write_mirror(conn, &self.mirror, RunStatus::Failed, now, event, None).await?;
        sqlx::query("UPDATE public.rakazo_runs SET settlement_mismatch = true WHERE run_id = $1")
            .bind(&self.mirror.run_id)
            .execute(conn)
            .await?;
        Ok(())
    }

    async fn canonical_lease_live(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(run) = &self.canonical else {
            return Ok(false);
        };
        if !is_active(run.status) {
            return Ok(false);
        }
        Ok(match run.expires_at {
            Some(expiry) => expiry > clock(conn).await?,
            None => matches!(run.status, RunStatus::Leased | RunStatus::Running),
        })
    }

    pub async fn can_settle_abandoned(&self, conn: &mut PgConnection) -> Result<bool, sqlx::Error> {
        let Some(canonical) = &self.canonical else {
            return Ok(self.mirror.canonical_lease_fence.is_none());
        };
        if !is_active(canonical.status) || self.canonical_lease_live(conn).await? {
            return Ok(false);
        }
        // Old copies can precede the first canonical claim. TypeScript recovers
        // every later generation unless the copy can prove it was ours.
        let never_claimed = self.mirror.canonical_lease_fence.is_none()
            && canonical.fence == 0
            && canonical.owner.is_none();
        Ok(never_claimed || self.matches_worker_lease(conn).await?)
    }
}

pub(super) async fn has_live_delivery(
    conn: &mut PgConnection,
    run_id: &str,
) -> Result<bool, sqlx::Error> {
    if !relation_exists(conn, "public.rakazo_jobs").await? {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT FROM public.rakazo_jobs
         WHERE task = $1 AND payload->'runId' = to_jsonb($2::text)
           AND locked_at > clock_timestamp() - make_interval(secs => $3::bigint))",
    )
    .bind(RUN_CONTINUE_TASK)
    .bind(run_id)
    .bind(LEASE_SECS)
    .fetch_one(conn)
    .await
}
