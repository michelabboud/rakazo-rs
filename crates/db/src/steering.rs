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
fn read_blocks(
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
