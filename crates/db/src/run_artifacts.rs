//! Files made by a run (PAG-19): attach one file to a chat's
//! artifact families. TS source: `attachWorkspaceFileToThread`
//! in `thread-artifacts.ts`, `withResolvedArtifactVersion` /
//! `resolveNextArtifactVersion` in db `artifact-versions.ts`,
//! `withTransactionRetry` in `transaction-retry.ts`, and
//! `privateMemberOfRun` in `member-threads.ts`.
//!
//! The version lock text, the previous-version lookup and the
//! retry classes are TS's exactly (PAG-4 S6–S8): the API upload
//! path takes the same lock through [`lock_and_resolve_version`],
//! so both programs serialize same-name publishes on one key.

use std::future::Future;
use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::integrations::MCP_APP_MIME_TYPE;
use rakazo_contracts::threads_attachments::{
    ARTIFACT_DESCRIPTION_MAX_LENGTH, ARTIFACT_NAME_MAX_LENGTH, ATTACHMENT_IMAGE_MIME_TYPES,
    attachment_max_bytes, attachment_size_label, attachment_stored_name,
    infer_attachment_mime_type, is_allowed_attachment_mime_type, is_attachment_image_mime_type,
    slice_well_formed, step_screenshot_mime_type,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction};

use crate::artifact_files::{ArtifactFiles, FileError};
use crate::error::DbError;
use crate::run_history::sanitize::sanitize_utf16_for_json;

/// What an attach needs beside the database: the file store, the
/// optional content key ring, and the upload limit override.
#[derive(Clone)]
pub struct FileDeps {
    pub pool: PgPool,
    pub files: ArtifactFiles,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub max_upload_size_bytes: Option<usize>,
}

impl FileDeps {
    pub fn new(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Self {
        Self {
            pool,
            files: ArtifactFiles::from_env(),
            ring,
            max_upload_size_bytes: None,
        }
    }
}

/// One file a run made (PAG-19 contract). Ids come from the
/// loaded run scope, never from tool arguments.
pub struct RunFile<'a> {
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub group_id: Option<&'a str>,
    pub run_id: &'a str,
    /// Where the file lives in the workspace; its last part names it.
    pub path: &'a str,
    pub name: Option<&'a str>,
    pub description: Option<&'a str>,
    pub bytes: &'a [u8],
}

/// The artifact row an attach wrote, handed to the caller's
/// `also` step inside the same transaction.
#[derive(Clone, Debug)]
pub struct AttachedArtifact {
    pub id: String,
    pub space_id: String,
    pub bot_id: Option<String>,
    pub group_id: Option<String>,
    pub user_id: String,
    pub run_id: String,
    pub member_user_id: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub mime_type: String,
    pub size: i64,
    pub hash: String,
    pub storage_key: String,
    pub root_artifact_id: Option<String>,
    pub version: i32,
}

/// The answer: the artifact id and its chat message block.
#[derive(Debug)]
pub struct Attached {
    pub artifact_id: String,
    pub block: Value,
}

/// Why an attach (or its `also` step) failed. The first three
/// carry TS's error texts.
#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("Unsupported attachment type for {0}")]
    UnsupportedName(String),
    #[error("Unsupported attachment type: {0}")]
    UnsupportedMime(String),
    #[error("file exceeds the {label} attachment limit")]
    TooLarge { label: String },
    #[error("{0}")]
    Message(String),
    #[error("artifact file store: {0}")]
    Files(#[from] FileError),
    #[error("artifact attach database: {0}")]
    Db(#[from] DbError),
}

/// The family one name belongs to (PAG-4 S7): same space, bot,
/// group and member, the stored name folded by SQL `lower()`.
pub struct VersionKey<'a> {
    pub space_id: &'a str,
    pub bot_id: Option<&'a str>,
    pub group_id: Option<&'a str>,
    pub member_user_id: Option<&'a str>,
    pub name: &'a str,
}

