//! The open-request search (MSG-27 B17): TS
//! `packages/adapters/src/messaging/peer-request-history.ts`.
//! Explicit result links settle their own requests; each
//! older unlinked result settles at most one preceding
//! request. Anything the bounded reads cannot settle reads
//! `unknown`, never a guess.

use std::collections::HashSet;
use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_core::bot_messages::{bot_message_context, is_quiet_peer_request};
use rakazo_core::runs::run_state::ACTIVE_RUN_STATUSES;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use super::{BotMessagesError, read_blocks};
use crate::system_tx::{Isolation, begin};

const OPEN_REQUEST_LOOKBACK: usize = 100;

/// The search outcome (TS `OpenRequest`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenRequest {
    Found(String),
    None,
    Unrelated,
    Unknown,
}

impl OpenRequest {
    pub fn found_id(&self) -> Option<&str> {
        match self {
            OpenRequest::Found(id) => Some(id),
            _ => None,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, OpenRequest::Unknown)
    }

    pub fn is_unrelated(&self) -> bool {
        matches!(self, OpenRequest::Unrelated)
    }
}

struct ScannedMessage {
    id: String,
    seq: i32,
    blocks: Vec<Value>,
    intact: bool,
    reply_to_message_id: Option<String>,
}

fn block_intent(block: &Value) -> Option<BotMessageIntent> {
    let raw = block.get("intent")?.as_str()?;
    serde_json::from_value(Value::String(raw.to_owned())).ok()
}

fn block_str<'a>(block: &'a Value, field: &str) -> Option<&'a str> {
    block.get(field).and_then(Value::as_str)
}

async fn scan_message(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    row: &sqlx::postgres::PgRow,
) -> Result<ScannedMessage, BotMessagesError> {
    let id: String = row.try_get("id")?;
    let stored: Value = row.try_get("blocks")?;
    let (blocks, intact) = read_blocks(ring, space_id, thread_id, &id, &stored);
    Ok(ScannedMessage {
        id,
        seq: row.try_get("seq")?,
        blocks,
        intact,
        reply_to_message_id: row.try_get("replyToMessageId")?,
    })
}

