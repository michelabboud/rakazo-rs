//! Threads reactions, skipped pictures and group follow-ups
//! (TOOL-35): TS `apps/api/src/threads/thread-reactions.ts`,
//! `thread-images.ts` and the `react` / `skipImage` / `followUp`
//! routes in `apps/api/src/routes/threads.ts`.
//!
//! One transaction per procedure, locks ordered group then
//! thread; wakes and realtime notices ride after the commit
//! (the route layer owns those). The takeover hand-back answers
//! the waiting run here (`answer_takeover_done`, the TS
//! `answerTakeoverRequest` core) but does not clear the computer
//! control lease: that is TOOL-32's `releaseComputerControl`.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::{PgConnection, PgPool, Row};

use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::spaces::GROUP_MEMBER_MIN;
use rakazo_contracts::threads_rpc::MESSAGE_REACTIONS;

use crate::chat_blocks::{
    append_event_with_run_in, is_stored_block, lock_thread, new_id, open_blocks,
    stored_blocks,
};
use crate::error::DbError;
use crate::run_input::answer::{AnswerInput, answer_in};
use crate::run_input::text_answer::eligible_text_answer;
use crate::run_teardown::{RunRef, cancel_runs};
use crate::system_tx::{Isolation, begin};

pub mod follow_up;
pub mod skip_image;

pub use follow_up::{GroupFollowUpOutcome, answer_takeover_done, follow_up_group};
pub use skip_image::skip_image;

/// 30 s between reaction turns (TS `REACTION_TURN_COOLDOWN_MS`).
const REACTION_TURN_COOLDOWN: &str = "30 seconds";

/// Active statuses (TS `ACTIVE_RUN_STATUSES`).
const ACTIVE_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_input",
    "waiting_takeover",
];
/// Queue-holding statuses: active minus `waiting_input`
/// (TS `QUEUE_HOLDING_RUN_STATUSES`).
pub(crate) const QUEUE_HOLDING_RUN_STATUSES: &[&str] = &[
    "queued",
    "leased",
    "running",
    "waiting_takeover",
];

/// Why a reaction write stopped.
#[derive(Debug)]
pub enum ReactionError {
    /// TS `IsolationError`: the chat, group or message is not
    /// visible to this actor.
    Isolation,
    /// A client-visible refusal with its TS message
    /// (`Image attachment not found.`, `Conversation not found.`).
    NotFound(String),
    /// Storage failure.
    Db(DbError),
}

impl From<sqlx::Error> for ReactionError {
    fn from(error: sqlx::Error) -> Self {
        Self::Db(DbError::Sqlx(error))
    }
}

impl From<DbError> for ReactionError {
    fn from(error: DbError) -> Self {
        Self::Db(error)
    }
}

impl From<crate::run_input::RunInputError> for ReactionError {
    fn from(error: crate::run_input::RunInputError) -> Self {
        Self::Db(DbError::Message(error.to_string()))
    }
}

pub type ReactionResult<T> = Result<T, ReactionError>;

/// The chat a reaction procedure acts on, resolved by the caller
/// (TS `ThreadTarget` plus its thread). Group member ids are the
/// resolve-time read `skipImage` names its event bot from; the
/// react and follow-up paths reload members under the lock.
#[derive(Clone, Debug)]
pub struct ResolvedTarget {
    pub thread_id: String,
    /// The chat's bot in a bot chat; `None` in a group.
    pub bot_id: Option<String>,
    /// The group in a group chat; `None` in a bot chat.
    pub group_id: Option<String>,
    /// Group members in join order at resolve time.
    pub member_bot_ids: Vec<String>,
}

impl ResolvedTarget {
    /// The bot a bot chat names.
    pub fn bot_chat(bot_id: &str, thread_id: &str) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            bot_id: Some(bot_id.to_owned()),
            group_id: None,
            member_bot_ids: Vec::new(),
        }
    }

    /// A group chat with its resolve-time members.
    pub fn group_chat(group_id: &str, thread_id: &str, member_bot_ids: Vec<String>) -> Self {
        Self {
            thread_id: thread_id.to_owned(),
            bot_id: None,
            group_id: Some(group_id.to_owned()),
            member_bot_ids,
        }
    }
}