/// TS `storedArtifactName`: the write's sanitized stored text.
fn stored_artifact_name(name: &str) -> String {
    sanitize_utf16_for_json(name)
        .chars()
        .filter(|c| {
            !matches!(*c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect()
}

/// TS `artifactVersionLockPrefix`: space, bot, group or "", the
/// member when set, then "", joined by U+001F. The stored name
/// follows, folded by SQL `lower()` in the lock statement itself.
fn version_lock_prefix(key: &VersionKey<'_>) -> String {
    let mut parts: Vec<&str> = vec![
        key.space_id,
        key.bot_id.unwrap_or_default(),
        key.group_id.unwrap_or(""),
    ];
    if let Some(member) = key.member_user_id {
        parts.push(member);
    }
    parts.push("");
    parts.join("\u{1f}")
}

/// Hidden types never count as a family's previous version (TS
/// `HIDDEN_ARTIFACT_MIME_TYPES`).
fn hidden_mime_types() -> Vec<String> {
    let mut hidden = vec![MCP_APP_MIME_TYPE.to_owned()];
    hidden.extend(
        ATTACHMENT_IMAGE_MIME_TYPES
            .iter()
            .map(|image| step_screenshot_mime_type(image)),
    );
    hidden
}

/// The owner a step screenshot is kept under.
pub struct ScreenshotOwner<'a> {
    pub space_id: &'a str,
    pub user_id: &'a str,
    pub bot_id: &'a str,
    pub group_id: Option<&'a str>,
    pub run_id: &'a str,
}

/// Keep a step screenshot as a hidden artifact (TS
/// `storeStepScreenshot` over `storeHiddenArtifact`):
/// one copy per content per owner, named `screenshot`
/// under the step-screenshot mime type; a failed row
/// insert removes the stored bytes again.
pub async fn store_step_screenshot(
    deps: &FileDeps,
    owner: &ScreenshotOwner<'_>,
    image_mime_type: &str,
    bytes: &[u8],
) -> Result<String, AttachError> {
    let ScreenshotOwner {
        space_id,
        user_id,
        bot_id,
        group_id,
        run_id,
    } = owner;
    let (space_id, user_id, bot_id, group_id, run_id) =
        (*space_id, *user_id, *bot_id, *group_id, *run_id);
    let mime_type = step_screenshot_mime_type(image_mime_type);
    let hash = format!("{:x}", Sha256::digest(bytes));
    let member_user_id = private_member_of_run(&deps.pool, run_id)
        .await
        .map_err(AttachError::Db)?;
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = $3
             AND "groupId" IS NOT DISTINCT FROM $4
             AND "memberUserId" IS NOT DISTINCT FROM $5
             AND hash = $6 AND "mimeType" = $7
           LIMIT 1"#,
    )
    .bind(space_id)
    .bind(user_id)
    .bind(bot_id)
    .bind(group_id)
    .bind(member_user_id.as_deref())
    .bind(&hash)
    .bind(&mime_type)
    .fetch_optional(&deps.pool)
    .await
    .map_err(DbError::from)?;
    if let Some(id) = existing {
        return Ok(id);
    }
    let storage_key = hex_bytes(16);
    deps.files
        .write_bytes(
            &deps.pool,
            deps.ring.as_deref(),
            space_id,
            &storage_key,
            bytes,
        )
        .await?;
    let artifact_id = format!("art_{}", hex_bytes(12));
    let inserted = sqlx::query(
        r#"INSERT INTO "artifacts"
           ("id", "spaceId", "botId", "groupId", "userId", "runId", "memberUserId",
            "name", "mimeType", "size", "hash", "storageKey")
           VALUES ($1,$2,$3,$4,$5,$6,$7,'screenshot',$8,$9,$10,$11)"#,
    )
    .bind(&artifact_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(group_id)
    .bind(user_id)
    .bind(run_id)
    .bind(member_user_id.as_deref())
    .bind(&mime_type)
    .bind(bytes.len() as i64)
    .bind(&hash)
    .bind(&storage_key)
    .execute(&deps.pool)
    .await;
    if let Err(error) = inserted {
        deps.files.remove_bytes(space_id, &storage_key).await;
        return Err(AttachError::Db(DbError::from(error)));
    }
    Ok(artifact_id)
}

/// Take the family's advisory lock inside `tx` (PAG-4 S6): the
/// TS lock text, so every program publishing this name serializes
/// on one key.
pub async fn lock_version_family(
    tx: &mut Transaction<'_, Postgres>,
    key: &VersionKey<'_>,
) -> Result<(), DbError> {
    let stored = stored_artifact_name(key.name);
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1 || lower($2), 0))")
        .bind(version_lock_prefix(key))
        .bind(&stored)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Take the family's advisory lock and resolve its next version
/// (root id, version) inside `tx`. The lock runs first, so the
/// lookup sees every same-name publish queued before it.
pub async fn lock_and_resolve_version(
    tx: &mut Transaction<'_, Postgres>,
    key: &VersionKey<'_>,
) -> Result<(Option<String>, i32), DbError> {
    lock_version_family(tx, key).await?;
    resolve_version_in_tx(tx, key).await
}

/// The previous-version lookup (PAG-4 S7) for a caller that
/// already holds the family lock inside `tx`.
pub async fn resolve_version_in_tx(
    tx: &mut Transaction<'_, Postgres>,
    key: &VersionKey<'_>,
) -> Result<(Option<String>, i32), DbError> {
    let stored = stored_artifact_name(key.name);
    let row = sqlx::query(
        r#"SELECT "id", "rootArtifactId", "version" FROM "artifacts"
           WHERE "spaceId" = $1
             AND "botId" IS NOT DISTINCT FROM $2
             AND "groupId" IS NOT DISTINCT FROM $3
             AND "memberUserId" IS NOT DISTINCT FROM $4
             AND lower("name") = lower($5)
             AND "standalone" = FALSE
             AND "mimeType" <> ALL($6::text[])
           ORDER BY "version" DESC, "createdAt" DESC
           LIMIT 1"#,
    )
    .bind(key.space_id)
    .bind(key.bot_id)
    .bind(key.group_id)
    .bind(key.member_user_id)
    .bind(&stored)
    .bind(hidden_mime_types())
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match row {
        Some(row) => {
            let id: String = row.try_get("id")?;
            let root: Option<String> = row.try_get("rootArtifactId")?;
            let version: i32 = row.try_get("version")?;
            (Some(root.unwrap_or(id)), version + 1)
        }
        None => (None, 1),
    })
}

