//! Saving the run's computer at the end (TOOL-43):
//! the dirty flush (T43-15), the shared computer's
//! checkpoint claim and rate limit (T43-16), and a
//! failed save that logs and goes on (T43-17). TS:
//! `createRunWorkspaceCheckpoint` in `run-lifecycle.ts`
//! and `checkpointRunComputerWorkspace` in
//! `computer-workspace.ts`:

use std::sync::Arc;
use std::sync::atomic::Ordering;

use chrono::Utc;
use rakazo_computers::leases::ExecutionLease;
use rakazo_computers::save::SaveError as WorkspaceSaveError;
use rakazo_computers::start::{ComputerDeps, StartContext};
use rakazo_db::computer_rows::ComputerRow;
use rakazo_db::leases::{LeaseError, with_lease};

use super::{Inner, SaveReason};

/// How many minutes between a shared computer's
/// run-driven saves (TS `TEAM_HOME_SAVE_INTERVAL_MS`).
const TEAM_HOME_SAVE_INTERVAL_MS: i64 = 30 * 60_000;

/// Why an end-of-turn save failed.
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error(transparent)]
    Workspace(#[from] WorkspaceSaveError),
    #[error(transparent)]
    Storage(#[from] sqlx::Error),
    #[error(transparent)]
    Lease(#[from] LeaseError),
}

impl From<rakazo_db::error::DbError> for SaveError {
    fn from(error: rakazo_db::error::DbError) -> Self {
        match error {
            rakazo_db::error::DbError::Sqlx(inner) => SaveError::Storage(inner),
            other => SaveError::Storage(sqlx::Error::Protocol(other.to_string())),
        }
    }
}

/// The end-of-turn flush (T43-15): saves only when
/// dirty and never while a person holds this run's
/// screen. A resumed turn that never started its
/// computer saves only a still-running row nobody
/// holds. A failed save re-dirties and logs; only a
/// cancellation throws (T43-17).
pub(crate) async fn flush(inner: &Inner, why: SaveReason) -> Result<bool, SaveError> {
    if !inner.dirty.swap(false, Ordering::SeqCst) {
        return Ok(false);
    }
    // A save would close the browsers on the person with the screen.
    if inner.held_for_takeover.load(Ordering::SeqCst) {
        return Ok(true);
    }
    let resume =
        matches!(why, SaveReason::ResumeTurnEnd) || inner.resume_checkpoint.load(Ordering::SeqCst);
    let outcome = checkpoint(inner, resume).await;
    match outcome {
        Ok(()) => Ok(true),
        Err(error) => {
            inner.dirty.store(true, Ordering::SeqCst);
            if inner.spec.signal.is_aborted() {
                return Err(error);
            }
            tracing::warn!(
                run_id = %inner.spec.run_id,
                reason = %error,
                "computer.checkpoint_failed"
            );
            Ok(false)
        }
    }
}

async fn checkpoint(inner: &Inner, resume: bool) -> Result<(), SaveError> {
    let ready = inner.started.get().and_then(|result| result.clone().ok());
    let (row, reference) = match ready {
        Some(ready) => (ready.row.clone(), ready.reference),
        None if resume => {
            // A resumed turn that used no tools still saves the
            // takeover, but never starts a computer (T43-15).
            let Some(row) = running_row(inner).await? else {
                return Ok(());
            };
            let reference = row.computer_ref();
            (row, reference)
        }
        None => return Ok(()),
    };
    let lease = ready_lease(inner);
    let cx = start_context(inner, &lease);
    checkpoint_run_workspace(&inner.deps(), &row, &reference, &cx, resume, lease.as_ref()).await?;
    Ok(())
}

fn ready_lease(inner: &Inner) -> Option<ExecutionLease> {
    inner
        .started
        .get()
        .and_then(|result| result.clone().ok())
        .and_then(|ready| ready.lease)
}

fn start_context(inner: &Inner, lease: &Option<ExecutionLease>) -> StartContext {
    StartContext {
        operation_id: format!("{}:computer", inner.spec.run_id),
        user_id: inner.spec.user_id.clone(),
        run: Some(rakazo_computers::start::RunLeaseRef {
            run_id: inner.spec.run_id.clone(),
            fence: i64::from(inner.spec.fence),
        }),
        bot_id: Some(inner.spec.bot_id.clone()),
        lease: lease.clone(),
        hand_back_idle_takeover: false,
        signal: inner.spec.signal.clone(),
    }
}

/// The still-running row a resumed turn may save, or
/// `None` when it is not running or a person holds it.
async fn running_row(inner: &Inner) -> Result<Option<ComputerRow>, SaveError> {
    let Some(target) = super::start::resolve_target(inner).await? else {
        return Ok(None);
    };
    let row = rakazo_db::computer_rows::computer_row(&inner.deps().pool, &target.computer_id)
        .await
        .map_err(|error| match error {
            rakazo_db::error::DbError::Sqlx(inner) => SaveError::Storage(inner),
            other => SaveError::Storage(sqlx::Error::Protocol(other.to_string())),
        })?;
    let Some(row) = row else { return Ok(None) };
    let now = rakazo_computers::claims::cut_to_ms(Utc::now());
    if row.state != "running"
        || row.provider_ref.is_none()
        || row
            .control_lease_expires_at
            .is_some_and(|expires| expires > now)
    {
        return Ok(None);
    }
    Ok(Some(row))
}

/// Save one running computer's workspace (T43-16).
/// A dedicated computer saves directly unless the
/// caller requires nobody holds the screen; a shared
/// one takes the suspending claim so a start waits,
/// and leaves the save to the idle loop while another
/// bot's lease or a person's screen stands. A mounted
/// team home revises under the checkpoint lease,
/// rate-limited to one save per interval.
pub async fn checkpoint_run_workspace(
    deps: &Arc<ComputerDeps>,
    row: &ComputerRow,
    reference: &rakazo_adapters::computers::ComputerRef,
    cx: &StartContext,
    require_no_user_control: bool,
    own_lease: Option<&ExecutionLease>,
) -> Result<Option<String>, SaveError> {
    let shared = row.scope == "team";
    if !shared && !require_no_user_control {
        let saved = rakazo_computers::save::checkpoint(deps, row, reference, cx).await?;
        return Ok(saved);
    }
    let adapter = rakazo_computers::start::adapter_context(cx, row);
    if shared
        && deps.home.is_local()
        && rakazo_computers::layout::home_is_mounted(&*deps.sandbox, reference, &adapter).await
    {
        return checkpoint_mounted_team(deps, row).await;
    }
    let now = rakazo_computers::claims::cut_to_ms(Utc::now());
    let claimed = claim_suspending(deps, row, reference, own_lease, now).await?;
    if !claimed {
        // The last finishing run or the idle job will checkpoint.
        return Ok(None);
    }
    let outcome = rakazo_computers::save::checkpoint(deps, row, reference, cx).await;
    // Back to running, fenced on the claim's machine.
    let _ = sqlx::query(
        r#"UPDATE computers SET state = 'running'
           WHERE id = $1 AND state = 'suspending'
             AND "providerRef" IS NOT DISTINCT FROM $2"#,
    )
    .bind(&row.id)
    .bind(&reference.provider_ref)
    .execute(&deps.pool)
    .await;
    Ok(outcome?)
}

/// The mounted team home branch (T43-16): revise under
/// the `team-home-checkpoint` lease, at most one save
/// per interval, only while running and not restoring.
/// The revision write follows the fenced row update;
/// a lost fence leaves an unrecorded revision behind.
async fn checkpoint_mounted_team(
    deps: &Arc<ComputerDeps>,
    row: &ComputerRow,
) -> Result<Option<String>, SaveError> {
    let key = format!("team-home-checkpoint:{}", row.id);
    let pool = deps.pool.clone();
    let work_deps = Arc::clone(deps);
    let home_key = row.home_key.clone();
    let computer_id = row.id.clone();
    let work = with_lease(
        &pool,
        &key,
        std::time::Duration::from_secs(60),
        || async { Ok(true) },
        move |_lease| {
            let deps = Arc::clone(&work_deps);
            async move {
                let fresh: Option<(String, bool, Option<chrono::DateTime<Utc>>, i64)> =
                    sqlx::query_as(
                        r#"SELECT state, "restorePending", "homeRevisionAt", "screenGeneration"
                           FROM computers WHERE id = $1"#,
                    )
                    .bind(&computer_id)
                    .fetch_optional(&deps.pool)
                    .await?;
                let Some((state, restore_pending, revision_at, generation)) = fresh else {
                    return Ok(None);
                };
                if state != "running" || restore_pending {
                    return Ok(None);
                }
                let at = rakazo_computers::claims::cut_to_ms(Utc::now());
                if let Some(at_seen) = revision_at
                    && at.signed_duration_since(at_seen).num_milliseconds()
                        < TEAM_HOME_SAVE_INTERVAL_MS
                {
                    return Ok(None);
                }
                let revision = deps.home.revise(&home_key).await.map_err(|error| {
                    SaveError::Workspace(WorkspaceSaveError::Sandbox(
                        rakazo_adapters::computers::SandboxError::Other(error.to_string()),
                    ))
                })?;
                let updated = sqlx::query(
                    r#"UPDATE computers
                       SET "homeRevision" = $1, "homeRevisionAt" = $2
                       WHERE id = $3 AND state = 'running' AND "screenGeneration" = $4"#,
                )
                .bind(&revision)
                .bind(at)
                .bind(&computer_id)
                .bind(generation)
                .execute(&deps.pool)
                .await?;
                if updated.rows_affected() != 1 {
                    return Ok(None);
                }
                Ok(Some(revision))
            }
        },
    )
    .await;
    match work {
        Ok(saved) => Ok(saved),
        Err(SaveError::Lease(LeaseError::Held(_))) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The suspending claim (T43-16): running, the same
/// machine, no live lease but this run's own, and no
/// person's screen (or no live control at all).
async fn claim_suspending(
    deps: &Arc<ComputerDeps>,
    row: &ComputerRow,
    reference: &rakazo_adapters::computers::ComputerRef,
    own_lease: Option<&ExecutionLease>,
    now: chrono::DateTime<Utc>,
) -> Result<bool, SaveError> {
    let (own_run, own_fence) = match own_lease {
        Some(lease) => (Some(lease.run_id.clone()), Some(lease.fence)),
        None => (None, None),
    };
    let done = sqlx::query(
        r#"UPDATE computers SET state = 'suspending', "updatedAt" = $3
           WHERE id = $1 AND state = 'running'
             AND "providerRef" IS NOT DISTINCT FROM $2
             AND NOT EXISTS (
               SELECT 1 FROM computer_execution_leases l
               WHERE l."computerId" = $1 AND l."expiresAt" > $3
                 AND NOT (l."runId" IS NOT DISTINCT FROM $4 AND l.fence IS NOT DISTINCT FROM $5))
             AND ("controlHolder" <> 'user' OR "controlLeaseId" IS NULL
                  OR "controlLeaseExpiresAt" IS NULL OR "controlLeaseExpiresAt" <= $3)"#,
    )
    .bind(&row.id)
    .bind(&reference.provider_ref)
    .bind(now)
    .bind(own_run)
    .bind(own_fence)
    .execute(&deps.pool)
    .await?;
    Ok(done.rows_affected() == 1)
}
