//! The call card in the chat (MTG-16): one bot message per
//! call, found by its nonce, changed under the thread lock
//! with a `thread.message.updated` event. TS source:
//! `phone-call-cards.ts`. The card is skipped once it shows
//! the call ended, unless the change cannot reopen it
//! (the line count after the end).

use std::sync::Arc;

use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;

use crate::error::Result;

/// The card's nonce in the thread: one card per call.
pub fn card_nonce(call_id: &str) -> String {
    format!("phone-call:{call_id}")
}

/// The initial card block for a dialing call.
pub fn initial_block(call_id: &str, to: &str, to_label: &str, goal: &str) -> Value {
    json!({
        "kind": "phone_call",
        "callId": call_id,
        "to": to,
        "toLabel": to_label,
        "goal": goal,
        "status": "dialing",
        "lines": 0,
    })
}

/// The phone-call block in a stored list, when present.
pub fn find_block(blocks: &[Value]) -> Option<Value> {
    blocks
        .iter()
        .find(|block| block.get("kind").and_then(Value::as_str) == Some("phone_call"))
        .cloned()
}

/// Change the call's card inside the caller's transaction
/// (the caller holds or takes the thread lock first; this
/// locks it too, which is a no-op re-lock in the same
/// transaction). `change` sees the current block and returns
/// the next one, or `None` to leave it. Returns the next
/// block and the event seq; the caller notifies the thread
/// after commit.
pub async fn change_in(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    call_id: &str,
    thread_id: &str,
    after_end: bool,
    change: &(dyn Fn(&Value) -> Option<Value> + Sync),
) -> Result<Option<(Value, i32)>> {
    crate::chat_blocks::lock_thread(conn, thread_id).await?;
    let row = sqlx::query(
        r#"SELECT id, blocks, "botId" FROM messages
            WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(thread_id)
    .bind(card_nonce(call_id))
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let message_id: String = row.try_get("id")?;
    let bot_id: Option<String> = row.try_get("botId")?;
    if bot_id.is_none() {
        return Ok(None);
    }
    let stored: Value = row.try_get("blocks")?;
    let opened = crate::run_history::open_blocks(ring, space_id, thread_id, &message_id, &stored);
    let entries = opened
        .as_array()
        .ok_or_else(|| crate::error::DbError::Message("phone call card blocks".to_owned()))?
        .clone();
    let block = find_block(&entries);
    let Some(block) = block else {
        return Ok(None);
    };
    if block.get("status").and_then(Value::as_str) == Some("ended") && !after_end {
        return Ok(None);
    }
    let Some(next) = change(&block) else {
        return Ok(None);
    };
    let changed = crate::chat_blocks::change_blocks(&opened, &message_id, |entry| {
        if entry.get("kind").and_then(Value::as_str) == Some("phone_call") {
            next.clone()
        } else {
            entry.clone()
        }
    });
    let Some(changed) = changed else {
        return Ok(None);
    };
    let sealed = crate::run_history::seal_blocks(ring, space_id, thread_id, &message_id, &changed.stored);
    sqlx::query(r#"UPDATE messages SET blocks = $2::jsonb WHERE id = $1"#)
        .bind(&message_id)
        .bind(&sealed)
        .execute(&mut *conn)
        .await?;
    let seq = crate::chat_blocks::append_event_with_run_in(
        conn,
        ring.and_then(|ring| ring.current_for_space(space_id)).as_ref(),
        space_id,
        thread_id,
        bot_id.as_deref().unwrap_or_default(),
        None,
        "thread.message.updated",
        json!({
            "messageId": message_id,
            "role": "bot",
            "blocks": changed.blocks,
        }),
    )
    .await?;
    Ok(Some((next, seq)))
}

/// Change the card in its own transaction and notify the
/// thread after commit (TS `updatePhoneCallCard`). Returns
/// the next block, when the card changed.
pub async fn update(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    call_id: &str,
    thread_id: &str,
    after_end: bool,
    change: &(dyn Fn(&Value) -> Option<Value> + Sync),
) -> Result<Option<Value>> {
    let mut tx = pool.begin().await?;
    let result = change_in(&mut tx, ring, space_id, call_id, thread_id, after_end, change).await?;
    let Some((next, seq)) = result else {
        tx.rollback().await?;
        return Ok(None);
    };
    tx.commit().await?;
    crate::chat_blocks::notify_thread(pool, thread_id, seq).await;
    Ok(Some(next))
}
