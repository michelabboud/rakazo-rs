//! Machines without an owner (TS `sandbox-cleanup.ts`): a machine
//! is recorded the moment its id is known, before a later step can
//! fail or the process die; a cleanup that cannot delete one hands
//! it to the records instead of losing it. The records themselves
//! are the caller's (the worker/API implement
//! [`AbandonedMachines`] in TOOL-46); the job that deletes due
//! records is TOOL-31's.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use crate::computers::{SandboxError, UnreferencedMachine};
use crate::types::AbortSignal;

use super::Clock;

/// A provider machine no stored computer points at (plan name for
/// TS `UnreferencedMachine`).
pub type Machine = UnreferencedMachine;

const ATTEMPTS: u32 = 4;
/// The caller's own failure waits behind the cleanup, and often a
/// person waits behind that, so every try and pause together end
/// within this budget. A healthy delete answers in a second or two.
const BUDGET_MS: i64 = 20_000;
/// One try that hangs leaves time for another.
const ATTEMPT_MS: i64 = 10_000;
/// How long a start is taken to need its new machine before it is
/// stored. A start has normally stored or deleted it well before;
/// the backup waits out one still running.
pub const START_MS: i64 = 15 * 60_000;
/// Lets the caller's own delete finish before the backup is due.
const BACKUP_MARGIN_MS: i64 = 60_000;

const BACKOFF_BASE_MS: u64 = 250;
const BACKOFF_MAX_MS: u64 = 30_000;

/// The record of machines without an owner (TS
/// `UnreferencedMachineRecords`).
#[async_trait::async_trait]
pub trait AbandonedMachines: Send + Sync {
    /// Stores the machine with the time its delete falls due.
    async fn record(&self, machine: &Machine, delete_at_ms: i64) -> Result<(), SandboxError>;
    /// Drops the machine's record (it was deleted, or a computer
    /// stores it now).
    async fn forget(&self, machine: &Machine);
    /// Hands the machine back due at once.
    async fn delete_soon(&self, machine: &Machine, now_ms: i64) {
        let _ = self.record(machine, now_ms).await;
    }
}

/// Records a machine the moment its id is known, due
/// `used_for_ms` from now plus the backup margin. Never fails: a
/// start does not fail because its backup could not be written.
pub async fn record_unreferenced_machine(
    records: Option<&Arc<dyn AbandonedMachines>>,
    machine: &Machine,
    used_for_ms: i64,
    clock: &dyn Clock,
) {
    let delete_at = clock.now_ms() + used_for_ms + BACKUP_MARGIN_MS;
    write_record(records, machine, delete_at).await;
}

/// The record is all that deletes its machine later, so a write
/// that fails is tried again.
async fn write_record(
    records: Option<&Arc<dyn AbandonedMachines>>,
    machine: &Machine,
    delete_at_ms: i64,
) {
    let Some(records) = records else {
        return;
    };
    let mut attempt = 0;
    loop {
        match records.record(machine, delete_at_ms).await {
            Ok(()) => return,
            Err(error) => {
                if attempt >= 2 {
                    tracing::warn!(
                        "record a provider machine no computer stores yet failed: {error}"
                    );
                    return;
                }
                let delay = [200u64, 1_000][attempt as usize];
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
    }
}

/// jittered backoff between delete tries: half to all of the
/// doubling wait (TS `jitterMs`).
fn jittered_backoff(attempt: u32) -> u64 {
    let backoff = (BACKOFF_BASE_MS << attempt).min(BACKOFF_MAX_MS);
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("getrandom");
    let fraction = u32::from_le_bytes(bytes) as f64 / u32::MAX as f64;
    backoff - ((backoff as f64 * fraction) / 2.0) as u64
}

/// Deletes a provider machine no stored computer points at: one
/// left by a start that failed, or a finished snapshot build's.
/// Nothing else would delete it, so every failure is tried again
/// (a machine still being created refuses), and a machine that may
/// still be there after that is reported and handed to the records
/// to delete later. Never fails: the failure that led here stays
/// the one the caller throws. `delete` resolves once the machine
/// is gone, which includes never having existed.
///
/// `delete` gets the signal that ends its try and the time that try
/// has left, for a client that takes a timeout instead. A try that
/// ignores both is no longer waited for once its time is up.
pub async fn delete_unreferenced<F, Fut>(
    records: Option<&Arc<dyn AbandonedMachines>>,
    machine: &Machine,
    clock: &dyn Clock,
    delete: F,
) where
    F: Fn(AbortSignal, Duration) -> Fut,
    Fut: Future<Output = Result<(), SandboxError>>,
{
    let ends_at = clock.now_ms() + BUDGET_MS;
    let mut failure: Option<SandboxError> = None;
    let mut attempt = 0u32;
    let deleted = loop {
        let remaining = ends_at - clock.now_ms();
        if remaining <= 0 && attempt > 0 {
            break false;
        }
        let timeout_ms = ATTEMPT_MS.min(remaining).max(1);
        let controller = crate::types::AbortController::new();
        let signal = controller.signal();
        let mut fut = Box::pin(delete(signal, Duration::from_millis(timeout_ms as u64)));
        let outcome = tokio::select! {
            result = &mut fut => Some(result),
            _ = tokio::time::sleep(Duration::from_millis(timeout_ms as u64)) => {
                controller.abort();
                None
            }
        };
        match outcome {
            Some(Ok(())) => break true,
            Some(Err(error)) => failure = Some(error),
            None => {
                failure = Some(SandboxError::Other(
                    "provider machine delete timed out".to_owned(),
                ));
            }
        }
        attempt += 1;
        if attempt >= ATTEMPTS {
            break false;
        }
        let remaining = ends_at - clock.now_ms();
        if remaining <= 0 {
            break false;
        }
        let wait = jittered_backoff(attempt - 1).min(remaining as u64);
        if wait > 0 {
            tokio::time::sleep(Duration::from_millis(wait)).await;
        }
    };

    if deleted {
        if let Some(records) = records {
            records.forget(machine).await;
        }
        return;
    }
    match &failure {
        Some(error) => {
            tracing::error!(
                provider = machine.provider.as_str(),
                machine_id = machine.machine_id.as_str(),
                "sandbox.cleanup_failed: {error}"
            );
        }
        None => {
            tracing::error!(
                provider = machine.provider.as_str(),
                machine_id = machine.machine_id.as_str(),
                "sandbox.cleanup_failed"
            );
        }
    }
    // Hand the machine that could not be deleted to its backup,
    // due at once.
    write_record(records, machine, clock.now_ms()).await;
}
