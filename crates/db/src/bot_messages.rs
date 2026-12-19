//! Bots writing to other bots (MSG-27 B11-B20): the one
//! delivery entry `message_bot(run, sender, input,
//! return_from, force_unread)` in its transaction, plus the
//! loaders the worker tools and TOOL-22 read through.
//! TS `packages/adapters/src/messaging/bot-messages.ts`.

mod delivery;
pub mod loaders;
pub use loaders::{
    load_bot_group_directory, load_group_context, teammate_addresses,
};
pub mod group_handoff;
pub mod group_post;
pub mod open_request;

use std::sync::Arc;

use rakazo_auth::content_crypto::{ContentLocation, DataKey};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_message_blocks::BotMessageIntent;
use rakazo_core::bot_messages::{
    BotAddress, BotMessageContext, bot_message_context, bot_message_hop_exhausted,
    is_quiet_peer_update, next_bot_message_hop,
    resolve_bot_address, sanitize_messaging_label, utf16_len, BOT_MESSAGE_MAX_LENGTH,
    BOT_MESSAGE_TOO_LONG,
};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::chat_blocks::{is_stored_block, mark_unread_for_members, new_id, open_blocks};
use crate::error::DbError;
use crate::system_tx::{Isolation, begin};

/// Why a bot delivery stopped before it could answer.
#[derive(Debug)]
pub enum BotMessagesError {
    /// The database failed the read or the transaction.
    Storage(sqlx::Error),
    /// The run can no longer write thread history (TS
    /// `RunHistoryWriteError`): gone, cancelled, or superseded.
    HistoryWrite,
}

impl From<sqlx::Error> for BotMessagesError {
    fn from(error: sqlx::Error) -> Self {
        BotMessagesError::Storage(error)
    }
}

impl From<DbError> for BotMessagesError {
    fn from(error: DbError) -> Self {
        match error {
            DbError::Sqlx(inner) => BotMessagesError::Storage(inner),
            other => BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(other))),
        }
    }
}

impl std::fmt::Display for BotMessagesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BotMessagesError::Storage(error) => write!(f, "bot message storage: {error}"),
            BotMessagesError::HistoryWrite => write!(f, "Run cannot write thread history"),
        }
    }
}

impl std::error::Error for BotMessagesError {}

/// One run as its own identity (TS `DelegatedRun`).
#[derive(Clone, Debug)]
pub struct BotRunRef {
    pub id: String,
    pub space_id: String,
    pub thread_id: String,
    pub bot_id: String,
    pub user_id: String,
    pub source_message_id: Option<String>,
}

/// The sending bot (TS `sender`).
#[derive(Clone, Debug)]
pub struct BotSender {
    pub id: String,
    pub name: String,
}

/// The status the sender's run must still have (TS `returnFrom`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReturnFrom {
    Running,
    Ended,
    Waiting,
}

/// One delivery (TS `input` of `messageBot`).
#[derive(Clone, Debug, Default)]
pub struct MessageBotInput {
    pub bot_id: Option<String>,
    pub confirm_name: Option<String>,
    pub message: String,
    pub intent: Option<BotMessageIntent>,
    pub delivery_key: Option<String>,
    /// Attachment blocks filed under the recipient's chat.
    pub files: Vec<Value>,
    /// Shared-computer paths listed in the message.
    pub has_shared_files: bool,
}

/// The outcome of one delivery (TS return shape).
#[derive(Clone, Debug)]
pub struct BotMessageOutcome {
    pub ok: bool,
    pub error: Option<String>,
    pub bot_id: Option<String>,
    pub name: Option<String>,
    pub delivered: Option<String>,
    pub note: Option<String>,
    pub replayed: bool,
}

impl BotMessageOutcome {
    fn refused(error: &str) -> Self {
        BotMessageOutcome {
            ok: false,
            error: Some(error.to_owned()),
            bot_id: None,
            name: None,
            delivered: None,
            note: None,
            replayed: false,
        }
    }
}

