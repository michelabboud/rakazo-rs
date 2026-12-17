//! The pending-steering continuation run (ORG-6 P6):
//! when a departure cancels a run, the follow-ups other
//! people queued in that conversation start a run now.
//! TS source: `createPendingSteeringRun` in
//! `packages/db/src/threads/thread-steering.ts`, with
//! `HOLDS_CHAT` from `packages/db/src/runs/chat-holding-runs.ts`.
//! TOOL-8 will reuse this port for run endings generally.

use sqlx::{PgConnection, Row};

use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_core::runs::run_state::{
    CHAT_WAITING_RUN_TRIGGERS, QUEUE_HOLDING_RUN_STATUSES, STEERING_CONTINUATION_PROMPT,
};

use crate::chat_blocks::new_id;
use crate::content_read::{ContentSource, open_json};

struct PendingSteering {
    id: String,
    user_id: String,
    message_id: String,
    origin_trigger: Option<String>,
    model_provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    blocks: Vec<MessageBlock>,
    intact: bool,
}

impl PendingSteering {
    /// TS `steeringOrigin`: webhook/routine by record,
    /// else private unless a messaging origin with a
    /// channel marker (or unreadable blocks) says channel.
    fn origin(&self) -> String {
        match self.origin_trigger.as_deref() {
            Some("webhook") => return "webhook".to_owned(),
            Some("routine") => return "routine".to_owned(),
            Some("messaging") => {}
            _ => return "private".to_owned(),
        }
        let channel_id = self.blocks.iter().find_map(|block| match block {
            MessageBlock::ChannelMessage { channel_id, .. } => Some(channel_id.clone()),
            _ => None,
        });
        match channel_id {
            Some(channel) => format!("channel:{channel}"),
            None if self.intact => "private".to_owned(),
            None => "channel:unknown".to_owned(),
        }
    }

    fn may_be_channel(&self) -> bool {
        !self.intact
            || self
                .blocks
                .iter()
                .any(|block| matches!(block, MessageBlock::ChannelMessage { .. }))
    }
}

fn queue_holding_statuses() -> Vec<String> {
    use rakazo_contracts::ids::RunStatus;
    QUEUE_HOLDING_RUN_STATUSES
        .iter()
        .map(|status| match status {
            RunStatus::Queued => "queued",
            RunStatus::Leased => "leased",
            RunStatus::Running => "running",
            RunStatus::WaitingInput => "waiting_input",
            RunStatus::WaitingTakeover => "waiting_takeover",
            RunStatus::Completed => "completed",
            RunStatus::Failed => "failed",
            RunStatus::Cancelled => "cancelled",
        }.to_owned())
        .collect()
}

/// Whether a chat-holding run blocks a continuation in
/// this thread and bot (TS `blockingRun`): statuses that
/// hold the queue, excluding routine runs outside the
/// chat; optionally ignoring waiting automation queues.
async fn blocking_run(
    conn: &mut PgConnection,
    thread_id: &str,
    bot_id: &str,
    ignore_waiting_automation: bool,
) -> Result<bool, sqlx::Error> {
    let found: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (
             SELECT 1 FROM runs r
              LEFT JOIN routines rt ON rt.id = r."routineId"
             WHERE r."threadId" = $1 AND r."botId" = $2
               AND r.status = ANY($3)
               AND NOT (r.trigger = 'routine' AND rt.id IS NOT NULL AND NOT rt."inChat")
               AND ($4 = false OR NOT (
                     r.status = 'queued' AND r."startedAt" IS NULL
                     AND r.trigger = ANY($5))))"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(queue_holding_statuses())
    .bind(ignore_waiting_automation)
    .bind(CHAT_WAITING_RUN_TRIGGERS.to_vec())
    .fetch_one(&mut *conn)
    .await?;
    Ok(found)
}

/// Open one message's stored blocks (sealed ones through
/// the space keyring), reporting TS's `intact`: every
/// stored entry parsed as a block.
async fn read_blocks(
    conn: &mut PgConnection,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &serde_json::Value,
) -> (Vec<MessageBlock>, bool) {
    let ring = crate::group_rows::send_keyring();
    let location = rakazo_auth::content_crypto::ContentLocation {
        table: "messages".to_owned(),
        column: "blocks".to_owned(),
        row_id: message_id.to_owned(),
        owner: thread_id.to_owned(),
    };
    let opened = match open_json(
        ContentSource::Transaction(&mut *conn),
        ring.as_deref(),
        space_id,
        &location,
        stored.clone(),
    )
    .await
    {
        Ok(opened) => opened,
        Err(_) => return (Vec::new(), false),
    };
    let Some(array) = opened.as_array() else {
        return (Vec::new(), false);
    };
    let mut blocks = Vec::with_capacity(array.len());
    let mut intact = true;
    for entry in array {
        match serde_json::from_value::<MessageBlock>(entry.clone()) {
            Ok(block) => blocks.push(block),
            Err(_) => intact = false,
        }
    }
    (blocks, intact)
}

