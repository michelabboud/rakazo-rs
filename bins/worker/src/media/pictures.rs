//! Attached pictures for image edits (PAG-16 J1/J2): the newest
//! message this run took in that carries images — the triggering
//! message, replies to the question it answered, anything sent in
//! while it worked, and for a helper the messages it started
//! with — newest four, read from the artifact store and converted
//! with the render helper's `edit_picture` (GIF becomes a still
//! PNG). TS root: `attachedPictureIds` / `attachedSourceImages`
//! in `run-tools-files.ts` over `loadRunSourceAttachmentMessages`.

use std::sync::Arc;

use rakazo_adapters::media::SourceImage;
use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_attachments::is_attachment_image_mime_type;
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::content_read::{ContentSource, open_json};
use rakazo_page_kit::Render;
use serde_json::Value;
use sqlx::{PgPool, Row};

/// Most input pictures one edit takes (J1).
pub const SOURCE_IMAGES_MAX: usize = 4;
/// Input and converted pictures together stay under this (J1).
pub const SOURCE_IMAGES_MAX_BYTES: usize = 20 * 1024 * 1024;
/// "The attached pictures are too large to edit: together they are over 20 MB."
pub const PICTURES_TOO_LARGE: &str =
    "The attached pictures are too large to edit: together they are over 20 MB.";
/// "An attached picture could not be read."
pub const PICTURE_UNREADABLE: &str = "An attached picture could not be read.";

/// Model-visible picture ids of one stored message (TS
/// `modelPictureIds`): image blocks the model may see, in order.
fn model_picture_ids(blocks: &Value) -> Vec<String> {
    let Some(blocks) = blocks.as_array() else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for block in blocks {
        if block.get("kind").and_then(Value::as_str) != Some("image") {
            continue;
        }
        // `skipModel` is the mark-up tool's opt-out (PAG-6).
        if block.get("skipModel").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(id) = block.get("artifactId").and_then(Value::as_str) {
            ids.push(id.to_owned());
        }
    }
    ids
}

async fn message_picture_ids(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    blocks: &Value,
) -> Vec<String> {
    let opened = open_json(
        ContentSource::Pool(pool),
        ring.map(Arc::as_ref),
        space_id,
        &ContentLocation {
            table: "messages".to_owned(),
            column: "blocks".to_owned(),
            row_id: message_id.to_owned(),
            owner: thread_id.to_owned(),
        },
        blocks.clone(),
    )
    .await;
    match opened {
        Ok(blocks) => model_picture_ids(&blocks),
        Err(error) => {
            tracing::warn!(%error, message_id, "media.attached_pictures_unreadable");
            Vec::new()
        }
    }
}

/// The newest four picture ids among the messages this run took
/// in (J1): the triggering message, replies to its question,
/// steering sent while it worked, and — for a background helper —
/// the messages it started with, ahead of those.
#[allow(clippy::too_many_arguments)]
pub async fn attached_picture_ids(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    run_id: &str,
    source_message_id: Option<&str>,
    trigger: &str,
) -> Result<Vec<String>, String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Some(source_message_id) = source_message_id {
        candidates.push(source_message_id.to_owned());
    }
    let steering: Vec<String> = sqlx::query_scalar(
        r#"SELECT "messageId" FROM steering_messages
           WHERE "runId" = $1 AND "claimedAt" IS NOT NULL"#,
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    candidates.extend(steering);

    let mut rows: Vec<(String, Value)> = Vec::new();
    // A helper starts from a message nobody sent it (TS helper
    // load): those come first, then the candidates above.
    if trigger == rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER {
        let started: Vec<(String, Value)> = sqlx::query_as(
            r#"SELECT id, blocks FROM messages
               WHERE "threadId" = $1 AND role = 'user' AND "runId" = $2
               ORDER BY seq ASC"#,
        )
        .bind(thread_id)
        .bind(run_id)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
        rows.extend(started);
    }
    if !candidates.is_empty() {
        let found: Vec<(String, Value)> = sqlx::query_as(
            r#"SELECT id, blocks FROM messages
               WHERE "threadId" = $1 AND role = 'user' AND id = ANY($2)
               ORDER BY seq ASC"#,
        )
        .bind(thread_id)
        .bind(&candidates)
        .fetch_all(pool)
        .await
        .map_err(|error| error.to_string())?;
        rows.extend(found);
    }

    let mut newest: Vec<String> = Vec::new();
    for (message_id, blocks) in &rows {
        let ids = message_picture_ids(pool, ring, space_id, thread_id, message_id, blocks).await;
        if !ids.is_empty() {
            newest = ids;
        }
    }
    newest.truncate(SOURCE_IMAGES_MAX);
    Ok(newest)
}

/// Read and convert the attached pictures (J2): non-picture
/// artifacts are skipped; a missing, unreadable, or unconvertible
/// picture refuses the edit with the reader text. File bytes
/// never enter the logs.
pub async fn attached_source_images(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    files: &ArtifactFiles,
    render: &dyn Render,
    space_id: &str,
    ids: &[String],
) -> Result<Vec<SourceImage>, String> {
    let mut images: Vec<SourceImage> = Vec::new();
    let mut total_bytes: usize = 0;
    for id in ids.iter().take(SOURCE_IMAGES_MAX) {
        let row = sqlx::query(
            r#"SELECT "mimeType" AS mime_type, "storageKey" AS storage_key, size::bigint AS size
               FROM artifacts WHERE id = $1 AND "spaceId" = $2"#,
        )
        .bind(id)
        .bind(space_id)
        .fetch_optional(pool)
        .await
        .map_err(|error| error.to_string())?;
        let Some(row) = row else {
            return Err(PICTURE_UNREADABLE.to_owned());
        };
        let mime_type: String = row
            .try_get("mime_type")
            .map_err(|_| PICTURE_UNREADABLE.to_owned())?;
        if !is_attachment_image_mime_type(&mime_type) {
            continue;
        }
        let size: i64 = row
            .try_get("size")
            .map_err(|_| PICTURE_UNREADABLE.to_owned())?;
        if total_bytes + (size.max(0) as usize) > SOURCE_IMAGES_MAX_BYTES {
            return Err(PICTURES_TOO_LARGE.to_owned());
        }
        let storage_key: String = row
            .try_get("storage_key")
            .map_err(|_| PICTURE_UNREADABLE.to_owned())?;
        let bytes = files
            .read_bytes(pool, ring.map(Arc::as_ref), space_id, &storage_key)
            .await
            .map_err(|error| {
                tracing::warn!(%error, artifact_id = %id, "media.attached_picture_read_failed");
                PICTURE_UNREADABLE.to_owned()
            })?;
        total_bytes += bytes.len();
        if total_bytes > SOURCE_IMAGES_MAX_BYTES {
            return Err(PICTURES_TOO_LARGE.to_owned());
        }
        let edited = render.edit_picture(&bytes, &mime_type).await.map_err(|error| {
            tracing::warn!(%error, artifact_id = %id, "media.attached_picture_edit_failed");
            PICTURE_UNREADABLE.to_owned()
        })?;
        total_bytes += edited.bytes.len();
        if total_bytes > SOURCE_IMAGES_MAX_BYTES {
            return Err(PICTURES_TOO_LARGE.to_owned());
        }
        images.push(SourceImage {
            bytes: edited.bytes,
            mime_type: edited.mime_type,
        });
    }
    Ok(images)
}