/// The space content key for sealing, when configured.
pub(crate) fn space_key(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
) -> Option<DataKey> {
    ring.and_then(|ring| ring.current_for_space(space_id))
}

/// Lock the space's group row (TS `lockSpaceGroup`): exactly one
/// row or the group is not this space's.
pub(super) async fn lock_space_group(
    tx: &mut PgConnection,
    space_id: &str,
    group_id: &str,
) -> ReactionResult<()> {
    let locked: Vec<String> = sqlx::query_scalar(
        r#"SELECT id FROM chat_groups
           WHERE id = $1 AND "spaceId" = $2 FOR NO KEY UPDATE"#,
    )
    .bind(group_id)
    .bind(space_id)
    .fetch_all(&mut *tx)
    .await?;
    if locked.len() != 1 {
        return Err(ReactionError::Isolation);
    }
    Ok(())
}

/// Touch the group's `updatedAt` (TS `touchGroupUpdatedAt`).
pub(super) async fn touch_group(tx: &mut PgConnection, group_id: &str) -> ReactionResult<()> {
    sqlx::query(r#"UPDATE chat_groups SET "updatedAt" = now() WHERE id = $1"#)
        .bind(group_id)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

/// The event payload author (TS `loadMessageAuthor`): the user
/// row's id and name, when the row exists.
pub(crate) async fn load_author(
    tx: &mut PgConnection,
    user_id: &str,
) -> ReactionResult<Option<Value>> {
    let row = sqlx::query(r#"SELECT id, name FROM "user" WHERE id = $1"#)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
    Ok(row.map(|row| {
        json!({
            "id": row.get::<String, _>("id"),
            "name": row.get::<Option<String>, _>("name"),
        })
    }))
}

/// Allocate the next message seq from the thread counter (the
/// `chat_blocks::post_in` shape).
async fn alloc_message_seq(tx: &mut PgConnection, thread_id: &str) -> ReactionResult<i32> {
    let seq: i32 = sqlx::query_scalar(
        r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1
           WHERE id = $1 RETURNING "nextMessageSeq" - 1"#,
    )
    .bind(thread_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(seq)
}

/// Seal stored blocks for one message row (the `chat_blocks`
/// `seal_for` messages arm).
pub(super) fn seal_blocks(
    key: Option<&DataKey>,
    message_id: &str,
    thread_id: &str,
    blocks: &Value,
) -> Value {
    match key {
        Some(key) => {
            let location = ContentLocation {
                table: "messages".to_owned(),
                column: "blocks".to_owned(),
                row_id: message_id.to_owned(),
                owner: thread_id.to_owned(),
            };
            rakazo_auth::content_rows::seal_message_blocks(key, &location, blocks)
        }
        None => blocks.clone(),
    }
}

/// One posted user message: id, seq and its stored `createdAt`.
pub struct PostedUser {
    pub id: String,
    pub seq: i32,
    pub created_at: DateTime<Utc>,
}

/// Post one user message inside the caller's transaction (TS
/// `createThreadMessageInTransaction` for a person): allocates
/// the seq, seals the blocks, advances the author's read row.
/// The caller holds the thread lock.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_user_message_in(
    tx: &mut PgConnection,
    key: Option<&DataKey>,
    thread_id: &str,
    user_id: &str,
    blocks: &Value,
    reply_to_message_id: Option<&str>,
    client_nonce: Option<&str>,
) -> ReactionResult<PostedUser> {
    let seq = alloc_message_seq(tx, thread_id).await?;
    let message_id = new_id("msg");
    let sealed = seal_blocks(key, &message_id, thread_id, blocks);
    let search_tokens: Vec<i32> = match key {
        Some(key) => rakazo_auth::content_rows::message_search_tokens(key, blocks, None),
        None => Vec::new(),
    };
    let blocks_text = serde_json::to_string(&sealed)
        .map_err(|error| DbError::Message(format!("message blocks: {error}")))?;
    let created_at: DateTime<Utc> = sqlx::query_scalar(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId",
                                 "replyToMessageId", "replyQuote", "replyQuotes", "runId",
                                 "clientNonce", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, 'user', $4::jsonb, NULL, $5, $6, NULL, NULL, NULL, $7, $8, now())
           RETURNING ("createdAt"::timestamptz) AS created_at"#,
    )
    .bind(&message_id)
    .bind(thread_id)
    .bind(seq)
    .bind(&blocks_text)
    .bind(user_id)
    .bind(reply_to_message_id)
    .bind(client_nonce)
    .bind(&search_tokens)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE thread_reads
           SET unread = FALSE, "lastReadSeq" = GREATEST("lastReadSeq", $3)
           WHERE "threadId" = $1 AND "userId" = $2"#,
    )
    .bind(thread_id)
    .bind(user_id)
    .bind(seq)
    .execute(&mut *tx)
    .await?;
    Ok(PostedUser {
        id: message_id,
        seq,
        created_at,
    })
}

/// Lock the group and load its member bots in join order (TS
/// `lockAndLoadGroupMembers`): the group must be live, threaded
/// here, and hold at least `GROUP_MEMBER_MIN` unarchived bots.
async fn lock_and_load_group_members(
    tx: &mut PgConnection,
    space_id: &str,
    group_id: &str,
    thread_id: &str,
) -> ReactionResult<Vec<String>> {
    lock_space_group(tx, space_id, group_id).await?;
    let group: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM chat_groups g
           WHERE g.id = $1 AND g."spaceId" = $2 AND g."archivedAt" IS NULL
             AND EXISTS (SELECT 1 FROM threads t WHERE t.id = $3 AND t."groupId" = g.id)"#,
    )
    .bind(group_id)
    .bind(space_id)
    .bind(thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    if group.is_none() {
        return Err(ReactionError::Isolation);
    }
    let members: Vec<String> = sqlx::query_scalar(
        r#"SELECT m."botId" FROM chat_group_members m
           JOIN bots b ON b.id = m."botId" AND b."archivedAt" IS NULL
           WHERE m."groupId" = $1
           ORDER BY m."createdAt" ASC, m."botId" ASC"#,
    )
    .bind(group_id)
    .fetch_all(&mut *tx)
    .await?;
    if members.len() < GROUP_MEMBER_MIN {
        return Err(ReactionError::Isolation);
    }
    Ok(members)
}

/// Open one stored blocks value and report TS `readMessageBlocks`
/// intactness: an array at all, and no entry dropped.
fn open_intact(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> Option<Vec<Value>> {
    let opened = open_blocks(ring.map(|v| &**v), space_id, thread_id, message_id, stored).ok()?;
    let entries = opened.as_array()?;
    if !entries.iter().all(is_stored_block) {
        return None;
    }
    Some(stored_blocks(&opened))
}

/// TS `messageReaction`: an emoji-only user reply beneath its
/// target, with no quoted reply riding it. `reply_quotes` is the
/// stored column: sealed envelopes count as carrying quotes.
fn is_reaction_message(
    role: &str,
    blocks: &[Value],
    reply_to_message_id: Option<&str>,
    reply_quotes: Option<&Value>,
) -> bool {
    if role != "user" || reply_to_message_id.is_none() || blocks.len() != 1 {
        return false;
    }
    let quotes_empty = match reply_quotes {
        None => true,
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    };
    if !quotes_empty {
        return false;
    }
    let block = &blocks[0];
    block.get("kind").and_then(Value::as_str) == Some("text")
        && block
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|text| MESSAGE_REACTIONS.contains(&text))
}

/// Create the queued task, canonical run and mirror run for one
/// turn (the `steering.rs` create shape). Returns the run id.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn create_task_run(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    bot_id: &str,
    thread_id: &str,
    user_id: &str,
    prompt: &str,
    trigger: &str,
    source_message_id: &str,
    client_nonce: Option<&str>,
    model_pin: Option<(&str, &str, Option<&str>)>,
) -> ReactionResult<String> {
    let (pin_provider, pin_model, pin_thinking) = match model_pin {
        Some((provider, model, thinking)) => {
            (Some(provider), Some(model), thinking.map(str::to_owned))
        }
        None => (None, None, None),
    };
    let pin_thinking = pin_thinking.as_deref();
    let task_id = new_id("task");
    let sealed_prompt = match space_key(ring, space_id) {
        Some(key) => rakazo_auth::content_crypto::seal_text(
            &key,
            &ContentLocation {
                table: "tasks".to_owned(),
                column: "prompt".to_owned(),
                row_id: task_id.clone(),
                owner: thread_id.to_owned(),
            },
            prompt,
        ),
        None => prompt.to_owned(),
    };
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', now(), now())"#,
    )
    .bind(&task_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(user_id)
    .bind(&sealed_prompt)
    .execute(&mut *tx)
    .await?;
    let run_id = new_id("run");
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
               status, trigger, "clientNonce", "sourceMessageId", "modelProvider", "modelId",
               "thinkingLevel", "modelPinned", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'queued', $7, $8, $9, $10, $11, $12, $13, now(), now())"#,
    )
    .bind(&run_id)
    .bind(space_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(&task_id)
    .bind(user_id)
    .bind(trigger)
    .bind(client_nonce)
    .bind(source_message_id)
    .bind(pin_provider)
    .bind(pin_model)
    .bind(pin_thinking)
    .bind(model_pin.is_some())
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"INSERT INTO rakazo_runs
             (run_id, bot_id, thread_id, prompt, model_provider, model_id, status,
              status_history, task_id, space_id, user_id, created_at, updated_at, trigger)
           VALUES ($1, $2, $3, $4, $9, $10, 'queued', '["queued"]'::jsonb, $5, $6, $7, now(), now(), $8)"#,
    )
    .bind(&run_id)
    .bind(bot_id)
    .bind(thread_id)
    .bind(prompt)
    .bind(&task_id)
    .bind(space_id)
    .bind(user_id)
    .bind(trigger)
    .bind(pin_provider)
    .bind(pin_model)
    .execute(&mut *tx)
    .await?;
    Ok(run_id)
}

