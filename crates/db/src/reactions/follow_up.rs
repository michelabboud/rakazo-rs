//! Group follow-ups and the takeover hand-back (TOOL-35):
//! TS `threads.followUp`'s group path and
//! `answerTakeoverRequest` with reason `done`, minus the
//! computer-lease release TOOL-32 owns.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use crate::chat_blocks::{
    append_event_with_run_in, change_blocks, lock_thread, new_id, open_blocks, stored_blocks,
};
use crate::error::DbError;
use crate::system_tx::{Isolation, begin};

use super::{
    QUEUE_HOLDING_RUN_STATUSES, ReactionError, ReactionResult, create_task_run, load_author,
    lock_space_group, post_user_message_in, seal_blocks, space_key, touch_group,
};

/// What a committed group follow-up did next: the message, its
/// event, and the new run when the chat was idle (the caller
/// wakes it and notifies).
#[derive(Clone, Debug)]
pub struct GroupFollowUpOutcome {
    pub message_id: String,
    pub created_at: DateTime<Utc>,
    pub event_seq: i32,
    pub new_run_id: Option<String>,
}

/// Follow up in a group chat (TS `threads.followUp` group path):
/// the same nonce is already done; the first member takes the
/// message, starting a `follow_up` run when idle, else steering
/// the same person's run or waiting unclaimed for another's.
#[allow(clippy::too_many_arguments)]
pub async fn follow_up_group(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    user_id: &str,
    group_id: &str,
    thread_id: &str,
    text: &str,
    client_nonce: Option<&str>,
) -> ReactionResult<Option<GroupFollowUpOutcome>> {
    let key = space_key(ring, space_id);
    let mut tx = begin(pool, "group follow-up", Isolation::ReadCommitted).await?;
    if let Some(nonce) = client_nonce {
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(thread_id)
        .bind(nonce)
        .fetch_optional(&mut *tx)
        .await?;
        if existing.is_some() {
            tx.commit().await?;
            return Ok(None);
        }
    }
    lock_space_group(&mut tx, space_id, group_id).await?;
    let group: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM chat_groups g
           WHERE g.id = $1 AND g."spaceId" = $2 AND g."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $3 AND t."groupId" = g.id)"#,
    )
    .bind(group_id)
    .bind(space_id)
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    if group.is_none() {
        return Err(ReactionError::Isolation);
    }
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT "botId" FROM chat_group_members
           WHERE "groupId" = $1 ORDER BY "createdAt" ASC, "botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    let Some(bot_id) = members.first().cloned() else {
        return Err(ReactionError::Isolation);
    };
    let blocks = json!([{ "kind": "text", "text": text }]);
    let message = post_user_message_in(
        &mut tx,
        key.as_ref(),
        thread_id,
        user_id,
        &blocks,
        None,
        client_nonce,
    )
    .await?;
    let author = load_author(&mut tx, user_id).await?;
    let active = sqlx::query(
        r#"SELECT id, "userId" FROM runs
           WHERE "threadId" = $1 AND "botId" = $2 AND status = ANY($3) LIMIT 1"#,
    )
    .bind(thread_id)
    .bind(&bot_id)
    .bind(QUEUE_HOLDING_RUN_STATUSES)
    .fetch_optional(&mut *tx)
    .await?;
    let mut new_run_id: Option<String> = None;
    let mut event_run_id: Option<String> = None;
    match &active {
        None => {
            let run_id = create_task_run(
                &mut tx,
                ring,
                space_id,
                &bot_id,
                thread_id,
                user_id,
                text,
                "follow_up",
                &message.id,
                None,
                None,
            )
            .await?;
            sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                .bind(&run_id)
                .bind(&message.id)
                .execute(&mut *tx)
                .await?;
            event_run_id = Some(run_id.clone());
            new_run_id = Some(run_id);
        }
        Some(active_row) => {
            let active_id: String = active_row.get("id");
            let active_user: String = active_row.get("userId");
            let own_run_id = if active_user == user_id {
                event_run_id = Some(active_id.clone());
                Some(active_id.as_str())
            } else {
                None
            };
            sqlx::query(
                r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "runId", "claimedAt", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, NULL, now())"#,
            )
            .bind(new_id("steer"))
            .bind(&message.id)
            .bind(&bot_id)
            .bind(user_id)
            .bind(own_run_id)
            .execute(&mut *tx)
            .await?;
            if let Some(own) = own_run_id {
                sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                    .bind(own)
                    .bind(&message.id)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    let mut payload = serde_json::Map::new();
    payload.insert("messageId".to_owned(), json!(message.id));
    payload.insert("role".to_owned(), json!("user"));
    payload.insert("blocks".to_owned(), blocks);
    if let Some(author) = author {
        payload.insert("author".to_owned(), author);
    }
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        space_id,
        thread_id,
        &bot_id,
        event_run_id.as_deref(),
        "thread.message.created",
        Value::Object(payload),
    )
    .await?;
    touch_group(&mut tx, group_id).await?;
    tx.commit().await?;
    Ok(Some(GroupFollowUpOutcome {
        message_id: message.id,
        created_at: message.created_at,
        event_seq,
        new_run_id,
    }))
}

/// A pending takeover computer card still asking its person
/// (TS `isPendingTakeoverComputer`).
fn is_pending_takeover_computer(block: &Value) -> bool {
    block.get("kind").and_then(Value::as_str) == Some("computer")
        && block.get("state").and_then(Value::as_str) == Some("Needs you")
}

