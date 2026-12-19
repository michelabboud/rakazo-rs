//! Saving a computer's files into its stored home
//! (TOOL-27): stream the export into a staging folder of
//! the home store, then commit it as a new revision.
//! TS: `checkpointComputerWorkspace` +
//! `checkpointAndRecordComputerWorkspace` in
//! `computer-workspace.ts`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::Utc;

use rakazo_adapters::computers::{
    ComputerRef, PortableFile, SandboxError, SandboxProvider, WorkspaceExportLimits,
};
use rakazo_adapters::types::AdapterContext;
use rakazo_db::computer_rows::{self, ComputerRow};

use crate::home::policy::should_skip_portable_workspace_file;
use crate::layout;
use crate::start::{ComputerDeps, StartContext, adapter_context};

/// Disk a save leaves free for everything else (TS
/// `SAVE_DISK_RESERVE_BYTES`).
const SAVE_DISK_RESERVE_BYTES: i64 = 2 * 1024 * 1024 * 1024;
/// How often, in bytes written, free space is rechecked
/// (TS `FREE_DISK_CHECK_BYTES`).
const FREE_DISK_CHECK_BYTES: u64 = 256 * 1024 * 1024;
/// Disk a file costs beyond its contents (TS
/// `FILE_DISK_OVERHEAD_BYTES`).
const FILE_DISK_OVERHEAD_BYTES: u64 = 4096;
/// ENOSPC: the save's own volume filled (TS `disk_error`).
const ENOSPC: i32 = 28;

/// A saved home's revision text (TS returns the revision).
pub type SavedHome = String;