/// TS `continuationModelPin`: the pin applies only when
/// the whole batch agrees on provider, model and thinking.
fn continuation_model_pin(
    batch: &[&PendingSteering],
) -> Option<(String, String, Option<String>)> {
    let first = batch.first()?;
    let provider = first.model_provider.clone()?;
    let model = first.model_id.clone()?;
    let agreed = batch.iter().all(|item| {
        item.model_provider.as_deref() == Some(provider.as_str())
            && item.model_id.as_deref() == Some(model.as_str())
            && item.thinking_level == first.thinking_level
    });
    agreed.then(|| (provider, model, first.thinking_level.clone()))
}

/// Start a queued run for the pending steering of one
/// conversation and bot, as TS `createPendingSteeringRun`
/// does inside the caller's transaction. Returns the new
/// run id, or none when nothing may start now.
pub async fn create_pending_steering_run(
    conn: &mut PgConnection,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
) -> Result<Option<String>, sqlx::Error> {
    let paused: bool = sqlx::query_scalar(
        r#"SELECT "pausedAt" IS NOT NULL FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *conn)
    .await?
    .unwrap_or(true);
    if paused {
        return Ok(None);
    }
    let rows = sqlx::query(
        r#"SELECT s.id, s."userId", s."messageId", s."originTrigger",
                  s."modelProvider", s."modelId", s."thinkingLevel",
                  m.blocks AS message_blocks
             FROM steering_messages s
             JOIN messages m ON m.id = s."messageId"
            WHERE s."botId" = $1 AND s."runId" IS NULL AND m."threadId" = $2
            ORDER BY m.seq ASC, s.id ASC"#,
    )
    .bind(bot_id)
    .bind(thread_id)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut pending: Vec<PendingSteering> = Vec::with_capacity(rows.len());
    for row in &rows {
        let message_id: String = row.try_get("messageId")?;
        let (blocks, intact) = read_blocks(
            conn,
            space_id,
            thread_id,
            &message_id,
            &row.try_get::<serde_json::Value, _>("message_blocks")?,
        )
        .await;
        pending.push(PendingSteering {
            id: row.try_get("id")?,
            user_id: row.try_get("userId")?,
            message_id,
            origin_trigger: row.try_get("originTrigger")?,
            model_provider: row.try_get("modelProvider")?,
            model_id: row.try_get("modelId")?,
            thinking_level: row.try_get("thinkingLevel")?,
            blocks,
            intact,
        });
    }

    // One origin per continuation, private first; one
    // sender too. A blocked automatic origin may yield
    // to a channel origin in the same batch.
    let mut origin = if pending.iter().any(|item| item.origin() == "private") {
        "private".to_owned()
    } else {
        pending[0].origin()
    };
    let mut automatic = origin == "webhook" || origin == "routine";
    if blocking_run(conn, thread_id, bot_id, !automatic).await? {
        let channel = if automatic {
            pending
                .iter()
                .map(|item| item.origin())
                .find(|candidate| candidate.starts_with("channel:"))
        } else {
            None
        };
        match channel {
            Some(channel) if !blocking_run(conn, thread_id, bot_id, true).await? => {
                origin = channel;
                automatic = false;
            }
            _ => return Ok(None),
        }
    }
    let Some(user_item) = pending.iter().find(|item| item.origin() == origin) else {
        return Ok(None);
    };
    let user_id = user_item.user_id.clone();
    let batch: Vec<&PendingSteering> = pending
        .iter()
        .filter(|item| item.origin() == origin && item.user_id == user_id)
        .collect();
    let Some(source) = batch.last() else {
        return Ok(None);
    };
    let prompt = if automatic {
        rakazo_auth::content_rows::history_message_text(&serde_json::json!(source.blocks))
    } else {
        STEERING_CONTINUATION_PROMPT.to_owned()
    };
    let trigger = if automatic {
        origin.clone()
    } else if origin == "private"
        && batch
            .iter()
            .all(|item| item.origin_trigger.is_none() && !item.may_be_channel())
    {
        "follow_up".to_owned()
    } else {
        "messaging".to_owned()
    };
    let pin = continuation_model_pin(&batch);

    let task_id = new_id("task");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&user_id)
    .bind(&prompt)
    .execute(&mut *conn)
    .await?;
    let run_id = new_id("run");
    let (pin_provider, pin_model, pin_thinking) = match &pin {
        Some((provider, model, thinking)) => (
            Some(provider.clone()),
            Some(model.clone()),
            thinking.clone(),
        ),
        None => (None, None, None),
    };
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId", status, trigger,
                             "sourceMessageId", "modelProvider", "modelId", "thinkingLevel", "modelPinned",
                             "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9, $10, $11, $12, now(), now())"#,
    )
    .bind(&run_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&task_id)
    .bind(&user_id)
    .bind(&trigger)
    .bind(&source.message_id)
    .bind(&pin_provider)
    .bind(&pin_model)
    .bind(&pin_thinking)
    .bind(pin.is_some())
    .execute(&mut *conn)
    .await?;
    let batch_ids: Vec<String> = batch.iter().map(|item| item.id.clone()).collect();
    sqlx::query(
        r#"UPDATE steering_messages SET "runId" = $1, "claimedAt" = NULL
            WHERE id = ANY($2) AND "runId" IS NULL"#,
    )
    .bind(&run_id)
    .bind(&batch_ids)
    .execute(&mut *conn)
    .await?;
    Ok(Some(run_id))
}