/// What woke this run, with the reply-link readings the
/// delivery logic decides from (TS `loadBotMessageContext`).
#[derive(Clone, Debug)]
pub struct LoadedSourceContext {
    pub context: BotMessageContext,
    pub replies_to_request: bool,
    pub replies_to_own_request: bool,
    pub replies_to_own_update: bool,
}

/// Map the reactions sibling's error (TS storage throws ride
/// the same transaction) onto this module's error.
pub(crate) fn from_reaction(error: crate::reactions::ReactionError) -> BotMessagesError {
    match error {
        crate::reactions::ReactionError::Db(crate::error::DbError::Sqlx(inner)) => {
            BotMessagesError::Storage(inner)
        }
        crate::reactions::ReactionError::Db(other) => {
            BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(other)))
        }
        crate::reactions::ReactionError::Isolation => BotMessagesError::Storage(
            sqlx::Error::Io(std::io::Error::other("Resource not found")),
        ),
        crate::reactions::ReactionError::NotFound(message) => {
            BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(message)))
        }
    }
}

/// The space's data key, when the ring holds one (the
/// reactions sibling's `space_key`).
pub(crate) fn space_key(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
) -> Option<DataKey> {
    ring.and_then(|ring| ring.current_for_space(space_id))
}

/// Seal stored blocks for one message row (the chat_blocks
/// messages arm).
pub(crate) fn seal_blocks(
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

/// Open one stored blocks value and read it the TS way:
/// entries naming a kind stay, the rest drop and mark the
/// row not intact; a row that cannot open reads as no
/// blocks and not intact (the restrictive answer).
pub(crate) fn read_blocks(
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    thread_id: &str,
    message_id: &str,
    stored: &Value,
) -> (Vec<Value>, bool) {
    let opened = match ring {
        Some(ring) => match open_blocks(Some(ring), space_id, thread_id, message_id, stored) {
            Ok(opened) => opened,
            Err(_) => return (Vec::new(), false),
        },
        None => stored.clone(),
    };
    match opened.as_array() {
        Some(entries) => {
            let blocks: Vec<Value> =
                entries.iter().filter(|e| is_stored_block(e)).cloned().collect();
            let intact = blocks.len() == entries.len();
            (blocks, intact)
        }
        None => (Vec::new(), false),
    }
}

/// Allocate the next message seq from the thread counter.
pub(crate) async fn alloc_message_seq(
    tx: &mut PgConnection,
    thread_id: &str,
) -> Result<i32, BotMessagesError> {
    let seq: i32 = sqlx::query_scalar(
        r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1
           WHERE id = $1 RETURNING "nextMessageSeq" - 1"#,
    )
    .bind(thread_id)
    .fetch_one(&mut *tx)
    .await?;
    Ok(seq)
}

/// TS `assertRunCanWriteHistory`: the row share-locked when a
/// lease is passed, then liveness and lease checked.
pub(crate) async fn assert_run_writable(
    tx: &mut PgConnection,
    run_id: &str,
    lease: Option<(&str, i32)>,
    allow_cancelled: bool,
) -> Result<(), BotMessagesError> {
    if lease.is_some() {
        sqlx::query("SELECT id FROM runs WHERE id = $1 FOR SHARE")
            .bind(run_id)
            .execute(&mut *tx)
            .await?;
    }
    let row = sqlx::query(
        r#"SELECT status, "leaseFence" AS fence, "leaseOwner" AS owner
           FROM runs WHERE id = $1"#,
    )
    .bind(run_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Err(BotMessagesError::HistoryWrite);
    };
    let status: String = row.try_get("status")?;
    if status == "cancelled" && !allow_cancelled {
        return Err(BotMessagesError::HistoryWrite);
    }
    if let Some((owner, fence)) = lease {
        let row_fence: i32 = row.try_get("fence")?;
        let row_owner: Option<String> = row.try_get("owner")?;
        if row_fence != fence || (row_owner.is_some() && row_owner.as_deref() != Some(owner)) {
            return Err(BotMessagesError::HistoryWrite);
        }
    }
    Ok(())
}

/// One message written inside the caller's transaction (TS
/// `createThreadMessageInTransaction`): seq allocated,
/// history asserted for the named run, unread marked when
/// asked, blocks sealed. The caller holds the thread lock.
/// Tool-history splitting never applies: the blocks written
/// here are never tool-history kinds.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn post_message_in(
    tx: &mut PgConnection,
    key: Option<&DataKey>,
    space_id: &str,
    thread_id: &str,
    role: &str,
    blocks: &Value,
    bot_id: Option<&str>,
    author_user_id: Option<&str>,
    run_id: Option<&str>,
    reply_to_message_id: Option<&str>,
    client_nonce: Option<&str>,
    mark_unread: bool,
    history: Option<(Option<(&str, i32)>, bool)>,
) -> Result<(String, i32), BotMessagesError> {
    let seq = alloc_message_seq(tx, thread_id).await?;
    if let Some((lease, allow_cancelled)) = history
        && let Some(run_id) = run_id
    {
        assert_run_writable(tx, run_id, lease, allow_cancelled).await?;
    }
    if mark_unread {
        mark_unread_for_members(tx, thread_id, space_id, seq, author_user_id).await?;
    }
    let message_id = new_id("msg");
    let sealed = seal_blocks(key, &message_id, thread_id, blocks);
    let search_tokens: Vec<i32> = match key {
        Some(key) => rakazo_auth::content_rows::message_search_tokens(key, blocks, None),
        None => Vec::new(),
    };
    let blocks_text = serde_json::to_string(&sealed)
        .map_err(|error| BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(error))))?;
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "authorUserId",
                                 "replyToMessageId", "replyQuote", "replyQuotes", "runId",
                                 "clientNonce", "searchTokens", "createdAt")
           VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, NULL, NULL, $9, $10, $11, now())"#,
    )
    .bind(&message_id)
    .bind(thread_id)
    .bind(seq)
    .bind(role)
    .bind(&blocks_text)
    .bind(bot_id)
    .bind(author_user_id)
    .bind(reply_to_message_id)
    .bind(run_id)
    .bind(client_nonce)
    .bind(&search_tokens)
    .execute(&mut *tx)
    .await?;
    Ok((message_id, seq))
}

