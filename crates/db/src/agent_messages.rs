//! Bots of different people: request, answer and use a
//! connection (MSG-28, TS
//! `packages/adapters/src/bots/agent-connections.ts`).
//! The target is found by chat address on the whole
//! deployment; messages ride the MSG-27 bot-message
//! machinery into the target identity's space and person.

use std::collections::HashSet;
use std::sync::Arc;

use rakazo_auth::content_crypto::DataKey;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::bot_messages::{
    BotAddress, bot_message_hop_exhausted, build_bot_message_wake_prompt, clamp_bot_message,
    next_bot_message_hop, sanitize_messaging_label,
};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool};

use crate::bot_messages::{
    BotMessagesError, BotRunRef, BotSender, current_bot_message_hop, from_reaction,
    is_retryable_conflict, is_unique_violation, post_message_in, space_key, space_takes_work,
};
use crate::chat_blocks::{append_event_with_run_in, new_id, notify_thread, wake_run};
use crate::error::DbError;
use crate::messaging_accounts::{MessagingIdentity, load_identity, shared_bot_messaging_identity};
use crate::messaging_commands::cross_space_communication_allowed;
use crate::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use crate::pg_row::column;
use crate::reactions::create_task_run;
use crate::system_tx::{Isolation, begin};

/// Why a connection call stopped before it could answer.
#[derive(Debug)]
pub enum AgentMessagesError {
    /// The database failed the read or the transaction.
    Storage(sqlx::Error),
    /// The run can no longer write thread history.
    HistoryWrite,
}

impl From<sqlx::Error> for AgentMessagesError {
    fn from(error: sqlx::Error) -> Self {
        AgentMessagesError::Storage(error)
    }
}

impl From<DbError> for AgentMessagesError {
    fn from(error: DbError) -> Self {
        match error {
            DbError::Sqlx(inner) => AgentMessagesError::Storage(inner),
            other => AgentMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(other))),
        }
    }
}

impl From<BotMessagesError> for AgentMessagesError {
    fn from(error: BotMessagesError) -> Self {
        match error {
            BotMessagesError::Storage(inner) => AgentMessagesError::Storage(inner),
            BotMessagesError::HistoryWrite => AgentMessagesError::HistoryWrite,
        }
    }
}

impl std::fmt::Display for AgentMessagesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AgentMessagesError::Storage(error) => write!(f, "agent message storage: {error}"),
            AgentMessagesError::HistoryWrite => write!(f, "Run cannot write thread history"),
        }
    }
}

impl std::error::Error for AgentMessagesError {}

/// One call's answer (TS `Result`): a refusal carries the
/// exact user-facing text.
#[derive(Debug)]
pub enum AgentResult<T> {
    Ok(T),
    Refused(String),
}

fn refused<T>(text: &str) -> AgentResult<T> {
    AgentResult::Refused(text.to_owned())
}

/// The unreachable-address text shared by every failing
/// lookup (G3): unknown, other platform, archived, or the
/// two bots may not talk across spaces.
const UNREACHABLE: &str = "no agent can be reached at that address";
const CHAT_LINKED_ONLY: &str = "only chat-linked agents can use agent connections";
const NOT_AVAILABLE: &str = "that agent is not available";

/// A bot row's owner and chat kind (TS `isSharedBotIdentity`
/// and the target reads).
struct BotBits {
    user_id: String,
    name: String,
    conversation_mode: String,
    archived: bool,
}

async fn load_bot_bits(
    conn: &mut PgConnection,
    bot_id: &str,
) -> Result<Option<BotBits>, AgentMessagesError> {
    let row = sqlx::query(
        r#"SELECT "userId", name, "conversationMode", "archivedAt" FROM bots WHERE id = $1"#,
    )
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    match row {
        Some(row) => Ok(Some(BotBits {
            user_id: column(&row, "userId")?,
            name: column(&row, "name")?,
            conversation_mode: column(&row, "conversationMode")?,
            archived: column::<Option<chrono::NaiveDateTime>>(&row, "archivedAt")?.is_some(),
        })),
        None => Ok(None),
    }
}

