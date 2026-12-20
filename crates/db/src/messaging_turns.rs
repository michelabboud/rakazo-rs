//! MSG-10: one turn written into a chat (TS
//! `sendUserMessage` in `packages/db/src/threads/events.ts`,
//! rules T1-T10): replay by client nonce, the space-work
//! gate, the message first under the thread lock, then a
//! new run, a joined steering message, or a held one, the
//! caller's linked-chat claim, and the
//! `thread.message.created` event. The group fan-out in
//! `messaging_group_turn` is this shape specialized; this
//! is the general turn the direct path uses.

use std::sync::Arc;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use rakazo_auth::content_rows::ContentKeyRing;

use crate::chat_blocks;
use crate::error::DbError;
use crate::inbound_routines::{DeliverError, assert_bot_chat_open, is_linked_chat};
use crate::pg_row::column;
use crate::reactions;
use crate::system_tx::{Isolation, begin as begin_tx};

/// What one turn needs (TS `SendUserMessageInput` narrowed
/// to what the direct path passes).
pub struct TurnInput<'a> {
    pub space_id: &'a str,
    pub thread_id: &'a str,
    pub bot_id: &'a str,
    /// The run and task owner (the message's person).
    pub user_id: &'a str,
    /// Blocks for the message row (sealed on insert).
    pub blocks: Value,
    /// The task prompt (sealed on insert).
    pub prompt: &'a str,
    pub trigger: &'a str,
    pub client_nonce: Option<&'a str>,
    /// False writes the message and its event only (a
    /// quiet delivery): no space gate, no run, no steering.
    pub create_run: bool,
    pub allow_parallel_run: bool,
    /// Set the message's `runId` to a newly created run
    /// (the app send path; messaging turns leave it unset
    /// on the create path and set it only when steering).
    pub link_message_to_run: bool,
    pub model_pin: Option<(&'a str, &'a str, Option<&'a str>)>,
    /// A group text never bypasses a takeover wait (TS
    /// `fromGroup`); direct turns pass false.
    pub from_group: bool,
    /// The messaging channel this turn belongs to, when it
    /// comes from one (group turns); steers matching reads it.
    pub channel_id: Option<&'a str>,
    /// The T9 claim: the delivery must still reach this
    /// chat inside the transaction (TS `isLinkedChat`).
    pub linked_chat_claim: bool,
    /// A sender bot in another space (MSG-7 peer fanout): the
    /// in-transaction cross-space recheck (TS
    /// `crossSpaceSenderBotId`); the message rolls back with it.
    pub cross_space_sender_bot_id: Option<&'a str>,
    /// The team-chat claim (MSG-14 B12/B15): the external
    /// message is claimed inside this transaction, so a
    /// routine wake and the agent run can never both take it.
    pub team_chat_claim: Option<TeamChatClaim<'a>>,
}

/// One team-chat claim (TS `claim` in `sendUserMessage`
/// calls): the external message moves in the run's own
/// transaction or the whole turn rolls back.
#[derive(Clone, Copy, Debug)]
pub enum TeamChatClaim<'a> {
    /// A message routine took the message (B12): it becomes
    /// `ignored` with reason `message_routine_wake`.
    RoutineWake(&'a str),
    /// The agent run takes the message (B15): it becomes
    /// `running` under `runId` from one of `from`.
    AgentRun {
        external_message_id: &'a str,
        from: &'a [&'a str],
    },
}

impl TeamChatClaim<'_> {
    fn external_message_id(&self) -> &str {
        match self {
            TeamChatClaim::RoutineWake(id) => id,
            TeamChatClaim::AgentRun {
                external_message_id,
                ..
            } => external_message_id,
        }
    }
}