/// TS `spaceTakesWork`: the space lock shared until the
/// transaction ends, then the deletion/pause reading.
pub(crate) async fn space_takes_work(
    tx: &mut PgConnection,
    space_id: &str,
) -> Result<bool, BotMessagesError> {
    crate::system_tx::lock_name_shared(tx, space_id).await?;
    let row = sqlx::query(
        r#"SELECT "deletingAt", "pausedAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(row) = row else {
        return Ok(true);
    };
    let deleting_at: Option<chrono::NaiveDateTime> = row.try_get("deletingAt")?;
    let paused_at: Option<chrono::NaiveDateTime> = row.try_get("pausedAt")?;
    Ok(deleting_at.is_none() && paused_at.is_none())
}

/// Whether a failed attempt repeats whole (TS
/// `withTransactionRetry`): a deadlock or serialization
/// conflict only.
pub(crate) fn is_retryable_conflict(error: &sqlx::Error) -> bool {
    matches!(
        error.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("40001") | Some("40P01")
    )
}

/// Whether the failure is the (threadId, clientNonce) unique
/// key (TS `isUniqueViolation`).
pub(crate) fn is_unique_violation(error: &sqlx::Error) -> bool {
    matches!(
        error.as_database_error().and_then(|d| d.code()).as_deref(),
        Some("23505")
    )
}

