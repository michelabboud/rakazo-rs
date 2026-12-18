//! Posting into a group (MSG-27 B27-B29): TS
//! `packages/adapters/src/bots/group-post.ts`.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::bot_messages::{utf16_len, BOT_MESSAGE_MAX_LENGTH, BOT_MESSAGE_TOO_LONG};
use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use super::{
    BotMessagesError, BotRunRef, assert_run_writable, is_retryable_conflict,
    is_unique_violation, post_message_in, space_key,
};
use super::group_handoff::{lock_space_group, touch_group};
use crate::chat_blocks::{append_event_in, notify_thread};
use crate::system_tx::{Isolation, begin};

/// How the posting bot names the group (TS `ref`).
#[derive(Clone, Debug, Default)]
pub struct PostGroupRef {
    pub group_id: Option<String>,
    pub group_name: Option<String>,
}

/// A group the bot may post into.
#[derive(Clone, Debug)]
pub struct PostableGroup {
    pub id: String,
    pub name: String,
}

/// TS `findPostableGroup`: a group the bot belongs to, by id
/// or exact name, other than the one this run is in.
pub async fn find_postable_group(
    pool: &PgPool,
    run: &BotRunRef,
    reference: &PostGroupRef,
) -> Result<Result<PostableGroup, String>, BotMessagesError> {
    if reference.group_id.is_some() && reference.group_name.is_some() {
        return Ok(Err("pass group_id or group_name, not both".to_owned()));
    }
    if reference.group_id.is_none() && reference.group_name.is_none() {
        return Ok(Err("pass group_id or group_name".to_owned()));
    }
    let named_id = reference.group_id.as_deref();
    let named_name = reference.group_name.as_deref();
    let rows = sqlx::query(
        r#"SELECT g.id, g.name, t.id AS thread_id FROM chat_groups g
           JOIN threads t ON t."groupId" = g.id
           WHERE g."spaceId" = $1 AND g."archivedAt" IS NULL
             AND ($2::text IS NOT NULL AND g.id = $2
                  OR $2::text IS NULL AND g.name = $3)
             AND EXISTS (SELECT 1 FROM chat_group_members gm
                         JOIN bots b ON b.id = gm."botId"
                         WHERE gm."groupId" = g.id AND gm."botId" = $4
                           AND b."archivedAt" IS NULL)
           LIMIT 2"#,
    )
    .bind(&run.space_id)
    .bind(named_id)
    .bind(named_name)
    .bind(&run.bot_id)
    .fetch_all(pool)
    .await?;
    if rows.len() > 1 {
        return Ok(Err(format!(
            "more than one of your groups is named \"{}\"; pass group_id",
            named_name.unwrap_or_default()
        )));
    }
    if rows.is_empty() {
        let exists: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM chat_groups
               WHERE "spaceId" = $1 AND "archivedAt" IS NULL
                 AND EXISTS (SELECT 1 FROM threads t WHERE t."groupId" = chat_groups.id)
                 AND ($2::text IS NOT NULL AND id = $2
                      OR $2::text IS NULL AND name = $3)
               LIMIT 1"#,
        )
        .bind(&run.space_id)
        .bind(named_id)
        .bind(named_name)
        .fetch_optional(pool)
        .await?;
        if exists.is_some() {
            return Ok(Err("you are not a member of that group".to_owned()));
        }
        return Ok(Err(match named_id {
            Some(_) => "no group with that id".to_owned(),
            None => format!("no group named \"{}\"", named_name.unwrap_or_default()),
        }));
    }
    let row = &rows[0];
    let thread_id: String = row.try_get("thread_id")?;
    if thread_id == run.thread_id {
        return Ok(Err("you are already in this group; reply here instead".to_owned()));
    }
    Ok(Ok(PostableGroup {
        id: row.try_get("id")?,
        name: row.try_get("name")?,
    }))
}

/// One group post (TS `input`).
#[derive(Clone, Debug, Default)]
pub struct PostToGroupInput {
    pub message: String,
    pub delivery_key: Option<String>,
    pub files: Vec<Value>,
}

/// The post outcome (TS return shape).
#[derive(Clone, Debug)]
pub struct PostOutcome {
    pub ok: bool,
    pub error: Option<String>,
    pub group: Option<String>,
    pub message_id: Option<String>,
    pub note: Option<String>,
}

impl PostOutcome {
    fn refused(error: &str) -> Self {
        PostOutcome {
            ok: false,
            error: Some(error.to_owned()),
            group: None,
            message_id: None,
            note: None,
        }
    }

    fn posted(group: &PostableGroup, message_id: &str) -> Self {
        PostOutcome {
            ok: true,
            error: None,
            group: Some(group.name.clone()),
            message_id: Some(message_id.to_owned()),
            note: Some(format!("Posted in {}. It started no member.", group.name)),
        }
    }
}

