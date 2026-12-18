//! Writing into a conversation from a run (TOOL-2): the
//! one way tools append events, add bot messages and
//! replace blocks. Order inside a transaction: thread
//! counter update (takes the lock) → run `FOR SHARE` lease
//! assertion → message insert → event counter and insert →
//! `firstResponseAt`. TS sources: `packages/db/src/threads/
//! messages.ts`, `events.ts`, `thread-reads.ts`, and
//! `packages/adapters/src/runs/assembly/run-messages.ts`.

pub mod blocks;
pub mod sanitize;

use std::sync::Arc;

use chrono::{NaiveDateTime, Utc};
use rakazo_auth::content_crypto::{ContentLocation, seal_text};
use rakazo_auth::content_rows::{
    ContentKeyRing, message_search_tokens, open_json_located, seal_event_payload,
    seal_message_blocks,
};
use rakazo_contracts::threads_events::has_thinking_activity_marker;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool, Row};

use blocks::{is_run_response, split_tool_history};
use sanitize::sanitize_json_value;

/// What a run's writes must name (plan contract T2):
/// all ids from the loaded run scope, never tool arguments.
#[derive(Clone, Debug)]
pub struct RunWrite<'a> {
    pub run_id: &'a str,
    pub space_id: &'a str,
    pub thread_id: &'a str,
    pub bot_id: &'a str,
    /// `(leaseOwner, runs."leaseFence")` of this attempt.
    pub lease: Option<(&'a str, i32)>,
}

/// Why a history write stopped.
#[derive(Debug)]
pub enum HistoryError {
    /// The run is gone, cancelled, or the lease moved.
    RunLost,
    /// The thread row is gone (bot or space deleted).
    ThreadGone,
    Storage(sqlx::Error),
}

impl From<sqlx::Error> for HistoryError {
    fn from(error: sqlx::Error) -> Self {
        HistoryError::Storage(error)
    }
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HistoryError::RunLost => write!(formatter, "run lost"),
            HistoryError::ThreadGone => write!(formatter, "thread gone"),
            HistoryError::Storage(error) => write!(formatter, "storage: {error}"),
        }
    }
}

impl std::error::Error for HistoryError {}

/// What a message write landed.
#[derive(Clone, Debug, Default)]
pub struct Written {
    pub message_id: Option<String>,
    pub event_seq: Option<i32>,
    pub first_response: bool,
}

/// What an event append landed.
#[derive(Clone, Debug)]
pub struct AppendedEvent {
    pub id: String,
    pub seq: i32,
    pub created_at: NaiveDateTime,
    pub first_response: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    User,
    Bot,
    System,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::User => "user",
            Role::Bot => "bot",
            Role::System => "system",
        }
    }
}

/// One message to add. `tool_history` wins over the history
/// split out of `blocks` when both are present.
#[derive(Clone, Debug)]
pub struct NewMessage {
    pub role: Role,
    pub blocks: Vec<Value>,
    pub tool_history: Option<Value>,
    /// `None` defaults: bot messages mark unread.
    pub mark_unread: Option<bool>,
    pub client_nonce: Option<String>,
}

struct ThreadCounters {
    space_id: String,
    next_message_seq: i32,
    max_message_seq: i32,
    next_event_seq: i32,
    max_event_seq: i32,
}

/// Lock the thread row and read both counters with their
/// legacy max-seq guards (the SQL persist_bot_completion
/// already uses).
async fn lock_thread_counters(
    tx: &mut PgConnection,
    thread_id: &str,
) -> Result<ThreadCounters, HistoryError> {
    let row = sqlx::query(
        r#"SELECT "spaceId",
                  "nextMessageSeq" AS counter,
                  (SELECT COALESCE(MAX("seq"), -1) FROM "messages" WHERE "threadId" = $1) AS max_message_seq,
                  "nextEventSeq" AS event_counter,
                  (SELECT COALESCE(MAX("seq"), -1) FROM "events" WHERE "threadId" = $1) AS max_event_seq
           FROM "threads" WHERE "id" = $1 FOR UPDATE"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(HistoryError::ThreadGone);
    };
    Ok(ThreadCounters {
        space_id: row.try_get("spaceId")?,
        next_message_seq: row.try_get("counter")?,
        max_message_seq: row.try_get("max_message_seq")?,
        next_event_seq: row.try_get("event_counter")?,
        max_event_seq: row.try_get("max_event_seq")?,
    })
}