/// Applies one claim and removes the message's backup job,
/// in the caller's transaction (TS `claim` + `cancelIn`).
/// Answers whether the claim landed.
pub(crate) async fn apply_team_chat_claim(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    claim: &TeamChatClaim<'_>,
    run_id: Option<&str>,
) -> Result<bool, DbError> {
    let applied = match claim {
        TeamChatClaim::RoutineWake(id) => {
            sqlx::query(
                r#"UPDATE external_messages
                      SET status = 'ignored', "engagementReason" = 'message_routine_wake',
                          "updatedAt" = now()
                    WHERE id = $1 AND status = 'deferred'"#,
            )
            .bind(id)
            .execute(&mut **tx)
            .await?
        }
        TeamChatClaim::AgentRun {
            external_message_id,
            from,
        } => {
            sqlx::query(
                r#"UPDATE external_messages
                      SET status = 'running', "runId" = $1, "updatedAt" = now()
                    WHERE id = $2 AND status = ANY($3)"#,
            )
            .bind(run_id)
            .bind(external_message_id)
            .bind(from)
            .execute(&mut **tx)
            .await?
        }
    };
    if applied.rows_affected() != 1 {
        return Ok(false);
    }
    sqlx::query(crate::queue::CANCEL_JOB_SQL)
        .bind(format!("team_chat.engage:{}", claim.external_message_id()))
        .execute(&mut **tx)
        .await?;
    Ok(true)
}

/// One append's outcome (TS `SendUserMessageResult`).
pub struct Turn {
    pub message_id: String,
    pub seq: i32,
    /// The created run's id, else the busy run this turn
    /// joined or waits behind, else none.
    pub run_id: Option<String>,
    pub created_run: bool,
    /// The nonce was pruned with its message: nothing was
    /// written and no run exists.
    pub pruned: bool,
    /// The committed event's sequence, for the caller's
    /// realtime notify; none on a replay.
    pub event_seq: Option<i32>,
}

/// How an append can be refused (TS errors of the same names).
#[derive(Debug)]
pub enum TurnError {
    /// The space takes no work (paused or being deleted),
    /// including the runs trigger's `RKZ01` (T2).
    SpaceDeleting,
    /// The chat moved under the read target (T9 claim or
    /// the open-chat check): roll back, deliver elsewhere.
    ChatMoved,
    /// The cross-space sender may not reach this bot; the
    /// whole append rolled back (TS
    /// `CrossSpaceCommunicationBlockedError`).
    CrossSpaceBlocked,
    /// The team-chat claim lost: somebody else holds the
    /// external message (TS `SendClaimLostError`).
    ClaimLost,
    /// Storage failure.
    Db(DbError),
}

impl From<sqlx::Error> for TurnError {
    fn from(error: sqlx::Error) -> Self {
        if error
            .as_database_error()
            .and_then(|db| db.code())
            .map(|code| code.as_ref() == "RKZ01")
            .unwrap_or(false)
        {
            TurnError::SpaceDeleting
        } else {
            TurnError::Db(DbError::from(error))
        }
    }
}

impl From<DbError> for TurnError {
    fn from(error: DbError) -> Self {
        TurnError::Db(error)
    }
}

impl From<DeliverError> for TurnError {
    fn from(error: DeliverError) -> Self {
        match error {
            DeliverError::SpaceDeleting => TurnError::SpaceDeleting,
            DeliverError::ChatMoved => TurnError::ChatMoved,
            DeliverError::ClaimLost => TurnError::ClaimLost,
            DeliverError::Db(error) => TurnError::Db(error),
        }
    }
}

impl From<crate::reactions::ReactionError> for TurnError {
    fn from(error: crate::reactions::ReactionError) -> Self {
        match error {
            crate::reactions::ReactionError::Db(inner) => TurnError::Db(inner),
            crate::reactions::ReactionError::Isolation => {
                TurnError::Db(DbError::Message("turn target is gone".to_owned()))
            }
            crate::reactions::ReactionError::NotFound(message) => {
                TurnError::Db(DbError::Message(message))
            }
        }
    }
}

type TurnResult<T> = std::result::Result<T, TurnError>;