/// Whether a failed attempt repeats whole (PAG-4 S8): a deadlock
/// or serialization conflict, a family-version unique clash, or
/// the root vanishing between lookup and insert (its foreign key).
fn retryable_sqlx(error: &sqlx::Error) -> bool {
    let Some(database) = error.as_database_error() else {
        return false;
    };
    match database.code().as_deref() {
        Some("40001") | Some("40P01") | Some("23505") => true,
        Some("23503") => database.constraint() == Some("artifacts_rootArtifactId_fkey"),
        _ => false,
    }
}

fn hex_bytes(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        return format!("{nanos:x}");
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// TS `privateMemberOfRun`: the run chat's member, or for a
/// background helper the chat that started it.
async fn private_member_of_run(pool: &PgPool, run_id: &str) -> Result<Option<String>, DbError> {
    let row = sqlx::query(
        r#"SELECT r."sourceMessageId" AS source_message_id,
                  t."memberUserId" AS member_user_id,
                  t."helperBotId" AS helper_bot_id
           FROM runs r JOIN threads t ON t.id = r."threadId"
           WHERE r.id = $1"#,
    )
    .bind(run_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if let Some(member) = row.try_get::<Option<String>, _>("member_user_id")? {
        return Ok(Some(member));
    }
    let helper: Option<String> = row.try_get("helper_bot_id")?;
    let source: Option<String> = row.try_get("source_message_id")?;
    let (Some(_), Some(source_id)) = (helper, source) else {
        return Ok(None);
    };
    let member = sqlx::query_scalar::<_, Option<String>>(
        r#"SELECT t."memberUserId" FROM messages m
           JOIN threads t ON t.id = m."threadId" WHERE m.id = $1"#,
    )
    .bind(source_id)
    .fetch_optional(pool)
    .await?;
    Ok(member.flatten())
}

/// Attach a run-made file (F3–F8). The file is written first,
/// then one versioned transaction inserts the row and runs
/// `also`; any failure after the write removes the file, and a
/// retryable clash repeats the whole transaction, `also`
/// included — so `also` may only write through its transaction.
pub async fn attach_run_file<'a, F>(
    deps: &'a FileDeps,
    file: RunFile<'_>,
    mut also: F,
) -> Result<Attached, AttachError>
where
    F: for<'b> FnMut(
        &'b mut Transaction<'a, Postgres>,
        &'b AttachedArtifact,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), AttachError>> + Send + 'b>,
    >,
{
    let posix_path = file.path.replace('\\', "/");
    let file_name = posix_path
        .rsplit('/')
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(file.path)
        .to_owned();
    let mime_type = infer_attachment_mime_type(&file_name, None)
        .ok_or_else(|| AttachError::UnsupportedName(file_name.clone()))?;
    let name = attachment_stored_name(
        &slice_well_formed(
            file.name
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or(&file_name),
            ARTIFACT_NAME_MAX_LENGTH,
        ),
        mime_type,
    );
    if !is_allowed_attachment_mime_type(mime_type) {
        return Err(AttachError::UnsupportedMime(mime_type.to_owned()));
    }
    let limit = attachment_max_bytes(deps.max_upload_size_bytes);
    if file.bytes.len() > limit {
        return Err(AttachError::TooLarge {
            label: attachment_size_label(limit),
        });
    }
    let member_user_id = private_member_of_run(&deps.pool, file.run_id)
        .await
        .map_err(AttachError::Db)?;
    let storage_key = hex_bytes(16);
    deps.files
        .write_bytes(
            &deps.pool,
            deps.ring.as_deref(),
            file.space_id,
            &storage_key,
            file.bytes,
        )
        .await?;
    let hash = format!("{:x}", Sha256::digest(file.bytes));
    let description = file
        .description
        .map(|text| slice_well_formed(text.trim(), ARTIFACT_DESCRIPTION_MAX_LENGTH))
        .filter(|text| !text.is_empty());
    let artifact_id = format!("art_{}", hex_bytes(12));
    let size = file.bytes.len() as i64;

    // TS withResolvedArtifactVersion (5 attempts on a version
    // clash) nested in withTransactionRetry (3 on conflict);
    // PAG-4 S8 folds both into this one repeat loop.
    let mut last_error: Option<AttachError> = None;
    for _attempt in 0..5 {
        match attach_attempt(
            deps,
            file.space_id,
            file.user_id,
            file.bot_id,
            file.group_id,
            file.run_id,
            member_user_id.as_deref(),
            &name,
            description.as_deref(),
            mime_type,
            size,
            &hash,
            &storage_key,
            &artifact_id,
            &mut also,
        )
        .await
        {
            Ok(attached) => {
                crate::space_changes::publish(
                    &deps.pool,
                    file.space_id,
                    rakazo_contracts::spaces::SpaceChangeKind::Artifacts,
                )
                .await;
                return Ok(attached);
            }
            Err(error) => {
                let retry = match &error {
                    AttachError::Db(DbError::Sqlx(sqlx_error)) => retryable_sqlx(sqlx_error),
                    _ => false,
                };
                last_error = Some(error);
                if !retry {
                    break;
                }
            }
        }
    }
    deps.files.remove_bytes(file.space_id, &storage_key).await;
    Err(last_error.expect("one attempt always runs"))
}

#[allow(clippy::too_many_arguments)]
async fn attach_attempt<'a, F>(
    deps: &'a FileDeps,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
    group_id: Option<&str>,
    run_id: &str,
    member_user_id: Option<&str>,
    name: &str,
    description: Option<&str>,
    mime_type: &str,
    size: i64,
    hash: &str,
    storage_key: &str,
    artifact_id: &str,
    also: &mut F,
) -> Result<Attached, AttachError>
where
    F: for<'b> FnMut(
        &'b mut Transaction<'a, Postgres>,
        &'b AttachedArtifact,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<(), AttachError>> + Send + 'b>,
    >,
{
    let mut tx = deps.pool.begin().await.map_err(DbError::from)?;
    let key = VersionKey {
        space_id,
        bot_id: Some(bot_id),
        group_id,
        member_user_id,
        name,
    };
    let (root_artifact_id, version) = lock_and_resolve_version(&mut tx, &key)
        .await
        .map_err(AttachError::Db)?;
    let row = sqlx::query(
        r#"INSERT INTO "artifacts"
           ("id", "spaceId", "botId", "groupId", "userId", "runId", "memberUserId",
            "name", "description", "mimeType", "size", "hash", "storageKey",
            "rootArtifactId", "version", "standalone")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,FALSE)"#,
    )
    .bind(artifact_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(group_id)
    .bind(user_id)
    .bind(run_id)
    .bind(member_user_id)
    .bind(name)
    .bind(description)
    .bind(mime_type)
    .bind(size)
    .bind(hash)
    .bind(storage_key)
    .bind(root_artifact_id.as_deref())
    .bind(version)
    .execute(&mut *tx)
    .await
    .map_err(DbError::from)?;
    let _ = row;
    let artifact = AttachedArtifact {
        id: artifact_id.to_owned(),
        space_id: space_id.to_owned(),
        bot_id: Some(bot_id.to_owned()),
        group_id: group_id.map(str::to_owned),
        user_id: user_id.to_owned(),
        run_id: run_id.to_owned(),
        member_user_id: member_user_id.map(str::to_owned),
        name: name.to_owned(),
        description: description.map(str::to_owned),
        mime_type: mime_type.to_owned(),
        size,
        hash: hash.to_owned(),
        storage_key: storage_key.to_owned(),
        root_artifact_id: root_artifact_id.clone(),
        version,
    };
    also(&mut tx, &artifact).await?;
    tx.commit().await.map_err(DbError::from)?;
    let block = if is_attachment_image_mime_type(mime_type) {
        json!({
            "kind": "image",
            "artifactId": artifact_id,
            "mimeType": mime_type,
            "name": name,
        })
    } else {
        json!({
            "kind": "file",
            "artifactId": artifact_id,
            "mimeType": mime_type,
            "name": name,
            "size": size,
        })
    };
    Ok(Attached {
        artifact_id: artifact_id.to_owned(),
        block,
    })
}