async fn bump_message_counter(
    tx: &mut PgConnection,
    thread_id: &str,
    counters: &ThreadCounters,
) -> Result<i32, HistoryError> {
    let seq = counters.next_message_seq.max(counters.max_message_seq + 1);
    sqlx::query(r#"UPDATE "threads" SET "nextMessageSeq" = $2 WHERE "id" = $1"#)
        .bind(thread_id)
        .bind(seq + 1)
        .execute(&mut *tx)
        .await?;
    Ok(seq)
}

async fn bump_event_counter(
    tx: &mut PgConnection,
    thread_id: &str,
    counters: &ThreadCounters,
) -> Result<i32, HistoryError> {
    let seq = counters.next_event_seq.max(counters.max_event_seq + 1);
    sqlx::query(r#"UPDATE "threads" SET "nextEventSeq" = $2 WHERE "id" = $1"#)
        .bind(thread_id)
        .bind(seq + 1)
        .execute(&mut *tx)
        .await?;
    Ok(seq)
}

struct RunTiming {
    status: String,
    lease_owner: Option<String>,
    first_response_at: Option<NaiveDateTime>,
}

/// The liveness + lease assertion (TS
/// `assertRunCanWriteHistory`). With no run id there is
/// nothing to assert.
async fn assert_run_writable(
    tx: &mut PgConnection,
    write: &RunWrite<'_>,
    allow_cancelled: bool,
) -> Result<Option<RunTiming>, HistoryError> {
    if write.run_id.is_empty() {
        return Ok(None);
    }
    if write.lease.is_some() {
        sqlx::query("SELECT id FROM runs WHERE id = $1 FOR SHARE")
            .bind(write.run_id)
            .execute(&mut *tx)
            .await?;
    }
    let row = sqlx::query(
        r#"SELECT status, "leaseFence" AS fence, "leaseOwner" AS owner, "firstResponseAt" AS first_response_at
           FROM runs WHERE id = $1"#,
    )
    .bind(write.run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        // Mirror-era chat runs (pre-ORG-11) have no canonical
        // row yet; an unleased caller that already fenced on
        // the mirror row in this transaction may still write.
        // A leased write always needs the canonical row.
        if write.lease.is_none() {
            return Ok(None);
        }
        return Err(HistoryError::RunLost);
    };
    let status: String = row.try_get("status")?;
    if status == "cancelled" && !allow_cancelled {
        return Err(HistoryError::RunLost);
    }
    if let Some((owner, fence)) = write.lease {
        let row_fence: i32 = row.try_get("fence")?;
        let row_owner: Option<String> = row.try_get("owner")?;
        if row_fence != fence || (row_owner.is_some() && row_owner.as_deref() != Some(owner)) {
            return Err(HistoryError::RunLost);
        }
    }
    Ok(Some(RunTiming {
        status,
        lease_owner: row.try_get("owner")?,
        first_response_at: row.try_get("first_response_at")?,
    }))
}

fn is_thinking_activity(kind: &str, payload: &Value) -> bool {
    kind == "thread.meta" && has_thinking_activity_marker(payload)
}

/// Append one event inside the caller's transaction
/// (T2-1/T2-2/T2-7). `run.cancelled` instead asserts the
/// run already reads cancelled, and is refused otherwise.
pub async fn append_event_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    kind: &str,
    payload: &Value,
) -> Result<AppendedEvent, HistoryError> {
    append_event_in_ref(tx, ring.map(Arc::as_ref), write, kind, payload).await
}

/// [`append_event_in`] over a borrowed ring (callers
/// that hold `&ContentKeyRing` rather than the `Arc`).
pub async fn append_event_in_ref(
    tx: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    write: &RunWrite<'_>,
    kind: &str,
    payload: &Value,
) -> Result<AppendedEvent, HistoryError> {
    append_event_inner(tx, ring, write, kind, payload, false).await
}

async fn append_event_inner(
    tx: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    write: &RunWrite<'_>,
    kind: &str,
    payload: &Value,
    allow_cancelled: bool,
) -> Result<AppendedEvent, HistoryError> {
    let payload = sanitize_json_value(payload);
    let counters = lock_thread_counters(tx, write.thread_id).await?;
    let timing = if kind == "run.cancelled" {
        if write.run_id.is_empty() {
            return Err(HistoryError::RunLost);
        }
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM runs WHERE id = $1")
            .bind(write.run_id)
            .fetch_optional(&mut *tx)
            .await?;
        if status.as_deref() != Some("cancelled") {
            return Err(HistoryError::RunLost);
        }
        None
    } else {
        let timing = assert_run_writable(tx, write, allow_cancelled).await?;
        if is_thinking_activity(kind, &payload) {
            let (owner, _) = write.lease.ok_or(HistoryError::RunLost)?;
            let running = timing.as_ref().is_some_and(|timing| {
                timing.status == "running" && timing.lease_owner.as_deref() == Some(owner)
            });
            if !running {
                return Err(HistoryError::RunLost);
            }
        }
        timing
    };

    let seq = bump_event_counter(tx, write.thread_id, &counters).await?;
    let event_id = crate::chat_blocks::new_id("evt");
    let created_at = Utc::now().naive_utc();
    let space_id = if write.space_id.is_empty() {
        &counters.space_id
    } else {
        write.space_id
    };
    let sealed_payload = match ring.and_then(|ring| ring.current_for_space(space_id)) {
        Some(key) => seal_event_payload(
            &key,
            &ContentLocation {
                table: "events".to_owned(),
                column: "payload".to_owned(),
                row_id: event_id.clone(),
                owner: write.thread_id.to_owned(),
            },
            &payload,
        ),
        None => payload.clone(),
    };
    let run_id: Option<&str> = (!write.run_id.is_empty()).then_some(write.run_id);
    sqlx::query(
        r#"INSERT INTO "events" ("id", "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
    )
    .bind(&event_id)
    .bind(space_id)
    .bind(write.thread_id)
    .bind(write.bot_id)
    .bind(seq)
    .bind(kind)
    .bind(&sealed_payload)
    .bind(run_id)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;

    let mut first_response = false;
    if run_id.is_some()
        && is_run_response(kind, &payload)
        && timing.as_ref().is_some_and(|timing| timing.first_response_at.is_none())
    {
        let updated = sqlx::query(
            r#"UPDATE runs SET "firstResponseAt" = $2 WHERE id = $1 AND "firstResponseAt" IS NULL"#,
        )
        .bind(write.run_id)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        first_response = updated.rows_affected() == 1;
    }
    Ok(AppendedEvent {
        id: event_id,
        seq,
        created_at,
        first_response,
    })
}

fn space_key(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
) -> Option<rakazo_auth::content_crypto::DataKey> {
    ring.and_then(|ring| ring.current_for_space(space_id))
}

pub(crate) fn seal_blocks(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    blocks: &Value,
) -> String {
    match space_key(ring, space_id) {
        Some(key) => serde_json::to_string(&seal_message_blocks(
            &key,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            blocks,
        ))
        .unwrap_or_else(|_| blocks.to_string()),
        None => blocks.to_string(),
    }
}

fn seal_tool_history(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    history: &Value,
) -> String {
    let text = history.to_string();
    match space_key(ring, space_id) {
        Some(key) => seal_text(
            &key,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "toolHistory".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            &text,
        ),
        None => text,
    }
}

pub(crate) fn call_id_from_client_nonce(client_nonce: Option<&str>) -> Option<String> {
    let rest = client_nonce?.strip_prefix("call:")?;
    let suffix_at = rest.rfind(':')?;
    let call_id = &rest[..suffix_at];
    (!call_id.is_empty()).then(|| call_id.to_owned())
}

/// Add a message and its `thread.message.created` event in
/// the caller's transaction (T2-4/T2-5/T2-10). Counters
/// advance only inside this transaction, so a rolled-back
/// insert leaves no gap the caller must explain.
pub async fn add_message_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    message: &NewMessage,
) -> Result<Written, HistoryError> {
    add_message_inner(tx, ring, write, message, false).await
}

