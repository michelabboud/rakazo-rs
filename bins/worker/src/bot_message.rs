//! H8 remainder: worker-originated bot message persistence.
//! TS source: adapters runs/assembly/run-messages.ts
//! (`persistMessageInTransaction`) + db threads/messages.ts
//! (`createThreadMessageInTransaction`): on turn completion the bot's
//! final text becomes a `bot` message (seq allocated under the thread
//! row lock, members marked unread) plus a `thread.message.created`
//! event, in the same transaction that settles the run completed
//! under its lease fence. Subscribers are notified after commit.

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::RunStatus;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_core::runs::assert_transition;
use rakazo_db::run_settlement::{MirrorEvent, Release, lock_worker_run};
use sqlx::{PgPool, Row};

fn unique_id(prefix: &str) -> Result<String, String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes)
        .map_err(|_| "could not allocate bot message identifiers".to_owned())?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("{prefix}_pg_{hex}"))
}

/// Persists the bot's final text and settles the run completed in one
/// fenced transaction. Returns `Ok(false)` when the fence no longer
/// matches (a replacement lease owns the run; nothing was written).
/// Mirrors `transition_fenced(Completed)` semantics on that path.
pub async fn persist_bot_completion(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run_id: &str,
    bot_id: &str,
    thread_id: &str,
    expected_fence: i64,
    text: &str,
) -> Result<bool, String> {
    let mut tx = pool.begin().await.map_err(storage_error)?;
    // Message allocation locks the thread before the copy and canonical run.
    let thread = sqlx::query(
        r#"SELECT "spaceId", "nextMessageSeq" AS counter,
                  (SELECT COALESCE(MAX("seq"), -1) FROM "messages" WHERE "threadId" = $1) AS max_seq,
                  (SELECT COALESCE(MAX("seq"), -1) FROM "events" WHERE "threadId" = $1) AS max_event_seq
           FROM "threads" WHERE "id" = $1 FOR UPDATE"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(storage_error)?;
    let Some(thread) = thread else {
        tx.rollback().await.map_err(storage_error)?;
        return Err(format!("thread {thread_id} not found for bot message"));
    };
    let space_id: String = thread.try_get("spaceId").map_err(storage_error)?;
    let counter: i32 = thread.try_get("counter").map_err(storage_error)?;
    let max_seq: i32 = thread.try_get("max_seq").map_err(storage_error)?;
    let max_event_seq: i32 = thread.try_get("max_event_seq").map_err(storage_error)?;

    let Some(run) = lock_worker_run(&mut tx, run_id, expected_fence)
        .await
        .map_err(storage_error)?
    else {
        tx.commit().await.map_err(storage_error)?;
        return Ok(false);
    };
    if !run.matches_thread(thread_id, bot_id) {
        return Err("bot completion run scope disagrees with the message".to_owned());
    }
    assert_transition(run.status().map_err(storage_error)?, RunStatus::Completed)
        .map_err(|error| error.to_string())?;

    let now = run
        .release(
            &mut tx,
            Release::Completed {
                first_response: true,
            },
            Some(MirrorEvent {
                kind: "done",
                payload: serde_json::json!({"type": "done", "text": text}),
            }),
        )
        .await
        .map_err(storage_error)?;

    // Message seq: TS counter semantics (zero-based) with the
    // legacy max-seq guard, identical to the API send allocation.
    let seq = counter.max(max_seq + 1);
    sqlx::query(r#"UPDATE "threads" SET "nextMessageSeq" = $2 WHERE "id" = $1"#)
        .bind(thread_id)
        .bind(seq + 1)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;

    let blocks = vec![MessageBlock::Text {
        text: text.to_owned(),
        peer_inline: None,
    }];
    let blocks_value =
        serde_json::to_value(&blocks).map_err(|_| "could not encode bot blocks".to_owned())?;
    let message_id = unique_id("msg")?;
    let location = rakazo_auth::content_crypto::ContentLocation {
        table: "messages".to_string(),
        column: "blocks".to_string(),
        row_id: message_id.clone(),
        owner: thread_id.to_owned(),
    };
    let key = ring.and_then(|r| r.current_for_space(&space_id));
    let (blocks_text, search_tokens): (String, Vec<i32>) = match &key {
        Some(key) => {
            let sealed =
                rakazo_auth::content_rows::seal_message_blocks(key, &location, &blocks_value);
            let tokens = rakazo_auth::content_rows::message_search_tokens(key, &blocks_value, None);
            (
                serde_json::to_string(&sealed)
                    .map_err(|_| "could not encode bot blocks".to_owned())?,
                tokens,
            )
        }
        None => (
            serde_json::to_string(&blocks_value)
                .map_err(|_| "could not encode bot blocks".to_owned())?,
            Vec::new(),
        ),
    };
    sqlx::query(
        r#"INSERT INTO "messages"
             ("id", "threadId", "seq", "role", "blocks", "botId", "authorUserId",
              "replyToMessageId", "replyQuote", "replyQuotes", "runId", "clientNonce",
              "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'bot', $4::jsonb, $5, NULL, NULL, NULL, NULL, $6, NULL, $7, $8)"#,
    )
    .bind(&message_id)
    .bind(thread_id)
    .bind(seq)
    .bind(&blocks_text)
    .bind(bot_id)
    .bind(run_id)
    .bind(&search_tokens)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?;

    // TS markThreadUnreadForMembers for a bot message: every space
    // member (private chats: only their member), cursor parked at
    // seq-1 for newcomers.
    sqlx::query(
        r#"INSERT INTO "thread_reads" ("threadId", "userId", "spaceId", "unread", "lastReadSeq")
           SELECT $1, m."userId", m."spaceId", true, $3::int
           FROM "space_members" m
           LEFT JOIN "threads" t ON t."id" = $1
           WHERE m."spaceId" = $2 AND m."userId" <> ''
             AND (t."memberUserId" IS NULL OR t."memberUserId" = m."userId")
           ON CONFLICT ("threadId", "userId") DO UPDATE SET "unread" = true"#,
    )
    .bind(thread_id)
    .bind(&space_id)
    .bind(seq - 1)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?;

    // Creation event (H8 counters, same allocation as API send).
    let event_seq_row = sqlx::query(
        r#"SELECT GREATEST("nextEventSeq", $2) AS next_seq FROM "threads" WHERE "id" = $1"#,
    )
    .bind(thread_id)
    .bind(max_event_seq + 1)
    .fetch_one(&mut *tx)
    .await
    .map_err(storage_error)?;
    let event_seq: i32 = event_seq_row.try_get("next_seq").map_err(storage_error)?;
    sqlx::query(r#"UPDATE "threads" SET "nextEventSeq" = $2 WHERE "id" = $1"#)
        .bind(thread_id)
        .bind(event_seq + 1)
        .execute(&mut *tx)
        .await
        .map_err(storage_error)?;
    let event_id = unique_id("evt")?;
    let payload_value = serde_json::json!({
        "messageId": message_id,
        "role": "bot",
        "blocks": blocks_value,
    });
    let payload_value = match &key {
        Some(key) => rakazo_auth::content_rows::seal_event_payload(
            key,
            &rakazo_auth::content_crypto::ContentLocation {
                table: "events".to_string(),
                column: "payload".to_string(),
                row_id: event_id.clone(),
                owner: thread_id.to_owned(),
            },
            &payload_value,
        ),
        None => payload_value,
    };
    sqlx::query(
        r#"INSERT INTO "events" ("id", "spaceId", "threadId", "botId", "seq", "type", "payload", "runId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, 'thread.message.created', $6, $7, $8)"#,
    )
    .bind(&event_id)
    .bind(&space_id)
    .bind(thread_id)
    .bind(bot_id)
    .bind(event_seq)
    .bind(&payload_value)
    .bind(run_id)
    .bind(now)
    .execute(&mut *tx)
    .await
    .map_err(storage_error)?;

    tx.commit().await.map_err(storage_error)?;

    let notify_payload = serde_json::json!({
        "topic": format!("thread:{thread_id}"),
        "payload": serde_json::json!({ "cursor": event_seq }).to_string(),
    })
    .to_string();
    if sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(&notify_payload)
        .execute(pool)
        .await
        .is_err()
    {
        tracing::warn!(thread_id, run_id, "bot message notification failed");
    }
    Ok(true)
}

fn storage_error(_: sqlx::Error) -> String {
    "bot completion storage failed".to_owned()
}