/// Cancel the queued runs this new turn supersedes (TS
/// `cancelSupersededQueuedRuns`): queued `user` turns off a user
/// source message and queued `reaction` turns of these bots in
/// this thread, except the runs to keep.
async fn cancel_superseded_queued_runs(
    tx: &mut PgConnection,
    space_id: &str,
    thread_id: &str,
    bot_ids: &[String],
    keep_run_ids: &[String],
) -> ReactionResult<()> {
    let rows = sqlx::query(
        r#"SELECT id, "botId" FROM runs
           WHERE "threadId" = $1 AND "botId" = ANY($2) AND status = 'queued'
             AND id <> ALL($3)
             AND (trigger = 'reaction'
                  OR (trigger = 'user' AND "sourceMessageId" IN
                      (SELECT id FROM messages WHERE "threadId" = $1 AND role = 'user')))"#,
    )
    .bind(thread_id)
    .bind(bot_ids)
    .bind(keep_run_ids)
    .fetch_all(&mut *tx)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let refs: Vec<RunRef> = rows
        .iter()
        .map(|row| RunRef {
            id: row.get("id"),
            bot_id: row.get("botId"),
            thread_id: thread_id.to_owned(),
            space_id: space_id.to_owned(),
        })
        .collect();
    cancel_runs(tx, &refs, None).await?;
    Ok(())
}