/// [`add_message_in`] for a message posted after its run ended
/// (TS `persistMessageInTransaction(..., allowCancelledRun)`):
/// a cancelled run still takes the message.
pub async fn add_message_after_run_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    message: &NewMessage,
) -> Result<Written, HistoryError> {
    add_message_inner(tx, ring, write, message, true).await
}

async fn add_message_inner(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    message: &NewMessage,
    allow_cancelled: bool,
) -> Result<Written, HistoryError> {
    let (shown, split_history) = split_tool_history(&message.blocks);
    let tool_history = message
        .tool_history
        .clone()
        .or(split_history)
        .map(|history| sanitize_json_value(&history));
    let shown_value = sanitize_json_value(&Value::Array(shown));

    let counters = lock_thread_counters(tx, write.thread_id).await?;
    let seq = bump_message_counter(tx, write.thread_id, &counters).await?;
    assert_run_writable(tx, write, allow_cancelled).await?;
    let space_id = if write.space_id.is_empty() {
        &counters.space_id
    } else {
        write.space_id
    };

    if message.mark_unread.unwrap_or(message.role == Role::Bot) {
        sqlx::query(
            r#"INSERT INTO "thread_reads" ("threadId", "userId", "spaceId", "unread", "lastReadSeq")
               SELECT $1, m."userId", m."spaceId", true, $3::int
               FROM "space_members" m
               LEFT JOIN "threads" t ON t."id" = $1
               WHERE m."spaceId" = $2 AND m."userId" <> ''
                 AND (t."memberUserId" IS NULL OR t."memberUserId" = m."userId")
               ON CONFLICT ("threadId", "userId") DO UPDATE SET "unread" = true"#,
        )
        .bind(write.thread_id)
        .bind(space_id)
        .bind(seq - 1)
        .execute(&mut *tx)
        .await?;
    }

    let message_id = crate::chat_blocks::new_id("msg");
    let created_at = Utc::now().naive_utc();
    let blocks_text = seal_blocks(ring, space_id, write.thread_id, &message_id, &shown_value);
    let tool_history_text = tool_history
        .as_ref()
        .map(|history| seal_tool_history(ring, space_id, write.thread_id, &message_id, history));
    let search_tokens = match space_key(ring, space_id) {
        Some(key) => message_search_tokens(&key, &shown_value, None),
        None => Vec::new(),
    };
    let run_id: Option<&str> = (!write.run_id.is_empty()).then_some(write.run_id);
    sqlx::query(
        r#"INSERT INTO "messages"
             ("id", "threadId", "seq", "role", "blocks", "toolHistory", "botId", "authorUserId",
              "replyToMessageId", "replyQuote", "replyQuotes", "runId", "clientNonce",
              "searchTokens", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, NULL, NULL, NULL, NULL, $8, $9, $10, $11)"#,
    )
    .bind(&message_id)
    .bind(write.thread_id)
    .bind(seq)
    .bind(message.role.as_str())
    .bind(&blocks_text)
    .bind(&tool_history_text)
    .bind(write.bot_id)
    .bind(run_id)
    .bind(message.client_nonce.as_deref())
    .bind(&search_tokens)
    .bind(created_at)
    .execute(&mut *tx)
    .await?;

    let mut payload = Map::new();
    payload.insert("messageId".to_owned(), Value::String(message_id.clone()));
    payload.insert("role".to_owned(), Value::String(message.role.as_str().to_owned()));
    payload.insert("blocks".to_owned(), shown_value);
    if let Some(call_id) = call_id_from_client_nonce(message.client_nonce.as_deref()) {
        payload.insert("callId".to_owned(), Value::String(call_id));
    }
    let event = append_event_inner(
        tx,
        ring.map(Arc::as_ref),
        write,
        "thread.message.created",
        &Value::Object(payload),
        allow_cancelled,
    )
    .await?;
    Ok(Written {
        message_id: Some(message_id),
        event_seq: Some(event.seq),
        first_response: event.first_response,
    })
}

