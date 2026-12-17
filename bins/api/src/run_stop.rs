//! Stopping a conversation, after the commit (ORG-34
//! S8): wake the thread's followers, signal the space,
//! delete the stopped runs' jobs, cancel their computer
//! work and release their screens, settle their helper
//! cards, and expire their leases. TS source:
//! `finishThreadStop` / `stopCancelledGroupRuns` in
//! `apps/api/src/threads/thread-stop.ts` and
//! `packages/adapters/src/computers/computer-idle.ts`.
//!
//! Every step is best effort after the cancellation is
//! durable: a computer that does not answer never fails
//! the stop, and the leases expire last so no other run
//! can claim a screen whose work is still being torn
//! down.

use sqlx::PgPool;

use rakazo_contracts::spaces::SpaceChangeKind;
use rakazo_db::queue::CANCEL_JOB_SQL;
use rakazo_db::run_cancellation::notify_cancellation_event;
use rakazo_db::run_teardown::{StoppedWork, expire_leases};
use rakazo_db::space_changes;
use rakazo_db::thread_stop::ThreadStop;

use crate::rpc_computer2::{ComputerSupervisor, SupervisorCall};

/// The outcome a stopped helper's card settles with.
/// Empty by default; ORG-15's card writer implements it.
pub trait HelperOutcome: Send + Sync {
    fn complete(&self, helper_thread_id: &str, run_id: &str, outcome: &HelperOutcomeKind);
}

/// What `HelperOutcome::complete` is told (TS
/// `returnHelperOutcome(..., { status: "stopped", text: "" })`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperOutcomeKind {
    Stopped,
}

/// Everything the after-commit half needs.
pub struct StopDeps<'a> {
    pub pool: &'a PgPool,
    pub supervisor: &'a dyn ComputerSupervisor,
    /// Settles stopped helpers' cards; `None` skips that
    /// step (no live card writer yet).
    pub helper: Option<&'a dyn HelperOutcome>,
}

/// Signal the space, delete the stopped runs' jobs,
/// and tear down their computer work (T4). Never fails
/// the caller: each failure is logged and the rest
/// still runs.
pub(crate) async fn stop_runs(
    pool: &PgPool,
    supervisor: &dyn ComputerSupervisor,
    space_id: &str,
    user_id: &str,
    work: &StoppedWork,
) {
    if !work.run_ids.is_empty() {
        space_changes::publish(pool, space_id, SpaceChangeKind::Runs).await;
    }
    for run_id in &work.run_ids {
        if let Err(error) = sqlx::query(CANCEL_JOB_SQL)
            .bind(format!("run:{run_id}"))
            .execute(pool)
            .await
        {
            tracing::warn!(run_id, error = %error, "run job cancel failed");
        }
    }
    for computer in &work.computers {
        let call = SupervisorCall {
            bot_id: computer.bot_id.clone(),
            computer_id: computer.computer_id.clone(),
            space_id: space_id.to_string(),
            user_id: user_id.to_string(),
            kind: computer.kind.clone(),
            provider_ref: computer.provider_ref.clone(),
            home_path: None,
            control_token: None,
            // TS `screenLeaseIdForRun(lease, runId)`.
            screen_lease_id: Some(format!("{}:{}", computer.run_id, computer.fence)),
        };
        if let Err(error) = supervisor
            .cancel_run_work(&call, &computer.computer_id, &computer.run_id)
            .await
        {
            tracing::warn!(
                run_id = %computer.run_id,
                bot_id = %computer.bot_id,
                error = ?error,
                "computer run cancel failed"
            );
        }
        if let Err(error) = supervisor.release_screen(&call, true).await {
            tracing::warn!(
                run_id = %computer.run_id,
                bot_id = %computer.bot_id,
                error = ?error,
                "computer screen release failed"
            );
        }
    }
}

/// The after-commit half of one stop (S8), in TS
/// `finishThreadStop` order: wake, signal and tear
/// down, settle helper cards, expire the leases last.
pub async fn finish_stop(
    deps: &StopDeps<'_>,
    space_id: &str,
    user_id: &str,
    thread_id: &str,
    stop: ThreadStop,
) {
    if stop.work.run_ids.is_empty() && stop.stopped_helpers.is_empty() {
        return;
    }
    if let Some(seq) = stop.event_seq {
        let run_id = stop.work.run_ids.last().map(String::as_str).unwrap_or("");
        notify_cancellation_event(deps.pool, thread_id, run_id, seq).await;
    }
    stop_runs(deps.pool, deps.supervisor, space_id, user_id, &stop.work).await;
    if let Some(helper) = deps.helper {
        for run in &stop.stopped_helpers {
            helper.complete(&run.thread_id, &run.id, &HelperOutcomeKind::Stopped);
        }
    }
    if let Err(error) = expire_leases(deps.pool, &stop.work.run_ids).await {
        tracing::warn!(error = %error, "stopped runs' lease expiry failed");
    }
}
