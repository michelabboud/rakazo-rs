//! Inbound routine delivery (MSG-12 W5–W9, MEM-21 W9): one
//! transaction that posts a delivery message to the owner's
//! chat and either starts its turn or leaves the message as
//! unclaimed steering on the run that holds the chat. TS
//! sources: `apps/api/src/webhooks/webhook-inbound.ts`
//! (`deliverWebhookEvent`) over `sendUserMessage` in
//! `packages/db/src/threads/events.ts`, with the owner-chat
//! claim from `packages/adapters/src/threads/linked-chat-thread.ts`.
//!
//! A webhook delivery never steers a run as its own turn
//! (TS `messageSteersRun`): it waits unclaimed, or starts a
//! `webhook`-trigger run when the chat is free. The caller
//! wakes the returned run and notifies after the commit; a
//! moved chat surfaces as [`DeliverError::ChatMoved`] so the
//! caller can deliver once more to the owner's current chat.

use std::sync::Arc;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::routine_events::inbound_routine_block;

use crate::chat_blocks::{append_event_with_run_in, lock_thread, new_id};
use crate::error::{DbError, SPACE_PAUSED_SQLSTATE};
use crate::reactions::{
    QUEUE_HOLDING_RUN_STATUSES, create_task_run, load_author, post_user_message_in, space_key,
};
use crate::system_tx::{Isolation, begin};

/// One routine a delivery starts, as the turn reads it.
#[derive(Clone, Debug)]
pub struct DeliverRoutine {
    pub member_user_id: Option<String>,
    pub name: String,
    pub prompt: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<String>,
}

/// One delivery attempt.
pub struct DeliverInput<'a> {
    pub space_id: &'a str,
    pub bot_id: &'a str,
    /// The chat resolved before the transaction.
    pub thread_id: &'a str,
    /// The bot creator the delivery runs as.
    pub user_id: &'a str,
    /// The target chat's member, when it is a private chat.
    pub member_user_id: Option<&'a str>,
    /// The event prompt (already fenced by the caller).
    pub prompt: &'a str,
    /// `webhook` or `github` (the run trigger stays `webhook`).
    pub source: &'static str,
    pub routines: Vec<DeliverRoutine>,
    pub idempotency_key: Option<&'a str>,
    /// Attachment blocks after the delivery text (none from the
    /// webhook routes; messaging and email pass theirs).
    pub attachment_blocks: Vec<Value>,
    /// Messaging wakes share the live chat thread; keep a separate
    /// run instead of holding the delivery as steering (TS
    /// `allowParallelRun`).
    pub allow_parallel_run: bool,
    /// The target is the owner's own chat, checked again as the
    /// delivery commits (TS `ownerChat`); without it a private-only
    /// routine set checks the linked chat instead.
    pub owner_chat: bool,
    /// The team-chat claim (MSG-14 B12): replaces the
    /// owner/private claim checks inside the transaction.
    pub team_chat_claim: Option<crate::messaging_turns::TeamChatClaim<'a>>,
}

/// What one delivery committed.
#[derive(Clone, Debug)]
pub struct DeliverOutcome {
    pub message_id: String,
    pub run_id: Option<String>,
    pub seq: i32,
    /// The `thread.message.created` event seq, absent on a
    /// nonce replay (nothing was appended then).
    pub event_seq: Option<i32>,
}

/// Why a delivery stopped.
#[derive(Debug)]
pub enum DeliverError {
    /// The space is paused or being deleted (TS
    /// `SpaceDeletionInProgressError`): the route answers 409.
    SpaceDeleting,
    /// The owner's chat moved under the read target (TS
    /// `OwnerChatMovedError` / `ChatMovedError`): the caller
    /// may deliver once more to the current chat.
    ChatMoved,
    /// The team-chat claim lost: somebody else holds the
    /// external message (TS `SendClaimLostError`).
    ClaimLost,
    /// Storage failure.
    Db(DbError),
}