fn is_stored_block(block: &Value) -> bool {
    serde_json::from_value::<MessageBlock>(block.clone()).is_ok()
}

pub(crate) fn open_blocks(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Value {
    match ring {
        Some(ring) => open_json_located(
            ring,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            space_id,
            stored,
        )
        .unwrap_or_else(|_| stored.clone()),
        None => stored.clone(),
    }
}

/// Apply `edit` to the known blocks of one of this run's bot
/// messages (T2-13/T2-14): unknown entries stay byte-for-byte
/// in storage and out of the shown blocks; an unchanged
/// result writes nothing and appends no event.
pub async fn replace_block_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    message_id: &str,
    edit: impl Fn(&Value) -> Option<Value>,
) -> Result<Written, HistoryError> {
    lock_thread_counters(tx, write.thread_id).await?;
    assert_run_writable(tx, write, false).await?;
    let row = sqlx::query(
        r#"SELECT blocks FROM "messages"
           WHERE id = $1 AND "threadId" = $2 AND "runId" = $3 AND role = 'bot' FOR UPDATE"#,
    )
    .bind(message_id)
    .bind(write.thread_id)
    .bind(write.run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(Written::default());
    };
    let stored: Value = row.try_get("blocks")?;
    let opened = open_blocks(ring, write.space_id, write.thread_id, message_id, &stored);
    let Some(blocks) = opened.as_array() else {
        return Ok(Written::default());
    };
    let mut changed = false;
    let mut stored_new: Vec<Value> = Vec::with_capacity(blocks.len());
    let mut shown_new: Vec<Value> = Vec::new();
    for entry in blocks {
        if !is_stored_block(entry) {
            stored_new.push(entry.clone());
            continue;
        }
        match edit(entry) {
            Some(replacement) => {
                changed = true;
                shown_new.push(replacement.clone());
                stored_new.push(replacement);
            }
            None => {
                shown_new.push(entry.clone());
                stored_new.push(entry.clone());
            }
        }
    }
    if !changed || stored_new == *blocks {
        return Ok(Written {
            message_id: Some(message_id.to_owned()),
            event_seq: None,
            first_response: false,
        });
    }
    store_replaced_blocks(tx, ring, write, message_id, &stored_new, shown_new).await
}

