//! Stored message blocks changed or posted inside a caller-owned
//! transaction (ACC-8 step 2), mirroring the TS mechanics in
//! packages/db/src/threads/message-blocks.ts, messages.ts and
//! events.ts: entries without a text `kind` are written back as they
//! were and left out of the reader's block list; sequence numbers come
//! from the thread row counters; unread marking and the read advance
//! ride the same transaction; the realtime notify and the run wake
//! happen only after commit.

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_auth::content_rows::ContentKeyRing;

use crate::error::{DbError, Result};

fn warn_dropped(message_id: &str, dropped: usize) {
    tracing::warn!(
        class = "json_column",
        table = "messages",
        column = "blocks",
        id = %message_id,
        dropped = dropped as i64,
        "stored message blocks hold entries that are not blocks; reading the rest"
    );
}

/// Row id for a row this module inserts (the API store's durable-id
/// shape: OS-random through the session-token generator, with a
/// counter fallback that never repeats in-process).
pub fn new_id(prefix: &str) -> String {
    if let Ok(token) = rakazo_auth::generate_session_token() {
        let short: String = token.chars().take(24).collect();
        return format!("{prefix}_{short}");
    }
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(format!("{prefix}:{}:{nanos}:{n}", std::process::id()).as_bytes());
    let hex: String = digest.iter().take(12).map(|b| format!("{b:02x}")).collect();
    format!("{prefix}_{hex}")
}

/// TS `isStoredBlock`: an object that names its kind.
pub fn is_stored_block(entry: &Value) -> bool {
    entry
        .as_object()
        .is_some_and(|object| object.get("kind").is_some_and(|kind| kind.is_string()))
}

/// The `kind` a stored entry names, when it is a block.
pub fn block_kind(entry: &Value) -> Option<&str> {
    if is_stored_block(entry) {
        entry.get("kind").and_then(Value::as_str)
    } else {
        None
    }
}