/// One addressable bot of the space (TS `candidates`).
#[derive(Clone, Debug)]
pub(crate) struct CandidateBot {
    pub address: BotAddress,
    pub private: bool,
    pub thread_id: Option<String>,
}

/// The space's unarchived bots with their chat state (TS
/// `bot.findMany` for addressing): the shared thread is the
/// bot's oldest thread.
pub(crate) async fn candidate_bots(
    pool: &PgPool,
    space_id: &str,
) -> Result<Vec<CandidateBot>, BotMessagesError> {
    let rows = sqlx::query(
        r#"SELECT b.id, b.name, b."conversationMode" AS mode,
                  (SELECT t.id FROM threads t WHERE t."botId" = b.id
                   ORDER BY t."createdAt" ASC, t.id ASC LIMIT 1) AS thread_id
           FROM bots b
           WHERE b."spaceId" = $1 AND b."archivedAt" IS NULL"#,
    )
    .bind(space_id)
    .fetch_all(pool)
    .await?;
    let mut candidates = Vec::with_capacity(rows.len());
    for row in rows {
        candidates.push(CandidateBot {
            address: BotAddress {
                id: row.try_get("id")?,
                name: row.try_get("name")?,
                description: None,
            },
            private: row.try_get::<Option<String>, _>("mode")?.as_deref() == Some("private"),
            thread_id: row.try_get("thread_id")?,
        });
    }
    Ok(candidates)
}

/// TS `unresolvedBotError`.
pub(crate) fn unresolved_bot_error(candidates: &[CandidateBot], sender_id: &str) -> String {
    let reachable: Vec<&CandidateBot> = candidates
        .iter()
        .filter(|bot| bot.address.id != sender_id && bot.thread_id.is_some())
        .collect();
    if reachable.is_empty() {
        return "no bot found with that id or name. No other bot in this space has a chat to message"
            .to_owned();
    }
    let listed: Vec<String> = reachable
        .iter()
        .take(12)
        .map(|bot| format!("{} ({})", sanitize_messaging_label(&bot.address.name), bot.address.id))
        .collect();
    let hidden = reachable.len() - listed.len();
    let mut text = format!(
        "no bot found with that id or name. Bots reachable from this space (use bot_id): {}",
        listed.join("; ")
    );
    if hidden > 0 {
        text.push_str(&format!("; and {hidden} more"));
    }
    text
}

/// The member a run's chat is private to (TS
/// `privateMemberOfRun` over the source thread row).
async fn private_member_of(
    conn: &mut PgConnection,
    run: &BotRunRef,
    member_user_id: Option<&str>,
    helper_bot_id: Option<&str>,
) -> Result<Option<String>, BotMessagesError> {
    if let Some(member) = member_user_id {
        return Ok(Some(member.to_owned()));
    }
    if helper_bot_id.is_none() {
        return Ok(None);
    }
    let Some(source_message_id) = run.source_message_id.as_deref() else {
        return Ok(None);
    };
    let member: Option<String> = sqlx::query_scalar(
        r#"SELECT t."memberUserId" FROM messages m
           JOIN threads t ON t.id = m."threadId" WHERE m.id = $1"#,
    )
    .bind(source_message_id)
    .fetch_optional(&mut *conn)
    .await?
    .flatten();
    Ok(member)
}

/// Where the route landed (TS `botMessageRoute`).
pub(crate) struct Route {
    pub thread_id: String,
    pub member_user_id: Option<String>,
}

/// TS `ensureMemberThread`: the member's private chat with
/// the bot, created when missing (a concurrent create
/// settles on one row).
pub(crate) async fn ensure_member_thread(
    conn: &mut PgConnection,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> Result<String, BotMessagesError> {
    let existing: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = existing {
        return Ok(id);
    }
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "memberBotId", "memberUserId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, $4, now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(new_id("thread"))
    .bind(space_id)
    .bind(bot_id)
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    let created: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2
           ORDER BY "createdAt" ASC, id ASC LIMIT 1"#,
    )
    .bind(bot_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    created.ok_or_else(|| {
        BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(
            "member chat was not created",
        )))
    })
}

