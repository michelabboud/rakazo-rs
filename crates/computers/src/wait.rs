//! Waiting out another caller's transition (TOOL-15,
//! T15-6/T15-9): poll the row while a boot or suspend is
//! in progress, and ask the provider to confirm a running
//! machine with short retries. TS: `waitForComputerReady`,
//! `waitForSuspendToSettle`, `confirmedRunning` in
//! `computer-lifecycle.ts`.

use std::time::Duration;

use chrono::Utc;
use sqlx::PgPool;
use tokio::time::sleep;

use rakazo_adapters::computers::{ComputerRef, SandboxProvider};
use rakazo_adapters::types::{AbortSignal, AdapterContext};
use rakazo_db::computer_rows::{ComputerRow, computer_row};

use crate::claims::{EXECUTION_LEASE_MS, cut_to_ms};
use crate::start::StartError;

/// Looks at the row while waiting for a boot to finish.
const BOOT_WAIT_ATTEMPTS: u32 = 40;
/// Pause between looks.
const BOOT_WAIT_MS: u64 = 250;
/// Pause between suspend-settle polls.
const SUSPEND_WAIT_MS: u64 = 500;
/// Pauses before giving up on confirming a running machine.
const RUNNING_CHECK_RETRY_MS: [u64; 2] = [250, 750];

async fn abortable_sleep(ms: u64, signal: &AbortSignal) -> Result<(), StartError> {
    // Sleep in short slices so an abort lands promptly.
    let mut left = ms;
    while left > 0 {
        if signal.is_aborted() {
            return Err(StartError::Cancelled);
        }
        let slice = left.min(25);
        sleep(Duration::from_millis(slice)).await;
        left -= slice;
    }
    if signal.is_aborted() {
        return Err(StartError::Cancelled);
    }
    Ok(())
}

/// Wait until the boot settles: `running` with a reference,
/// or any state that is neither booting nor suspending.
/// After the attempts, the row as last read.
pub async fn wait_for_computer_ready(
    pool: &PgPool,
    computer_id: &str,
    signal: &AbortSignal,
) -> Result<ComputerRow, StartError> {
    for _ in 0..BOOT_WAIT_ATTEMPTS {
        if signal.is_aborted() {
            return Err(StartError::Cancelled);
        }
        let current = computer_row(pool, computer_id)
            .await
            .map_err(StartError::from)?
            .ok_or(StartError::Storage(sqlx::Error::RowNotFound))?;
        if current.state == "running" && current.provider_ref.is_some() {
            return Ok(current);
        }
        if current.state != "booting" && current.state != "suspending" {
            return Ok(current);
        }
        abortable_sleep(BOOT_WAIT_MS, signal).await?;
    }
    computer_row(pool, computer_id)
        .await
        .map_err(StartError::from)?
        .ok_or(StartError::Storage(sqlx::Error::RowNotFound))
}

/// The row once a live suspend has finished or turned
/// back, or `None` when its claim ages out first (TS
/// `waitForSuspendToSettle`: only a state change ends the
/// wait; writes that leave the claim in place do not).
pub async fn wait_for_suspend_to_settle(
    pool: &PgPool,
    suspending_stamp: chrono::DateTime<Utc>,
    computer_id: &str,
    signal: &AbortSignal,
) -> Result<Option<ComputerRow>, StartError> {
    let deadline_ms = suspending_stamp.timestamp_millis() + EXECUTION_LEASE_MS;
    loop {
        if signal.is_aborted() {
            return Err(StartError::Cancelled);
        }
        let current = computer_row(pool, computer_id)
            .await
            .map_err(StartError::from)?
            .ok_or(StartError::Storage(sqlx::Error::RowNotFound))?;
        if current.state != "suspending" {
            return Ok(Some(current));
        }
        let left = deadline_ms - cut_to_ms(Utc::now()).timestamp_millis();
        if left <= 0 {
            return Ok(None);
        }
        abortable_sleep(SUSPEND_WAIT_MS.min(left as u64), signal).await?;
    }
}

/// Whether the provider confirms this reference is running
/// (T15-6): asked up to three times, after 250 ms and
/// 750 ms. A status it still cannot read is not a
/// confirmation, so the caller reconnects as before.
/// `None` means the provider cannot confirm at all (TS:
/// no `isRunning` method), so the reuse branch is skipped.
pub async fn confirmed_running<P: SandboxProvider>(
    sandbox: &P,
    reference: &ComputerRef,
    context: &AdapterContext,
) -> Result<Option<bool>, StartError> {
    let mut attempt = 0usize;
    loop {
        match sandbox.is_running(reference, context).await {
            Some(Ok(running)) => {
                if context.signal.is_aborted() {
                    return Err(StartError::Cancelled);
                }
                return Ok(Some(running));
            }
            Some(Err(error)) => {
                if context.signal.is_aborted() {
                    return Err(StartError::Cancelled);
                }
                let Some(wait) = RUNNING_CHECK_RETRY_MS.get(attempt) else {
                    tracing::warn!(
                        provider = %reference.kind,
                        error = %error,
                        "computer running check unconfirmed"
                    );
                    return Ok(Some(false));
                };
                attempt += 1;
                abortable_sleep(*wait, &context.signal).await?;
            }
            None => {
                if attempt == 0 {
                    return Ok(None);
                }
                return Ok(Some(false));
            }
        }
    }
}