/// TS `storedMessageBlocks`: the entries that are blocks, in order.
pub fn stored_blocks(stored: &Value) -> Vec<Value> {
    match stored.as_array() {
        Some(entries) => entries
            .iter()
            .filter(|e| is_stored_block(e))
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

/// The result of [`change_blocks`]: `stored` is the row's own list
/// with only the changed blocks replaced (entries a read drops are
/// written back as they were); `blocks` is the same list as readers
/// see it. Both are plaintext values; the caller seals `stored` for
/// the row and `blocks` rides the event payload.
#[derive(Clone, Debug)]
pub struct ChangedBlocks {
    pub stored: Value,
    pub blocks: Value,
}

/// TS `changeMessageBlocks` over the opened (plaintext) stored value.
/// `None` when the row holds no list or `change` returned every block
/// itself: there is nothing to write.
pub fn change_blocks<F>(stored: &Value, message_id: &str, mut change: F) -> Option<ChangedBlocks>
where
    F: FnMut(&Value) -> Value,
{
    let entries = stored.as_array()?;
    let mut changed = false;
    let mut blocks: Vec<Value> = Vec::new();
    let mut next_stored: Vec<Value> = Vec::with_capacity(entries.len());
    for entry in entries {
        if !is_stored_block(entry) {
            next_stored.push(entry.clone());
            continue;
        }
        let next = change(entry);
        if next != *entry {
            changed = true;
        }
        blocks.push(next.clone());
        next_stored.push(next);
    }
    if blocks.len() < next_stored.len() {
        warn_dropped(message_id, next_stored.len() - blocks.len());
    }
    changed.then(|| ChangedBlocks {
        stored: Value::Array(next_stored),
        blocks: Value::Array(blocks),
    })
}

/// Open one stored `messages.blocks` value. Plaintext rows pass
/// through; sealed rows need the ring's registered space keys.
pub fn open_blocks(
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Result<Value> {
    let Some(ring) = ring else {
        return Ok(stored.clone());
    };
    let location = ContentLocation {
        table: "messages".to_owned(),
        column: "blocks".to_owned(),
        row_id: message_id.to_owned(),
        owner: thread_id.to_owned(),
    };
    rakazo_auth::content_rows::open_json_located(ring, &location, space_id, stored)
        .map_err(|error| DbError::Message(format!("stored message blocks: {error}")))
}

fn seal_for(
    key: Option<&DataKey>,
    table: &str,
    column: &str,
    row_id: &str,
    owner: &str,
    value: &Value,
) -> Value {
    match key {
        Some(key) => {
            let location = ContentLocation {
                table: table.to_owned(),
                column: column.to_owned(),
                row_id: row_id.to_owned(),
                owner: owner.to_owned(),
            };
            if table == "messages" {
                rakazo_auth::content_rows::seal_message_blocks(key, &location, value)
            } else {
                rakazo_auth::content_rows::seal_event_payload(key, &location, value)
            }
        }
        None => value.clone(),
    }
}

/// Lock the thread row (the onboarding transactions' first step).
/// `false` when the thread is gone.
pub async fn lock_thread(conn: &mut PgConnection, thread_id: &str) -> Result<bool> {
    let found: Option<String> =
        sqlx::query_scalar(r#"SELECT id FROM threads WHERE id = $1 FOR UPDATE"#)
            .bind(thread_id)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(found.is_some())
}

async fn alloc_seq(conn: &mut PgConnection, thread_id: &str, column: &'static str) -> Result<i32> {
    let sql = sqlx::AssertSqlSafe(format!(
        r#"UPDATE threads SET "{column}" = "{column}" + 1 WHERE id = $1 RETURNING "{column}" - 1"#
    ));
    let seq: i32 = sqlx::query_scalar(sql)
        .bind(thread_id)
        .fetch_one(&mut *conn)
        .await?;
    Ok(seq)
}

/// TS `markThreadUnreadForMembers`: every space member but the author
/// gets an unread row (private chats only their member's).
pub async fn mark_unread_for_members(
    conn: &mut PgConnection,
    thread_id: &str,
    space_id: &str,
    seq: i32,
    except_user_id: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO thread_reads ("threadId", "userId", "spaceId", unread, "lastReadSeq")
           SELECT $1, m."userId", m."spaceId", true, $3::int - 1
           FROM space_members m
           LEFT JOIN threads t ON t.id = $1
           WHERE m."spaceId" = $2 AND m."userId" <> $4
             AND (t."memberUserId" IS NULL OR t."memberUserId" = m."userId")
           ON CONFLICT ("threadId", "userId") DO UPDATE SET unread = true"#,
    )
    .bind(thread_id)
    .bind(space_id)
    .bind(seq)
    .bind(except_user_id.unwrap_or(""))
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// What one [`post_in`] committed: the message and its event.
#[derive(Clone, Debug)]
pub struct Posted {
    pub message_id: String,
    pub seq: i32,
    pub event_seq: i32,
}

/// Post one bot message and its event inside the caller's transaction
/// (TS `createThreadMessageInTransaction` + `appendEventInTransaction`
/// for the onboarding `post`). The caller holds the thread lock and
/// notifies after commit. `blocks` is the plaintext JSON array.
#[allow(clippy::too_many_arguments)]
pub async fn post_in(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    blocks: &Value,
    mark_unread: bool,
    event_type: &str,
) -> Result<Posted> {
    let seq = alloc_seq(conn, thread_id, "nextMessageSeq").await?;
    if mark_unread {
        mark_unread_for_members(conn, thread_id, space_id, seq, None).await?;
    }
    let message_id = new_id("msg");
    let sealed_blocks = seal_for(key, "messages", "blocks", &message_id, thread_id, blocks);
    let search_tokens: Vec<i32> = match key {
        Some(key) => rakazo_auth::content_rows::message_search_tokens(key, blocks, None),
        None => Vec::new(),
    };
    let blocks_text = serde_json::to_string(&sealed_blocks)
        .map_err(|error| DbError::Message(format!("message blocks: {error}")))?;
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId",
                                 "replyToMessageId", "replyQuote", "replyQuotes", "runId",
                                 "clientNonce", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'bot', $4::jsonb, $5, NULL, NULL, NULL, NULL, NULL, NULL, $6, now())"#,
    )
    .bind(&message_id)
    .bind(thread_id)
    .bind(seq)
    .bind(&blocks_text)
    .bind(bot_id)
    .bind(&search_tokens)
    .execute(&mut *conn)
    .await?;
    let event_seq = append_event_in(
        conn,
        key,
        space_id,
        thread_id,
        bot_id,
        event_type,
        serde_json::json!({
            "messageId": message_id,
            "role": "bot",
            "blocks": blocks,
        }),
    )
    .await?;
    Ok(Posted {
        message_id,
        seq,
        event_seq,
    })
}

/// Append one event inside the caller's transaction (TS
/// `appendEventInTransaction` without a run): allocates the event
/// seq from the thread row and seals the payload for its own row.
pub async fn append_event_in(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    event_type: &str,
    payload: Value,
) -> Result<i32> {
    append_event_with_run_in(
        conn, key, space_id, thread_id, bot_id, None, event_type, payload,
    )
    .await
}

/// Append one event carrying a run id inside the caller's
/// transaction (TS `appendEventInTransaction` with `runId`).
#[allow(clippy::too_many_arguments)]
pub async fn append_event_with_run_in(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    run_id: Option<&str>,
    event_type: &str,
    payload: Value,
) -> Result<i32> {
    let seq = alloc_seq(conn, thread_id, "nextEventSeq").await?;
    let event_id = new_id("evt");
    let sealed = seal_for(key, "events", "payload", &event_id, thread_id, &payload);
    sqlx::query(
        r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, now())"#,
    )
    .bind(&event_id)
    .bind(space_id)
    .bind(thread_id)
    .bind(bot_id)
    .bind(seq)
    .bind(event_type)
    .bind(&sealed)
    .bind(run_id)
    .execute(&mut *conn)
    .await?;
    Ok(seq)
}

/// Write changed blocks back and append `thread.message.updated`
/// (TS onboarding `answerPendingChoice` save). Returns the event seq.
pub async fn write_changed_in(
    conn: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
    message_id: &str,
    changed: &ChangedBlocks,
) -> Result<i32> {
    let sealed = seal_for(
        key,
        "messages",
        "blocks",
        message_id,
        thread_id,
        &changed.stored,
    );
    let blocks_text = serde_json::to_string(&sealed)
        .map_err(|error| DbError::Message(format!("message blocks: {error}")))?;
    sqlx::query(r#"UPDATE messages SET blocks = $2::jsonb WHERE id = $1"#)
        .bind(message_id)
        .bind(&blocks_text)
        .execute(&mut *conn)
        .await?;
    append_event_in(
        conn,
        key,
        space_id,
        thread_id,
        bot_id,
        "thread.message.updated",
        serde_json::json!({
            "messageId": message_id,
            "role": "bot",
            "blocks": changed.blocks,
        }),
    )
    .await
}

/// The realtime signal after a commit (TS `events.notify`): one
/// `thread:<id>` topic message on `rakazo_events` carrying the event
/// cursor. A lost notification is recoverable from the persisted
/// cursor; failures warn and never fail the call.
pub async fn notify_thread(pool: &PgPool, thread_id: &str, event_seq: i32) {
    let payload = serde_json::json!({
        "topic": format!("thread:{thread_id}"),
        "payload": serde_json::json!({ "cursor": event_seq }).to_string(),
    })
    .to_string();
    let notify = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(&payload)
        .execute(pool);
    if !matches!(
        tokio::time::timeout(crate::error::CHECKOUT_TIMEOUT, notify).await,
        Ok(Ok(_))
    ) {
        tracing::warn!(
            class = "notification",
            "thread realtime notification failed"
        );
    }
}

/// Wake one queued run through the job queue (TS `wakeRun`): a
/// failure is logged and swallowed, never fails the caller.
pub async fn wake_run(pool: &PgPool, run_id: &str) {
    let enqueued = sqlx::query(crate::queue::ENQUEUE_JOB_SQL)
        .bind("run.continue")
        .bind(serde_json::json!({ "runId": run_id }))
        .bind(None::<String>)
        .bind(None::<chrono::DateTime<chrono::Utc>>)
        .bind(None::<i32>)
        .bind(Some(format!("run:{run_id}")))
        .execute(pool)
        .await;
    if let Err(error) = enqueued {
        tracing::error!(run_id = %run_id, "run wake failed: {error}");
    }
}

/// One stored message row as the onboarding reads take it.
#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub id: String,
    pub seq: i32,
    pub role: String,
    pub bot_id: Option<String>,
    pub run_id: Option<String>,
    pub author_user_id: Option<String>,
    pub blocks: Value,
}

impl StoredMessage {
    /// The opened blocks: sealed rows open under the ring.
    pub fn opened_blocks(
        &self,
        ring: Option<&ContentKeyRing>,
        space_id: &str,
        thread_id: &str,
    ) -> Result<Value> {
        open_blocks(ring, space_id, thread_id, &self.id, &self.blocks)
    }
}

const MESSAGE_COLUMNS: &str = r#"
    id, seq, role, "botId", "runId", "authorUserId", blocks
"#;

/// Every message of the thread, oldest first by `createdAt` then seq
/// (the promptFocus and answerPendingChoice read).
pub async fn thread_messages_all(
    conn: &mut PgConnection,
    thread_id: &str,
) -> Result<Vec<StoredMessage>> {
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        r#"SELECT {MESSAGE_COLUMNS} FROM messages WHERE "threadId" = $1
           ORDER BY "createdAt" ASC, seq ASC"#
    )))
    .bind(thread_id)
    .fetch_all(&mut *conn)
    .await?;
    rows.iter().map(row_to_message).collect()
}

