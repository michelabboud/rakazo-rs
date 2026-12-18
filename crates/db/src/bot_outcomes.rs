//! Bot outcome return reads and marks (TOOL-22 step 1):
//! TS `packages/adapters/src/messaging/bot-messages.ts`
//! (`botRequester`, `alreadyReturnedBotMessage`,
//! `markBotOutcomeReturned`, `peerUpdateEndsQuietly` reads)
//! and the reconciler's outcome listing/text reconstruction
//! (`job-reconciler.ts`).

use std::sync::Arc;

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::bot_messages::{BotMessagesError, BotRunRef, read_blocks};
use crate::system_tx::{Isolation, begin};

/// TS `botRequester`: the bot whose message woke this run,
/// while it is still an unarchived bot of the space.
pub async fn requester_bot_id(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
) -> Result<Option<String>, BotMessagesError> {
    let Some(source_message_id) = run.source_message_id.as_deref() else {
        return Ok(None);
    };
    let row = sqlx::query(
        r#"SELECT blocks, "threadId" FROM messages WHERE id = $1"#,
    )
    .bind(source_message_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let thread_id: String = row.try_get("threadId")?;
    let stored: Value = row.try_get("blocks")?;
    let (blocks, intact) =
        read_blocks(ring, &run.space_id, &thread_id, source_message_id, &stored);
    if !intact {
        return Ok(None);
    }
    let Some(context) = rakazo_core::bot_messages::bot_message_context(&blocks) else {
        return Ok(None);
    };
    if context.from_bot_id == run.bot_id {
        return Ok(None);
    }
    let alive: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM bots
           WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
    )
    .bind(&context.from_bot_id)
    .bind(&run.space_id)
    .fetch_optional(pool)
    .await?;
    Ok(alive)
}

/// TS `alreadyReturnedBotMessage`: the run already sent a
/// result to the requester (its quiet nonce aside).
pub async fn already_returned_bot_message(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    requester_bot_id: &str,
) -> Result<bool, BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT id, blocks FROM messages
           WHERE "threadId" = $1 AND "runId" = $2
             AND blocks @> '[{"kind":"bot_message_sent"}]'::jsonb"#,
    )
    .bind(&run.thread_id)
    .bind(&run.id)
    .fetch_all(pool)
    .await?;
    for row in rows {
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let (blocks, _intact) =
            read_blocks(ring, &run.space_id, &run.thread_id, &message_id, &stored);
        let sent = blocks.iter().any(|block| {
            block.get("kind").and_then(Value::as_str) == Some("bot_message_sent")
                && block.get("toBotId").and_then(Value::as_str) == Some(requester_bot_id)
                && block.get("intent").and_then(Value::as_str) == Some("result")
        });
        if sent {
            return Ok(true);
        }
    }
    Ok(false)
}

/// TS `markBotOutcomeReturned`: claim the return under the
/// status guard so concurrent passes settle it once.
pub async fn mark_bot_outcome_returned(pool: &PgPool, run_id: &str) -> Result<(), BotMessagesError> {
    sqlx::query(
        r#"UPDATE runs SET "botOutcomeReturnedAt" = now()
           WHERE id = $1 AND "botOutcomeReturnedAt" IS NULL
             AND status IN ('completed', 'failed', 'cancelled')"#,
    )
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// TS `peerUpdateEndsQuietly`: the waking update nobody
/// asked for, and the run has not turned to the user since.
pub async fn peer_update_ends_quietly(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
) -> Result<bool, BotMessagesError> {
    let Some(loaded) = crate::bot_messages::load_bot_message_context(
        pool,
        ring,
        &run.space_id,
        run.source_message_id.as_deref(),
    )
    .await?
    else {
        return Ok(false);
    };
    if !rakazo_core::bot_messages::is_quiet_peer_update(
        loaded.context.intent,
        loaded.replies_to_request,
    ) {
        return Ok(false);
    }
    let mut tx = begin(pool, "peer update quiet check", Isolation::ReadCommitted).await?;
    let turned = crate::bot_messages::run_turned_to_user_in(
        &mut tx,
        ring,
        &run.space_id,
        run,
        None,
        false,
        None,
    )
    .await?;
    tx.rollback().await.ok();
    Ok(!turned)
}

/// The attempt row id for a wait notice's delivery key
/// (TS `ctx.attempt.id`): the run's attempt at this fence.
pub async fn attempt_id_for(
    pool: &PgPool,
    run_id: &str,
    fence: i32,
) -> Result<Option<String>, BotMessagesError> {
    let id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM attempts WHERE "runId" = $1 AND fence = $2
           ORDER BY "createdAt" DESC, id DESC LIMIT 1"#,
    )
    .bind(run_id)
    .bind(fence)
    .fetch_optional(pool)
    .await?;
    Ok(id)
}