/// Why a save failed (TS `WorkspaceSaveFailedError`,
/// `WorkspaceTooLargeError`, and the provider errors).
#[derive(Debug, thiserror::Error)]
pub enum SaveError {
    #[error("The computer's files are too large to save")]
    TooLargeBytes,
    #[error("The computer has too many files to save")]
    TooLargeFiles,
    #[error("The computer's files could not be saved")]
    FailedDisk,
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error(transparent)]
    Storage(#[from] rakazo_db::error::DbError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

fn home_error(error: crate::home::HomeError) -> SaveError {
    SaveError::Sandbox(SandboxError::Other(error.to_string()))
}

/// Bytes free on the volume beyond the reserve; `None`
/// where the platform cannot tell (TS `freeDisk`).
fn free_disk(directory: &Path) -> Option<i64> {
    let c_path = std::ffi::CString::new(directory.as_os_str().as_encoded_bytes()).ok()?;
    let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let stat = unsafe { stat.assume_init() };
    let free = (stat.f_bavail as i64).saturating_mul(stat.f_bsize as i64);
    Some(free.saturating_sub(SAVE_DISK_RESERVE_BYTES))
}

/// The save limits lowered to the disk space left (TS
/// `withinFreeDisk`); unlimited where unknowable.
fn within_free_disk(limits: WorkspaceExportLimits, directory: &Path) -> WorkspaceExportLimits {
    match free_disk(directory) {
        Some(free) => WorkspaceExportLimits {
            max_bytes: limits.max_bytes.min(free.max(0) as u64),
            max_files: limits.max_files,
        },
        None => limits,
    }
}

/// Save the workspace and record the revision (T27-5):
/// the record writes `homeRevision`/`homeRevisionAt`
/// without changing `updatedAt`. Answers `None` when
/// nothing was saved (T27-1).
pub async fn checkpoint(
    deps: &ComputerDeps,
    row: &ComputerRow,
    reference: &ComputerRef,
    cx: &StartContext,
) -> Result<Option<SavedHome>, SaveError> {
    let exported = AtomicBool::new(false);
    let at = crate::claims::cut_to_ms(Utc::now());
    let revision = checkpoint_workspace(deps, row, reference, cx, &exported).await?;
    if let Some(revision) = &revision {
        computer_rows::record_home_revision(&deps.pool, &row.id, revision, at).await?;
    }
    Ok(revision)
}

/// The workspace save itself (T27-1 to T27-4): nothing
/// from a booting or restore-pending machine, a mounted
/// home only revises, otherwise stream the export
/// through staging and commit. `exported` turns true once
/// the export finished (replace's recover may skip a
/// save that failed before that point, T27-11).
pub(crate) async fn checkpoint_workspace(
    deps: &ComputerDeps,
    row: &ComputerRow,
    reference: &ComputerRef,
    cx: &StartContext,
    exported: &AtomicBool,
) -> Result<Option<SavedHome>, SaveError> {
    let fresh = computer_rows::computer_row(&deps.pool, &row.id).await?;
    let Some(fresh) = fresh else {
        return Ok(None);
    };
    if fresh.restore_pending || fresh.state == "booting" {
        return Ok(None);
    }
    let adapter = adapter_context(cx, row);
    if deps.home.is_local() && layout::home_is_mounted(&*deps.sandbox, reference, &adapter).await {
        return deps
            .home
            .revise(&row.home_key)
            .await
            .map(Some)
            .map_err(home_error);
    }
    let staging = deps.home.create_staging().await.map_err(home_error)?;
    let staging_path = staging.path().to_path_buf();
    match write_export(deps, row, reference, &adapter, &staging_path, exported).await {
        Ok(()) => {}
        Err(error) => {
            staging.remove().await;
            return Err(error);
        }
    }
    exported.store(true, Ordering::SeqCst);
    // A start that began or finished during the export
    // changed the generation: save nothing (T27-1).
    let after = computer_rows::computer_row(&deps.pool, &row.id).await?;
    if after.as_ref().map(|r| r.screen_generation) != Some(fresh.screen_generation) {
        staging.remove().await;
        return Ok(None);
    }
    remove_deleted_folders(deps, row, &staging_path).await?;
    match deps.home.commit(&row.home_key, staging).await {
        Ok(revision) => Ok(Some(revision)),
        Err(error) => Err(home_error(error)),
    }
}

/// Stream the provider export into the staging tree
/// under the save limits and the free-disk checks.
async fn write_export(
    deps: &ComputerDeps,
    row: &ComputerRow,
    reference: &ComputerRef,
    adapter: &AdapterContext,
    staging_path: &Path,
    _exported: &AtomicBool,
) -> Result<(), SaveError> {
    let limits = within_free_disk(deps.home.save_limits(), staging_path);
    let files = deps
        .sandbox
        .export_workspace(reference, adapter, Some(limits))
        .await?;
    let mut copied_bytes: u64 = 0;
    let mut copied_files: u64 = 0;
    let mut unchecked: u64 = 0;
    for file in &files {
        if should_skip_portable_workspace_file(&file.path, false) {
            continue;
        }
        copied_files += 1;
        if copied_files > limits.max_files {
            return Err(SaveError::TooLargeFiles);
        }
        unchecked += FILE_DISK_OVERHEAD_BYTES;
        check_free(staging_path, &mut unchecked)?;
        write_portable_file(staging_path, file)?;
        copied_bytes += file.content.len() as u64;
        if copied_bytes > limits.max_bytes {
            return Err(SaveError::TooLargeBytes);
        }
        unchecked += file.content.len() as u64;
        check_free(staging_path, &mut unchecked)?;
    }
    let _ = row;
    Ok(())
}

fn check_free(staging_path: &Path, unchecked: &mut u64) -> Result<(), SaveError> {
    if *unchecked < FREE_DISK_CHECK_BYTES {
        return Ok(());
    }
    *unchecked = 0;
    match free_disk(staging_path) {
        Some(free) if free < 0 => Err(SaveError::TooLargeBytes),
        _ => Ok(()),
    }
}

/// Write one exported file into staging (TS
/// `writePortableFile`): normalized path contained in the
/// staging root, parent folders made, an entry landing on
/// a staged directory is skipped.
fn write_portable_file(staging_path: &Path, file: &PortableFile) -> Result<(), SaveError> {
    let relative = rakazo_adapters::fake_sandbox::normalize_workspace_path(&file.path)
        .map_err(SaveError::Sandbox)?;
    if relative.is_empty() {
        return Err(SaveError::Sandbox(SandboxError::Other(
            "Workspace snapshots cannot contain an empty file path".to_owned(),
        )));
    }
    let target = staging_path.join(&relative);
    if target.is_dir() {
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(io_save_error)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(if file.executable { 0o700 } else { 0o600 });
    }
    let mut handle = options.open(&target).map_err(io_save_error)?;
    use std::io::Write as _;
    handle.write_all(&file.content).map_err(io_save_error)?;
    Ok(())
}

fn io_save_error(error: std::io::Error) -> SaveError {
    if error.raw_os_error() == Some(ENOSPC) {
        SaveError::FailedDisk
    } else {
        SaveError::Io(error)
    }
}

/// Remove a deleted bot's folders from the staged tree
/// before committing (T27-2's exclusions, team scope).
async fn remove_deleted_folders(
    deps: &ComputerDeps,
    row: &ComputerRow,
    staging_path: &Path,
) -> Result<(), SaveError> {
    if row.scope != "team" {
        return Ok(());
    }
    let deleted = computer_rows::deleted_bot_ids(&deps.pool, &row.space_id).await?;
    for id in &deleted {
        if layout::is_team_bot_folder_name(id) {
            let _ = tokio::fs::remove_dir_all(staging_path.join(format!("bots/{id}"))).await;
        }
        let profile = layout::team_browser_profile_name(id);
        let _ =
            tokio::fs::remove_dir_all(staging_path.join(format!(".browser-profiles/{profile}")))
                .await;
    }
    Ok(())
}
