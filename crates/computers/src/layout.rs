//! Workspace layout and deleted-bot cleanup on a Team
//! Computer (TOOL-15, T15-16/T15-20/T15-21): the `shared`
//! and `bots/<id>` folders, restoring the saved home onto
//! a replacement machine, and removing folders of bots
//! deleted while the computer was away. TS:
//! `computer-workspace.ts`.

use std::collections::HashSet;
use std::time::Duration;

use sha2::{Digest, Sha256};
use sqlx::PgPool;

use rakazo_adapters::computer_providers::{ServerHomeMount, sandbox_kind_capabilities};
use rakazo_adapters::computers::{
    ComputerRef, SandboxError, SandboxProvider, WorkspaceDirectoryRequest,
};
use rakazo_adapters::types::AdapterContext;
use rakazo_db::computer_rows;

use crate::home::HomeStore;
use crate::router::manage_workspace_directories;

/// Deleted-bot folders removed per batch (TS
/// `DELETED_BOT_FOLDER_BATCH`).
const DELETED_BOT_FOLDER_BATCH: usize = 200;
/// Worst time the cleanup may hold a boot (TS
/// `DELETED_BOT_FOLDER_BUDGET_MS`).
const DELETED_BOT_FOLDER_BUDGET_MS: u64 = 20_000;

/// The bot's folder path on a Team Computer (TS
/// `teamBotWorkspaceDirectory`).
pub fn team_bot_workspace_directory(bot_id: &str) -> String {
    format!("bots/{bot_id}")
}

/// Whether the id names exactly one folder under `bots/`
/// (TS `isTeamBotFolderName`).
pub fn is_team_bot_folder_name(bot_id: &str) -> bool {
    !bot_id.is_empty()
        && bot_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The bot's browser profile folder name under
/// `.browser-profiles` (TS `teamBrowserProfileName`):
/// `chromium-bot-` plus the first 32 hex of the bot id's
/// SHA-256.
pub fn team_browser_profile_name(bot_id: &str) -> String {
    let digest = Sha256::digest(bot_id.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("chromium-bot-{}", &hex[..32])
}

/// Make the shared layout on a Team Computer (T15-21): a
/// computer of one bot has none of this.
pub async fn ensure_workspace_layout<P: SandboxProvider + ?Sized>(
    sandbox: &P,
    computer: &ComputerRef,
    scope: &str,
    bot_id: Option<&str>,
    context: &AdapterContext,
) -> Result<(), SandboxError> {
    if scope != "team" {
        return Ok(());
    }
    let Some(bot_id) = bot_id else {
        return Ok(());
    };
    manage_workspace_directories(
        sandbox,
        computer,
        WorkspaceDirectoryRequest::Ensure {
            paths: vec!["shared".to_owned(), team_bot_workspace_directory(bot_id)],
        },
        context,
    )
    .await?;
    Ok(())
}

/// Whether the computer already reads and writes the
/// stored home directly, so there is nothing to copy
/// (TS `homeIsMounted` for the local store; remote-disk
/// homes arrive with TOOL-42).
pub(crate) async fn home_is_mounted<P: SandboxProvider + ?Sized>(
    sandbox: &P,
    computer: &ComputerRef,
    context: &AdapterContext,
) -> bool {
    let mount = sandbox_kind_capabilities(&computer.kind).server_home_mount;
    match mount {
        ServerHomeMount::Always => true,
        ServerHomeMount::Optional => {
            matches!(
                sandbox.has_mounted_home(computer, context).await,
                Some(Ok(true))
            )
        }
        ServerHomeMount::Never => false,
    }
}

/// Restore the saved home onto a replacement machine
/// (T15-16), unless the provider already mounts it.
pub async fn restore_workspace<P: SandboxProvider + ?Sized>(
    home: &dyn HomeStore,
    sandbox: &P,
    home_key: &str,
    computer: &ComputerRef,
    context: &AdapterContext,
) -> Result<(), SandboxError> {
    if home_is_mounted(sandbox, computer, context).await {
        return Ok(());
    }
    let files = home
        .export(
            home_key,
            "",
            crate::home::ExportOptions {
                skip_hidden: false,
                max_file_bytes: None,
                on_oversized: None,
            },
        )
        .await
        .map_err(|error| SandboxError::Other(error.to_string()))?;
    let files = files
        .into_iter()
        .map(|file| rakazo_adapters::computers::PortableFile {
            path: file.path,
            content: file.content,
            executable: file.executable,
        })
        .collect();
    sandbox.import_workspace(computer, files, context).await
}

/// Remove folders and browser profiles left by bots
/// deleted while this Team Computer was asleep (T15-20).
/// Runs at most the budget; anything left is retried on
/// a later boot, and running out of time is not a failure.
pub async fn remove_deleted_bot_workspaces<P: SandboxProvider + ?Sized>(
    pool: &PgPool,
    sandbox: &P,
    computer: &ComputerRef,
    space_id: &str,
    context: &AdapterContext,
) {
    let work = remove_deleted_bot_folders(pool, sandbox, computer, space_id, context);
    if tokio::time::timeout(Duration::from_millis(DELETED_BOT_FOLDER_BUDGET_MS), work)
        .await
        .is_err()
    {
        tracing::warn!("computer cleanup ran out of time");
    }
}

async fn remove_deleted_bot_folders<P: SandboxProvider + ?Sized>(
    pool: &PgPool,
    sandbox: &P,
    computer: &ComputerRef,
    space_id: &str,
    context: &AdapterContext,
) {
    // Work follows what is still on the computer, not the
    // space's whole deletion history.
    let present: HashSet<String> = match manage_workspace_directories(
        sandbox,
        computer,
        WorkspaceDirectoryRequest::List,
        context,
    )
    .await
    {
        Ok(entries) => entries.into_iter().collect(),
        Err(error) => {
            tracing::error!("team bot folder cleanup: {error}");
            return;
        }
    };
    if present.is_empty() {
        return;
    }
    let deleted = match computer_rows::deleted_bot_ids(pool, space_id).await {
        Ok(ids) => ids,
        Err(error) => {
            tracing::error!("team bot folder cleanup: {error}");
            return;
        }
    };
    let mut folders: Vec<String> = Vec::new();
    let mut profiles: Vec<String> = Vec::new();
    for id in &deleted {
        if !is_team_bot_folder_name(id) {
            continue;
        }
        if present.contains(&format!("bots/{id}")) {
            folders.push(id.clone());
        }
        let profile = team_browser_profile_name(id);
        if present.contains(&format!(".browser-profiles/{profile}")) {
            profiles.push(profile);
        }
    }
    for (parent, names) in [("bots", folders), (".browser-profiles", profiles)] {
        for chunk in names.chunks(DELETED_BOT_FOLDER_BATCH) {
            if context.signal.is_aborted() {
                return;
            }
            if let Err(error) = manage_workspace_directories(
                sandbox,
                computer,
                WorkspaceDirectoryRequest::Remove {
                    parent: parent.to_owned(),
                    names: chunk.to_vec(),
                },
                context,
            )
            .await
                && !context.signal.is_aborted()
            {
                tracing::error!("team bot folder cleanup: {error}");
            }
        }
    }
}