/// TS `postToGroup`: posts as the bot's own message and
/// starts no member; a replayed delivery key returns the
/// first post.
pub async fn post_to_group(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    group: &PostableGroup,
    input: &PostToGroupInput,
    lease: Option<(&str, i32)>,
) -> Result<PostOutcome, BotMessagesError> {
    let text = input.message.trim();
    if text.is_empty() {
        return Ok(PostOutcome::refused("message is required"));
    }
    if utf16_len(text) > BOT_MESSAGE_MAX_LENGTH {
        return Ok(PostOutcome::refused(BOT_MESSAGE_TOO_LONG));
    }
    let client_nonce = input
        .delivery_key
        .as_deref()
        .map(|key| format!("group-post:{key}"));
    let mut last_error = None;
    for _attempt in 0..3 {
        match post_attempt(pool, ring, run, group, input, lease, text, client_nonce.as_deref()).await {
            Ok(Posted::Created { message_id, thread_id, event_seq }) => {
                notify_thread(pool, &thread_id, event_seq).await;
                return Ok(PostOutcome::posted(group, &message_id));
            }
            Ok(Posted::Existing(message_id)) => {
                return Ok(PostOutcome::posted(group, &message_id));
            }
            Ok(Posted::Refused(error)) => return Ok(PostOutcome::refused(&error)),
            Err(BotMessagesError::Storage(ref error)) if is_retryable_conflict(error) => {
                last_error = Some(BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(
                    "transaction conflict",
                ))));
            }
            Err(BotMessagesError::Storage(ref error))
                if client_nonce.is_some() && is_unique_violation(error) =>
            {
                let winner: Option<String> = sqlx::query_scalar(
                    r#"SELECT m.id FROM messages m
                       JOIN threads t ON t.id = m."threadId"
                       WHERE m."clientNonce" = $1 AND t."groupId" = $2 LIMIT 1"#,
                )
                .bind(client_nonce.as_deref())
                .bind(&group.id)
                .fetch_optional(pool)
                .await?;
                match winner {
                    Some(message_id) => return Ok(PostOutcome::posted(group, &message_id)),
                    None => {
                        return Err(BotMessagesError::Storage(sqlx::Error::Io(
                            std::io::Error::other("posting failed"),
                        )))
                    }
                }
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("attempts ran"))
}

enum Posted {
    Created { message_id: String, thread_id: String, event_seq: i32 },
    Existing(String),
    Refused(String),
}

#[allow(clippy::too_many_arguments)]
async fn post_attempt(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    group: &PostableGroup,
    input: &PostToGroupInput,
    lease: Option<(&str, i32)>,
    text: &str,
    client_nonce: Option<&str>,
) -> Result<Posted, BotMessagesError> {
    let key = space_key(ring, &run.space_id);
    let mut tx = begin(pool, "group post", Isolation::ReadCommitted).await?;
    if !lock_space_group(&mut tx, &run.space_id, &group.id).await? {
        return Ok(Posted::Refused("that group is no longer available".to_owned()));
    }
    let current = sqlx::query(
        r#"SELECT t.id AS thread_id FROM chat_groups g
           JOIN threads t ON t."groupId" = g.id
           WHERE g.id = $1 AND g."spaceId" = $2 AND g."archivedAt" IS NULL"#,
    )
    .bind(&group.id)
    .bind(&run.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(current) = current else {
        return Ok(Posted::Refused("that group is no longer available".to_owned()));
    };
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT gm.id FROM chat_group_members gm
           JOIN bots b ON b.id = gm."botId"
           WHERE gm."groupId" = $1 AND gm."botId" = $2 AND b."archivedAt" IS NULL LIMIT 1"#,
    )
    .bind(&group.id)
    .bind(&run.bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    if member.is_none() {
        return Ok(Posted::Refused("you are not a member of that group".to_owned()));
    }
    let thread_id: String = current.try_get("thread_id")?;
    sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
        .bind(&thread_id)
        .execute(&mut *tx)
        .await?;
    if let Some(nonce) = client_nonce {
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(&thread_id)
        .bind(nonce)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(message_id) = existing {
            tx.commit().await?;
            return Ok(Posted::Existing(message_id));
        }
    }
    assert_run_writable(&mut tx, &run.id, lease, false).await?;
    let mut blocks: Vec<Value> = vec![json!({ "kind": "text", "text": text })];
    blocks.extend(input.files.iter().cloned());
    let blocks_value = Value::Array(blocks);
    let (message_id, _seq) = post_message_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &thread_id,
        "bot",
        &blocks_value,
        Some(&run.bot_id),
        None,
        None,
        None,
        client_nonce,
        true,
        None,
    )
    .await?;
    let event_seq = append_event_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &thread_id,
        &run.bot_id,
        "thread.message.created",
        json!({
            "messageId": message_id,
            "role": "bot",
            "blocks": blocks_value,
        }),
    )
    .await
    .map_err(BotMessagesError::from)?;
    touch_group(&mut tx, &group.id).await?;
    tx.commit().await?;
    Ok(Posted::Created {
        message_id,
        thread_id,
        event_seq,
    })
}