/// TS `findOpenRequestTo` inside the caller's transaction.
#[allow(clippy::too_many_arguments)]
pub async fn find_open_request_to_in(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    peer_bot_id: &str,
    before_seq: Option<i32>,
    request_id: Option<&str>,
    repeatable_update: Option<(BotMessageIntent, &str)>,
) -> Result<OpenRequest, BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT id, seq, blocks, "replyToMessageId" FROM messages
           WHERE "threadId" = $1
             AND ($2::int IS NULL OR seq < $2)
             AND (blocks @> '[{"kind":"bot_message_sent"}]'::jsonb
                  OR blocks @> '[{"kind":"bot_message_received"}]'::jsonb)
           ORDER BY seq DESC LIMIT 101"#,
    )
    .bind(thread_id)
    .bind(before_seq)
    .fetch_all(&mut *conn)
    .await?;
    let mut recent: Vec<ScannedMessage> = Vec::with_capacity(rows.len());
    for row in &rows {
        recent.push(scan_message(ring, space_id, thread_id, row).await?);
    }
    let oldest_unexamined = recent.get(OPEN_REQUEST_LOOKBACK);
    fn is_request_to_peer(block: &Value, peer_bot_id: &str) -> bool {
        block.get("kind").and_then(Value::as_str) == Some("bot_message_sent")
            && block.get("toBotId").and_then(Value::as_str) == Some(peer_bot_id)
            && is_quiet_peer_request(block_intent(block), false)
    }
    let mut answered: HashSet<String> = HashSet::new();
    let mut unlinked_results = 0usize;
    let mut prior_update_ids: HashSet<String> = HashSet::new();
    let record_peer_receipts = |message: &ScannedMessage,
                                    answered: &mut HashSet<String>,
                                    unlinked_results: &mut usize,
                                    prior_update_ids: &mut HashSet<String>| {
        for block in &message.blocks {
            if block.get("kind").and_then(Value::as_str) != Some("bot_message_received")
                || block_str(block, "fromBotId") != Some(peer_bot_id)
            {
                continue;
            }
            if let Some((intent, text)) = repeatable_update
                && block_intent(block) == Some(intent)
                && block_str(block, "text") == Some(text)
                && request_id.is_some()
                && message.reply_to_message_id.as_deref() == request_id
            {
                prior_update_ids.insert(message.id.clone());
            }
            if block_intent(block) == Some(BotMessageIntent::Result) {
                match &message.reply_to_message_id {
                    Some(answered_id) => {
                        answered.insert(answered_id.clone());
                    }
                    None => *unlinked_results += 1,
                }
            }
        }
    };
    let mut open_request_id: Option<String> = None;
    for message in recent.iter().take(OPEN_REQUEST_LOOKBACK) {
        if !message.intact {
            return Ok(OpenRequest::Unknown);
        }
        record_peer_receipts(message, &mut answered, &mut unlinked_results, &mut prior_update_ids);
        if message.blocks.iter().any(|block| is_request_to_peer(block, peer_bot_id)) {
            let explicitly_answered = answered.contains(&message.id);
            let open = !explicitly_answered && unlinked_results == 0;
            if message.id == request_id.unwrap_or_default() || (request_id.is_none() && open) {
                if !open {
                    return Ok(OpenRequest::None);
                }
                open_request_id = Some(message.id.clone());
                break;
            }
            if !explicitly_answered && unlinked_results > 0 {
                unlinked_results -= 1;
            }
        }
        if Some(message.id.as_str()) == request_id {
            return Ok(OpenRequest::Unrelated);
        }
    }

    if open_request_id.is_none() {
        let Some(oldest) = oldest_unexamined else {
            return Ok(if request_id.is_none() {
                OpenRequest::None
            } else {
                OpenRequest::Unrelated
            });
        };
        if request_id.is_none() {
            return Ok(OpenRequest::Unknown);
        }
        let request_id = request_id.expect("request id read above");
        if answered.contains(request_id) {
            return Ok(OpenRequest::None);
        }
        let request_row = sqlx::query(
            r#"SELECT id, seq, blocks FROM messages WHERE id = $1 AND "threadId" = $2"#,
        )
        .bind(request_id)
        .bind(thread_id)
        .fetch_optional(&mut *conn)
        .await?;
        let Some(request_row) = request_row else {
            return Ok(OpenRequest::Unrelated);
        };
        let request = scan_message(ring, space_id, thread_id, &request_row).await?;
        if !request.intact {
            return Ok(OpenRequest::Unknown);
        }
        if !request.blocks.iter().any(|block| is_request_to_peer(block, peer_bot_id)) {
            return Ok(OpenRequest::Unrelated);
        }
        let reply_rows = sqlx::query(
            r#"SELECT id, seq, blocks, "replyToMessageId" FROM messages
               WHERE "replyToMessageId" = $1 AND "threadId" = $2
                 AND blocks @> '[{"kind":"bot_message_received"}]'::jsonb
               ORDER BY seq DESC LIMIT 101"#,
        )
        .bind(request_id)
        .bind(thread_id)
        .fetch_all(&mut *conn)
        .await?;
        let replies_count = reply_rows.len();
        for row in &reply_rows {
            let reply = scan_message(ring, space_id, thread_id, row).await?;
            if !reply.intact {
                return Ok(OpenRequest::Unknown);
            }
            record_peer_receipts(&reply, &mut answered, &mut unlinked_results, &mut prior_update_ids);
        }
        if answered.contains(request_id) {
            return Ok(OpenRequest::None);
        }
        if unlinked_results > 0 || replies_count > OPEN_REQUEST_LOOKBACK {
            return Ok(OpenRequest::Unknown);
        }
        if request.seq < oldest.seq {
            let gap_rows = sqlx::query(
                r#"SELECT id, seq, blocks, "replyToMessageId" FROM messages
                   WHERE "threadId" = $1 AND seq > $2 AND seq <= $3
                   ORDER BY seq DESC LIMIT 101"#,
            )
            .bind(thread_id)
            .bind(request.seq)
            .bind(oldest.seq)
            .fetch_all(&mut *conn)
            .await?;
            if gap_rows.len() > OPEN_REQUEST_LOOKBACK {
                return Ok(OpenRequest::Unknown);
            }
            for row in &gap_rows {
                let gap = scan_message(ring, space_id, thread_id, row).await?;
                if gap.reply_to_message_id.is_some() {
                    continue;
                }
                if !gap.intact {
                    return Ok(OpenRequest::Unknown);
                }
                record_peer_receipts(&gap, &mut answered, &mut unlinked_results, &mut prior_update_ids);
                if unlinked_results > 0 {
                    return Ok(OpenRequest::Unknown);
                }
            }
        }
        open_request_id = Some(request_id.to_owned());
    }

    let open_request_id = open_request_id.expect("open request settled above");
    if !prior_update_ids.is_empty() {
        let mut statuses: Vec<&str> = ACTIVE_RUN_STATUSES
            .iter()
            .map(|status| match status {
                rakazo_contracts::ids::RunStatus::Queued => "queued",
                rakazo_contracts::ids::RunStatus::Leased => "leased",
                rakazo_contracts::ids::RunStatus::Running => "running",
                rakazo_contracts::ids::RunStatus::WaitingInput => "waiting_input",
                rakazo_contracts::ids::RunStatus::WaitingTakeover => "waiting_takeover",
                rakazo_contracts::ids::RunStatus::Completed => "completed",
                rakazo_contracts::ids::RunStatus::Failed => "failed",
                rakazo_contracts::ids::RunStatus::Cancelled => "cancelled",
            })
            .collect();
        statuses.push("completed");
        let ids: Vec<&str> = prior_update_ids.iter().map(String::as_str).collect();
        let relay: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM runs
               WHERE "threadId" = $1 AND "sourceMessageId" = ANY($2::text[])
                 AND trigger = 'bot_message' AND status = ANY($3::text[])
               LIMIT 1"#,
        )
        .bind(thread_id)
        .bind(&ids)
        .bind(&statuses)
        .fetch_optional(&mut *conn)
        .await?;
        if relay.is_some() {
            return Ok(OpenRequest::None);
        }
    }
    Ok(OpenRequest::Found(open_request_id))
}