/// TS `botMessageRoute`: a member's private chat reaches
/// only the same member's private chat with a private bot.
pub(crate) async fn bot_message_route(
    pool: &PgPool,
    run: &BotRunRef,
    target: &CandidateBot,
) -> Result<Result<Route, String>, BotMessagesError> {
    let mut tx = begin(pool, "bot message route", Isolation::ReadCommitted).await?;
    let source = sqlx::query(
        r#"SELECT "memberUserId", "helperBotId" FROM threads WHERE id = $1"#,
    )
    .bind(&run.thread_id)
    .fetch_optional(&mut *tx)
    .await?;
    let member = match &source {
        Some(row) => {
            let member_user_id: Option<String> = row.try_get("memberUserId")?;
            let helper_bot_id: Option<String> = row.try_get("helperBotId")?;
            private_member_of(&mut tx, run, member_user_id.as_deref(), helper_bot_id.as_deref())
                .await?
        }
        None => None,
    };
    if target.private != member.is_some() {
        let error = match &member {
            Some(_) => format!(
                "this chat is private, so it can only message bots that keep a private chat with each member, and {} does not",
                target.address.name
            ),
            None => format!(
                "{} keeps a private chat with each member, so only a member's own private chat can message it",
                target.address.name
            ),
        };
        tx.rollback().await.ok();
        return Ok(Err(error));
    }
    if let Some(member) = member {
        let thread_id = ensure_member_thread(&mut tx, &run.space_id, &member, &target.address.id).await?;
        tx.commit().await?;
        return Ok(Ok(Route {
            thread_id,
            member_user_id: Some(member),
        }));
    }
    match &target.thread_id {
        Some(thread_id) => Ok(Ok(Route {
            thread_id: thread_id.clone(),
            member_user_id: None,
        })),
        None => Ok(Err(format!("{} has no chat to deliver to", target.address.name))),
    }
}

