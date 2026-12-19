//! Saving, then stopping (TOOL-27, T27-6): nothing on a
//! damaged computer can be read, so it stops without the
//! save and keeps the provider's last good copy; any
//! other save failure throws before anything is stopped.
//! TS: `checkpointAndStopComputer` in
//! `computer-workspace.ts`.

use rakazo_adapters::computers::{ComputerRef, SandboxError, SandboxProvider};
use rakazo_db::computer_rows::ComputerRow;

use crate::save::{SaveError, checkpoint};
use crate::start::{ComputerDeps, StartContext, adapter_context};

/// Why a checkpoint-and-stop failed: the save, or the
/// provider stop after a save.
#[derive(Debug, thiserror::Error)]
pub enum StopError {
    #[error(transparent)]
    Save(#[from] SaveError),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
}

/// Whether this sandbox error means the machine is gone
/// (TS `isSandboxGoneError` over Rust's variants: an
/// unsafe stop never counts as gone).
pub fn is_sandbox_gone(error: &SandboxError) -> bool {
    matches!(error, SandboxError::ComputerNotFound)
}

/// Save the workspace, then stop the machine discarding
/// nothing; a damaged machine stops discarding what
/// cannot be read (TS `checkpointAndStopComputer`).
pub async fn checkpoint_and_stop(
    deps: &ComputerDeps,
    row: &ComputerRow,
    reference: &ComputerRef,
    cx: &StartContext,
) -> Result<(), StopError> {
    let adapter = adapter_context(cx, row);
    match checkpoint(deps, row, reference, cx).await {
        Ok(_) => deps
            .sandbox
            .stop(reference, &adapter, false)
            .await
            .map_err(StopError::Sandbox),
        Err(SaveError::Sandbox(SandboxError::Damaged)) => deps
            .sandbox
            .stop(reference, &adapter, true)
            .await
            .map_err(StopError::Sandbox),
        Err(error) => Err(StopError::Save(error)),
    }
}