pub(crate) fn row_to_message(row: &sqlx::postgres::PgRow) -> Result<StoredMessage> {
    Ok(StoredMessage {
        id: row.try_get("id")?,
        seq: row.try_get("seq")?,
        role: row.try_get("role")?,
        bot_id: row.try_get("botId")?,
        run_id: row.try_get("runId")?,
        author_user_id: row.try_get("authorUserId")?,
        blocks: row.try_get("blocks")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn change_preserves_non_blocks() {
        let stored = json!([
            { "kind": "text", "text": "hi" },
            42,
            { "noKind": true },
            { "kind": "choice", "question": "q", "options": [] },
        ]);
        let changed = change_blocks(&stored, "m1", |block| {
            let mut next = block.clone();
            if block_kind(block) == Some("choice") {
                next["answerId"] = json!("day");
            }
            next
        })
        .expect("changed");
        // Stored keeps the dropped entries byte for byte.
        assert_eq!(changed.stored[1], 42);
        assert_eq!(changed.stored[2], json!({ "noKind": true }));
        assert_eq!(changed.stored[3]["answerId"], "day");
        // Blocks is the reader's list: kind entries only.
        assert_eq!(changed.blocks.as_array().unwrap().len(), 2);
        assert_eq!(changed.blocks[1]["answerId"], "day");
    }

    #[test]
    fn change_none_when_nothing_or_not_list() {
        let stored = json!([{ "kind": "text", "text": "hi" }]);
        assert!(change_blocks(&stored, "m1", |b| b.clone()).is_none());
        assert!(change_blocks(&json!({ "x": 1 }), "m1", |b| b.clone()).is_none());
        assert!(change_blocks(&json!(null), "m1", |b| b.clone()).is_none());
    }

    #[test]
    fn stored_blocks_filters() {
        let stored = json!([{ "kind": "text" }, "junk", { "kind": 3 }, []]);
        assert_eq!(stored_blocks(&stored).len(), 1);
        assert!(stored_blocks(&json!(7)).is_empty());
    }
}
