//! Skipped pictures (TOOL-35): TS `skipThreadImage`.

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use crate::chat_blocks::{
    append_event_with_run_in, change_blocks, is_stored_block, lock_thread, open_blocks,
    stored_blocks,
};
use crate::error::DbError;
use crate::system_tx::{Isolation, begin};

use super::{
    ReactionError, ReactionResult, ResolvedTarget, load_author, seal_blocks, space_key,
};


/// Skip one picture for the model (TS `skipThreadImage`): only
/// the message's author, thread locked. Returns the event seq,
/// or `None` when the picture was already skipped.
pub async fn skip_image(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    user_id: &str,
    target: &ResolvedTarget,
    message_id: &str,
    artifact_id: &str,
) -> ReactionResult<Option<i32>> {
    let key = space_key(ring, space_id);
    let mut tx = begin(pool, "skip a message picture", Isolation::ReadCommitted).await?;
    let not_found = || ReactionError::NotFound("Image attachment not found.".to_owned());
    if !lock_thread(&mut tx, &target.thread_id).await? {
        return Err(not_found());
    }
    let row = sqlx::query(
        r#"SELECT id, seq, blocks FROM messages
           WHERE id = $1 AND "threadId" = $2 AND role = 'user' AND "authorUserId" = $3"#,
    )
    .bind(message_id)
    .bind(&target.thread_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(not_found());
    };
    let stored_id: String = row.get("id");
    let seq: i32 = row.get("seq");
    let stored: Value = row.get("blocks");
    let opened = open_blocks(ring.map(|v| &**v), space_id, &target.thread_id, &stored_id, &stored)
        .ok()
        .filter(|opened| {
            opened
                .as_array()
                .is_some_and(|entries| entries.iter().all(is_stored_block))
        });
    let Some(opened) = opened else {
        return Err(not_found());
    };
    let blocks = stored_blocks(&opened);
    let image = blocks.iter().find(|block| {
        block.get("kind").and_then(Value::as_str) == Some("image")
            && block.get("artifactId").and_then(Value::as_str) == Some(artifact_id)
    });
    if image.is_none() {
        return Err(not_found());
    }
    let changed = change_blocks(&opened, &stored_id, |block| {
        if block.get("kind").and_then(Value::as_str) == Some("image")
            && block.get("artifactId").and_then(Value::as_str) == Some(artifact_id)
            && block.get("skipModel") != Some(&Value::Bool(true))
        {
            let mut next = block.clone();
            if let Some(object) = next.as_object_mut() {
                object.insert("skipModel".to_owned(), Value::Bool(true));
            }
            next
        } else {
            block.clone()
        }
    });
    let Some(changed) = changed else {
        tx.commit().await?;
        return Ok(None);
    };
    let bot_id = match (&target.bot_id, target.member_bot_ids.first()) {
        (Some(bot), _) => bot.clone(),
        (None, Some(bot)) => bot.clone(),
        (None, None) => {
            return Err(ReactionError::NotFound(
                "Conversation not found.".to_owned(),
            ));
        }
    };
    let sealed = seal_blocks(key.as_ref(), &stored_id, &target.thread_id, &changed.stored);
    let sealed_text = serde_json::to_string(&sealed)
        .map_err(|error| DbError::Message(format!("message blocks: {error}")))?;
    sqlx::query(r#"UPDATE messages SET blocks = $2::jsonb WHERE id = $1"#)
        .bind(&stored_id)
        .bind(&sealed_text)
        .execute(&mut *tx)
        .await?;
    let author = load_author(&mut tx, user_id).await?;
    let mut payload = serde_json::Map::new();
    payload.insert("messageId".to_owned(), json!(stored_id));
    payload.insert("seq".to_owned(), json!(seq));
    payload.insert("role".to_owned(), json!("user"));
    if let Some(author) = author {
        payload.insert("author".to_owned(), author);
    }
    payload.insert("blocks".to_owned(), changed.blocks);
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        space_id,
        &target.thread_id,
        &bot_id,
        None,
        "thread.message.updated",
        Value::Object(payload),
    )
    .await?;
    tx.commit().await?;
    Ok(Some(event_seq))
}