impl std::fmt::Display for DeliverError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeliverError::SpaceDeleting => f.write_str("space is paused or being deleted"),
            DeliverError::ChatMoved => f.write_str("owner chat moved"),
            DeliverError::ClaimLost => f.write_str("team chat claim lost"),
            DeliverError::Db(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for DeliverError {}

impl From<sqlx::Error> for DeliverError {
    fn from(error: sqlx::Error) -> Self {
        if error
            .as_database_error()
            .and_then(|db| db.code())
            .as_deref()
            == Some(SPACE_PAUSED_SQLSTATE)
        {
            Self::SpaceDeleting
        } else {
            Self::Db(DbError::Sqlx(error))
        }
    }
}

impl From<crate::reactions::ReactionError> for DeliverError {
    fn from(error: crate::reactions::ReactionError) -> Self {
        match error {
            crate::reactions::ReactionError::Db(inner) => Self::from(inner),
            crate::reactions::ReactionError::Isolation => {
                Self::Db(DbError::Message("delivery target is gone".to_owned()))
            }
            crate::reactions::ReactionError::NotFound(message) => {
                Self::Db(DbError::Message(message))
            }
        }
    }
}

impl From<DbError> for DeliverError {
    fn from(error: DbError) -> Self {
        match error {
            DbError::Sqlx(inner) => Self::from(inner),
            other => Self::Db(other),
        }
    }
}

pub type DeliverResult<T> = Result<T, DeliverError>;

/// The nonce a delivery deduplicates on (TS
/// `inboundDeliveryClientNonce`): source, bot, and the
/// base64url SHA-256 of the caller's key.
pub fn inbound_delivery_client_nonce(source: &str, bot_id: &str, idempotency_key: &str) -> String {
    let digest = Sha256::digest(idempotency_key.as_bytes());
    format!("{source}:{bot_id}:{}", base64url_nopad(&digest))
}

/// Base64url without padding (TS `digest("base64url")`).
fn base64url_nopad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(triple >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[triple as usize & 63] as char);
        }
    }
    out
}

/// The model pin one delivery's routines agree on (TS
/// `inboundRoutineModelPin`): every routine pinned the same
/// provider, model and thinking level, or none is pinned.
fn agreed_model_pin(routines: &[DeliverRoutine]) -> Option<(String, String, Option<String>)> {
    let pin_of = |routine: &DeliverRoutine| match (&routine.model_provider, &routine.model_id) {
        (Some(provider), Some(model)) if !model.trim().is_empty() => Some((
            provider.clone(),
            model.clone(),
            routine.thinking_level.clone(),
        )),
        _ => None,
    };
    let first = pin_of(routines.first()?)?;
    if routines
        .iter()
        .all(|routine| pin_of(routine).as_ref() == Some(&first))
    {
        Some(first)
    } else {
        None
    }
}

/// The heading above the event prompt (TS
/// `deliverWebhookEvent`'s source lines).
fn source_heading(source: &str) -> &'static str {
    match source {
        "github" => "Inbound GitHub event metadata:",
        "messaging" => "Inbound messaging event:",
        "email" => "Inbound email:",
        _ => "Inbound webhook payload:",
    }
}

/// Non-conversational run triggers (TS
/// `NON_CONVERSATIONAL_RUN_TRIGGERS`): a delivery never joins
/// one of these as its busy run's steering partner choice.
const NON_CONVERSATIONAL_RUN_TRIGGERS: &[&str] = &[
    "routine",
    "webhook",
    "created",
    "tickets",
    "bot_message",
    "helper",
];

fn is_conversational(trigger: &str) -> bool {
    !NON_CONVERSATIONAL_RUN_TRIGGERS.contains(&trigger)
}

