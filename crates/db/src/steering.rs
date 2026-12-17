//! Claiming steering messages into a running turn
//! (TOOL-10): TS `claimSteering` in
//! `packages/db/src/threads/thread-steering.ts`. The
//! caller owns the transaction; the claim locks the
//! thread row first, then the run lease, and writes the
//! `run.steering.claimed` event in the same transaction.
//! Rows of another person are never read into this run.

use std::collections::HashSet;
use std::sync::Arc;

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, open_json_located};
use rakazo_core::runs::run_state::{
    BACKGROUND_HELPER_TRIGGER, HELPER_RESULT_TRIGGER, is_conversational_run,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, Row};

use crate::run_history::{HistoryError, RunWrite, append_event_in};

#[derive(Debug)]
pub enum SteeringError {
    History(HistoryError),
    Storage(sqlx::Error),
}

impl std::fmt::Display for SteeringError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SteeringError::History(error) => write!(formatter, "{error}"),
            SteeringError::Storage(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for SteeringError {}

impl From<sqlx::Error> for SteeringError {
    fn from(error: sqlx::Error) -> Self {
        SteeringError::Storage(error)
    }
}

impl From<HistoryError> for SteeringError {
    fn from(error: HistoryError) -> Self {
        SteeringError::History(error)
    }
}

/// Who sent a claimed steering message (TS
/// `ClaimedSteeringMessage.origin`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SteeringOrigin {
    User,
    Member,
    Messaging,
    Webhook,
    Routine,
}

impl SteeringOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            SteeringOrigin::User => "user",
            SteeringOrigin::Member => "member",
            SteeringOrigin::Messaging => "messaging",
            SteeringOrigin::Webhook => "webhook",
            SteeringOrigin::Routine => "routine",
        }
    }
}

/// Everything a claim needs beyond the transaction.
pub struct ClaimSteering<'a> {
    pub thread_id: &'a str,
    pub bot_id: &'a str,
    pub run_id: &'a str,
    pub lease_owner: &'a str,
    pub lease_fence: i32,
    /// Steering row ids this turn already claimed.
    pub seen_ids: &'a [String],
}

/// One claimed message, as the model receives it.
#[derive(Clone, Debug)]
pub struct ClaimedSteering {
    pub id: String,
    pub message_id: String,
    pub text: String,
    pub blocks: Vec<Value>,
    pub origin: SteeringOrigin,
}

struct RunRow {
    space_id: String,
    user_id: String,
    trigger: String,
    thread_id: String,
    delegated_from_run_id: Option<String>,
    source_message_id: Option<String>,
}

fn channel_block(blocks: &[Value]) -> Option<&Value> {
    blocks
        .iter()
        .find(|block| block.get("kind").and_then(Value::as_str) == Some("channel_message"))
}