/// One run a reaction touched, with the status the caller reads
/// it at (the takeover hand-back keys off `waiting_takeover`).
#[derive(Clone, Debug)]
pub struct ReactRun {
    pub id: String,
    pub status: String,
}

/// What one `react` committed: the event seq (`None` on a nonce
/// replay) and the runs it started or steered.
#[derive(Clone, Debug)]
pub struct ReactOutcome {
    pub event_seq: Option<i32>,
    pub runs: Vec<ReactRun>,
}

/// The reacted-to message's row, as the turn decision reads it.
struct ParentMessage {
    id: String,
    seq: i32,
    role: String,
    bot_id: Option<String>,
    run_id: Option<String>,
}

/// TS `reactionReplyBotId`: the bot that wrote the parent, when
/// the parent is that member bot's latest word — nothing but
/// reactions (at most 50 looked at, all intact) came after it.
async fn reaction_reply_bot_id(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    member_bot_ids: &[String],
    parent: &ParentMessage,
) -> ReactionResult<Option<String>> {
    if parent.role != "bot" {
        return Ok(None);
    }
    let Some(parent_bot) = &parent.bot_id else {
        return Ok(None);
    };
    if !member_bot_ids.contains(parent_bot) {
        return Ok(None);
    }
    let newer = sqlx::query(
        r#"SELECT id, role, blocks, "replyToMessageId", "replyQuotes"
           FROM messages WHERE "threadId" = $1 AND seq > $2
           ORDER BY seq ASC LIMIT 51"#,
    )
    .bind(thread_id)
    .bind(parent.seq)
    .fetch_all(&mut *tx)
    .await?;
    if newer.len() > 50 {
        return Ok(None);
    }
    for row in &newer {
        let message_id: String = row.get("id");
        let stored: Value = row.get("blocks");
        let Some(blocks) =
            open_intact(ring, space_id, thread_id, &message_id, &stored)
        else {
            return Ok(None);
        };
        let role: String = row.get("role");
        let reply_to: Option<String> = row.get("replyToMessageId");
        let reply_quotes: Option<Value> = row.get("replyQuotes");
        if !is_reaction_message(&role, &blocks, reply_to.as_deref(), reply_quotes.as_ref()) {
            return Ok(None);
        }
    }
    Ok(Some(parent_bot.clone()))
}

