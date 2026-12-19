//! The failure path of a claimed boot (TOOL-15,
//! T15-22 to T15-24): roll back what this start made,
//! store what remains, and surface the primary error
//! (or both, aggregated). Split from `start.rs` for the
//! line cap.

use serde_json::json;

use rakazo_adapters::computers::{ComputerRef, SandboxError, SandboxProvider};
use rakazo_db::reactions::space_key;

use crate::start::{Start, StartError};
use rakazo_db::computer_rows;

#[derive(Clone, Copy, PartialEq, Eq)]
enum RollbackCause {
    Busy,
    Damaged,
    Other,
}

pub(crate) fn is_damaged(error: &StartError) -> bool {
    matches!(error, StartError::Sandbox(SandboxError::Damaged))
}

pub(crate) fn is_unsafe(error: &StartError) -> bool {
    matches!(error, StartError::Sandbox(SandboxError::UnsafeStop(_)))
}

fn rollback_cause(error: &StartError) -> RollbackCause {
    match error {
        StartError::Busy(_) => RollbackCause::Busy,
        StartError::Sandbox(SandboxError::Damaged) => RollbackCause::Damaged,
        _ => RollbackCause::Other,
    }
}

/// Roll one provisioned machine back (T15-22): release its
/// screen, then destroy a fresh one, stop a busy one's
/// replacement path, else stop. A damaged machine is
/// stopped discarding what cannot be read. Returns the
/// rollback error when the cleanup itself failed.
async fn rollback(
    state: &Start<'_>,
    computer: &ComputerRef,
    cause: RollbackCause,
) -> Option<SandboxError> {
    // Never pass an already-aborted signal to rollback;
    // otherwise a cancelled provision leaks the sandbox.
    let mut cleanup = state.adapter.clone();
    if cleanup.signal.is_aborted() {
        let controller = rakazo_adapters::types::AbortController::new();
        cleanup.signal = controller.signal();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            controller.abort();
        });
    }
    let _ = state.deps.sandbox.release_screen(computer, &cleanup).await;
    let discard = cause == RollbackCause::Damaged;
    let result = if computer.fresh == Some(true) {
        state
            .deps
            .sandbox
            .destroy(computer, &cleanup, discard)
            .await
    } else if cause == RollbackCause::Busy {
        match state.deps.sandbox.stop(computer, &cleanup, false).await {
            Ok(()) => Ok(()),
            Err(_) => state.deps.sandbox.destroy(computer, &cleanup, false).await,
        }
    } else {
        state.deps.sandbox.stop(computer, &cleanup, discard).await
    };
    result.err()
}

/// The failure path of a claimed boot (T15-22 to T15-24):
/// roll back what this start made, store what remains,
/// and surface the primary error (or both, aggregated).
pub(crate) async fn failure_path(state: &mut Start<'_>, primary: StartError) -> StartError {
    tracing::warn!(
        provider = %state.existing.kind,
        duration_ms = state.elapsed_ms(),
        error = %primary,
        "computer provision failed"
    );
    let damaged = state.recovery_spent && is_damaged(&primary);
    let rollback_error = match &state.provisioned {
        Some(provisioned) if !state.reconnecting || provisioned.fresh == Some(true) || damaged => {
            rollback(state, &provisioned.clone(), rollback_cause(&primary)).await
        }
        _ => None,
    };
    let unsafe_stop =
        is_unsafe(&primary) || matches!(&rollback_error, Some(SandboxError::UnsafeStop(_)));
    let kept = if (!state.reconnecting
        || (unsafe_stop
            && state
                .provisioned
                .as_ref()
                .is_some_and(|p| p.fresh == Some(true))))
        && rollback_error.is_some()
    {
        state.provisioned.clone()
    } else {
        None
    };
    let parked = damaged && rollback_error.is_none();
    let fail_state = if damaged || ((state.reconnecting || rollback_error.is_some()) && unsafe_stop)
    {
        "quarantined"
    } else if state.reconnecting && !state.existing.restore_pending && !state.incomplete {
        "running"
    } else {
        "error"
    };
    let kept_arg = kept.as_ref().map(|kept| {
        (
            kept.provider_ref.as_str(),
            kept.kind.as_str(),
            kept.own_connection == Some(true),
            state.replaces(kept),
        )
    });
    let stored = match computer_rows::fail_write(
        &state.deps.pool,
        &state.existing,
        state.claim_stamp,
        fail_state,
        kept_arg,
        state.incomplete || damaged,
        parked,
    )
    .await
    {
        Ok(stored) => stored,
        Err(record_error) => {
            return StartError::Aggregate(format!(
                "Computer provisioning failed and its failure could not be recorded: {primary}; {record_error}"
            ));
        }
    };
    if parked && stored {
        state.end_teaching().await;
    }
    if let Some(rollback_error) = rollback_error {
        if matches!(rollback_error, SandboxError::ProvisionLimitReached(_)) {
            // The provider was still down for the cleanup,
            // which adds nothing to why the start failed.
            tracing::warn!(
                provider = %state.provisioned.as_ref().map(|p| p.kind.as_str()).unwrap_or_default(),
                error = %rollback_error,
                "computer rollback failed"
            );
            return primary;
        }
        tracing::warn!(
            provider = %state.provisioned.as_ref().map(|p| p.kind.as_str()).unwrap_or_default(),
            error = %rollback_error,
            "computer rollback failed"
        );
        return StartError::Aggregate(
            "Computer provisioning failed and its sandbox could not be rolled back".to_owned(),
        );
    }
    primary
}

impl Start<'_> {
    /// Announce `running` to each bot on this computer
    /// (T15-20): its own thread gets the status event.
    pub(crate) async fn announce_running(&self) {
        let targets = match computer_rows::announce_targets(
            &self.deps.pool,
            &self.existing.id,
            &self.existing.space_id,
        )
        .await
        {
            Ok(targets) => targets,
            Err(error) => {
                tracing::error!("announce running computer: {error}");
                return;
            }
        };
        let key = space_key(self.deps.ring.as_ref(), &self.existing.space_id);
        for (bot_id, thread_id) in targets {
            let mut conn = match self.deps.pool.acquire().await {
                Ok(conn) => conn,
                Err(error) => {
                    tracing::error!("announce running computer: {error}");
                    continue;
                }
            };
            if let Err(error) = rakazo_db::chat_blocks::append_event_in(
                &mut conn,
                key.as_ref(),
                &self.existing.space_id,
                &thread_id,
                &bot_id,
                "computer.status",
                json!({ "status": "running" }),
            )
            .await
            {
                tracing::error!("announce running computer: {error}");
            }
        }
    }

    /// End a recording whose control lease had lapsed
    /// (T15-20): drafting is the recorded lesson's end.
    pub(crate) async fn end_teaching(&self) {
        let Some(lease_id) = self.existing.control_lease_id.clone() else {
            return;
        };
        let mut tx = match self.deps.pool.begin().await {
            Ok(tx) => tx,
            Err(error) => {
                tracing::error!("teaching recording of a lapsed lease: {error}");
                return;
            }
        };
        match rakazo_db::computer_control::draft_recordings_of_lease(&mut tx, &lease_id).await {
            Ok(_) => {
                if let Err(error) = tx.commit().await {
                    tracing::error!("teaching recording of a lapsed lease: {error}");
                }
            }
            Err(error) => tracing::error!("teaching recording of a lapsed lease: {error}"),
        }
    }
}