async fn store_replaced_blocks(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    message_id: &str,
    stored_new: &[Value],
    shown_new: Vec<Value>,
) -> Result<Written, HistoryError> {
    let stored_value = sanitize_json_value(&Value::Array(stored_new.to_vec()));
    let blocks_text =
        seal_blocks(ring, write.space_id, write.thread_id, message_id, &stored_value);
    let search_tokens = match space_key(ring, write.space_id) {
        Some(key) => message_search_tokens(&key, &stored_value, None),
        None => Vec::new(),
    };
    sqlx::query(r#"UPDATE "messages" SET blocks = $2::jsonb, "searchTokens" = $3 WHERE id = $1"#)
        .bind(message_id)
        .bind(&blocks_text)
        .bind(&search_tokens)
        .execute(&mut *tx)
        .await?;
    let payload = json!({
        "messageId": message_id,
        "role": "bot",
        "blocks": shown_new,
    });
    let event = append_event_in(tx, ring, write, "thread.message.updated", &payload).await?;
    Ok(Written {
        message_id: Some(message_id.to_owned()),
        event_seq: Some(event.seq),
        first_response: event.first_response,
    })
}

/// Replace the newest matching block among this run's bot
/// messages, or add the block as a new message (T2-13).
/// Other runs' messages are never touched.
pub async fn add_or_replace_block_in(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    write: &RunWrite<'_>,
    block: Value,
    matches: impl Fn(&Value) -> bool,
    mark_unread: Option<bool>,
) -> Result<Written, HistoryError> {
    lock_thread_counters(tx, write.thread_id).await?;
    assert_run_writable(tx, write, false).await?;
    let rows = sqlx::query(
        r#"SELECT id, blocks FROM "messages"
           WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot'
           ORDER BY seq DESC FOR UPDATE"#,
    )
    .bind(write.thread_id)
    .bind(write.run_id)
    .fetch_all(&mut *tx)
    .await?;
    for row in &rows {
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let opened = open_blocks(ring, write.space_id, write.thread_id, &message_id, &stored);
        let Some(blocks) = opened.as_array() else {
            continue;
        };
        let mut stored_new: Vec<Value> = Vec::with_capacity(blocks.len());
        let mut shown_new: Vec<Value> = Vec::new();
        let mut replaced = false;
        for entry in blocks {
            if !is_stored_block(entry) {
                stored_new.push(entry.clone());
                continue;
            }
            if !replaced && matches(entry) {
                replaced = true;
                shown_new.push(block.clone());
                stored_new.push(block.clone());
            } else {
                shown_new.push(entry.clone());
                stored_new.push(entry.clone());
            }
        }
        if !replaced {
            continue;
        }
        if stored_new == *blocks {
            return Ok(Written::default());
        }
        return store_replaced_blocks(tx, ring, write, &message_id, &stored_new, shown_new).await;
    }
    add_message_in(
        tx,
        ring,
        write,
        &NewMessage {
            role: Role::Bot,
            blocks: vec![block],
            tool_history: None,
            mark_unread,
            client_nonce: None,
        },
    )
    .await
}

/// Tell realtime subscribers about `thread_id` after the
/// write committed (the notify shape already shipped).
pub async fn notify_thread(pool: &PgPool, thread_id: &str, event_seq: i32) {
    let payload = serde_json::json!({
        "topic": format!("thread:{thread_id}"),
        "payload": serde_json::json!({ "cursor": event_seq }).to_string(),
    })
    .to_string();
    if let Err(error) = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
        .bind(&payload)
        .execute(pool)
        .await
    {
        tracing::warn!(error = %error, thread_id, "thread notification failed");
    }
}