/// Whether the thread is still the chat the owner's own events
/// reach on this bot, read inside the send's transaction
/// (TS `isOwnerChat` when `require_bot_owner`, else
/// `isLinkedChat`): the bot row is held `FOR SHARE` so a mode
/// switch cannot commit between check and write.
async fn matches_bot_chat(
    tx: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    user_id: &str,
    thread_id: &str,
    private_only: bool,
    require_bot_owner: bool,
) -> Result<bool, DeliverError> {
    let bot = sqlx::query(
        r#"SELECT "conversationMode", "userId" FROM bots
           WHERE id = $1 AND "spaceId" = $2 FOR SHARE"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(bot) = bot else {
        return Ok(false);
    };
    let bot_user: String = bot.get("userId");
    let bot_private =
        bot.get::<Option<String>, _>("conversationMode").as_deref() == Some("private");
    let thread =
        sqlx::query(r#"SELECT "botId", "memberBotId", "memberUserId" FROM threads WHERE id = $1"#)
            .bind(thread_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(thread) = thread else {
        return Ok(false);
    };
    let bot_owner_ok = !require_bot_owner || bot_user == user_id;
    let shared_bot: Option<String> = thread.get("botId");
    if shared_bot.as_deref() == Some(bot_id) {
        return Ok(!private_only && bot_owner_ok && !bot_private);
    }
    let member_bot: Option<String> = thread.get("memberBotId");
    let member_user: Option<String> = thread.get("memberUserId");
    if member_bot.as_deref() != Some(bot_id)
        || member_user.as_deref() != Some(user_id)
        || !bot_private
        || !bot_owner_ok
    {
        return Ok(false);
    }
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(member.is_some())
}

/// TS `isLinkedChat`: the bot's chat for this user, without
/// requiring the bot to be the user's own. Used by the messaging
/// group fan-out (MSG-12 G14).
pub(crate) async fn is_linked_chat(
    conn: &mut PgConnection,
    space_id: &str,
    bot_id: &str,
    user_id: &str,
    thread_id: &str,
) -> Result<bool, DeliverError> {
    matches_bot_chat(conn, space_id, bot_id, user_id, thread_id, false, false).await
}

/// Refuses a chat its bot's mode now hides from everyone
/// (TS `assertBotChatOpen`): the shared chat of a private bot,
/// or a member's chat of a shared one.
pub(crate) async fn assert_bot_chat_open(
    tx: &mut PgConnection,
    thread_id: &str,
) -> Result<(), DeliverError> {
    let row = sqlx::query(
        r#"SELECT b.id IS NOT NULL AS has_shared, b."conversationMode" AS shared_mode,
                  mb.id IS NOT NULL AS has_member, mb."conversationMode" AS member_mode
           FROM threads t
           LEFT JOIN bots b ON b.id = t."botId"
           LEFT JOIN bots mb ON mb.id = t."memberBotId"
           WHERE t.id = $1"#,
    )
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(DeliverError::ChatMoved);
    };
    let shared_mode: Option<String> = row.get("shared_mode");
    let member_mode: Option<String> = row.get("member_mode");
    if (row.get::<bool, _>("has_shared") && shared_mode.as_deref() == Some("private"))
        || (row.get::<bool, _>("has_member") && member_mode.as_deref() != Some("private"))
    {
        return Err(DeliverError::ChatMoved);
    }
    Ok(())
}

/// Deliver one inbound event (TS `deliverWebhookEvent` over
/// `sendUserMessage`): the owner's routines that belong in
/// this chat head the prompt; the message then starts a
/// `webhook` turn or waits unclaimed on the holding run. A
/// repeated idempotency key replays the landed message; when
/// every routine was filtered out for this chat, nothing is
/// written (`Ok(None)`).
pub async fn deliver(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    input: DeliverInput<'_>,
) -> DeliverResult<Option<DeliverOutcome>> {
    let routines: Vec<DeliverRoutine> = input
        .routines
        .iter()
        .filter(|routine| {
            routine.member_user_id.is_none()
                || (routine.member_user_id.as_deref() == input.member_user_id
                    && input.member_user_id == Some(input.user_id))
        })
        .cloned()
        .collect();
    if !input.routines.is_empty() && routines.is_empty() {
        return Ok(None);
    }
    let prompt_text = if routines.is_empty() {
        input.prompt.to_owned()
    } else {
        let mut parts: Vec<String> = routines
            .iter()
            .map(|routine| inbound_routine_block(&routine.name, &routine.prompt))
            .collect();
        parts.push(String::new());
        parts.push(source_heading(input.source).to_owned());
        parts.push(input.prompt.to_owned());
        parts.join("\n")
    };
    let client_nonce = input
        .idempotency_key
        .map(|key| inbound_delivery_client_nonce(input.source, input.bot_id, key));
    let pin = agreed_model_pin(&routines);
    let private_only = routines
        .iter()
        .any(|routine| routine.member_user_id.is_some());
    let key = space_key(ring, input.space_id);
    let mut tx = begin(pool, "deliver an inbound event", Isolation::ReadCommitted).await?;
    // The space takes work: advisory-shared lock, then the
    // paused/deleting read (TS `spaceTakesWork`).
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(input.space_id)
        .execute(&mut *tx)
        .await?;
    let space_row = sqlx::query(r#"SELECT "deletingAt", "pausedAt" FROM spaces WHERE id = $1"#)
        .bind(input.space_id)
        .fetch_optional(&mut *tx)
        .await?;
    let space_gone = match &space_row {
        None => true,
        Some(row) => {
            row.get::<Option<chrono::NaiveDateTime>, _>("deletingAt")
                .is_some()
                || row
                    .get::<Option<chrono::NaiveDateTime>, _>("pausedAt")
                    .is_some()
        }
    };
    if space_gone {
        return Err(DeliverError::SpaceDeleting);
    }
    if !lock_thread(&mut tx, input.thread_id).await? {
        return Err(DeliverError::Db(DbError::Message(
            "delivery thread is missing".to_owned(),
        )));
    }
    // Nonce replay under the thread lock (TS `replay`).
    if let Some(nonce) = &client_nonce {
        let existing = sqlx::query(
            r#"SELECT id, seq, "runId" FROM messages
               WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(input.thread_id)
        .bind(nonce)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = existing {
            let message_id: String = row.get("id");
            let seq: i32 = row.get("seq");
            let linked: Option<String> = row.get("runId");
            let created: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM runs WHERE "sourceMessageId" = $1
                   ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
            )
            .bind(&message_id)
            .fetch_optional(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(Some(DeliverOutcome {
                message_id,
                run_id: created.or(linked),
                seq,
                event_seq: None,
            }));
        }
        let pruned = sqlx::query(
            r#"SELECT "messageId", seq FROM pruned_message_nonces
               WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(input.thread_id)
        .bind(nonce)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(row) = pruned {
            tx.commit().await?;
            return Ok(Some(DeliverOutcome {
                message_id: row.get("messageId"),
                run_id: None,
                seq: row.get("seq"),
                event_seq: None,
            }));
        }
    }
    let mut blocks: Vec<Value> = vec![
        json!({"kind": "delivery"}),
        json!({"kind": "text", "text": prompt_text}),
    ];
    blocks.extend(input.attachment_blocks.iter().cloned());
    let blocks_value = Value::Array(blocks);
    let message = post_user_message_in(
        &mut tx,
        key.as_ref(),
        input.thread_id,
        input.user_id,
        &blocks_value,
        None,
        client_nonce.as_deref(),
    )
    .await?;
    let author = load_author(&mut tx, input.user_id).await?;
    // The holding runs (TS `activeRuns` filtered by
    // `messageBypassesTakeoverWait`): a webhook delivery never
    // steers, so a waiting-takeover run is bypassed; the busy
    // run is the first conversational one, else the first held.
    let active_rows = sqlx::query(
        r#"SELECT r.id, r.trigger, r.status FROM runs r
           WHERE r."threadId" = $1 AND r."botId" = $2 AND r.status = ANY($3)
             AND NOT (r.trigger = 'routine' AND EXISTS (
                 SELECT 1 FROM routines ro
                 WHERE ro.id = r."routineId" AND NOT ro."inChat"))"#,
    )
    .bind(input.thread_id)
    .bind(input.bot_id)
    .bind(QUEUE_HOLDING_RUN_STATUSES)
    .fetch_all(&mut *tx)
    .await?;
    let busy: Option<String> = if input.allow_parallel_run {
        None
    } else {
        active_rows
            .iter()
            .filter(|row| row.get::<String, _>("status") != "waiting_takeover")
            .find(|row| {
                let trigger: String = row.get("trigger");
                is_conversational(&trigger)
            })
            .or_else(|| {
                active_rows
                    .iter()
                    .find(|row| row.get::<String, _>("status") != "waiting_takeover")
            })
            .map(|row| row.get("id"))
    };
    let pin_ref = pin.as_ref().map(|(provider, model, thinking)| {
        (provider.as_str(), model.as_str(), thinking.as_deref())
    });
    let event_run_id: Option<String> = match &busy {
        None => {
            let run_nonce = client_nonce
                .as_ref()
                .map(|_| format!("send:{}", message.id));
            let run_id = create_task_run(
                &mut tx,
                ring,
                input.space_id,
                input.bot_id,
                input.thread_id,
                input.user_id,
                &prompt_text,
                "webhook",
                &message.id,
                run_nonce.as_deref(),
                pin_ref,
            )
            .await?;
            Some(run_id)
        }
        Some(busy_id) => {
            // Held deliveries wait unclaimed (a webhook never
            // steers): the steering row carries the origin and
            // the agreed pin for the continuation that claims it.
            sqlx::query(
                r#"INSERT INTO steering_messages
                     (id, "messageId", "botId", "userId", "runId", "originTrigger",
                      "modelProvider", "modelId", "thinkingLevel", "claimedAt", "createdAt")
                   VALUES ($1, $2, $3, $4, NULL, 'webhook', $5, $6, $7, NULL, now())"#,
            )
            .bind(new_id("steer"))
            .bind(&message.id)
            .bind(input.bot_id)
            .bind(input.user_id)
            .bind(pin_ref.map(|pin| pin.0))
            .bind(pin_ref.map(|pin| pin.1))
            .bind(pin_ref.and_then(|pin| pin.2))
            .execute(&mut *tx)
            .await?;
            sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                .bind(busy_id)
                .bind(&message.id)
                .execute(&mut *tx)
                .await?;
            Some(busy_id.clone())
        }
    };
    // The claim (TS `isOwnerChat` / `isLinkedChat`): checked inside
    // the transaction that writes when the delivery targets the
    // owner's chat or only private routines matched.
    if let Some(claim) = &input.team_chat_claim {
        if !crate::messaging_turns::apply_team_chat_claim(&mut tx, claim, event_run_id.as_deref())
            .await?
        {
            return Err(DeliverError::ClaimLost);
        }
    } else if (input.owner_chat || private_only)
        && !matches_bot_chat(
            &mut tx,
            input.space_id,
            input.bot_id,
            input.user_id,
            input.thread_id,
            private_only,
            input.owner_chat,
        )
        .await?
    {
        return Err(DeliverError::ChatMoved);
    }
    assert_bot_chat_open(&mut tx, input.thread_id).await?;
    let mut payload = serde_json::Map::new();
    payload.insert("messageId".to_owned(), json!(message.id));
    payload.insert("role".to_owned(), json!("user"));
    payload.insert("blocks".to_owned(), blocks_value);
    if let Some(author) = author {
        payload.insert("author".to_owned(), author);
    }
    if let Some(call_id) =
        rakazo_core::bot_export::call_id_from_client_nonce(client_nonce.as_deref())
    {
        payload.insert("callId".to_owned(), json!(call_id));
    }
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        input.space_id,
        input.thread_id,
        input.bot_id,
        event_run_id.as_deref(),
        "thread.message.created",
        Value::Object(payload),
    )
    .await?;
    tx.commit().await?;
    Ok(Some(DeliverOutcome {
        message_id: message.id,
        run_id: event_run_id,
        seq: message.seq,
        event_seq: Some(event_seq),
    }))
}
