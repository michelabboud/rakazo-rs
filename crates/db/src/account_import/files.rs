//! Artifact files and workspace homes (S12, S13): bytes
//! are stored as they stream, workspace files staged
//! into the bot's checked-out home, executables marked,
//! and at space finish the artifact rows land — only
//! versions whose root stayed — before homes commit.
//! TS source: `account-import.ts` (`storeArtifact`,
//! `stageHomeFile`, `markExecutables`, `finishSpace`).

use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use chrono::{DateTime, Utc};
use rakazo_contracts::account::AccountExportExecutable;
use sha2::{Digest, Sha256};

use super::{
    ImportDeps, ImportFailure, SpaceImport, StoredArtifact, tenant_write, unexpected, unreadable,
};

fn ts(value: &rakazo_contracts::ids::IsoDate) -> DateTime<Utc> {
    value.to_chrono().with_timezone(&Utc)
}

/// Stores one artifact entry's bytes (S12): the store
/// assigns the storage key; the importer keeps hash and
/// size for the row.
pub async fn store_artifact(
    deps: &ImportDeps<'_>,
    space: &mut SpaceImport,
    source_id: &str,
    bytes: &[u8],
) -> Result<(), ImportFailure> {
    let Some(&index) = space.artifact_index.get(source_id) else {
        return Err(unexpected());
    };
    let (space_id, bot_id, name, mime_type) = {
        let pending = &space.artifacts[index];
        (
            space.space_id.clone(),
            pending.bot_id.clone(),
            pending.name.clone(),
            pending.mime_type.clone(),
        )
    };
    let storage_key = deps
        .artifacts
        .put(
            &space_id,
            bot_id.as_deref(),
            &name,
            &mime_type,
            bytes,
        )
        .await?;
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let hash: String = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    space.artifacts[index].stored = Some(StoredArtifact {
        storage_key,
        hash,
        size: bytes.len() as u64,
    });
    Ok(())
}

async fn ensure_staging(
    deps: &ImportDeps<'_>,
    space: &mut SpaceImport,
    home_key: &str,
) -> Result<std::path::PathBuf, ImportFailure> {
    if let Some(staging) = space.homes.get(home_key) {
        return Ok(staging.clone());
    }
    let staging = space
        .temp_dir
        .join(format!("home-{}", space.homes.len()));
    std::fs::create_dir_all(&staging).map_err(ImportFailure::internal)?;
    deps.homes.checkout(home_key, &staging).await?;
    space.homes.insert(home_key.to_owned(), staging.clone());
    Ok(staging)
}

fn join_inside(staging: &Path, directory: &str, path: &str) -> std::path::PathBuf {
    let mut target = staging.to_path_buf();
    if !directory.is_empty() {
        target.push(directory);
    }
    target.push(path);
    target
}

/// Stages one workspace file into its bot's checked-out
/// home (S13).
pub async fn stage_home_file(
    deps: &ImportDeps<'_>,
    space: &mut SpaceImport,
    source_bot_id: &str,
    path: &str,
    bytes: &[u8],
) -> Result<(), ImportFailure> {
    let Some(bot) = space.bots.get(source_bot_id).cloned() else {
        return Err(unexpected());
    };
    let staging = ensure_staging(deps, space, &bot.home_key.clone()).await?;
    let target = join_inside(&staging, &bot.directory, path);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(ImportFailure::internal)?;
    }
    std::fs::write(&target, bytes).map_err(ImportFailure::internal)?;
    Ok(())
}

/// Marks the manifest's executables in the staged homes
/// (S13): unknown bots, paths and unstaged homes refuse.
pub fn mark_executables(space: &mut SpaceImport, bytes: &[u8]) -> Result<(), ImportFailure> {
    let executables: Vec<AccountExportExecutable> =
        serde_json::from_slice(bytes).map_err(|_| unreadable())?;
    for entry in &executables {
        if !rakazo_core::account_archive::is_account_home_path(&entry.path) {
            return Err(unexpected());
        }
        let Some(bot) = space.bots.get(entry.bot_id.as_str()).cloned() else {
            return Err(unexpected());
        };
        let Some(staging) = space.homes.get(&bot.home_key).cloned() else {
            return Err(unexpected());
        };
        let target = join_inside(&staging, &bot.directory, &entry.path);
        // TS chmods with errors ignored; a missing file
        // was never staged, so there is nothing to mark.
        if let Ok(metadata) = std::fs::metadata(&target) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o755);
            let _ = std::fs::set_permissions(&target, permissions);
        }
    }
    Ok(())
}

/// Finishing a space (S12/S13): stored artifacts whose
/// root chain stayed become rows (dropped versions lose
/// their files), then every staged home commits.
pub async fn finish_space(
    deps: &ImportDeps<'_>,
    user_id: &str,
    space: &mut SpaceImport,
) -> Result<(), ImportFailure> {
    let mut kept: HashSet<String> = HashSet::new();
    let mut rows: Vec<(usize, StoredArtifact)> = Vec::new();
    for index in 0..space.artifacts.len() {
        let pending = &space.artifacts[index];
        let Some(stored) = pending.stored.clone() else {
            continue;
        };
        let root_kept = match &pending.root_artifact_id {
            None => true,
            Some(root) => kept.contains(root),
        };
        if !root_kept {
            let _ = deps
                .artifacts
                .remove(&space.space_id, &stored.storage_key)
                .await;
            continue;
        }
        kept.insert(pending.new_id.clone());
        rows.push((index, stored));
    }
    if !rows.is_empty() {
        let mut tx = tenant_write(deps.pool, &space.space_id.clone(), user_id).await?;
        for (index, stored) in &rows {
            let pending = &space.artifacts[*index];
            sqlx::query(
                r#"INSERT INTO "artifacts"
                   (id, "spaceId", "userId", "botId", "groupId", name, description,
                    "mimeType", size, hash, "storageKey", "rootArtifactId",
                    version, standalone, "createdAt")
                   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)"#,
            )
            .bind(&pending.new_id)
            .bind(&space.space_id)
            .bind(user_id)
            .bind(&pending.bot_id)
            .bind(&pending.group_id)
            .bind(&pending.name)
            .bind(&pending.description)
            .bind(&pending.mime_type)
            .bind(stored.size as i64)
            .bind(&stored.hash)
            .bind(&stored.storage_key)
            .bind(&pending.root_artifact_id)
            .bind(pending.version as i32)
            .bind(pending.standalone)
            .bind(ts(&pending.created_at))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
    }
    let homes: Vec<(String, std::path::PathBuf)> =
        space.homes.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    for (home_key, staging) in &homes {
        deps.homes.commit(home_key, staging).await?;
    }
    Ok(())
}