fn messaging_channel_id(blocks: &[Value]) -> Option<String> {
    channel_block(blocks)
        .and_then(|block| block.get("channelId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Open a message's blocks and read them as TS
/// `readMessageBlocks` does: known blocks in order, with
/// `intact` false when any entry was dropped (or the
/// sealed text would not open).
pub(crate) fn read_blocks(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> (Vec<Value>, bool) {
    let opened: Value = match ring {
        Some(ring) => match open_json_located(
            ring,
            &ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            },
            space_id,
            stored,
        ) {
            Ok(opened) => opened,
            Err(_) => return (Vec::new(), false),
        },
        None => stored.clone(),
    };
    let Some(entries) = opened.as_array() else {
        return (Vec::new(), false);
    };
    let blocks = crate::chat_blocks::stored_blocks(&opened);
    let intact = blocks.len() == entries.len();
    (blocks, intact)
}

async fn load_run(
    tx: &mut PgConnection,
    run_id: &str,
    bot_id: &str,
    space_id: &str,
    user_id: &str,
) -> Result<Option<RunRow>, SteeringError> {
    let row = sqlx::query(
        r#"SELECT "spaceId" AS space_id, "userId" AS user_id, trigger,
                  "delegatedFromRunId" AS delegated_from, "sourceMessageId" AS source_message_id,
                  "threadId" AS thread_id
           FROM runs WHERE id = $1 AND "botId" = $2 AND "spaceId" = $3 AND "userId" = $4"#,
    )
    .bind(run_id)
    .bind(bot_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(row.map(|row| RunRow {
        space_id: row.get("space_id"),
        user_id: row.get("user_id"),
        trigger: row.get("trigger"),
        thread_id: row.get("thread_id"),
        delegated_from_run_id: row.get("delegated_from"),
        source_message_id: row.get("source_message_id"),
    }))
}

struct Candidate {
    id: String,
    message_id: String,
    origin_trigger: Option<String>,
    user_id: String,
    blocks: Vec<Value>,
    intact: bool,
}

/// Claim the steering messages waiting for this run (and,
/// for a conversational run, this conversation's pending
/// rows), stamping them with the run and appending the
/// claim event. Anything not eligible leaves an empty
/// result, never an error.
pub async fn claim(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    input: &ClaimSteering<'_>,
) -> Result<Vec<ClaimedSteering>, SteeringError> {
    let locked: Option<String> =
        sqlx::query_scalar("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(input.thread_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked.is_none() {
        return Ok(Vec::new());
    }
    let run = sqlx::query(
        r#"SELECT "spaceId" AS space_id, "userId" AS user_id, trigger,
                  "delegatedFromRunId" AS delegated_from, "sourceMessageId" AS source_message_id
           FROM runs
           WHERE id = $1 AND "threadId" = $2 AND "botId" = $3 AND status = 'running'
             AND "leaseOwner" = $4 AND "leaseFence" = $5"#,
    )
    .bind(input.run_id)
    .bind(input.thread_id)
    .bind(input.bot_id)
    .bind(input.lease_owner)
    .bind(input.lease_fence)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(run) = run else {
        return Ok(Vec::new());
    };
    let run = RunRow {
        space_id: run.get("space_id"),
        user_id: run.get("user_id"),
        trigger: run.get("trigger"),
        thread_id: input.thread_id.to_owned(),
        delegated_from_run_id: run.get("delegated_from"),
        source_message_id: run.get("source_message_id"),
    };
    if run.trigger == "created" {
        return Ok(Vec::new());
    }
    let delegated_result = run.trigger == HELPER_RESULT_TRIGGER;
    // A helper-result turn answers in the originating
    // conversation, at most two delegations back.
    let mut conversation_trigger = run.trigger.clone();
    let mut conversation_source = run.source_message_id.clone();
    if delegated_result {
        let mut next_id = run.delegated_from_run_id.clone();
        let mut found = false;
        for _ in 0..2 {
            let Some(origin_id) = next_id.take() else { break };
            let Some(origin) = load_run(
                tx,
                &origin_id,
                input.bot_id,
                &run.space_id,
                &run.user_id,
            )
            .await?
            else {
                return Ok(Vec::new());
            };
            if origin.trigger != BACKGROUND_HELPER_TRIGGER
                && origin.trigger != HELPER_RESULT_TRIGGER
            {
                if origin.thread_id != input.thread_id {
                    return Ok(Vec::new());
                }
                conversation_trigger = origin.trigger.clone();
                conversation_source = origin.source_message_id.clone();
                found = true;
                break;
            }
            next_id = origin.delegated_from_run_id;
        }
        if !found {
            return Ok(Vec::new());
        }
    }
    let messaging = conversation_trigger == "messaging";
    if delegated_result && messaging && conversation_source.is_none() {
        return Ok(Vec::new());
    }
    // The conversation's source message decides the channel
    // shape; a source that lost entries may have lost its
    // channel marker, so it takes only addressed rows.
    let source_read: Option<(Vec<Value>, bool)> = match (&conversation_source, messaging) {
        (Some(source_id), true) => {
            let row = sqlx::query(r#"SELECT blocks FROM messages WHERE id = $1"#)
                .bind(source_id)
                .fetch_optional(&mut *tx)
                .await?;
            match row {
                Some(row) => {
                    let stored: Value = row.get("blocks");
                    Some(read_blocks(
                        ring,
                        &run.space_id,
                        input.thread_id,
                        source_id,
                        &stored,
                    ))
                }
                None => None,
            }
        }
        _ => None,
    };
    if delegated_result && source_read.as_ref().is_some_and(|(_, intact)| !intact) {
        return Ok(Vec::new());
    }
    let channel_id = source_read
        .as_ref()
        .and_then(|(blocks, _)| messaging_channel_id(blocks));
    let unknown_chat = source_read.as_ref().is_some_and(|(_, intact)| !intact)
        && channel_id.is_none();
    let direct_message = messaging && channel_id.is_none() && !unknown_chat;
    let pending_origin: Option<String> = if direct_message || channel_id.is_some() {
        Some("messaging".to_owned())
    } else {
        None
    };
    let conversational = is_conversational_run(Some(&run.trigger)) && !unknown_chat;
    let delegated_origin: Option<String> = if delegated_result {
        messaging.then(|| "messaging".to_owned())
    } else {
        None
    };

    let rows = sqlx::query(
        r#"SELECT s.id, s."messageId" AS message_id, s."originTrigger" AS origin_trigger,
                  s."userId" AS user_id, m.blocks, m.seq
           FROM steering_messages s
           JOIN messages m ON m.id = s."messageId"
           WHERE s."botId" = $1 AND s."userId" = $2
             AND (NOT $4 OR s."originTrigger" IS NOT DISTINCT FROM $3)
             AND NOT (s.id = ANY($5::text[]))
             AND (
               CASE WHEN $6 THEN (s."runId" IS NULL AND s."originTrigger" IS NOT DISTINCT FROM $7)
                             OR s."runId" = $8
                    ELSE s."runId" = $8 END
             )
             AND m."threadId" = $9
           ORDER BY m.seq ASC, s.id ASC"#,
    )
    .bind(input.bot_id)
    .bind(&run.user_id)
    .bind(&delegated_origin)
    .bind(delegated_result)
    .bind(input.seen_ids)
    .bind(conversational)
    .bind(&pending_origin)
    .bind(input.run_id)
    .bind(input.thread_id)
    .fetch_all(&mut *tx)
    .await?;

    let mut candidates: Vec<Candidate> = Vec::new();
    for row in rows {
        let message_id: String = row.get("message_id");
        let stored: Value = row.get("blocks");
        let (blocks, intact) = read_blocks(
            ring,
            &run.space_id,
            input.thread_id,
            &message_id,
            &stored,
        );
        if let Some(channel_id) = &channel_id {
            let in_channel = channel_block(&blocks).is_some_and(|block| {
                block.get("channelId").and_then(Value::as_str) == Some(channel_id.as_str())
            });
            if !in_channel {
                continue;
            }
        } else if direct_message && channel_block(&blocks).is_some() {
            continue;
        }
        candidates.push(Candidate {
            id: row.get("id"),
            message_id,
            origin_trigger: row.get("origin_trigger"),
            user_id: row.get("user_id"),
            intact,
            blocks,
        });
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
    sqlx::query(
        r#"UPDATE steering_messages SET "runId" = $1, "claimedAt" = now()
           WHERE id = ANY($2::text[]) AND "claimedAt" IS NULL"#,
    )
    .bind(input.run_id)
    .bind(&ids)
    .execute(&mut *tx)
    .await?;

    let next_message_seq: i32 = sqlx::query_scalar(
        r#"SELECT "nextMessageSeq" FROM threads WHERE id = $1"#,
    )
    .bind(input.thread_id)
    .fetch_one(&mut *tx)
    .await?;
    let mut payload = json!({
        "steeringIds": ids,
        "nextMessageSeq": next_message_seq,
    });
    if delegated_result {
        let external_safe = messaging
            && candidates
                .iter()
                .all(|c| c.origin_trigger.as_deref() == Some("messaging") && c.intact);
        payload["externalSafe"] = json!(external_safe);
    }
    append_event_in(
        tx,
        ring,
        &RunWrite {
            run_id: input.run_id,
            space_id: &run.space_id,
            thread_id: input.thread_id,
            bot_id: input.bot_id,
            lease: Some((input.lease_owner, input.lease_fence)),
        },
        "run.steering.claimed",
        &payload,
    )
    .await?;

    // In a group chat the row's user is the bot's owner,
    // not the sender, so the sender is matched by address.
    let mut own_addresses: HashSet<String> = HashSet::new();
    let group_pairs: Vec<(String, String)> = candidates
        .iter()
        .filter_map(|c| channel_block(&c.blocks))
        .map(|block| {
            (
                block
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                block
                    .get("fromAddress")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect();
    if !group_pairs.is_empty() {
        let providers: Vec<&str> = group_pairs.iter().map(|(p, _)| p.as_str()).collect();
        let addresses: Vec<&str> = group_pairs.iter().map(|(_, a)| a.as_str()).collect();
        let identities = sqlx::query(
            r#"SELECT provider, address FROM messaging_identities
               WHERE "userId" = $1 AND provider = ANY($2::text[]) AND address = ANY($3::text[])"#,
        )
        .bind(&run.user_id)
        .bind(&providers)
        .bind(&addresses)
        .fetch_all(&mut *tx)
        .await?;
        for identity in identities {
            own_addresses.insert(format!(
                "{}:{}",
                identity.get::<String, _>("provider"),
                identity.get::<String, _>("address")
            ));
        }
    }

    Ok(candidates
        .into_iter()
        .map(|candidate| {
            let sent_by_run_person = match channel_block(&candidate.blocks) {
                Some(block) => {
                    let key = format!(
                        "{}:{}",
                        block
                            .get("provider")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        block
                            .get("fromAddress")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    );
                    own_addresses.contains(&key)
                }
                None => candidate.intact && candidate.user_id == run.user_id,
            };
            let origin = match candidate.origin_trigger.as_deref() {
                Some("webhook") => SteeringOrigin::Webhook,
                Some("routine") => SteeringOrigin::Routine,
                _ if sent_by_run_person => SteeringOrigin::User,
                Some("messaging") => SteeringOrigin::Messaging,
                _ => SteeringOrigin::Member,
            };
            let text = rakazo_core::messages::attachments::blocks_to_agent_history_text(
                &candidate.blocks,
            );
            ClaimedSteering {
                id: candidate.id,
                message_id: candidate.message_id,
                text,
                blocks: candidate.blocks,
                origin,
            }
        })
        .collect())
}

struct PendingRow {
    id: String,
    message_id: String,
    user_id: String,
    origin_trigger: Option<String>,
    model_provider: Option<String>,
    model_id: Option<String>,
    thinking_level: Option<String>,
    blocks: Vec<Value>,
    intact: bool,
}

fn pending_origin(row: &PendingRow) -> String {
    match row.origin_trigger.as_deref() {
        Some("webhook") => "webhook".to_owned(),
        Some("routine") => "routine".to_owned(),
        Some("messaging") => match messaging_channel_id(&row.blocks) {
            Some(channel) => format!("channel:{channel}"),
            None => {
                if row.intact {
                    "private".to_owned()
                } else {
                    "channel:unknown".to_owned()
                }
            }
        },
        _ => "private".to_owned(),
    }
}

async fn blocking_run_exists(
    tx: &mut PgConnection,
    thread_id: &str,
    bot_id: &str,
    ignore_waiting_automation: bool,
) -> Result<bool, SteeringError> {
    let holding: Vec<String> = rakazo_core::runs::run_state::QUEUE_HOLDING_RUN_STATUSES
        .iter()
        .map(|status| {
            serde_json::to_value(status)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default()
        })
        .collect();
    let found: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM runs
           WHERE "threadId" = $1 AND "botId" = $2 AND status = ANY($3::text[])
             AND NOT (trigger = 'routine' AND EXISTS (
               SELECT 1 FROM routines ro
               WHERE ro.id = runs."routineId" AND NOT ro."inChat"))
             AND (NOT $4 OR NOT (status = 'queued' AND "startedAt" IS NULL
               AND trigger = ANY($5::text[])))
           LIMIT 1"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(&holding)
    .bind(ignore_waiting_automation)
    .bind(rakazo_core::runs::run_state::CHAT_WAITING_RUN_TRIGGERS)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(found.is_some())
}

/// Start a queued continuation run for pending steering
/// in this conversation (TS `createPendingSteeringRun`):
/// one origin (private first) and one sender per run;
/// nothing when the space is paused, nothing is pending,
/// or another run already holds the chat. The canonical
/// run and its worker mirror row are created together.
pub async fn create_pending_steering_run(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    bot_id: &str,
) -> Result<Option<String>, SteeringError> {
    let paused_at: Option<String> = sqlx::query_scalar(
        r#"SELECT "pausedAt"::text FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    if paused_at.is_some() {
        return Ok(None);
    }
    let rows = sqlx::query(
        r#"SELECT s.id, s."messageId" AS message_id, s."userId" AS user_id,
                  s."originTrigger" AS origin_trigger,
                  s."modelProvider" AS model_provider, s."modelId" AS model_id,
                  s."thinkingLevel" AS thinking_level, m.blocks
           FROM steering_messages s
           JOIN messages m ON m.id = s."messageId"
           WHERE s."botId" = $1 AND s."runId" IS NULL AND m."threadId" = $2
           ORDER BY m.seq ASC, s.id ASC"#,
    )
    .bind(bot_id)
    .bind(thread_id)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let mut pending: Vec<PendingRow> = Vec::with_capacity(rows.len());
    for row in rows {
        let message_id: String = row.get("message_id");
        let stored: Value = row.get("blocks");
        let (blocks, intact) = read_blocks(ring, space_id, thread_id, &message_id, &stored);
        pending.push(PendingRow {
            id: row.get("id"),
            message_id,
            user_id: row.get("user_id"),
            origin_trigger: row.get("origin_trigger"),
            model_provider: row.get("model_provider"),
            model_id: row.get("model_id"),
            thinking_level: row.get("thinking_level"),
            blocks,
            intact,
        });
    }
    let origins: Vec<String> = pending.iter().map(pending_origin).collect();
    let mut origin = if origins.iter().any(|value| value == "private") {
        "private".to_owned()
    } else {
        origins[0].clone()
    };
    let mut automatic = origin == "webhook" || origin == "routine";
    if blocking_run_exists(tx, thread_id, bot_id, !automatic).await? {
        let channel = if automatic {
            origins
                .iter()
                .find(|candidate| candidate.starts_with("channel:"))
                .cloned()
        } else {
            None
        };
        match channel {
            Some(channel) if !blocking_run_exists(tx, thread_id, bot_id, true).await? => {
                origin = channel;
                automatic = false;
            }
            _ => return Ok(None),
        }
    }
    let user_id = pending
        .iter()
        .zip(&origins)
        .find(|(_, candidate)| **candidate == origin)
        .map(|(row, _)| row.user_id.clone())
        .expect("origin picked from pending rows");
    let batch: Vec<&PendingRow> = pending
        .iter()
        .zip(&origins)
        .filter(|(row, candidate)| **candidate == origin && row.user_id == user_id)
        .map(|(row, _)| row)
        .collect();
    let source = batch.last().expect("batch non-empty");
    let prompt = if automatic {
        rakazo_core::messages::attachments::blocks_to_agent_history_text(&source.blocks)
    } else {
        "Respond to the user's steering context.".to_owned()
    };
    let model_pin = match (source_model_pin(&batch),) {
        (Some(pin),) => Some(pin),
        _ => None,
    };

    let task_id = crate::chat_blocks::new_id("task");
    let sealed_prompt = match ring.and_then(|ring| ring.current_for_space(space_id)) {
        Some(key) => rakazo_auth::content_crypto::seal_text(
            &key,
            &rakazo_auth::content_crypto::ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.clone(),
                owner: thread_id.to_owned(),
            },
            &prompt,
        ),
        None => prompt.clone(),
    };
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&user_id)
    .bind(&sealed_prompt)
    .execute(&mut *tx)
    .await?;

    let trigger = if automatic {
        origin.clone()
    } else if origin == "private"
        && batch.iter().all(|row| {
            row.origin_trigger.is_none() && channel_block(&row.blocks).is_none()
        }) {
        "follow_up".to_owned()
    } else {
        "messaging".to_owned()
    };
    let run_id = crate::chat_blocks::new_id("run");
    let (pin_provider, pin_model, pin_thinking, pin_pinned) = match &model_pin {
        Some((provider, model, thinking)) => {
            (Some(provider.as_str()), Some(model.as_str()), thinking.as_deref(), true)
        }
        None => (None, None, None, false),
    };
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
               status, trigger, "sourceMessageId", "modelProvider", "modelId",
               "thinkingLevel", "modelPinned", "createdAt", "updatedAt")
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
    .bind(pin_provider)
    .bind(pin_model)
    .bind(pin_thinking)
    .bind(pin_pinned)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, model_provider, model_id, status,
              status_history, task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', '["queued"]'::jsonb, $7, $8, $9, now(), now(), $10)"#,
    )
    .bind(&run_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&prompt)
    .bind(pin_provider)
    .bind(pin_model)
    .bind(&task_id)
    .bind(space_id)
    .bind(&user_id)
    .bind(&trigger)
    .execute(&mut *tx)
    .await?;

    let batch_ids: Vec<&str> = batch.iter().map(|row| row.id.as_str()).collect();
    sqlx::query(
        r#"UPDATE steering_messages SET "runId" = $1, "claimedAt" = NULL
           WHERE id = ANY($2::text[]) AND "runId" IS NULL"#,
    )
    .bind(&run_id)
    .bind(&batch_ids)
    .execute(&mut *tx)
    .await?;
    Ok(Some(run_id))
}

fn source_model_pin(
    batch: &[&PendingRow],
) -> Option<(String, String, Option<String>)> {
    let first = batch.first()?;
    let provider = first.model_provider.as_ref()?;
    let model = first.model_id.as_ref()?;
    let agreed = batch.iter().all(|row| {
        row.model_provider.as_ref() == Some(provider)
            && row.model_id.as_ref() == Some(model)
            && row.thinking_level == first.thinking_level
    });
    agreed.then(|| (provider.clone(), model.clone(), first.thinking_level.clone()))
}