/// Whether an identity is its bot's shared one (TS
/// `isSharedBotIdentity`): the bot owner's, on a bot that
/// is not private.
fn is_shared(bits: &BotBits, identity: &MessagingIdentity) -> bool {
    bits.user_id == identity.user_id && bits.conversation_mode != "private"
}

/// `connect_agent` (G3-G7): request a standing connection
/// to the agent reachable at `address` on the sender's own
/// platform. Answers the resulting status.
pub async fn connect_agent(
    pool: &PgPool,
    sender: &BotSender,
    address: Option<&str>,
    reply_only_providers: &HashSet<String>,
) -> Result<AgentResult<String>, AgentMessagesError> {
    let address = address.map(str::trim).unwrap_or_default();
    if address.is_empty() {
        return Ok(refused("address is required"));
    }
    let Some(requester_identity) = shared_bot_messaging_identity(pool, &sender.id).await? else {
        return Ok(refused(CHAT_LINKED_ONLY));
    };
    let Some(target_identity) = load_identity(pool, &requester_identity.provider, address).await?
    else {
        return Ok(refused(UNREACHABLE));
    };
    let mut conn = pool.acquire().await?;
    let Some(target_bits) = load_bot_bits(&mut conn, &target_identity.bot_id).await? else {
        return Ok(refused(UNREACHABLE));
    };
    if !is_shared(&target_bits, &target_identity) {
        return Ok(refused(UNREACHABLE));
    }
    if target_identity.bot_id == sender.id {
        return Ok(refused("a bot cannot connect to itself"));
    }
    if target_bits.archived {
        return Ok(refused(UNREACHABLE));
    }
    if !cross_space_communication_allowed(&mut conn, &sender.id, &target_identity.bot_id).await? {
        return Ok(refused(UNREACHABLE));
    }
    let existing: Option<(String, String)> = sqlx::query_as(
        r#"SELECT id, status FROM agent_connections
           WHERE "requesterBotId" = $1 AND "targetBotId" = $2"#,
    )
    .bind(&sender.id)
    .bind(&target_identity.bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some((_, status)) = &existing
        && (status == "approved" || status == "pending")
    {
        return Ok(AgentResult::Ok(status.clone()));
    }

    let owner_name: Option<String> = sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
        .bind(&requester_identity.user_id)
        .fetch_optional(&mut *conn)
        .await?;
    let first_raw = owner_name
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default();
    let first_sanitized = sanitize_messaging_label(first_raw);
    let requester_first = if first_sanitized.is_empty() {
        "Someone".to_owned()
    } else {
        first_sanitized
    };
    let send_invite = !reply_only_providers.contains(&target_identity.provider);
    let invite_key = format!("connect:{}:{}", sender.id, target_identity.bot_id);
    let invite_body = format!(
        "{}'s agent ({}) wants to connect with your agent. Reply YES to allow, NO to decline.",
        requester_first,
        sanitize_messaging_label(&sender.name)
    );
    drop(conn);

    match claim_connection(
        pool,
        sender,
        &target_identity,
        existing.as_ref().map(|(id, _)| id.clone()),
        existing.as_ref().map(|(_, status)| status.clone()),
        send_invite,
        &invite_key,
        &invite_body,
    )
    .await?
    {
        Claim::Status(status) => Ok(AgentResult::Ok(status)),
        Claim::Refused(text) => Ok(refused(&text)),
        Claim::RaceLost => match load_pair_status(pool, sender, &target_identity.bot_id).await? {
            Some(status) if status == "approved" || status == "pending" => {
                Ok(AgentResult::Ok(status))
            }
            _ => Ok(refused("connection changed; try again")),
        },
    }
}

enum Claim {
    Status(String),
    Refused(String),
    RaceLost,
}

async fn load_pair_status(
    pool: &PgPool,
    sender: &BotSender,
    target_bot_id: &str,
) -> Result<Option<String>, AgentMessagesError> {
    Ok(sqlx::query_scalar(
        r#"SELECT status FROM agent_connections
           WHERE "requesterBotId" = $1 AND "targetBotId" = $2"#,
    )
    .bind(&sender.id)
    .bind(target_bot_id)
    .fetch_optional(pool)
    .await?)
}

/// The claim transaction (G6, G7): re-check the pair,
/// lock and reopen or insert the row, and record or
/// retire the invitation in the same transaction.
#[allow(clippy::too_many_arguments)]
async fn claim_connection(
    pool: &PgPool,
    sender: &BotSender,
    target_identity: &MessagingIdentity,
    existing_id: Option<String>,
    existing_status: Option<String>,
    send_invite: bool,
    invite_key: &str,
    invite_body: &str,
) -> Result<Claim, AgentMessagesError> {
    let outbound = MessagingOutboundRepository::new(pool.clone());
    let mut tx = begin(
        pool,
        "request an agent connection",
        Isolation::ReadCommitted,
    )
    .await?;
    if !cross_space_communication_allowed(&mut tx, &sender.id, &target_identity.bot_id).await? {
        tx.rollback().await.ok();
        return Ok(Claim::Refused(UNREACHABLE.to_owned()));
    }
    if let Some(existing_id) = &existing_id {
        let locked: Option<String> =
            sqlx::query_scalar(r#"SELECT status FROM agent_connections WHERE id = $1 FOR UPDATE"#)
                .bind(existing_id)
                .fetch_optional(&mut *tx)
                .await?;
        let Some(status) = locked else {
            tx.rollback().await.ok();
            return Ok(Claim::Refused("connection changed; try again".to_owned()));
        };
        if status == "approved" || status == "pending" {
            tx.commit().await?;
            return Ok(Claim::Status(status));
        }
        // Only reopen the status the caller observed; a
        // revoke landing meanwhile wins (G6).
        if existing_status.as_deref() != Some(status.as_str()) {
            tx.rollback().await.ok();
            return Ok(Claim::Refused("connection changed; try again".to_owned()));
        }
        sqlx::query(
            r#"UPDATE agent_connections
               SET status = 'pending', "requestVersion" = "requestVersion" + 1, "updatedAt" = now()
               WHERE id = $1"#,
        )
        .bind(existing_id)
        .execute(&mut *tx)
        .await?;
    } else {
        let inserted = sqlx::query(
            r#"INSERT INTO agent_connections
                 (id, "requesterBotId", "targetBotId", status, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, 'pending', now(), now())"#,
        )
        .bind(new_id("conn"))
        .bind(&sender.id)
        .bind(&target_identity.bot_id)
        .execute(&mut *tx)
        .await;
        match inserted {
            Ok(_) => {}
            Err(error) if is_unique_violation(&error) => {
                tx.rollback().await.ok();
                return Ok(Claim::RaceLost);
            }
            Err(error) => return Err(AgentMessagesError::Storage(error)),
        }
    }
    if send_invite {
        let lane = Lane::Dm(target_identity.id.clone());
        outbound
            .record_in(
                &mut tx,
                &lane,
                &[NewOutboundRow {
                    id: new_id("out"),
                    idempotency_key: invite_key.to_owned(),
                    kind: "dm".to_owned(),
                    identity_id: Some(target_identity.id.clone()),
                    thread_id: None,
                    body: invite_body.to_owned(),
                    source_message_id: None,
                }],
                true,
            )
            .await?;
        outbound.wake_lane(&mut tx, &lane).await?;
    } else {
        sqlx::query(r#"DELETE FROM "messaging_outbound" WHERE "idempotencyKey" = $1"#)
            .bind(invite_key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(Claim::Status("pending".to_owned()))
}

/// The newest pending request to this bot and the exact
/// arguments its approval card covers (G8): `None` when
/// there is no pending request, or the requester bot or
/// its shared identity is gone.
pub async fn prepare_agent_connection_response(
    pool: &PgPool,
    target_bot_id: &str,
    accept: bool,
) -> Result<Option<Value>, AgentMessagesError> {
    let pending: Option<(String, i32, String)> = sqlx::query_as(
        r#"SELECT id, "requestVersion", "requesterBotId" FROM agent_connections
           WHERE "targetBotId" = $1 AND status = 'pending'
           ORDER BY "updatedAt" DESC LIMIT 1"#,
    )
    .bind(target_bot_id)
    .fetch_optional(pool)
    .await?;
    let Some((connection_id, version, requester_bot_id)) = pending else {
        return Ok(None);
    };
    let Some(identity) = shared_bot_messaging_identity(pool, &requester_bot_id).await? else {
        return Ok(None);
    };
    let mut conn = pool.acquire().await?;
    let Some(bits) = load_bot_bits(&mut conn, &requester_bot_id).await? else {
        return Ok(None);
    };
    Ok(Some(json!({
        "accept": accept,
        "connection_id": connection_id,
        "connection_version": version,
        "requester_name": bits.name,
        "requester_address": identity.address,
        "requester_provider": identity.provider,
    })))
}

/// Answer the exact pending request shown on the card
/// (G10): only that id at that version, still pending,
/// and G4 re-checked when accepting.
pub async fn respond_agent_connection(
    pool: &PgPool,
    target_bot_id: &str,
    accept: bool,
    connection_id: &str,
    connection_version: i64,
) -> Result<AgentResult<String>, AgentMessagesError> {
    let requester: Option<String> = sqlx::query_scalar(
        r#"SELECT "requesterBotId" FROM agent_connections
           WHERE id = $1 AND "targetBotId" = $2 AND status = 'pending' AND "requestVersion" = $3
           ORDER BY "updatedAt" DESC LIMIT 1"#,
    )
    .bind(connection_id)
    .bind(target_bot_id)
    .bind(connection_version)
    .fetch_optional(pool)
    .await?;
    let Some(requester_bot_id) = requester else {
        return Ok(refused("no pending connection request"));
    };
    let status = if accept { "approved" } else { "declined" };
    let mut tx = begin(
        pool,
        "respond to an agent connection",
        Isolation::ReadCommitted,
    )
    .await?;
    if accept
        && !cross_space_communication_allowed(&mut tx, &requester_bot_id, target_bot_id).await?
    {
        tx.rollback().await.ok();
        return Ok(refused("connection request is no longer pending"));
    }
    let updated = sqlx::query(
        r#"UPDATE agent_connections SET status = $1, "updatedAt" = now()
           WHERE id = $2 AND status = 'pending' AND "requestVersion" = $3"#,
    )
    .bind(status)
    .bind(connection_id)
    .bind(connection_version)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 0 {
        tx.rollback().await.ok();
        return Ok(refused("connection request is no longer pending"));
    }
    tx.commit().await?;
    Ok(AgentResult::Ok(status.to_owned()))
}

/// One delivered agent message (G15).
#[derive(Clone, Debug)]
pub struct AgentDelivered {
    pub bot_id: String,
    pub name: String,
    pub replayed: bool,
}

/// `message_agent` (G11-G15): deliver into the connected
/// agent's own chat, task and run in its space, and the
/// sender's copy in the sender's chat. The text is
/// clamped (trimmed, cut at 8,000 with an ellipsis).
#[allow(clippy::too_many_arguments)]
pub async fn message_agent(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    address: Option<&str>,
    message: &str,
    delivery_key: Option<String>,
    lease: Option<(&str, i32)>,
) -> Result<AgentResult<AgentDelivered>, AgentMessagesError> {
    let message = clamp_bot_message(message);
    if message.is_empty() {
        return Ok(refused("message is required"));
    }
    let address = address.map(str::trim).unwrap_or_default();
    if address.is_empty() {
        return Ok(refused("address is required"));
    }
    let Some(sender_identity) = shared_bot_messaging_identity(pool, &sender.id).await? else {
        return Ok(refused(CHAT_LINKED_ONLY));
    };
    let Some(target_identity) = load_identity(pool, &sender_identity.provider, address).await?
    else {
        return Ok(refused(UNREACHABLE));
    };
    let mut conn = pool.acquire().await?;
    let Some(target_bits) = load_bot_bits(&mut conn, &target_identity.bot_id).await? else {
        return Ok(refused(UNREACHABLE));
    };
    if !is_shared(&target_bits, &target_identity) {
        return Ok(refused(UNREACHABLE));
    }
    if target_identity.bot_id == sender.id {
        return Ok(refused("a bot cannot message itself"));
    }
    let connection_id: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM agent_connections
           WHERE status = 'approved'
             AND (("requesterBotId" = $1 AND "targetBotId" = $2)
               OR ("requesterBotId" = $2 AND "targetBotId" = $1))
           LIMIT 1"#,
    )
    .bind(&sender.id)
    .bind(&target_identity.bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(connection_id) = connection_id else {
        return Ok(refused(UNREACHABLE));
    };
    let hop = next_bot_message_hop(Some(
        current_bot_message_hop(pool, ring, &run.space_id, run.source_message_id.as_deref())
            .await?,
    ));
    if bot_message_hop_exhausted(hop) {
        return Ok(refused(
            "bot-to-bot message limit reached for this chain; report back to the user instead of messaging another bot",
        ));
    }
    if target_bits.archived || target_bits.conversation_mode == "private" {
        return Ok(refused(NOT_AVAILABLE));
    }
    let target_thread_id: Option<String> =
        sqlx::query_scalar(r#"SELECT id FROM threads WHERE "botId" = $1 LIMIT 1"#)
            .bind(&target_identity.bot_id)
            .fetch_optional(&mut *conn)
            .await?;
    let Some(target_thread_id) = target_thread_id else {
        return Ok(refused(NOT_AVAILABLE));
    };
    let target_name = target_bits.name.clone();
    drop(conn);

    let delivery_key = delivery_key
        .as_ref()
        .map(|key| format!("agent-message:{key}"));
    let prompt = build_bot_message_wake_prompt(
        &BotAddress {
            id: sender.id.clone(),
            name: sender.name.clone(),
            description: None,
        },
        &message,
        None,
        None,
        true,
    );
    let mut last_error = None;
    for _attempt in 0..3 {
        match deliver_attempt(
            pool,
            ring,
            run,
            sender,
            &message,
            hop,
            &target_identity,
            &target_name,
            &target_thread_id,
            &connection_id,
            &prompt,
            delivery_key.as_deref(),
            lease,
        )
        .await
        {
            Ok(AgentResult::Ok(delivered)) => return Ok(AgentResult::Ok(delivered)),
            Ok(refusal @ AgentResult::Refused(_)) => return Ok(refusal),
            Err(AgentMessagesError::Storage(ref error)) if is_retryable_conflict(error) => {
                last_error = Some(AgentMessagesError::Storage(sqlx::Error::Io(
                    std::io::Error::other("transaction conflict"),
                )));
            }
            Err(AgentMessagesError::Storage(ref error))
                if delivery_key.is_some() && is_unique_violation(error) =>
            {
                let winner: Option<String> = sqlx::query_scalar(
                    r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
                )
                .bind(&target_thread_id)
                .bind(delivery_key.as_deref())
                .fetch_optional(pool)
                .await?;
                if winner.is_some() {
                    return Ok(AgentResult::Ok(AgentDelivered {
                        bot_id: target_identity.bot_id.clone(),
                        name: target_name.clone(),
                        replayed: true,
                    }));
                }
                return Err(AgentMessagesError::Storage(sqlx::Error::Io(
                    std::io::Error::other("delivery failed"),
                )));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("attempts ran"))
}

#[allow(clippy::too_many_arguments)]
async fn deliver_attempt(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    message: &str,
    hop: i64,
    target_identity: &MessagingIdentity,
    target_name: &str,
    target_thread_id: &str,
    connection_id: &str,
    prompt: &str,
    delivery_key: Option<&str>,
    lease: Option<(&str, i32)>,
) -> Result<AgentResult<AgentDelivered>, AgentMessagesError> {
    let sender_key: Option<DataKey> = space_key(ring, &run.space_id);
    let target_key: Option<DataKey> = space_key(ring, &target_identity.space_id);
    let mut tx = begin(pool, "agent message delivery", Isolation::ReadCommitted).await?;
    if !space_takes_work(&mut tx, &target_identity.space_id).await? {
        return Ok(refused("this Space is being deleted"));
    }
    if let Some(key) = delivery_key {
        let already: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
        )
        .bind(target_thread_id)
        .bind(key)
        .fetch_optional(&mut *tx)
        .await?;
        if already.is_some() {
            return Ok(AgentResult::Ok(AgentDelivered {
                bot_id: target_identity.bot_id.clone(),
                name: target_name.to_owned(),
                replayed: true,
            }));
        }
    }
    let mut thread_ids = vec![run.thread_id.clone(), target_thread_id.to_owned()];
    thread_ids.sort();
    thread_ids.dedup();
    for thread_id in &thread_ids {
        sqlx::query("SELECT id FROM threads WHERE id = $1 FOR UPDATE")
            .bind(thread_id)
            .execute(&mut *tx)
            .await?;
    }
    let mode: Option<String> =
        sqlx::query_scalar(r#"SELECT "conversationMode" FROM bots WHERE id = $1 FOR SHARE"#)
            .bind(&target_identity.bot_id)
            .fetch_optional(&mut *tx)
            .await?;
    if mode.as_deref() != Some("shared") {
        return Ok(refused(NOT_AVAILABLE));
    }
    if !cross_space_communication_allowed(&mut tx, &sender.id, &target_identity.bot_id).await? {
        return Ok(refused(UNREACHABLE));
    }
    let still_running: Option<String> =
        sqlx::query_scalar(r#"SELECT id FROM runs WHERE id = $1 AND status = 'running'"#)
            .bind(&run.id)
            .fetch_optional(&mut *tx)
            .await?;
    if still_running.is_none() {
        return Ok(refused("source run is no longer active"));
    }
    let locked_status: Option<String> =
        sqlx::query_scalar(r#"SELECT status FROM agent_connections WHERE id = $1 FOR UPDATE"#)
            .bind(connection_id)
            .fetch_optional(&mut *tx)
            .await?;
    if locked_status.as_deref() != Some("approved") {
        return Ok(refused("connection is no longer approved"));
    }

    let inbound_block = json!({
        "kind": "bot_message_received",
        "fromBotId": sender.id,
        "fromBotName": sender.name,
        "text": message,
        "hop": hop,
    });
    let outbound_block = json!({
        "kind": "bot_message_sent",
        "toBotId": target_identity.bot_id,
        "toBotName": target_name,
        "text": message,
    });
    let (inbound_id, _) = post_message_in(
        &mut tx,
        target_key.as_ref(),
        &target_identity.space_id,
        target_thread_id,
        "user",
        &Value::Array(vec![inbound_block.clone()]),
        None,
        None,
        None,
        None,
        delivery_key,
        false,
        None,
    )
    .await?;
    let (outbound_id, _) = post_message_in(
        &mut tx,
        sender_key.as_ref(),
        &run.space_id,
        &run.thread_id,
        "bot",
        &Value::Array(vec![outbound_block.clone()]),
        Some(&run.bot_id),
        None,
        Some(&run.id),
        None,
        None,
        false,
        Some((lease, false)),
    )
    .await?;
    let next_run_id = create_task_run(
        &mut tx,
        ring,
        &target_identity.space_id,
        &target_identity.bot_id,
        target_thread_id,
        &target_identity.user_id,
        prompt,
        "bot_message",
        &inbound_id,
        None,
        None,
    )
    .await
    .map_err(from_reaction)?;
    sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
        .bind(&next_run_id)
        .bind(&inbound_id)
        .execute(&mut *tx)
        .await?;
    let target_event_seq = append_event_with_run_in(
        &mut tx,
        target_key.as_ref(),
        &target_identity.space_id,
        target_thread_id,
        &target_identity.bot_id,
        Some(&next_run_id),
        "thread.message.created",
        json!({
            "messageId": inbound_id,
            "role": "user",
            "blocks": [inbound_block],
        }),
    )
    .await?;
    let sender_event_seq = append_event_with_run_in(
        &mut tx,
        sender_key.as_ref(),
        &run.space_id,
        &run.thread_id,
        &run.bot_id,
        Some(&run.id),
        "thread.message.created",
        json!({
            "messageId": outbound_id,
            "role": "bot",
            "blocks": [outbound_block],
        }),
    )
    .await?;
    tx.commit().await?;
    notify_thread(pool, target_thread_id, target_event_seq).await;
    notify_thread(pool, &run.thread_id, sender_event_seq).await;
    wake_run(pool, &next_run_id).await;
    Ok(AgentResult::Ok(AgentDelivered {
        bot_id: target_identity.bot_id.clone(),
        name: target_name.to_owned(),
        replayed: false,
    }))
}