/// TS `startReactionTurn`: steer or answer the run the reaction
/// lands on, or start a new `reaction` turn when the chat is
/// free and the 30 s cooldown has passed.
#[allow(clippy::too_many_arguments)]
async fn start_reaction_turn(
    tx: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    user_id: &str,
    thread_id: &str,
    bot_id: &str,
    parent: &ParentMessage,
    message: &PostedUser,
    reaction: &str,
    can_release_takeover: bool,
) -> ReactionResult<Vec<ReactRun>> {
    let rows = sqlx::query(
        r#"SELECT r.id, r.status, r."userId", r.trigger,
                  EXISTS (SELECT 1 FROM routines ro
                          WHERE ro.id = r."routineId" AND NOT ro."inChat") AS outside_chat
           FROM runs r
           WHERE r."threadId" = $1 AND r."botId" = $2 AND r.status = ANY($3)"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(ACTIVE_RUN_STATUSES)
    .fetch_all(&mut *tx)
    .await?;
    // TS `runHoldsChat`: a routine run outside the chat holds
    // nothing; queue holding also excludes `waiting_input`.
    let holds = |trigger: &str, outside_chat: bool| !(trigger == "routine" && outside_chat);
    let mut holding: Vec<ReactRun> = Vec::new();
    let mut active: Option<ReactRun> = None;
    let mut active_user: Option<String> = None;
    for row in &rows {
        let run = ReactRun {
            id: row.get("id"),
            status: row.get("status"),
        };
        let trigger: String = row.get("trigger");
        let outside_chat: bool = row.get("outside_chat");
        if parent.run_id.as_deref() == Some(run.id.as_str()) {
            active = Some(run.clone());
            active_user = Some(row.get("userId"));
        }
        if QUEUE_HOLDING_RUN_STATUSES.contains(&run.status.as_str())
            && holds(&trigger, outside_chat)
        {
            holding.push(run);
        }
    }
    if active.is_none() {
        active = holding.first().cloned();
        active_user = active.as_ref().map(|run| {
            rows.iter()
                .find(|row| row.get::<String, _>("id") == run.id)
                .map(|row| row.get::<String, _>("userId"))
                .unwrap_or_default()
        });
    }
    if let Some(active_run) = &active {
        let others = holding
            .iter()
            .any(|run| run.id != active_run.id);
        let is_asked_user = active_user.as_deref() == Some(user_id);
        // A thumbs-up while the run waits at the screen means
        // done: steer it, and the caller hands control back.
        if can_release_takeover
            && reaction == "👍"
            && !others
            && active_run.status == "waiting_takeover"
            && parent.run_id.as_deref() == Some(active_run.id.as_str())
            && is_asked_user
        {
            sqlx::query(
                r#"INSERT INTO steering_messages (id, "messageId", "botId", "userId", "runId", "claimedAt", "createdAt")
                   VALUES ($1, $2, $3, $4, $5, NULL, now())"#,
            )
            .bind(new_id("steer"))
            .bind(&message.id)
            .bind(bot_id)
            .bind(user_id)
            .bind(&active_run.id)
            .execute(&mut *tx)
            .await?;
            sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                .bind(&active_run.id)
                .bind(&message.id)
                .execute(&mut *tx)
                .await?;
            return Ok(vec![active_run.clone()]);
        }
        // A thumbs answer to the pending ordinary question,
        // through the typed-answer path; approval and secret
        // cards keep their explicit answers.
        if (reaction == "👍" || reaction == "👎")
            && active_run.status == "waiting_input"
            && parent.run_id.as_deref() == Some(active_run.id.as_str())
            && is_asked_user
        {
            let answer = if reaction == "👍" { "yes" } else { "no" };
            let card = eligible_text_answer(
                tx,
                ring,
                space_id,
                thread_id,
                &active_run.id,
                user_id,
                answer,
                message.seq,
                Some(parent.id.as_str()),
            )
            .await?;
            if let Some(card_message_id) = card {
                let answered = answer_in(
                    tx,
                    ring,
                    &[],
                    &AnswerInput {
                        answer_message_id: Some(message.id.as_str()),
                        space_id,
                        thread_id,
                        run_id: &active_run.id,
                        message_id: &card_message_id,
                        answered_by: user_id.to_owned(),
                        answer: answer.to_owned(),
                        client_nonce: None,
                        login_fields: None,
                        username: None,
                        remember: None,
                        dismiss: false,
                        expired: false,
                    },
                )
                .await?;
                if answered.is_some() {
                    sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
                        .bind(&active_run.id)
                        .bind(&message.id)
                        .execute(&mut *tx)
                        .await?;
                    return Ok(vec![ReactRun {
                        id: active_run.id.clone(),
                        status: "queued".to_owned(),
                    }]);
                }
            }
            return Ok(Vec::new());
        }
        if !holding.is_empty() {
            return Ok(Vec::new());
        }
    }
    // The cooldown limits new turns only.
    let recent_reaction: bool = sqlx::query_scalar(
        r#"SELECT EXISTS (SELECT 1 FROM runs
                         WHERE "threadId" = $1 AND "botId" = $2 AND trigger = 'reaction'
                           AND status <> 'cancelled'
                           AND "createdAt" >= now() - $3::interval)"#,
    )
    .bind(thread_id)
    .bind(bot_id)
    .bind(REACTION_TURN_COOLDOWN)
    .fetch_one(&mut *tx)
    .await?;
    if recent_reaction {
        return Ok(Vec::new());
    }
    let run_nonce = format!("send:{}", message.id);
    let run_id = create_task_run(
        tx,
        ring,
        space_id,
        bot_id,
        thread_id,
        user_id,
        reaction,
        "reaction",
        &message.id,
        Some(&run_nonce),
        None,
    )
    .await?;
    sqlx::query(r#"UPDATE messages SET "runId" = $1 WHERE id = $2"#)
        .bind(&run_id)
        .bind(&message.id)
        .execute(&mut *tx)
        .await?;
    cancel_superseded_queued_runs(
        tx,
        space_id,
        thread_id,
        &[bot_id.to_owned()],
        std::slice::from_ref(&run_id),
    )
    .await?;
    Ok(vec![ReactRun {
        id: run_id,
        status: "queued".to_owned(),
    }])
}

/// Post a human emoji reaction (TS `reactToThreadMessage`): one
/// transaction, group then thread locked. A repeated nonce
/// writes nothing new but re-offers an unfinished takeover
/// hand-back. The caller wakes returned runs, hands back the
/// screen for `waiting_takeover` ones, and notifies the event.
#[allow(clippy::too_many_arguments)]
pub async fn react(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    user_id: &str,
    target: &ResolvedTarget,
    message_id: &str,
    reaction: &str,
    client_nonce: &str,
    may_start_turn: bool,
    can_release_takeover: bool,
) -> ReactionResult<ReactOutcome> {
    let key = space_key(ring, space_id);
    let mut tx = begin(pool, "react to a message", Isolation::ReadCommitted).await?;
    let locked_members = match &target.group_id {
        Some(group_id) => Some(
            lock_and_load_group_members(&mut tx, space_id, group_id, &target.thread_id).await?,
        ),
        None => None,
    };
    if !lock_thread(&mut tx, &target.thread_id).await? {
        return Err(ReactionError::Isolation);
    }
    let parent_row = sqlx::query(
        r#"SELECT id, seq, role, "botId", "runId" FROM messages
           WHERE id = $1 AND "threadId" = $2"#,
    )
    .bind(message_id)
    .bind(&target.thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(parent_row) = parent_row else {
        return Err(ReactionError::Isolation);
    };
    let parent = ParentMessage {
        id: parent_row.get("id"),
        seq: parent_row.get("seq"),
        role: parent_row.get("role"),
        bot_id: parent_row.get("botId"),
        run_id: parent_row.get("runId"),
    };
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&target.thread_id)
    .bind(client_nonce)
    .fetch_optional(&mut *tx)
    .await?;
    if existing.is_some() {
        let mut runs = Vec::new();
        if can_release_takeover {
            let steering = sqlx::query(
                r#"SELECT r.id, r.status FROM steering_messages s
                   JOIN runs r ON r.id = s."runId"
                   WHERE s."messageId" = $1 AND s."claimedAt" IS NULL"#,
            )
            .bind(existing.as_deref().unwrap_or_default())
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(row) = steering {
                let run = ReactRun {
                    id: row.get("id"),
                    status: row.get("status"),
                };
                if run.status == "waiting_takeover" {
                    runs.push(run);
                }
            }
        }
        tx.commit().await?;
        return Ok(ReactOutcome {
            event_seq: None,
            runs,
        });
    }
    let member_bot_ids: Vec<String> = match &locked_members {
        Some(members) => members.clone(),
        None => vec![target.bot_id.clone().unwrap_or_default()],
    };
    let reply_bot_id = if may_start_turn {
        reaction_reply_bot_id(
            &mut tx,
            ring,
            space_id,
            &target.thread_id,
            &member_bot_ids,
            &parent,
        )
        .await?
    } else {
        None
    };
    let bot_id = match &reply_bot_id {
        Some(bot) => bot.clone(),
        None => match (&target.bot_id, member_bot_ids.first()) {
            (Some(bot), _) => bot.clone(),
            (None, Some(bot)) => bot.clone(),
            (None, None) => return Err(ReactionError::Isolation),
        },
    };
    let blocks = json!([{ "kind": "text", "text": reaction }]);
    let author = load_author(&mut tx, user_id).await?;
    let message = post_user_message_in(
        &mut tx,
        key.as_ref(),
        &target.thread_id,
        user_id,
        &blocks,
        Some(parent.id.as_str()),
        Some(client_nonce),
    )
    .await?;
    let runs = match &reply_bot_id {
        Some(reply_bot) => {
            start_reaction_turn(
                &mut tx,
                ring,
                space_id,
                user_id,
                &target.thread_id,
                reply_bot,
                &parent,
                &message,
                reaction,
                can_release_takeover,
            )
            .await?
        }
        None => Vec::new(),
    };
    if let Some(group_id) = &target.group_id {
        touch_group(&mut tx, group_id).await?;
    }
    let mut payload = serde_json::Map::new();
    payload.insert("messageId".to_owned(), json!(message.id));
    payload.insert("role".to_owned(), json!("user"));
    payload.insert("blocks".to_owned(), blocks);
    if let Some(author) = author {
        payload.insert("author".to_owned(), author);
    }
    payload.insert("replyToMessageId".to_owned(), json!(parent.id));
    if !runs.is_empty() {
        payload.insert(
            "runIds".to_owned(),
            json!(runs.iter().map(|run| run.id.clone()).collect::<Vec<_>>()),
        );
    }
    let event_seq = append_event_with_run_in(
        &mut tx,
        key.as_ref(),
        space_id,
        &target.thread_id,
        &bot_id,
        runs.first().map(|run| run.id.as_str()),
        "thread.message.created",
        Value::Object(payload),
    )
    .await?;
    tx.commit().await?;
    Ok(ReactOutcome {
        event_seq: Some(event_seq),
        runs,
    })
}

