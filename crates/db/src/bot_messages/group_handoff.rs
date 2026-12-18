//! Group handoffs (MSG-27 B21-B26): TS
//! `packages/adapters/src/bots/group-handoff.ts`.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_core::bot_messages::{
    bot_message_context, bot_message_hop_exhausted,
    next_bot_message_hop, resolve_bot_address, utf16_len, BotAddress, BOT_MESSAGE_MAX_LENGTH,
    BOT_MESSAGE_TOO_LONG,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use super::{
    BotMessagesError, BotRunRef, assert_run_writable, is_retryable_conflict, post_message_in,
    read_blocks, space_key,
};
use crate::chat_blocks::{append_event_with_run_in, notify_thread, wake_run};
use crate::system_tx::{Isolation, begin};

/// One handoff request (TS `input`).
#[derive(Clone, Debug, Default)]
pub struct HandoffInput {
    pub bot_id: Option<String>,
    pub confirm_name: Option<String>,
    pub message: String,
    pub delivery_key: Option<String>,
    pub files: Vec<Value>,
}

/// The handoff outcome (TS return shape).
#[derive(Clone, Debug)]
pub struct HandoffOutcome {
    pub ok: bool,
    pub error: Option<String>,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub note: Option<String>,
    pub in_group: bool,
}

impl HandoffOutcome {
    fn refused(error: &str) -> Self {
        HandoffOutcome {
            ok: false,
            error: Some(error.to_owned()),
            bot_id: None,
            run_id: None,
            group_id: None,
            group_name: None,
            note: None,
            in_group: false,
        }
    }
}

/// Lock the space's group row (TS `lockSpaceGroup`): exactly
/// one row or the group is not this space's (`None`).
pub(crate) async fn lock_space_group(
    tx: &mut PgConnection,
    space_id: &str,
    group_id: &str,
) -> Result<bool, BotMessagesError> {
    let locked: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM chat_groups
           WHERE id = $1 AND "spaceId" = $2 FOR NO KEY UPDATE"#,
    )
    .bind(group_id)
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    Ok(locked.len() == 1)
}