/// One ended bot-message run owing its requester an outcome
/// (the reconciler's listing, TS J:264-335).
#[derive(Clone, Debug)]
pub struct PendingBotOutcome {
    pub run: BotRunRef,
    pub sender_name: String,
    pub status: String,
    pub error: Option<String>,
}

/// The stuck-expiry texts a cancelled run may carry (TS
/// `stuckWorkStatusMessages`).
pub const STUCK_WORK_STATUS_MESSAGES: [&str; 3] = [
    "Stopped. This stayed queued without starting.",
    "Stopped. This was still waiting for an answer.",
    "Stopped. This was still waiting for you on the screen.",
];

/// Ended delegated runs not yet returned, oldest first.
pub async fn pending_bot_outcomes(
    pool: &PgPool,
    batch_size: i64,
) -> Result<Vec<PendingBotOutcome>, BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT r.id, r."spaceId", r."threadId", r."botId", r."userId",
                  r."sourceMessageId", r.status, r.error, b.name AS bot_name
           FROM runs r
           JOIN bots b ON b.id = r."botId"
           WHERE r.trigger = 'bot_message' AND r."botOutcomeReturnedAt" IS NULL
             AND (r.status IN ('completed', 'failed')
                  OR (r.status = 'cancelled' AND r.error = ANY($1::text[])))
           ORDER BY r."updatedAt" ASC, r.id ASC LIMIT $2"#,
    )
    .bind(STUCK_WORK_STATUS_MESSAGES)
    .bind(batch_size)
    .fetch_all(pool)
    .await?;
    let mut pending = Vec::with_capacity(rows.len());
    for row in rows {
        pending.push(PendingBotOutcome {
            run: BotRunRef {
                id: row.try_get("id")?,
                space_id: row.try_get("spaceId")?,
                thread_id: row.try_get("threadId")?,
                bot_id: row.try_get("botId")?,
                user_id: row.try_get("userId")?,
                source_message_id: row.try_get("sourceMessageId")?,
            },
            sender_name: row.try_get("bot_name")?,
            status: row.try_get("status")?,
            error: row.try_get("error")?,
        });
    }
    Ok(pending)
}

/// TS `botRunOutcomeText`: the run's latest written reply,
/// or its queued progress beats joined; progress-marked
/// messages (`user-progress:` nonces) stay out of the final.
pub async fn bot_run_outcome_text(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
) -> Result<(String, bool), BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT id, blocks, "clientNonce" FROM messages
           WHERE "runId" = $1 AND role = 'bot' ORDER BY seq ASC"#,
    )
    .bind(&run.id)
    .fetch_all(pool)
    .await?;
    let mut progress_parts: Vec<String> = Vec::new();
    let mut final_parts: Vec<String> = Vec::new();
    for row in rows {
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let client_nonce: Option<String> = row.try_get("clientNonce")?;
        let (blocks, _intact) =
            read_blocks(ring, &run.space_id, &run.thread_id, &message_id, &stored);
        let text: String = blocks
            .iter()
            .filter(|block| block.get("kind").and_then(Value::as_str) == Some("text"))
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        if client_nonce.as_deref().is_some_and(|nonce| nonce.starts_with("user-progress:")) {
            progress_parts.push(text.to_owned());
        } else {
            final_parts.push(text.to_owned());
        }
    }
    if let Some(last) = final_parts.last() {
        Ok((last.clone(), false))
    } else {
        let progress_only = !progress_parts.is_empty();
        Ok((progress_parts.join("\n\n"), progress_only))
    }
}

/// Bump a run's `updatedAt` so a failed outcome return
/// waits for the next pass (TS reconciler touch).
pub async fn touch_run_updated_at(pool: &PgPool, run_id: &str) -> Result<(), BotMessagesError> {
    sqlx::query(
        r#"UPDATE runs SET "updatedAt" = now()
           WHERE id = $1 AND "botOutcomeReturnedAt" IS NULL"#,
    )
    .bind(run_id)
    .execute(pool)
    .await?;
    Ok(())
}

/// The intent an outcome text carries (TS sweep mapping):
/// the latest final text is a result, progress is status.
pub fn outcome_intent(progress_only: bool) -> BotMessageIntent {
    if progress_only {
        BotMessageIntent::Status
    } else {
        BotMessageIntent::Result
    }
}