/// The run's bot messages with their opened blocks (TS
/// `hasPendingTakeoverCard` / settle reads).
async fn run_bot_messages(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    run_id: &str,
) -> ReactionResult<Vec<(String, Value)>> {
    let rows = sqlx::query(
        r#"SELECT id, blocks FROM messages
           WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot'"#,
    )
    .bind(thread_id)
    .bind(run_id)
    .fetch_all(&mut *tx)
    .await?;
    let mut messages = Vec::with_capacity(rows.len());
    for row in &rows {
        let message_id: String = row.get("id");
        let stored: Value = row.get("blocks");
        if let Ok(opened) = open_blocks(
            ring.map(|v| &**v),
            space_id,
            thread_id,
            &message_id,
            &stored,
        ) {
            messages.push((message_id, opened));
        }
    }
    Ok(messages)
}

/// Answer a waiting takeover as done (TS
/// `answerTakeoverRequest` with reason `done`, minus the
/// computer-lease release TOOL-32 owns): the run resumes from
/// the `takeover` checkpoint, its pending computer cards
/// settle to Done, and the release lands as an event. Only the
/// run's own pending card answers, once. Returns whether it
/// applied.
pub async fn answer_takeover_done(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    bot_id: &str,
    run_id: &str,
) -> ReactionResult<bool> {
    answer_takeover_request(pool, ring, space_id, bot_id, run_id, "done").await
}

/// Answer a waiting takeover (TS `answerTakeoverRequest`):
/// the run resumes from the `takeover` checkpoint (`done`) or
/// `takeover-skipped` (`skipped`), its pending computer cards
/// settle, and the release lands as an event. Only the run's own
/// pending card answers, once.
pub async fn answer_takeover_request(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    bot_id: &str,
    run_id: &str,
    reason: &str,
) -> ReactionResult<bool> {
    let checkpoint = if reason == "skipped" {
        "takeover-skipped"
    } else {
        "takeover"
    };
    let settled_state = if reason == "skipped" || reason == "expired" {
        "Skipped"
    } else {
        "Done"
    };
    let key = space_key(ring, space_id);
    let mut tx = begin(pool, "answer a takeover request", Isolation::ReadCommitted).await?;
    let run: Option<String> = sqlx::query_scalar(
        r#"SELECT "threadId" FROM runs WHERE id = $1 AND "spaceId" = $2 AND "botId" = $3"#,
    )
    .bind(run_id)
    .bind(space_id)
    .bind(bot_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(thread_id) = run else {
        return Ok(false);
    };
    if !lock_thread(&mut tx, &thread_id).await? {
        return Ok(false);
    }
    let messages = run_bot_messages(&mut tx, ring, space_id, &thread_id, run_id).await?;
    let has_pending = messages.iter().any(|(_, opened)| {
        stored_blocks(opened)
            .iter()
            .any(is_pending_takeover_computer)
    });
    if !has_pending {
        return Ok(false);
    }
    let resumed = sqlx::query(
        r#"UPDATE runs SET status = 'queued', checkpoint = $2
           WHERE id = $1 AND status = 'waiting_takeover'"#,
    )
    .bind(run_id)
    .bind(checkpoint)
    .execute(&mut *tx)
    .await?;
    let was_waiting = resumed.rows_affected() == 1;
    if !was_waiting {
        // A run still preparing its pause holds its lease; the
        // checkpoint stamp lets it continue.
        let stamped = sqlx::query(
            r#"UPDATE runs SET checkpoint = $2
               WHERE id = $1 AND status IN ('leased', 'running')"#,
        )
        .bind(run_id)
        .bind(checkpoint)
        .execute(&mut *tx)
        .await?;
        if stamped.rows_affected() != 1 {
            return Ok(false);
        }
    } else {
        sqlx::query(
            r#"UPDATE rakazo_runs SET status = 'queued', updated_at = now()
               WHERE run_id = $1 AND status = 'waiting_takeover'"#,
        )
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    }
    for (message_id, opened) in &messages {
        let changed = change_blocks(opened, message_id, |block| {
            if is_pending_takeover_computer(block) {
                let mut next = block.clone();
                if let Some(object) = next.as_object_mut() {
                    object.insert("state".to_owned(), json!(settled_state));
                }
                next
            } else {
                block.clone()
            }
        });
        let Some(changed) = changed else {
            continue;
        };
        let sealed = seal_blocks(key.as_ref(), message_id, &thread_id, &changed.stored);
        let sealed_text = serde_json::to_string(&sealed)
            .map_err(|error| DbError::Message(format!("message blocks: {error}")))?;
        sqlx::query(r#"UPDATE messages SET blocks = $2::jsonb WHERE id = $1"#)
            .bind(message_id)
            .bind(&sealed_text)
            .execute(&mut *tx)
            .await?;
        append_event_with_run_in(
            &mut tx,
            key.as_ref(),
            space_id,
            &thread_id,
            bot_id,
            Some(run_id),
            "thread.message.updated",
            json!({
                "messageId": message_id,
                "role": "bot",
                "blocks": changed.blocks,
            }),
        )
        .await?;
    }
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        space_id,
        &thread_id,
        bot_id,
        Some(run_id),
        "computer.takeover.released",
        json!({
            "holder": "none",
            "leaseId": Value::Null,
            "reason": reason,
            "answered": true,
        }),
    )
    .await?;
    tx.commit().await?;
    crate::chat_blocks::notify_thread(pool, &thread_id, event_seq).await;
    Ok(true)
}