/// Touch the group's `updatedAt` (TS `touchGroupUpdatedAt`).
pub(crate) async fn touch_group(
    tx: &mut PgConnection,
    group_id: &str,
) -> Result<(), BotMessagesError> {
    sqlx::query(r#"UPDATE chat_groups SET "updatedAt" = now() WHERE id = $1"#)
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

struct Committed {
    bot_id: String,
    run_id: String,
    event_seq: i32,
    thread_id: String,
    in_group: bool,
    group_name: String,
}

enum Attempt {
    Done(HandoffOutcome),
    Committed(Committed),
}

/// TS `handoffToGroupBot`.
pub async fn handoff_to_group_bot(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    group_id: &str,
    input: &HandoffInput,
    lease: Option<(&str, i32)>,
) -> Result<HandoffOutcome, BotMessagesError> {
    let text = input.message.trim();
    if text.is_empty() {
        return Ok(HandoffOutcome::refused(&format!(
            "message must contain 1 to {BOT_MESSAGE_MAX_LENGTH} characters"
        )));
    }
    if utf16_len(text) > BOT_MESSAGE_MAX_LENGTH {
        return Ok(HandoffOutcome::refused(BOT_MESSAGE_TOO_LONG));
    }
    let mut last_error = None;
    for _attempt in 0..3 {
        match handoff_attempt(pool, ring, run, group_id, input, lease, text).await {
            Ok(Attempt::Done(outcome)) => return Ok(outcome),
            Ok(Attempt::Committed(committed)) => {
                notify_thread(pool, &committed.thread_id, committed.event_seq).await;
                wake_run(pool, &committed.run_id).await;
                return Ok(HandoffOutcome {
                    ok: true,
                    error: None,
                    bot_id: Some(committed.bot_id),
                    run_id: Some(committed.run_id.clone()),
                    group_id: Some(group_id.to_owned()),
                    group_name: Some(committed.group_name),
                    note: Some(if committed.in_group {
                        "Handoff recorded. End this turn without narrating it; the next bot owns the next stage.".to_owned()
                    } else {
                        "Handoff recorded in the selected group. The next bot will reply there. Continue any independent work.".to_owned()
                    }),
                    in_group: committed.in_group,
                });
            }
            Err(BotMessagesError::Storage(ref error)) if is_retryable_conflict(error) => {
                last_error = Some(BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(
                    "transaction conflict",
                ))));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("attempts ran"))
}

#[allow(clippy::too_many_arguments)]
async fn handoff_attempt(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    group_id: &str,
    input: &HandoffInput,
    lease: Option<(&str, i32)>,
    text: &str,
) -> Result<Attempt, BotMessagesError> {
    let key = space_key(ring, &run.space_id);
    let mut tx = begin(pool, "group handoff", Isolation::ReadCommitted).await?;
    if !lock_space_group(&mut tx, &run.space_id, group_id).await? {
        return Ok(Attempt::Done(HandoffOutcome::refused("group is no longer available")));
    }
    let group = sqlx::query(
        r#"SELECT g.name, t.id AS thread_id FROM chat_groups g
           JOIN threads t ON t."groupId" = g.id
           WHERE g.id = $1 AND g."spaceId" = $2 AND g."archivedAt" IS NULL"#,
    )
    .bind(group_id)
    .bind(&run.space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(group) = group else {
        return Ok(Attempt::Done(HandoffOutcome::refused("group is no longer available")));
    };
    let group_name: String = group.try_get("name")?;
    let target_thread_id: String = group.try_get("thread_id")?;

    let mut thread_ids = vec![run.thread_id.clone(), target_thread_id.clone()];
    thread_ids.sort();
    thread_ids.dedup();
    for thread_id in &thread_ids {
        sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
    }
    let active = sqlx::query(
        r#"SELECT t."groupId" AS group_id, m.id AS source_id, m.blocks AS source_blocks
           FROM runs r
           JOIN threads t ON t.id = r."threadId"
           LEFT JOIN messages m ON m.id = r."sourceMessageId"
           WHERE r.id = $1 AND r."spaceId" = $2 AND r."threadId" = $3
             AND r."botId" = $4 AND r."userId" = $5 AND r.status = 'running'"#,
    )
    .bind(&run.id)
    .bind(&run.space_id)
    .bind(&run.thread_id)
    .bind(&run.bot_id)
    .bind(&run.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(active) = active else {
        return Ok(Attempt::Done(HandoffOutcome::refused("source run is no longer active")));
    };
    assert_run_writable(&mut tx, &run.id, lease, false).await?;
    let in_group = target_thread_id == run.thread_id;
    let source_group_id: Option<String> = active.try_get("group_id")?;
    if !in_group && source_group_id.is_some() {
        return Ok(Attempt::Done(HandoffOutcome::refused(
            "group handoffs must stay in the current group",
        )));
    }
    let member_rows = sqlx::query(
        r#"SELECT b.id, b.name FROM chat_group_members gm
           JOIN bots b ON b.id = gm."botId"
           WHERE gm."groupId" = $1 AND b."archivedAt" IS NULL
           ORDER BY gm."createdAt" ASC, gm.id ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut members: Vec<BotAddress> = Vec::with_capacity(member_rows.len());
    for row in &member_rows {
        members.push(BotAddress {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            description: None,
        });
    }
    if !members.iter().any(|member| member.id == run.bot_id) {
        return Ok(Attempt::Done(HandoffOutcome::refused(
            "source bot is no longer a group member",
        )));
    }

    let delivery_key = format!(
        "group-handoff:{}",
        if in_group {
            run.id.clone()
        } else {
            input.delivery_key.clone().unwrap_or_else(|| run.id.clone())
        }
    );
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&target_thread_id)
    .bind(&delivery_key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(existing_id) = existing {
        let next_run = sqlx::query(
            r#"SELECT id, "botId" FROM runs WHERE "sourceMessageId" = $1
               ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
        )
        .bind(&existing_id)
        .fetch_optional(&mut *tx)
        .await?;
        let event_seq: Option<i32> = sqlx::query_scalar(
            r#"SELECT seq FROM events
               WHERE "threadId" = $1 AND type = 'group.handoff'
                 AND payload @> jsonb_build_object('messageId', $2::text)
               ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&target_thread_id)
        .bind(&existing_id)
        .fetch_optional(&mut *tx)
        .await?;
        let (Some(next_run), Some(event_seq)) = (next_run, event_seq) else {
            return Ok(Attempt::Done(HandoffOutcome::refused(
                "recorded handoff is incomplete",
            )));
        };
        let next_bot_id: String = next_run.try_get("botId")?;
        let next_run_id: String = next_run.try_get("id")?;
        tx.commit().await?;
        notify_thread(pool, &target_thread_id, event_seq).await;
        wake_run(pool, &next_run_id).await;
        return Ok(Attempt::Done(HandoffOutcome {
            ok: true,
            error: None,
            bot_id: Some(next_bot_id),
            run_id: Some(next_run_id),
            group_id: Some(group_id.to_owned()),
            group_name: Some(group_name),
            note: Some(if in_group {
                "Handoff recorded. End this turn without narrating it; the next bot owns the next stage.".to_owned()
            } else {
                "Handoff recorded in the selected group. The next bot will reply there. Continue any independent work.".to_owned()
            }),
            in_group,
        }));
    }

    let Some(target) = resolve_bot_address(
        &members,
        input.bot_id.as_deref(),
        input.confirm_name.as_deref(),
    ) else {
        return Ok(Attempt::Done(HandoffOutcome::refused(
            "handoff target is not a group member",
        )));
    };
    let target_id = target.id.clone();
    if target_id == run.bot_id {
        return Ok(Attempt::Done(HandoffOutcome::refused("cannot hand off to yourself")));
    }

    let mut source_blocks: Vec<Value> = Vec::new();
    if let Ok(Some(source_id)) = active.try_get::<Option<String>, _>("source_id") {
        let stored: Value = active.try_get("source_blocks")?;
        let (opened, intact) = read_blocks(ring, &run.space_id, &run.thread_id, &source_id, &stored);
        let parses = intact
            && opened
                .iter()
                .all(|block| serde_json::from_value::<MessageBlock>(block.clone()).is_ok());
        if !parses {
            return Ok(Attempt::Done(HandoffOutcome::refused(
                "cannot verify the group handoff chain",
            )));
        }
        source_blocks = opened;
    }
    let source_hop = source_blocks
        .iter()
        .find(|block| block.get("kind").and_then(Value::as_str) == Some("handoff"))
        .and_then(|block| block.get("hop").and_then(Value::as_i64))
        .or_else(|| bot_message_context(&source_blocks).and_then(|c| c.hop));
    let hop = next_bot_message_hop(source_hop);
    if bot_message_hop_exhausted(hop) {
        return Ok(Attempt::Done(HandoffOutcome::refused(
            "group handoff limit reached for this chain; finish the current stage in the shared thread instead",
        )));
    }

    let mut blocks: Vec<Value> = vec![json!({
        "kind": "handoff",
        "fromBotId": run.bot_id,
        "toBotId": target_id,
        "text": text,
        "hop": hop,
    })];
    blocks.extend(input.files.iter().cloned());
    let blocks_value = Value::Array(blocks);
    let (message_id, _seq) = post_message_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &target_thread_id,
        "bot",
        &blocks_value,
        Some(&run.bot_id),
        None,
        if in_group { Some(run.id.as_str()) } else { None },
        None,
        Some(&delivery_key),
        true,
        Some((if in_group { lease } else { None }, false)),
    )
    .await?;
    let next_run_id = crate::reactions::create_task_run(
        &mut tx,
        ring,
        &run.space_id,
        &target_id,
        &target_thread_id,
        &run.user_id,
        text,
        "follow_up",
        &message_id,
        None,
        None,
    )
    .await
    .map_err(super::from_reaction)?;
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        &run.space_id,
        &target_thread_id,
        &run.bot_id,
        if in_group { Some(run.id.as_str()) } else { None },
        "group.handoff",
        json!({
            "messageId": message_id,
            "fromBotId": run.bot_id,
            "toBotId": target_id,
            "text": text,
        }),
    )
    .await
    .map_err(BotMessagesError::from)?;
    touch_group(&mut tx, group_id).await?;
    tx.commit().await?;
    Ok(Attempt::Committed(Committed {
        bot_id: target_id,
        run_id: next_run_id,
        event_seq,
        thread_id: target_thread_id,
        in_group,
        group_name,
    }))
}