/// Append one user turn (T1-T10). Owns its transaction;
/// after a commit that created or joined a run the caller
/// wakes the run and notifies the thread.
pub async fn append_turn(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    input: TurnInput<'_>,
) -> TurnResult<Turn> {
    let key = reactions::space_key(ring, input.space_id);
    let mut tx = begin_tx(pool, "append messaging turn", Isolation::ReadCommitted)
        .await
        .map_err(TurnError::from)?;
    // T2: the space gate, before anything is written.
    if input.create_run {
        let takes_work = crate::bot_messages::space_takes_work(&mut tx, input.space_id)
            .await
            .map_err(|error| match error {
                crate::bot_messages::BotMessagesError::Storage(sqlx_error) => {
                    TurnError::from(sqlx_error)
                }
                crate::bot_messages::BotMessagesError::HistoryWrite => TurnError::ChatMoved,
            })?;
        if !takes_work {
            tx.rollback().await.ok();
            return Err(TurnError::SpaceDeleting);
        }
    }
    // T3: the thread lock first; the message follows under it.
    chat_blocks::lock_thread(&mut tx, input.thread_id)
        .await
        .map_err(TurnError::from)?;
    // T1: replay by client nonce (message, then pruned).
    if let Some(nonce) = input.client_nonce
        && let Some(turn) = replay(&mut tx, input.thread_id, nonce).await?
    {
        tx.rollback().await.ok();
        return Ok(turn);
    }
    let message = reactions::post_user_message_in(
        &mut tx,
        key.as_ref(),
        input.thread_id,
        input.user_id,
        &input.blocks,
        None,
        input.client_nonce,
    )
    .await?;
    // The cross-space recheck rides the transaction (TS
    // sendUserMessage): a revocation between the caller's
    // pre-check and here still rolls the message back.
    if let Some(sender_bot) = input.cross_space_sender_bot_id
        && !crate::messaging_commands::cross_space_communication_allowed(
            &mut tx,
            sender_bot,
            input.bot_id,
        )
        .await
        .map_err(TurnError::from)?
    {
        tx.rollback().await.ok();
        return Err(TurnError::CrossSpaceBlocked);
    }
    let author = reactions::load_author(&mut tx, input.user_id).await?;
    let (mut created_run, mut event_run_id) = (false, None::<String>);
    if input.create_run && input.allow_parallel_run {
        // A parallel run starts beside any active run (TS
        // `allowParallelRun`): always a fresh run.
        let run_id = reactions::create_task_run(
            &mut tx,
            ring,
            input.space_id,
            input.bot_id,
            input.thread_id,
            input.user_id,
            input.prompt,
            input.trigger,
            &message.id,
            input
                .client_nonce
                .map(|_| format!("send:{}", message.id))
                .as_deref(),
            input.model_pin,
        )
        .await?;
        created_run = true;
        if input.link_message_to_run {
            sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                .bind(&run_id)
                .bind(&message.id)
                .execute(&mut *tx)
                .await?;
        }
        event_run_id = Some(run_id);
    }
    if input.create_run && !input.allow_parallel_run {
        // T4/T5: pick the busy run this turn joins or waits behind.
        struct ActiveRun {
            id: String,
            user_id: String,
            trigger: Option<String>,
            status: String,
            lease_fence: i32,
            wake_at: Option<chrono::NaiveDateTime>,
            source_message_id: Option<String>,
            source_blocks: Option<Value>,
        }
        let active_rows = sqlx::query(
            r#"SELECT r.id, r."userId" AS user_id, r.trigger, r.status,
                      r."leaseFence" AS lease_fence, r."wakeAt" AS wake_at,
                      r."sourceMessageId" AS source_message_id,
                      sm.blocks AS source_blocks
               FROM runs r
               LEFT JOIN messages sm ON sm.id = r."sourceMessageId"
               LEFT JOIN routines rt ON rt.id = r."routineId"
               WHERE r."threadId" = $1 AND r."botId" = $2
                 AND r.status IN ('queued', 'leased', 'running', 'waiting_takeover')
                 AND NOT (r.trigger = 'routine' AND rt."inChat" = false)
               ORDER BY r."createdAt" ASC"#,
        )
        .bind(input.thread_id)
        .bind(input.bot_id)
        .fetch_all(&mut *tx)
        .await?;
        let mut active: Vec<ActiveRun> = Vec::new();
        for row in &active_rows {
            active.push(ActiveRun {
                id: column(row, "id")?,
                user_id: column(row, "user_id")?,
                trigger: column(row, "trigger")?,
                status: column(row, "status")?,
                lease_fence: column(row, "lease_fence")?,
                wake_at: column(row, "wake_at")?,
                source_message_id: column(row, "source_message_id")?,
                source_blocks: column(row, "source_blocks")?,
            });
        }
        let steers = |run: &ActiveRun| -> bool {
            if run.user_id != input.user_id {
                return false;
            }
            let (run_channel_id, intact) = match (&run.source_message_id, &run.source_blocks) {
                (Some(source_id), Some(stored)) => {
                    match chat_blocks::open_blocks(
                        ring.map(|arc| &**arc),
                        input.space_id,
                        input.thread_id,
                        source_id,
                        stored,
                    ) {
                        Ok(opened) => (messaging_channel_id_of(&opened), true),
                        Err(_) => (None, false),
                    }
                }
                _ => (None, true),
            };
            if !intact && run_channel_id.is_none() && run.source_message_id.is_some() {
                return false;
            }
            rakazo_core::runs::run_state::message_steers_run(
                input.trigger,
                run.trigger.as_deref(),
                input.channel_id,
                run_channel_id.as_deref(),
            )
        };
        let holding: Vec<&ActiveRun> = active
            .iter()
            .filter(|run| {
                !rakazo_core::runs::run_state::message_bypasses_takeover_wait(
                    Some(&run.status),
                    run.trigger.as_deref(),
                    input.from_group || steers(run),
                )
            })
            .collect();
        let busy: Option<&ActiveRun> = holding
            .iter()
            .find(|run| steers(run))
            .or_else(|| {
                holding.iter().find(|run| {
                    rakazo_core::runs::run_state::is_conversational_run(run.trigger.as_deref())
                })
            })
            .or_else(|| holding.first())
            .copied();
        match busy {
            None => {
                // T6: a new run for this message.
                let run_id = reactions::create_task_run(
                    &mut tx,
                    ring,
                    input.space_id,
                    input.bot_id,
                    input.thread_id,
                    input.user_id,
                    input.prompt,
                    input.trigger,
                    &message.id,
                    input
                        .client_nonce
                        .map(|_| format!("send:{}", message.id))
                        .as_deref(),
                    input.model_pin,
                )
                .await?;
                created_run = true;
                if input.link_message_to_run {
                    sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                        .bind(&run_id)
                        .bind(&message.id)
                        .execute(&mut *tx)
                        .await?;
                }
                event_run_id = Some(run_id);
            }
            Some(busy) => {
                // T7: steering for the busy run (held behind
                // it, or joined to it); T8: wake a takeover wait.
                let held = !steers(busy);
                let origin_trigger = (input.trigger == "messaging" || input.trigger == "webhook")
                    .then_some(input.trigger);
                let (pin_provider, pin_model, pin_thinking) = match input.model_pin {
                    Some((provider, model, thinking)) => (Some(provider), Some(model), thinking),
                    None => (None, None, None),
                };
                sqlx::query(
                    r#"INSERT INTO steering_messages
                         (id, "messageId", "botId", "userId", "runId", "originTrigger",
                          "modelProvider", "modelId", "thinkingLevel", "claimedAt", "createdAt")
                       VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, NULL, now())"#,
                )
                .bind(chat_blocks::new_id("steer"))
                .bind(&message.id)
                .bind(input.bot_id)
                .bind(input.user_id)
                .bind(if held { None } else { Some(&busy.id) })
                .bind(origin_trigger)
                .bind(pin_provider)
                .bind(pin_model)
                .bind(pin_thinking)
                .execute(&mut *tx)
                .await?;
                if !held
                    && input.trigger == "messaging"
                    && busy.status == "waiting_takeover"
                    && busy.wake_at.is_none()
                {
                    sqlx::query(
                        r#"UPDATE runs SET "wakeAt" = now()
                           WHERE id = $1 AND status = 'waiting_takeover'
                             AND "leaseFence" = $2 AND "wakeAt" IS NULL"#,
                    )
                    .bind(&busy.id)
                    .bind(busy.lease_fence)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                    .bind(&busy.id)
                    .bind(&message.id)
                    .execute(&mut *tx)
                    .await?;
                event_run_id = Some(busy.id.clone());
            }
        }
    }
    // T9: the caller's claim, then the open-chat check.
    if input.linked_chat_claim
        && !is_linked_chat(
            &mut tx,
            input.space_id,
            input.bot_id,
            input.user_id,
            input.thread_id,
        )
        .await?
    {
        tx.rollback().await.ok();
        return Err(TurnError::ChatMoved);
    }
    // The team-chat claim (MSG-14 B12/B15): inside the
    // run's transaction, after the thread lock.
    if let Some(claim) = &input.team_chat_claim
        && !apply_team_chat_claim(&mut tx, claim, event_run_id.as_deref()).await?
    {
        tx.rollback().await.ok();
        return Err(TurnError::ClaimLost);
    }
    assert_bot_chat_open(&mut tx, input.thread_id).await?;
    // T10: the created event, inside the same transaction.
    let mut payload = Map::new();
    payload.insert("messageId".to_owned(), json!(message.id));
    payload.insert("role".to_owned(), json!("user"));
    payload.insert("blocks".to_owned(), input.blocks.clone());
    if let Some(author) = author {
        payload.insert("author".to_owned(), author);
    }
    let event_seq = chat_blocks::append_event_with_run_in(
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
    Ok(Turn {
        message_id: message.id,
        seq: message.seq,
        run_id: event_run_id,
        created_run,
        pruned: false,
        event_seq: Some(event_seq),
    })
}

/// T1's replay read (TS `replay()`): the message by nonce
/// and its run (the oldest created from it, else the
/// message's own `runId`), or the pruned-nonce record.
async fn replay(
    tx: &mut sqlx::PgConnection,
    thread_id: &str,
    nonce: &str,
) -> TurnResult<Option<Turn>> {
    let found: Option<(String, i32, Option<String>)> = sqlx::query_as(
        r#"SELECT id, seq, "runId" FROM messages
           WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(thread_id)
    .bind(nonce)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((message_id, seq, message_run_id)) = found {
        let created: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM runs WHERE "sourceMessageId" = $1
               ORDER BY "createdAt" ASC LIMIT 1"#,
        )
        .bind(&message_id)
        .fetch_optional(&mut *tx)
        .await?;
        return Ok(Some(Turn {
            run_id: created.or(message_run_id),
            message_id,
            seq,
            created_run: false,
            pruned: false,
            event_seq: None,
        }));
    }
    let pruned: Option<(String, i32)> = sqlx::query_as(
        r#"SELECT "messageId", seq FROM pruned_message_nonces
           WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(thread_id)
    .bind(nonce)
    .fetch_optional(&mut *tx)
    .await?;
    Ok(pruned.map(|(message_id, seq)| Turn {
        message_id,
        seq,
        run_id: None,
        created_run: false,
        pruned: true,
        event_seq: None,
    }))
}

/// The messaging channel a message's blocks belong to (TS
/// `messagingChannelId`), read from the opened blocks.
fn messaging_channel_id_of(blocks: &Value) -> Option<String> {
    let items = blocks.as_array()?;
    for block in items {
        if block.get("kind").and_then(Value::as_str) == Some("channel_message")
            && let Some(channel) = block.get("channelId").and_then(Value::as_str)
        {
            return Some(channel.to_owned());
        }
    }
    None
}