/// TS `loadBotMessageContext`: the waker block plus whether
/// this delivery answers one of the recipient's own requests.
pub async fn load_bot_message_context(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    source_message_id: Option<&str>,
) -> Result<Option<LoadedSourceContext>, BotMessagesError> {
    let Some(source_message_id) = source_message_id else {
        return Ok(None);
    };
    let row = sqlx::query(
        r#"SELECT m.blocks, m."threadId", m.seq, r.id AS reply_id, r.blocks AS reply_blocks
           FROM messages m
           LEFT JOIN messages r ON r.id = m."replyToMessageId"
           WHERE m.id = $1"#,
    )
    .bind(source_message_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let thread_id: String = row.try_get("threadId")?;
    let seq: i32 = row.try_get("seq")?;
    let stored: Value = row.try_get("blocks")?;
    let (blocks, _intact) = read_blocks(ring, space_id, &thread_id, source_message_id, &stored);
    let Some(context) = bot_message_context(&blocks) else {
        return Ok(None);
    };
    let reply_blocks: Vec<Value> = match (
        row.try_get::<Option<String>, _>("reply_id")?,
        row.try_get::<Option<Value>, _>("reply_blocks")?,
    ) {
        (Some(reply_id), Some(stored_reply)) => {
            read_blocks(ring, space_id, &thread_id, &reply_id, &stored_reply).0
        }
        _ => Vec::new(),
    };
    let replied_intent = reply_blocks
        .iter()
        .find(|block| {
            block.get("kind").and_then(Value::as_str) == Some("bot_message_sent")
                && block.get("toBotId").and_then(Value::as_str) == Some(context.from_bot_id.as_str())
        })
        .map(|block| {
            block
                .get("intent")
                .and_then(Value::as_str)
                .and_then(|raw| serde_json::from_value(Value::String(raw.to_owned())).ok())
        });
    let replies_to_own_request = matches!(
        replied_intent,
        Some(None) | Some(Some(BotMessageIntent::Request | BotMessageIntent::Question))
    );
    let report_update = matches!(
        context.intent,
        Some(BotMessageIntent::Result | BotMessageIntent::Status)
    ) && (replies_to_own_request
        || !matches!(
            open_request::find_open_request_to_pool(
                pool,
                ring,
                space_id,
                &thread_id,
                &context.from_bot_id,
                Some(seq),
                None,
                None,
            )
            .await?,
            open_request::OpenRequest::None
        ));
    let replies_to_request =
        report_update || (context.intent == Some(BotMessageIntent::Fyi) && replies_to_own_request);
    let replies_to_own_update = is_quiet_peer_update(replied_intent.flatten(), false);
    Ok(Some(LoadedSourceContext {
        context,
        replies_to_request,
        replies_to_own_request,
        replies_to_own_update,
    }))
}

/// TS `currentBotMessageHop`.
pub async fn current_bot_message_hop(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    source_message_id: Option<&str>,
) -> Result<i64, BotMessagesError> {
    let Some(source_message_id) = source_message_id else {
        return Ok(0);
    };
    let row = sqlx::query(
        r#"SELECT blocks, "threadId" FROM messages WHERE id = $1"#,
    )
    .bind(source_message_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(0);
    };
    let thread_id: String = row.try_get("threadId")?;
    let stored: Value = row.try_get("blocks")?;
    let (blocks, _intact) = read_blocks(ring, space_id, &thread_id, source_message_id, &stored);
    Ok(bot_message_context(&blocks).and_then(|c| c.hop).unwrap_or(0))
}

/// Whether a block is only tool activity (TS
/// `isToolActivityBlock`).
pub(crate) fn is_tool_activity_block(block: &Value) -> bool {
    match block.get("kind").and_then(Value::as_str) {
        Some("steps") => true,
        Some("progress") => block.get("activity").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// TS `runTurnedToUser` inside the caller's transaction.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_turned_to_user_in(
    conn: &mut PgConnection,
    ring: Option<&Arc<ContentKeyRing>>,
    space_id: &str,
    run: &BotRunRef,
    quiet_reply: Option<(&str, &str)>,
    include_queued_messages: bool,
    message_limit: Option<usize>,
) -> Result<bool, BotMessagesError> {
    let steered: Option<String> = sqlx::query_scalar(
        r#"SELECT id FROM steering_messages
           WHERE "runId" = $1 AND "claimedAt" IS NOT NULL LIMIT 1"#,
    )
    .bind(&run.id)
    .fetch_optional(&mut *conn)
    .await?;
    if steered.is_some() {
        return Ok(true);
    }
    let take = message_limit.map(|limit| (limit + 1) as i64);
    let rows = sqlx::query(
        r#"SELECT id, role, blocks, "clientNonce"
           FROM messages
           WHERE "threadId" = $1 AND "runId" = $2
             AND (role = 'bot'
                  OR (role = 'user' AND "authorUserId" IS NOT NULL
                      AND ($4 OR NOT EXISTS (
                          SELECT 1 FROM steering_messages s WHERE s."messageId" = messages.id))))
           LIMIT $3"#,
    )
    .bind(&run.thread_id)
    .bind(&run.id)
    .bind(take.unwrap_or(i64::MAX))
    .bind(include_queued_messages)
    .fetch_all(&mut *conn)
    .await?;
    if let Some(limit) = message_limit
        && rows.len() > limit
    {
        return Ok(true);
    }
    for row in rows {
        let role: String = row.try_get("role")?;
        if role == "user" {
            return Ok(true);
        }
        let message_id: String = row.try_get("id")?;
        let stored: Value = row.try_get("blocks")?;
        let client_nonce: Option<String> = row.try_get("clientNonce")?;
        let (blocks, intact) = read_blocks(ring, space_id, &run.thread_id, &message_id, &stored);
        if !intact {
            return Ok(true);
        }
        for block in &blocks {
            let turned = if block.get("kind").and_then(Value::as_str) == Some("bot_message_sent") {
                match quiet_reply {
                    Some((requester_id, text)) => {
                        block.get("toBotId").and_then(Value::as_str) == Some(requester_id)
                            && block.get("intent").and_then(Value::as_str) == Some("result")
                            && !(client_nonce.as_deref() == Some(&quiet_reply_nonce(&run.id))
                                && block.get("text").and_then(Value::as_str) == Some(text))
                    }
                    None => false,
                }
            } else {
                !is_tool_activity_block(block)
            };
            if turned {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) fn quiet_reply_nonce(run_id: &str) -> String {
    format!("bot-quiet-reply:{run_id}")
}

/// TS `runTurnedToUser` over the pool (the final-reply reads).
#[allow(clippy::too_many_arguments)]
pub async fn run_turned_to_user(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    quiet_reply: Option<(&str, &str)>,
    include_queued_messages: bool,
    message_limit: Option<usize>,
) -> Result<bool, BotMessagesError> {
    let mut tx = begin(pool, "bot run turned check", Isolation::ReadCommitted).await?;
    let turned = run_turned_to_user_in(
        &mut tx,
        ring,
        &run.space_id,
        run,
        quiet_reply,
        include_queued_messages,
        message_limit,
    )
    .await?;
    tx.rollback().await.ok();
    Ok(turned)
}

enum MessageAttempt {
    Done(BotMessageOutcome),
    Committed {
        run_id: Option<String>,
        target_event_seq: i32,
        sender_event_seq: i32,
    },
}

/// TS `messageBot`: the one bot-to-bot delivery, in one
/// transaction, replayable by its delivery key.
#[allow(clippy::too_many_arguments)]
pub async fn message_bot(
    pool: &PgPool,
    ring: Option<&Arc<ContentKeyRing>>,
    run: &BotRunRef,
    sender: &BotSender,
    input: &MessageBotInput,
    return_from: Option<ReturnFrom>,
    force_unread: bool,
    lease: Option<(&str, i32)>,
) -> Result<BotMessageOutcome, BotMessagesError> {
    let message = input.message.trim();
    if message.is_empty() {
        return Ok(BotMessageOutcome::refused("message is required"));
    }
    if utf16_len(message) > BOT_MESSAGE_MAX_LENGTH {
        return Ok(BotMessageOutcome::refused(BOT_MESSAGE_TOO_LONG));
    }
    let source_context =
        load_bot_message_context(pool, ring, &run.space_id, run.source_message_id.as_deref())
            .await?;
    let intent = input.intent.unwrap_or(BotMessageIntent::Request);
    let hop = next_bot_message_hop(source_context.as_ref().and_then(|c| c.context.hop));
    let candidates = candidate_bots(pool, &run.space_id).await?;
    let addresses: Vec<BotAddress> =
        candidates.iter().map(|candidate| candidate.address.clone()).collect();
    let Some(resolved) =
        resolve_bot_address(&addresses, input.bot_id.as_deref(), input.confirm_name.as_deref())
    else {
        return Ok(BotMessageOutcome::refused(&unresolved_bot_error(&candidates, &sender.id)));
    };
    let target_id = resolved.id.clone();
    let target = candidates
        .iter()
        .find(|candidate| candidate.address.id == target_id)
        .expect("resolved from candidates")
        .clone();
    if target.address.id == sender.id {
        return Ok(BotMessageOutcome::refused("a bot cannot message itself"));
    }
    let route = match bot_message_route(pool, run, &target).await? {
        Ok(route) => route,
        Err(error) => return Ok(BotMessageOutcome::refused(&error)),
    };
    let returns_to_sender = return_from.is_some()
        && matches!(intent, BotMessageIntent::Result | BotMessageIntent::Status)
        && matches!(
            source_context.as_ref().map(|c| c.context.intent),
            None | Some(None) | Some(Some(BotMessageIntent::Request | BotMessageIntent::Question))
        )
        && source_context
            .as_ref()
            .is_some_and(|c| c.context.from_bot_id == target.address.id);
    if bot_message_hop_exhausted(hop) && !returns_to_sender {
        return Ok(BotMessageOutcome::refused(
            "bot-to-bot message limit reached for this chain; report back to the user instead of messaging another bot",
        ));
    }
    let delivery_key = input
        .delivery_key
        .as_deref()
        .map(|key| format!("bot-message:{key}"));
    let replayed = |outcome: &mut BotMessageOutcome| {
        outcome.replayed = true;
        outcome.note = Some(format!(
            "Already sent to {} in this turn; it was not sent again.",
            target.address.name
        ));
    };
    let mut last_error = None;
    for _attempt in 0..3 {
        match delivery::message_bot_attempt(
            pool,
            ring,
            run,
            sender,
            input,
            message,
            intent,
            hop,
            &target,
            &route,
            &source_context,
            return_from,
            force_unread,
            lease,
            &delivery_key,
        )
        .await
        {
            Ok(MessageAttempt::Done(mut outcome)) => {
                if outcome.replayed {
                    replayed(&mut outcome);
                    outcome.bot_id = Some(target.address.id.clone());
                    outcome.name = Some(target.address.name.clone());
                    outcome.delivered = Some(message.to_owned());
                }
                return Ok(outcome);
            }
            Ok(MessageAttempt::Committed {
                run_id,
                target_event_seq,
                sender_event_seq,
            }) => {
                crate::chat_blocks::notify_thread(pool, &route.thread_id, target_event_seq).await;
                crate::chat_blocks::notify_thread(pool, &run.thread_id, sender_event_seq).await;
                match &run_id {
                    Some(next_run_id) => crate::chat_blocks::wake_run(pool, next_run_id).await,
                    None => {
                        tracing::info!(run_id = %run.id, hop, "bot_message.reply_loop_stopped")
                    }
                }
                return Ok(BotMessageOutcome {
                    ok: true,
                    error: None,
                    bot_id: Some(target.address.id.clone()),
                    name: Some(target.address.name.clone()),
                    delivered: Some(message.to_owned()),
                    note: Some(rakazo_core::bot_messages::bot_message_delivery_note(
                        &target.address.name,
                        run_id.is_some(),
                    )),
                    replayed: false,
                });
            }
            Err(BotMessagesError::Storage(ref error)) if is_retryable_conflict(error) => {
                last_error = Some(BotMessagesError::Storage(sqlx::Error::Io(
                    std::io::Error::other("transaction conflict"),
                )));
            }
            Err(BotMessagesError::Storage(ref error))
                if delivery_key.is_some() && is_unique_violation(error) =>
            {
                let winner: Option<String> = sqlx::query_scalar(
                    r#"SELECT id FROM messages WHERE "threadId" = $1 AND "clientNonce" = $2"#,
                )
                .bind(&route.thread_id)
                .bind(delivery_key.as_deref())
                .fetch_optional(pool)
                .await?;
                if winner.is_some() {
                    let mut outcome = BotMessageOutcome {
                        ok: true,
                        error: None,
                        bot_id: Some(target.address.id.clone()),
                        name: Some(target.address.name.clone()),
                        delivered: Some(message.to_owned()),
                        note: None,
                        replayed: false,
                    };
                    replayed(&mut outcome);
                    return Ok(outcome);
                }
                return Err(BotMessagesError::Storage(sqlx::Error::Io(std::io::Error::other(
                    "delivery failed",
                ))));
            }
            Err(error) => return Err(error),
        }
    }
    Err(last_error.expect("attempts ran"))
}
