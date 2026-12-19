//! Letting go (TOOL-43): the screen release and the
//! execution lease at the end of a run (T43-7), and
//! the takeover hold that retains both. TS:
//! `releaseComputerExecutionLease` and the run-end
//! cleanup in `run-lifecycle.ts`, `pauseForTakeover`
//! in `run-turn-pause.ts`.

use std::sync::atomic::Ordering;

use rakazo_adapters::computers::SandboxProvider;

use super::Inner;

/// Release the provider screen (when this run started
/// the computer) and expire the execution lease, so
/// the next run increments the fence. A takeover hold
/// retains both. Runs after the run settled, also when
/// it failed.
pub(crate) async fn release(inner: &Inner) {
    if inner.retain_for_takeover.load(Ordering::SeqCst) {
        return;
    }
    if let Some(ready) = inner.started.get().and_then(|result| result.clone().ok()) {
        let row = ready.row.clone();
        let cx = super::start::start_context(inner, &ready.lease);
        let adapter = rakazo_computers::start::adapter_context(&cx, &row);
        if let Err(error) = inner
            .deps()
            .sandbox
            .release_screen(&ready.reference, &adapter)
            .await
        {
            tracing::debug!(reason = %error, "computer screen release at run end failed");
        }
    }
    let lease = inner.spec.lease_cell.lock().expect("lease cell").take();
    if let Some(lease) = &lease
        && let Err(error) =
            rakazo_computers::leases::release_lease(&inner.deps().pool, Some(lease)).await
    {
        tracing::warn!(reason = %error, "computer execution lease release failed");
    }
}

/// Pause renewal and hold the lease for a day while
/// the screen stays with a person (T43-7). Answers
/// whether the hold landed; on success the run-end
/// release keeps the lease and screen.
pub(crate) async fn pause_for_takeover(inner: &Inner) -> Result<bool, rakazo_db::error::DbError> {
    inner.spec.lease_paused.store(true, Ordering::SeqCst);
    let lease = inner.spec.lease_cell.lock().expect("lease cell").clone();
    let held =
        rakazo_computers::leases::hold_lease_for_takeover(&inner.deps().pool, lease.as_ref())
            .await?;
    if held {
        inner.retain_for_takeover.store(true, Ordering::SeqCst);
    }
    Ok(held)
}