/// TS `findOpenRequestTo` over the pool (own read transaction).
#[allow(clippy::too_many_arguments)]
pub async fn find_open_request_to_pool(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    peer_bot_id: &str,
    before_seq: Option<i32>,
    request_id: Option<&str>,
    repeatable_update: Option<(BotMessageIntent, &str)>,
) -> Result<OpenRequest, BotMessagesError> {
    let mut tx = begin(pool, "bot open request search", Isolation::ReadCommitted).await?;
    let found = find_open_request_to_in(
        &mut tx,
        ring,
        space_id,
        thread_id,
        peer_bot_id,
        before_seq,
        request_id,
        repeatable_update,
    )
    .await?;
    tx.rollback().await.ok();
    Ok(found)
}

/// TS `requestBehindInitialFyi`: the originating run of an
/// initial FYI still identifies the exact request.
#[allow(clippy::too_many_arguments)]
pub async fn request_behind_initial_fyi_in(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    source_message_id: &str,
    source_blocks_stored: &Value,
    delegate_bot_id: &str,
    delegate_thread_id: &str,
    requester_id: &str,
) -> Result<Option<String>, BotMessagesError> {
    let (blocks, intact) =
        read_blocks(ring, space_id, delegate_thread_id, source_message_id, source_blocks_stored);
    let Some(receipt) = bot_message_context(&blocks) else {
        return Ok(None);
    };
    if !intact || receipt.intent != Some(BotMessageIntent::Fyi) || receipt.from_bot_id != delegate_bot_id {
        return Ok(None);
    }
    let Some(return_to) = receipt.return_to_message_id else {
        return Ok(None);
    };
    let sent_run_id: Option<String> = sqlx::query_scalar(
        r#"SELECT "runId" FROM messages
           WHERE id = $1 AND "threadId" = $2 AND "botId" = $3 AND role = 'bot'"#,
    )
    .bind(&return_to)
    .bind(delegate_thread_id)
    .bind(delegate_bot_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    let Some(sent_run_id) = sent_run_id else {
        return Ok(None);
    };
    let origin = sqlx::query(
        r#"SELECT m.id, m.blocks FROM runs r
           JOIN messages m ON m.id = r."sourceMessageId"
           WHERE r.id = $1 AND r."threadId" = $2 AND r."botId" = $3
             AND r.trigger = 'bot_message' AND m."threadId" = $2 AND m.role = 'user'"#,
    )
    .bind(&sent_run_id)
    .bind(delegate_thread_id)
    .bind(delegate_bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(origin) = origin else {
        return Ok(None);
    };
    let origin_message_id: String = origin.try_get("id")?;
    let stored: Value = origin.try_get("blocks")?;
    let (request_blocks, request_intact) =
        read_blocks(ring, space_id, delegate_thread_id, &origin_message_id, &stored);
    if !request_intact {
        return Ok(None);
    }
    let Some(request) = bot_message_context(&request_blocks) else {
        return Ok(None);
    };
    if request.from_bot_id == requester_id && is_quiet_peer_request(request.intent, false) {
        Ok(request.return_to_message_id)
    } else {
        Ok(None)
    }
}
