//! Postgres twin of [`crate::store::InMemoryStore`] over the base schema
//! (`crates/db/migrations/0001_base.sql` tables `bots`, `threads`,
//! `messages`, `thread_reads`) for the hot paths the `rpc_bts` handlers
//! exercise: bots list/get/create, thread messages, markRead.
//!
//! This module owns its SQL as string constants (the `CAPITALIZED_..._SQL`
//! pattern from `rakazo-db`'s queue), executed with sqlx against a caller
//! supplied pool. Method names and inputs mirror the in-memory store.
//! `rpc_bts` handlers branch on `BtsStore::Postgres` over this twin when
//! `RAKAZO_STORE=postgres` selects it (`app.rs` `selected_pg_stores`); the
//! in-memory store stays the default. Procedures with no twin here
//! (bots.update/remove/reorder, spaces.*) answer typed 501 on the PG
//! backend instead of silently serving memory state.
//!
//! Deliberate differences from the in-memory twin, forced by the schema:
//! - No auto-provisioned actor space: `spaces` rows need an
//!   `organizationId`, so the actor's space must already exist (auth
//!   bootstrap / org seed owns that row). Missing space reads as empty.
//! - `bots` has no `threadId`, `preview`, `unread`, `status`, or
//!   `computerMode` column: thread id comes from `threads."botId"`,
//!   preview from the latest message's first text block, unread/snooze
//!   from the actor's `thread_reads` row, status is the idle default the
//!   in-memory store also returns (runs own real status), and computer
//!   mode defaults to `Team`.
//! - `avatarSet` is `NOT NULL` in `bots`, so created bots read back as
//!   `Some(Organic)` instead of the in-memory `null` simplification.
//! - `dailyCheckIns` is `NOT NULL`, stored as `input.unwrap_or(true)` and
//!   read back as `Some(..)`.
//! - Message author names resolve from `"user"."email"` (the in-memory
//!   store stamps the actor's email as the author name on send).
//!
//! JSONB columns are read/written as text (`::text` casts, `$n::jsonb`
//! binds) and parsed with serde in Rust, so this module needs no sqlx
//! `json` feature.

use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use rakazo_contracts::{
    bots::{Bot, ComputerMode, CreateBotInput, validate_reserved_bot_id},
    bots_avatar::{resolve_bot_avatar_set, validate_bot_avatar_value},
    bots_memory::MemoryScopeSchema,
    ids::{Actor, ConversationMode, ReplyMode, ThinkingLevel},
    threads::{
        MessageAuthor, ThreadMessage, ThreadMessagePage, ThreadSendInput, ThreadSendOutput,
        send_has_content, thread_target_problem,
    },
    threads_message_blocks::{MessageBlock, MessageRole},
    threads_rpc::{MarkReadInput, MarkReadOutput, MarkUnreadInput, OkOutput, ThreadMessagesInput},
};
use sqlx::{PgPool, Row};

use crate::store::{ReadAdvance, ReadState, THREAD_MESSAGE_PAGE_SIZE, resolve_mark_read_advance};

/// Postgres failures for the twin. SQLSTATE `23505` (unique violation)
/// surfaces as [`PgStoreError::Conflict`]; everything else is `Db`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgStoreError {
    NotFound,
    Conflict(String),
    BadRequest(String),
    /// `expectedThreadId` mismatch on send (the in-memory
    /// `StoreError::ChatMoved` twin; handlers answer 409 CHAT_MOVED).
    ChatMoved,
    Db(String),
}

impl std::fmt::Display for PgStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PgStoreError::NotFound => f.write_str("not found"),
            PgStoreError::Conflict(m) => write!(f, "conflict: {m}"),
            PgStoreError::BadRequest(m) => write!(f, "bad request: {m}"),
            PgStoreError::ChatMoved => f.write_str("chat moved"),
            PgStoreError::Db(m) => write!(f, "database error: {m}"),
        }
    }
}

impl std::error::Error for PgStoreError {}

impl From<sqlx::Error> for PgStoreError {
    fn from(err: sqlx::Error) -> Self {
        if err.as_database_error().and_then(|db| db.code()).as_deref() == Some("23505") {
            PgStoreError::Conflict(err.to_string())
        } else {
            PgStoreError::Db(err.to_string())
        }
    }
}

pub type PgStoreResult<T> = Result<T, PgStoreError>;

fn db_err(err: sqlx::Error) -> PgStoreError {
    PgStoreError::Db(err.to_string())
}

fn not_found<T>() -> PgStoreResult<T> {
    Err(PgStoreError::NotFound)
}

/// Wire timestamp in the fixtures' format (mirrors `store::now_iso`).
pub fn iso_of(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `bot_pg_...` / `thread_pg_...` style ids for rows the twin creates
/// (the in-memory `next_id` shape, unique per process + wall clock).
fn new_id(prefix: &str) -> String {
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{prefix}_pg_{}_{nanos}_{n}", std::process::id())
}

fn check_len(field: &str, value: &str, min: usize, max: usize) -> PgStoreResult<()> {
    let len = value.chars().count();
    if len < min || len > max {
        return Err(PgStoreError::BadRequest(format!(
            "{field} must be {min} to {max} characters"
        )));
    }
    Ok(())
}

fn text_to_enum<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_value::<T>(serde_json::Value::String(text.to_owned())).ok()
}

fn enum_to_text<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
}

// ---------------------------------------------------------------------------
// SQL builders (pure constants so offline tests pin the tenant wall and
// ordering without a database).
// ---------------------------------------------------------------------------

/// Bot row for list/get/create-readback. Params: $1 spaceId, $2 actor
/// userId (read state), $3 includeArchived, $4 bot id (get only; the
/// list query passes `TRUE` via the `GET_BOT_SQL` split instead — see
/// [`get_bot_sql`]). Thread id, preview blocks, unread and snooze ride
/// along as aliases decoded by `row_to_bot`.
pub const BOT_SELECT: &str = r#"SELECT b."id" AS id, b."spaceId" AS space_id, b."userId" AS owner_id,
  b."name" AS name, b."description" AS description, b."instructions" AS instructions,
  b."instructionHistory"::text AS instruction_history_text,
  b."color" AS color, b."avatarSet" AS avatar_set, b."avatarSetPinned" AS avatar_set_pinned,
  b."notifyOnFinish" AS notify_on_finish, b."pinned" AS pinned, b."sectionId" AS section_id,
  b."archivedAt" AS archived_at, b."parentBotId" AS parent_bot_id,
  b."memoryScope" AS memory_scope, b."spawnKey" AS spawn_key,
  b."createdAt" AS created_at, b."updatedAt" AS updated_at,
  b."voiceId" AS voice_id, b."autoSpeak" AS auto_speak,
  b."modelProvider" AS model_provider, b."modelId" AS model_id,
  b."modelCredentialId" AS model_credential_id, b."thinkingLevel" AS thinking_level,
  b."teamChatAmbientEnabled" AS team_chat_ambient_enabled, b."teamChatRules" AS team_chat_rules,
  b."crossSpaceCommunication" AS cross_space_communication,
  b."dailyCheckIns" AS daily_check_ins, b."fleetManagement" AS fleet_management,
  b."replyMode" AS reply_mode, b."conversationMode" AS conversation_mode,
  b."disabledBuiltinTools" AS disabled_builtin_tools,
  t."id" AS thread_id, lm."blocks"::text AS latest_blocks_text,
  COALESCE(tr."unread", FALSE) AS read_unread, tr."snoozedUntil" AS read_snoozed_until
  FROM "bots" b
  LEFT JOIN "threads" t ON t."botId" = b."id"
  LEFT JOIN "thread_reads" tr ON tr."threadId" = t."id" AND tr."userId" = $2
  LEFT JOIN LATERAL (
    SELECT m."blocks" FROM "messages" m WHERE m."threadId" = t."id"
    ORDER BY m."seq" DESC LIMIT 1
  ) lm ON TRUE"#;

/// `bots.list` (+ get with the id clause): tenant wall on `spaceId`,
/// archived hidden unless $3, TS order pinned/position/createdAt/id.
pub fn list_bots_sql() -> String {
    format!(
        "{BOT_SELECT} WHERE b.\"spaceId\" = $1 AND ($3 OR b.\"archivedAt\" IS NULL) \
         ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC"
    )
}

/// `bots.get`: same select, one bot by id inside the actor's space.
pub fn get_bot_sql() -> String {
    format!(
        "{BOT_SELECT} WHERE b.\"spaceId\" = $1 AND b.\"id\" = $4 \
         AND ($3 OR b.\"archivedAt\" IS NULL)"
    )
}

/// Idempotent-create replay probe (`spawnKey` unique within a space).
pub const BOT_BY_SPAWN_KEY_SQL: &str =
    r#"SELECT "id" FROM "bots" WHERE "spaceId" = $1 AND "spawnKey" = $2"#;

/// Next free list position for a created bot.
pub const BOT_MAX_POSITION_SQL: &str =
    r#"SELECT COALESCE(MAX("position"), -1) FROM "bots" WHERE "spaceId" = $1"#;

/// Insert the bot's thread first (threads."botId" is UNIQUE).
pub const INSERT_THREAD_SQL: &str = r#"INSERT INTO "threads"
  ("id", "spaceId", "botId", "userId", "createdAt")
  VALUES ($1, $2, $3, $4, $5)"#;

/// Insert one bot row. $7 carries `instructionHistory` as JSONB text.
pub const INSERT_BOT_SQL: &str = r#"INSERT INTO "bots"
  ("id", "spaceId", "userId", "name", "description", "instructions",
   "instructionHistory", "color", "avatarSet", "avatarSetPinned",
   "notifyOnFinish", "pinned", "position", "sectionId", "archivedAt", "parentBotId",
   "spawnKey", "memoryScope", "createdAt", "updatedAt", "voiceId",
   "autoSpeak", "modelProvider", "modelId", "modelCredentialId",
   "thinkingLevel", "disabledBuiltinTools", "teamChatAmbientEnabled",
   "teamChatRules", "crossSpaceCommunication", "dailyCheckIns",
   "fleetManagement", "replyMode", "conversationMode")
  VALUES ($1, $2, $3, $4, $5, $6, $7::jsonb, $8, $9, $10, $11, $12, $13,
   $14, $15, $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27,
   $28, $29, $30, $31, $32, $33, $34)"#;

/// Bot target -> thread id. $3 includeArchived mirrors the in-memory
/// resolver's archived filtering.
pub const RESOLVE_BOT_THREAD_SQL: &str = r#"SELECT t."id" FROM "threads" t
  JOIN "bots" b ON b."id" = t."botId"
  WHERE t."botId" = $1 AND b."spaceId" = $2 AND ($3 OR b."archivedAt" IS NULL)"#;

/// Group target -> thread id (same archived rule on `chat_groups`).
pub const RESOLVE_GROUP_THREAD_SQL: &str = r#"SELECT t."id" FROM "threads" t
  JOIN "chat_groups" g ON g."id" = t."groupId"
  WHERE t."groupId" = $1 AND t."spaceId" = $2 AND ($3 OR g."archivedAt" IS NULL)"#;

/// Message rows with author email resolved. $5..$7 are the page window
/// bounds built by the caller (before/around), kept in one select shape.
pub const MESSAGE_SELECT: &str = r#"SELECT m."id" AS id, m."threadId" AS thread_id,
  m."seq" AS seq, m."role" AS role, m."blocks"::text AS blocks_text,
  m."botId" AS bot_id, m."authorUserId" AS author_id,
  COALESCE(u."email", m."authorUserId") AS author_name,
  m."replyToMessageId" AS reply_to_message_id, m."replyQuote" AS reply_quote,
  m."replyQuotes"::text AS reply_quotes_text, m."runId" AS run_id,
  m."createdAt" AS created_at
  FROM "messages" m
  LEFT JOIN "user" u ON u."id" = m."authorUserId""#;

/// `threads.messages` before-page: newest first, one extra row so the
/// caller can compute `olderCursor` exactly like the in-memory page.
pub fn thread_messages_before_sql() -> String {
    format!(
        "{MESSAGE_SELECT} WHERE m.\"threadId\" = $1 AND ($2::integer IS NULL OR m.\"seq\" < $2) \
         ORDER BY m.\"seq\" DESC LIMIT $3"
    )
}

/// `threads.messages` around-page window (ascending). Params: $1
/// threadId, $2 minSeq, $3 maxSeq, $4 limit.
pub fn thread_messages_around_sql() -> String {
    format!(
        "{MESSAGE_SELECT} WHERE m.\"threadId\" = $1 AND m.\"seq\" >= $2 AND m.\"seq\" <= $3 \
         ORDER BY m.\"seq\" ASC LIMIT $4"
    )
}
/// Around lookup: seq for a message id inside the thread.
pub const MESSAGE_SEQ_BY_ID_SQL: &str =
    r#"SELECT "seq" FROM "messages" WHERE "id" = $1 AND "threadId" = $2"#;

/// Latest seq in a thread (0 when empty), for markRead caps.
pub const LATEST_SEQ_SQL: &str =
    r#"SELECT COALESCE(MAX("seq"), 0) FROM "messages" WHERE "threadId" = $1"#;

/// One member's read state row.
pub const READ_STATE_SQL: &str =
    r#"SELECT "unread", "lastReadSeq" FROM "thread_reads" WHERE "threadId" = $1 AND "userId" = $2"#;

/// Advance a read cursor; $6 clearUnread=false keeps the flag (manual
/// unread at the frontier survives a stale displayedSeq cap).
pub const UPSERT_READ_STATE_SQL: &str = r#"INSERT INTO "thread_reads"
  ("threadId", "userId", "spaceId", "unread", "lastReadSeq")
  VALUES ($1, $2, $3, $4, $5)
  ON CONFLICT ("threadId", "userId") DO UPDATE SET
    "lastReadSeq" = EXCLUDED."lastReadSeq",
    "unread" = CASE WHEN $6 THEN FALSE ELSE "thread_reads"."unread" END"#;

/// `threads.send` nonce replay probe: prior output for this nonce.
pub const SEND_NONCE_SQL: &str = r#"SELECT "seq" AS seq, "runId" AS run_id
  FROM "messages" WHERE "threadId" = $1 AND "clientNonce" = $2"#;

/// Row-lock the thread inside the send transaction so seq allocation
/// (MAX+1) cannot race a concurrent send into the same thread.
pub const LOCK_THREAD_SQL: &str = r#"SELECT "id" FROM "threads" WHERE "id" = $1 FOR UPDATE"#;

/// Next message seq in the thread (contiguous from 1, mirroring the
/// in-memory `append_message`).
pub const NEXT_SEQ_SQL: &str =
    r#"SELECT COALESCE(MAX("seq"), 0) + 1 FROM "messages" WHERE "threadId" = $1"#;

/// Append one user message. $5 carries blocks as JSONB text; reply
/// quotes ride the TS column as NULL (the in-memory detailed send also
/// drops `replyQuotes` — see `send_message_detailed`).
pub const INSERT_MESSAGE_SQL: &str = r#"INSERT INTO "messages"
  ("id", "threadId", "seq", "role", "blocks", "botId", "authorUserId",
   "replyToMessageId", "replyQuote", "runId", "clientNonce",
   "searchTokens", "createdAt")
  VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, $9, $10, $11,
   ARRAY[]::INTEGER[], $12)"#;

/// Send moves the author's existing read row to the new seq (TS
/// `markThreadReadForAuthor`; no row is created).
pub const AUTHOR_READ_ADVANCE_SQL: &str = r#"UPDATE "thread_reads"
  SET "unread" = FALSE,
      "lastReadSeq" = GREATEST("lastReadSeq", $3)
  WHERE "threadId" = $1 AND "userId" = $2"#;

/// Touch the bot row on send (preview itself derives from the latest
/// message in [`BOT_SELECT`]).
pub const TOUCH_BOT_SQL: &str = r#"UPDATE "bots" SET "updatedAt" = $2 WHERE "id" = $1"#;

/// `threads.markUnread` with a message divider: cursor above it.
pub const MARK_UNREAD_WITH_MESSAGE_SQL: &str = r#"INSERT INTO "thread_reads"
  ("threadId", "userId", "spaceId", "unread", "lastReadSeq")
  VALUES ($1, $2, $3, TRUE, $4)
  ON CONFLICT ("threadId", "userId") DO UPDATE SET
    "unread" = TRUE, "lastReadSeq" = EXCLUDED."lastReadSeq""#;

/// `threads.markUnread` without a divider: flag only, cursor kept
/// (new rows start caught up at the latest seq).
pub const MARK_UNREAD_PLAIN_SQL: &str = r#"INSERT INTO "thread_reads"
  ("threadId", "userId", "spaceId", "unread", "lastReadSeq")
  VALUES ($1, $2, $3, TRUE, $4)
  ON CONFLICT ("threadId", "userId") DO UPDATE SET
    "unread" = TRUE"#;

/// Subscribe resolution by bot (no space wall: thread ids are global,
/// mirroring the in-memory resolver the live stream mounts).
pub const RESOLVE_SUBSCRIBE_BOT_SQL: &str = r#"SELECT t."id" AS thread_id,
  t."spaceId" AS space_id
  FROM "threads" t JOIN "bots" b ON b."id" = t."botId"
  WHERE t."botId" = $1"#;

/// Subscribe resolution by group (bot id falls back to the thread id,
/// mirroring the in-memory resolver).
pub const RESOLVE_SUBSCRIBE_GROUP_SQL: &str = r#"SELECT t."id" AS thread_id,
  t."spaceId" AS space_id
  FROM "threads" t JOIN "chat_groups" g ON g."id" = t."groupId"
  WHERE t."groupId" = $1"#;

/// Subscribe resolution by direct thread id.
pub const RESOLVE_SUBSCRIBE_THREAD_SQL: &str = r#"SELECT t."id" AS thread_id,
  t."spaceId" AS space_id, t."botId" AS bot_id
  FROM "threads" t WHERE t."id" = $1"#;

/// Session-resolver membership probes (PG twin of
/// `InMemoryStore::space_membership`): no space row reads as `None`.
pub const SPACE_EXISTS_SQL: &str = r#"SELECT EXISTS(SELECT 1 FROM "spaces" WHERE "id" = $1)"#;
pub const SPACE_MEMBER_EXISTS_SQL: &str = r#"SELECT EXISTS(
  SELECT 1 FROM "space_members" WHERE "spaceId" = $1 AND "userId" = $2)"#;

// ---------------------------------------------------------------------------
// PgStore
// ---------------------------------------------------------------------------

/// Postgres-backed twin over the base-schema tables, mirroring the
/// `InMemoryStore` hot-path method shapes (async, `PgStoreResult`).
#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// Decode one bot row selected by [`BOT_SELECT`].
    fn row_to_bot(row: &sqlx::postgres::PgRow) -> PgStoreResult<Bot> {
        let get_str = |name: &str| row.try_get::<String, _>(name).map_err(db_err);
        let get_opt = |name: &str| row.try_get::<Option<String>, _>(name).map_err(db_err);
        let get_ts = |name: &str| {
            row.try_get::<Option<DateTime<Utc>>, _>(name)
                .map_err(db_err)
        };
        let history_text: String = row.try_get("instruction_history_text").map_err(db_err)?;
        let instruction_history = if history_text.trim() == "[]" {
            None
        } else {
            serde_json::from_str(&history_text)
                .map_err(|e| PgStoreError::Db(format!("instructionHistory: {e}")))?
        };
        let avatar_text: String = row.try_get("avatar_set").map_err(db_err)?;
        let tools: Vec<String> = row.try_get("disabled_builtin_tools").map_err(db_err)?;
        let latest_blocks: Option<String> = row.try_get("latest_blocks_text").map_err(db_err)?;
        let preview = latest_blocks
            .as_deref()
            .and_then(|t| serde_json::from_str::<Vec<MessageBlock>>(t).ok())
            .and_then(|blocks| {
                blocks.into_iter().find_map(|b| match b {
                    MessageBlock::Text { text, .. } => Some(text),
                    _ => None,
                })
            })
            .unwrap_or_default();
        let thinking_text: Option<String> = row.try_get("thinking_level").map_err(db_err)?;
        let memory_text: Option<String> = row.try_get("memory_scope").map_err(db_err)?;
        Ok(Bot {
            meetings_enabled: None,
            id: get_str("id")?,
            space_id: get_str("space_id")?,
            owner_id: get_opt("owner_id")?,
            name: get_str("name")?,
            title: String::new(),
            description: get_str("description")?,
            instructions: get_str("instructions")?,
            instruction_history,
            color: get_str("color")?,
            avatar_set: Some(resolve_bot_avatar_set(Some(&avatar_text))),
            avatar_set_pinned: Some(
                row.try_get::<bool, _>("avatar_set_pinned")
                    .map_err(db_err)?,
            ),
            default_avatar_set: None,
            notify_on_finish: row.try_get::<bool, _>("notify_on_finish").map_err(db_err)?,
            pinned: row.try_get::<bool, _>("pinned").map_err(db_err)?,
            section_id: get_opt("section_id")?,
            archived_at: get_ts("archived_at")?.map(iso_of),
            unread: row.try_get::<bool, _>("read_unread").map_err(db_err)?,
            snoozed_until: get_ts("read_snoozed_until")?.map(|ts| Some(iso_of(ts))),
            parent_bot_id: get_opt("parent_bot_id")?,
            memory_scope: memory_text
                .as_deref()
                .and_then(text_to_enum::<MemoryScopeSchema>),
            thread_id: get_opt("thread_id")?.unwrap_or_default(),
            preview,
            status: "idle".into(),
            thread_status: None,
            run_error_id: None,
            computer_mode: ComputerMode::Team,
            updated_at: get_ts("updated_at")?.map(iso_of).unwrap_or_default(),
            created_at: get_ts("created_at")?.map(iso_of).unwrap_or_default(),
            voice_id: get_opt("voice_id")?,
            auto_speak: row.try_get::<bool, _>("auto_speak").map_err(db_err)?,
            model_provider: get_opt("model_provider")?,
            model_id: get_opt("model_id")?,
            model_credential_id: get_opt("model_credential_id")?.map(Some),
            thinking_level: thinking_text
                .as_deref()
                .and_then(text_to_enum::<ThinkingLevel>),
            team_chat_ambient_enabled: row
                .try_get::<bool, _>("team_chat_ambient_enabled")
                .map_err(db_err)?,
            team_chat_rules: get_str("team_chat_rules")?,
            cross_space_communication: Some(
                row.try_get::<bool, _>("cross_space_communication")
                    .map_err(db_err)?,
            ),
            daily_check_ins: Some(row.try_get::<bool, _>("daily_check_ins").map_err(db_err)?),
            fleet_management: row.try_get::<bool, _>("fleet_management").map_err(db_err)?,
            reply_mode: text_to_enum::<ReplyMode>(&get_str("reply_mode")?).unwrap_or_default(),
            conversation_mode: text_to_enum::<ConversationMode>(&get_str("conversation_mode")?)
                .unwrap_or_default(),
            can_change_conversation_mode: None,
            disabled_builtin_tools: tools,
            webhook_configured: false,
            spawn_key: get_opt("spawn_key")?,
            incoming_call: None,
        })
    }

    fn row_to_message(row: &sqlx::postgres::PgRow) -> PgStoreResult<ThreadMessage> {
        let blocks_text: String = row.try_get("blocks_text").map_err(db_err)?;
        let blocks: Vec<MessageBlock> = serde_json::from_str(&blocks_text)
            .map_err(|e| PgStoreError::Db(format!("message blocks: {e}")))?;
        let role_text: String = row.try_get("role").map_err(db_err)?;
        let role: MessageRole = text_to_enum(&role_text)
            .ok_or_else(|| PgStoreError::Db(format!("unknown message role {role_text}")))?;
        let author_id: Option<String> = row.try_get("author_id").map_err(db_err)?;
        let author = author_id.map(|id| MessageAuthor {
            name: row
                .try_get::<Option<String>, _>("author_name")
                .ok()
                .flatten()
                .unwrap_or_else(|| id.clone()),
            id,
        });
        let quotes_text: Option<String> = row.try_get("reply_quotes_text").map_err(db_err)?;
        let reply_quotes = match quotes_text {
            Some(t) if t.trim() != "null" => Some(
                serde_json::from_str(&t)
                    .map_err(|e| PgStoreError::Db(format!("replyQuotes: {e}")))?,
            ),
            _ => None,
        };
        let created: Option<DateTime<Utc>> = row.try_get("created_at").map_err(db_err)?;
        Ok(ThreadMessage {
            id: row.try_get("id").map_err(db_err)?,
            thread_id: row.try_get("thread_id").map_err(db_err)?,
            seq: i64::from(row.try_get::<i32, _>("seq").map_err(db_err)?),
            role,
            blocks,
            bot_id: row.try_get("bot_id").map_err(db_err)?,
            author,
            reply_to_message_id: row.try_get("reply_to_message_id").map_err(db_err)?,
            reply_quote: row.try_get("reply_quote").map_err(db_err)?,
            reply_quotes,
            reply_preview: None,
            run_id: row.try_get("run_id").map_err(db_err)?,
            call_id: None,
            created_at: created.map(iso_of).unwrap_or_default(),
        })
    }

    /// `bots.list`: non-archived bots of the actor's space, TS order.
    pub async fn list_bots(&self, actor: &Actor) -> PgStoreResult<Vec<Bot>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(list_bots_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(false)
            .fetch_all(&self.pool)
            .await?;
        rows.iter().map(Self::row_to_bot).collect()
    }

    /// `bots.get`: one non-archived bot in the actor's space.
    pub async fn get_bot(&self, actor: &Actor, bot_id: &str) -> PgStoreResult<Bot> {
        let row = sqlx::query(sqlx::AssertSqlSafe(get_bot_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(false)
            .bind(bot_id)
            .fetch_optional(&self.pool)
            .await?;
        row.as_ref().map(Self::row_to_bot).unwrap_or_else(not_found)
    }

    /// `bots.create`: same validation and spawn-key idempotency as the
    /// in-memory store; inserts the thread + bot rows in one transaction.
    pub async fn create_bot(&self, actor: &Actor, input: &CreateBotInput) -> PgStoreResult<Bot> {
        check_len("name", &input.name, 1, 80)?;
        check_len("description", &input.description, 0, 4000)?;
        check_len("instructions", &input.instructions, 0, 20000)?;
        if let Some(id) = &input.id {
            validate_reserved_bot_id(id)
                .map_err(|_| PgStoreError::BadRequest("id must be a reserved bot id".into()))?;
        }
        if let Some(color) = &input.color {
            validate_bot_avatar_value(color)
                .map_err(|_| PgStoreError::BadRequest("color is not a bot color".into()))?;
        }
        if let Some(key) = &input.spawn_key {
            check_len("spawnKey", key, 1, 120)?;
        }
        let space_id = actor.space_id.as_str();
        let spawn_key = input.spawn_key.clone().or_else(|| input.id.clone());
        let mut tx = self.pool.begin().await?;
        if let Some(key) = &spawn_key {
            let existing = sqlx::query(BOT_BY_SPAWN_KEY_SQL)
                .bind(space_id)
                .bind(key)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(row) = existing {
                let existing_id: String = row.try_get("id").map_err(db_err)?;
                let bot_row = sqlx::query(sqlx::AssertSqlSafe(get_bot_sql()))
                    .bind(space_id)
                    .bind(actor.user_id.as_str())
                    .bind(true)
                    .bind(&existing_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                let bot = bot_row
                    .as_ref()
                    .map(Self::row_to_bot)
                    .unwrap_or_else(not_found)?;
                tx.commit().await?;
                return Ok(bot);
            }
        }
        let bot_id = input.id.clone().unwrap_or_else(|| new_id("bot"));
        let thread_id = new_id("thread");
        let now = Utc::now();
        let max_pos: i32 = sqlx::query(BOT_MAX_POSITION_SQL)
            .bind(space_id)
            .fetch_one(&mut *tx)
            .await?
            .try_get(0)
            .map_err(db_err)?;
        sqlx::query(INSERT_THREAD_SQL)
            .bind(&thread_id)
            .bind(space_id)
            .bind(&bot_id)
            .bind(actor.user_id.as_str())
            .bind(now)
            .execute(&mut *tx)
            .await?;
        let conversation_mode = enum_to_text(&input.conversation_mode.unwrap_or_default())
            .unwrap_or_else(|| "shared".into());
        sqlx::query(INSERT_BOT_SQL)
            .bind(&bot_id)
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .bind(&input.name)
            .bind(&input.description)
            .bind(&input.instructions)
            .bind("[]")
            .bind(input.color.as_deref().unwrap_or("#2563eb"))
            .bind("organic")
            .bind(false)
            .bind(input.notify_on_finish)
            .bind(false)
            .bind(max_pos + 1)
            .bind(Option::<String>::None)
            .bind(Option::<DateTime<Utc>>::None)
            .bind(Option::<String>::None)
            .bind(&spawn_key)
            .bind(Option::<String>::None)
            .bind(now)
            .bind(now)
            .bind(Option::<String>::None)
            .bind(false)
            .bind(Option::<String>::None)
            .bind(Option::<String>::None)
            .bind(Option::<String>::None)
            .bind(Option::<String>::None)
            .bind(Vec::<String>::new())
            .bind(false)
            .bind("")
            .bind(true)
            .bind(input.daily_check_ins.unwrap_or(true))
            .bind(input.fleet_management.unwrap_or(true))
            .bind("chat")
            .bind(&conversation_mode)
            .execute(&mut *tx)
            .await
            .map_err(|e| match e {
                sqlx::Error::Database(ref db) if db.code().as_deref() == Some("23505") => {
                    PgStoreError::Conflict("Bot id already exists".into())
                }
                other => PgStoreError::Db(other.to_string()),
            })?;
        tx.commit().await?;
        self.get_bot(actor, &bot_id).await
    }

    /// Resolve a thread target inside the actor's space (bot via
    /// `threads."botId"`, group via `threads."groupId"`).
    pub async fn resolve_thread_id(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        include_archived: bool,
    ) -> PgStoreResult<String> {
        if let Some(bot_id) = bot_id {
            let row = sqlx::query(RESOLVE_BOT_THREAD_SQL)
                .bind(bot_id)
                .bind(actor.space_id.as_str())
                .bind(include_archived)
                .fetch_optional(&self.pool)
                .await?;
            return match row {
                Some(r) => r.try_get::<String, _>(0).map_err(db_err),
                None => not_found(),
            };
        }
        let Some(group_id) = group_id else {
            return not_found();
        };
        let row = sqlx::query(RESOLVE_GROUP_THREAD_SQL)
            .bind(group_id)
            .bind(actor.space_id.as_str())
            .bind(include_archived)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => r.try_get::<String, _>(0).map_err(db_err),
            None => not_found(),
        }
    }

    /// `threads.messages` page (size 100, mirroring the in-memory page:
    /// latest ascending page, `before` walks older, `around` windows).
    pub async fn thread_messages(
        &self,
        actor: &Actor,
        input: &ThreadMessagesInput,
    ) -> PgStoreResult<ThreadMessagePage> {
        let thread_id = self
            .resolve_thread_id(
                actor,
                input.target.bot_id.as_deref(),
                input.target.group_id.as_deref(),
                true,
            )
            .await?;
        if let Some(around) = &input.around {
            let mut target_seq = around.seq;
            if target_seq.is_none()
                && let Some(message_id) = &around.message_id
            {
                let row = sqlx::query(MESSAGE_SEQ_BY_ID_SQL)
                    .bind(message_id)
                    .bind(&thread_id)
                    .fetch_optional(&self.pool)
                    .await?;
                target_seq = row
                    .map(|r| i64::from(r.try_get::<i32, _>(0).unwrap_or(0)))
                    .filter(|s| *s > 0);
            }
            if let Some(target) = target_seq {
                let half = THREAD_MESSAGE_PAGE_SIZE as i64 / 2;
                let min_seq = (target - half).max(0);
                let max_seq = target + half;
                let rows = sqlx::query(sqlx::AssertSqlSafe(thread_messages_around_sql()))
                    .bind(&thread_id)
                    .bind(clamp_i32(min_seq))
                    .bind(clamp_i32(max_seq))
                    .bind(THREAD_MESSAGE_PAGE_SIZE as i32)
                    .fetch_all(&self.pool)
                    .await?;
                let page: Vec<ThreadMessage> = rows
                    .iter()
                    .map(Self::row_to_message)
                    .collect::<PgStoreResult<_>>()?;
                let truncated = page.len() >= THREAD_MESSAGE_PAGE_SIZE;
                let covered_through_seq = if truncated {
                    page.last().map(|m| m.seq).unwrap_or(max_seq)
                } else {
                    max_seq
                };
                let older_cursor = match page.first() {
                    Some(first) if self.has_older(&thread_id, first.seq).await? => Some(first.seq),
                    _ => None,
                };
                return Ok(ThreadMessagePage {
                    thread_id,
                    messages: page,
                    older_cursor,
                    covered_through_seq: Some(covered_through_seq),
                });
            }
        }
        let before: Option<i32> = input.before.map(clamp_i32);
        let rows = sqlx::query(sqlx::AssertSqlSafe(thread_messages_before_sql()))
            .bind(&thread_id)
            .bind(before)
            .bind(THREAD_MESSAGE_PAGE_SIZE as i32 + 1)
            .fetch_all(&self.pool)
            .await?;
        let mut page: Vec<ThreadMessage> = rows
            .iter()
            .map(Self::row_to_message)
            .collect::<PgStoreResult<_>>()?;
        page.reverse();
        let has_older_than_page = page.len() > THREAD_MESSAGE_PAGE_SIZE;
        if page.len() > THREAD_MESSAGE_PAGE_SIZE {
            let excess = page.len() - THREAD_MESSAGE_PAGE_SIZE;
            page.drain(..excess);
        }
        let older_cursor = page
            .first()
            .and_then(|first| has_older_than_page.then_some(first.seq));
        Ok(ThreadMessagePage {
            thread_id,
            messages: page,
            older_cursor,
            covered_through_seq: None,
        })
    }

    async fn has_older(&self, thread_id: &str, seq: i64) -> PgStoreResult<bool> {
        let row = sqlx::query(OLDER_MESSAGE_EXISTS_SQL)
            .bind(thread_id)
            .bind(clamp_i32(seq))
            .fetch_one(&self.pool)
            .await?;
        row.try_get::<bool, _>(0).map_err(db_err)
    }

    /// Current read state for one thread/user (`None` = no row).
    pub async fn read_state(
        &self,
        thread_id: &str,
        user_id: &str,
    ) -> PgStoreResult<Option<ReadState>> {
        let row = sqlx::query(READ_STATE_SQL)
            .bind(thread_id)
            .bind(user_id)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => Ok(Some(ReadState {
                unread: r.try_get::<bool, _>("unread").map_err(db_err)?,
                last_read_seq: i64::from(r.try_get::<i32, _>("lastReadSeq").map_err(db_err)?),
            })),
            None => Ok(None),
        }
    }

    /// `threads.markRead`: advance capped at `min(displayedSeq,
    /// latestSeq)` via the shared `resolve_mark_read_advance` decision,
    /// persisted with one upsert. Missing row stays a caught-up noop.
    pub async fn mark_read(
        &self,
        actor: &Actor,
        input: &MarkReadInput,
    ) -> PgStoreResult<MarkReadOutput> {
        let thread_id = self
            .resolve_thread_id(
                actor,
                input.target.bot_id.as_deref(),
                input.target.group_id.as_deref(),
                false,
            )
            .await?;
        let latest_row = sqlx::query(LATEST_SEQ_SQL)
            .bind(&thread_id)
            .fetch_one(&self.pool)
            .await?;
        let latest_seq = i64::from(latest_row.try_get::<i32, _>(0).map_err(db_err)?);
        let current = self.read_state(&thread_id, actor.user_id.as_str()).await?;
        let advance: ReadAdvance =
            resolve_mark_read_advance(latest_seq, current.as_ref(), input.displayed_seq);
        if !advance.noop {
            sqlx::query(UPSERT_READ_STATE_SQL)
                .bind(&thread_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(advance.clear_unread)
                .bind(clamp_i32(advance.seq))
                .bind(advance.clear_unread)
                .execute(&self.pool)
                .await?;
        }
        Ok(MarkReadOutput {
            ok: true,
            unread_after_seq: advance.unread_after_seq,
        })
    }

    /// `threads.send`: appends the user message in a transaction
    /// (thread row locked, seq = latest+1), replays on `clientNonce`,
    /// and moves the author's existing read row to the new seq —
    /// mirroring `InMemoryStore::send_message_detailed` (no run row is
    /// created; the returned ids are reserved, as in memory).
    /// Attachments/mentions/reply-quotes inputs are dropped the same
    /// way the in-memory detailed send drops them (text block only).
    pub async fn send_message_detailed(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
    ) -> PgStoreResult<(ThreadSendOutput, Option<ThreadMessage>)> {
        if let Some(problem) = thread_target_problem(&input.target.bot_id, &input.target.group_id) {
            return Err(PgStoreError::BadRequest(problem.into()));
        }
        if !send_has_content(input) {
            return Err(PgStoreError::BadRequest(
                "Provide text, at least one attachment, or a quote".into(),
            ));
        }
        if let Some(text) = &input.text {
            check_len("text", text, 0, 100_000)?;
        }
        let thread_id = self
            .resolve_thread_id(
                actor,
                input.target.bot_id.as_deref(),
                input.target.group_id.as_deref(),
                false,
            )
            .await?;
        if let Some(expected) = &input.expected_thread_id
            && *expected != thread_id
        {
            return Err(PgStoreError::ChatMoved);
        }
        if let Some(nonce) = &input.client_nonce {
            let replay = sqlx::query(SEND_NONCE_SQL)
                .bind(&thread_id)
                .bind(nonce)
                .fetch_optional(&self.pool)
                .await?;
            if let Some(row) = replay {
                let seq = i64::from(row.try_get::<i32, _>("seq").map_err(db_err)?);
                let run_id: Option<String> = row.try_get("run_id").map_err(db_err)?;
                let run_id = run_id.unwrap_or_default();
                return Ok((
                    ThreadSendOutput {
                        task_id: run_id.clone(),
                        run_id,
                        seq,
                        run_ids: None,
                    },
                    None,
                ));
            }
        }
        let text = input.text.clone().unwrap_or_default();
        let blocks = vec![MessageBlock::Text {
            text: text.clone(),
            peer_inline: None,
        }];
        let blocks_text = serde_json::to_string(&blocks)
            .map_err(|e| PgStoreError::Db(format!("message blocks: {e}")))?;
        let message_id = new_id("msg");
        let run_id = new_id("run");
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        sqlx::query(LOCK_THREAD_SQL)
            .bind(&thread_id)
            .fetch_one(&mut *tx)
            .await?;
        let next_row = sqlx::query(NEXT_SEQ_SQL)
            .bind(&thread_id)
            .fetch_one(&mut *tx)
            .await?;
        let seq_i32: i32 = next_row.try_get(0).map_err(db_err)?;
        let role = enum_to_text(&MessageRole::User).unwrap_or_else(|| "user".into());
        sqlx::query(INSERT_MESSAGE_SQL)
            .bind(&message_id)
            .bind(&thread_id)
            .bind(seq_i32)
            .bind(&role)
            .bind(&blocks_text)
            .bind(input.target.bot_id.as_deref())
            .bind(actor.user_id.as_str())
            .bind(input.reply_to_message_id.as_deref())
            .bind(input.reply_quote.as_deref())
            .bind(&run_id)
            .bind(input.client_nonce.as_deref())
            .bind(now)
            .execute(&mut *tx)
            .await?;
        sqlx::query(AUTHOR_READ_ADVANCE_SQL)
            .bind(&thread_id)
            .bind(actor.user_id.as_str())
            .bind(seq_i32)
            .execute(&mut *tx)
            .await?;
        if let Some(bot_id) = &input.target.bot_id {
            sqlx::query(TOUCH_BOT_SQL)
                .bind(bot_id)
                .bind(now)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        let seq = i64::from(seq_i32);
        let message = ThreadMessage {
            id: message_id,
            thread_id: thread_id.clone(),
            seq,
            role: MessageRole::User,
            blocks,
            bot_id: input.target.bot_id.clone(),
            author: Some(MessageAuthor {
                id: actor.user_id.as_str().to_owned(),
                name: actor.email.clone(),
            }),
            reply_to_message_id: input.reply_to_message_id.clone(),
            reply_quote: input.reply_quote.clone(),
            reply_quotes: None,
            reply_preview: None,
            run_id: None,
            call_id: None,
            created_at: iso_of(now),
        };
        Ok((
            ThreadSendOutput {
                task_id: run_id.clone(),
                run_id,
                seq,
                run_ids: None,
            },
            Some(message),
        ))
    }

    /// `threads.markUnread`: with `messageId` the divider moves above
    /// that message (unknown message -> NotFound, thread-read-state.ts);
    /// without, the chat is marked unread without moving the cursor
    /// (new rows start caught up). Mirrors
    /// `InMemoryStore::mark_unread`.
    pub async fn mark_unread(
        &self,
        actor: &Actor,
        input: &MarkUnreadInput,
    ) -> PgStoreResult<OkOutput> {
        let thread_id = self
            .resolve_thread_id(
                actor,
                input.target.bot_id.as_deref(),
                input.target.group_id.as_deref(),
                false,
            )
            .await?;
        if let Some(message_id) = &input.message_id {
            let row = sqlx::query(MESSAGE_SEQ_BY_ID_SQL)
                .bind(message_id)
                .bind(&thread_id)
                .fetch_optional(&self.pool)
                .await?;
            let seq_row = spi_ok(row)?;
            let seq: i32 = seq_row.try_get(0).map_err(db_err)?;
            sqlx::query(MARK_UNREAD_WITH_MESSAGE_SQL)
                .bind(&thread_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(seq - 1)
                .execute(&self.pool)
                .await?;
        } else {
            let latest_row = sqlx::query(LATEST_SEQ_SQL)
                .bind(&thread_id)
                .fetch_one(&self.pool)
                .await?;
            let latest: i32 = latest_row.try_get(0).map_err(db_err)?;
            sqlx::query(MARK_UNREAD_PLAIN_SQL)
                .bind(&thread_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(latest)
                .execute(&self.pool)
                .await?;
        }
        Ok(OkOutput { ok: true })
    }

    /// Subscribe-stream resolution (PG twin of
    /// `InMemoryStore::resolve_subscribe_thread`):
    /// `(thread_id, bot_id, space_id)`, `None` for an unknown target.
    pub async fn resolve_subscribe_thread(
        &self,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        thread_id: Option<&str>,
    ) -> PgStoreResult<Option<(String, String, String)>> {
        if let Some(bot_id) = bot_id {
            let row = sqlx::query(RESOLVE_SUBSCRIBE_BOT_SQL)
                .bind(bot_id)
                .fetch_optional(&self.pool)
                .await?;
            return match row {
                Some(r) => Ok(Some((
                    r.try_get::<String, _>("thread_id").map_err(db_err)?,
                    bot_id.to_owned(),
                    r.try_get::<String, _>("space_id").map_err(db_err)?,
                ))),
                None => Ok(None),
            };
        }
        if let Some(group_id) = group_id {
            let row = sqlx::query(RESOLVE_SUBSCRIBE_GROUP_SQL)
                .bind(group_id)
                .fetch_optional(&self.pool)
                .await?;
            return match row {
                Some(r) => {
                    let tid: String = r.try_get("thread_id").map_err(db_err)?;
                    Ok(Some((
                        tid.clone(),
                        tid,
                        r.try_get::<String, _>("space_id").map_err(db_err)?,
                    )))
                }
                None => Ok(None),
            };
        }
        let Some(thread_id) = thread_id else {
            return Ok(None);
        };
        let row = sqlx::query(RESOLVE_SUBSCRIBE_THREAD_SQL)
            .bind(thread_id)
            .fetch_optional(&self.pool)
            .await?;
        match row {
            Some(r) => {
                let tid: String = r.try_get("thread_id").map_err(db_err)?;
                let bot: Option<String> = r.try_get("bot_id").map_err(db_err)?;
                Ok(Some((
                    tid.clone(),
                    bot.unwrap_or(tid),
                    r.try_get::<String, _>("space_id").map_err(db_err)?,
                )))
            }
            None => Ok(None),
        }
    }

    /// Space membership for the live session resolver (PG twin of
    /// `InMemoryStore::space_membership`): `None` when the space row
    /// does not exist yet, `Some(member?)` otherwise.
    pub async fn space_membership(
        &self,
        space_id: &str,
        user_id: &str,
    ) -> PgStoreResult<Option<bool>> {
        let exists_row = sqlx::query(SPACE_EXISTS_SQL)
            .bind(space_id)
            .fetch_one(&self.pool)
            .await?;
        if !exists_row.try_get::<bool, _>(0).map_err(db_err)? {
            return Ok(None);
        }
        let member_row = sqlx::query(SPACE_MEMBER_EXISTS_SQL)
            .bind(space_id)
            .bind(user_id)
            .fetch_one(&self.pool)
            .await?;
        Ok(Some(member_row.try_get::<bool, _>(0).map_err(db_err)?))
    }
}

/// `NotFound` when the optional row is absent (markUnread divider).
fn spi_ok(row: Option<sqlx::postgres::PgRow>) -> PgStoreResult<sqlx::postgres::PgRow> {
    match row {
        Some(r) => Ok(r),
        None => not_found(),
    }
}

/// Whether any message sits below `seq` in the thread (around-page cursor).
pub const OLDER_MESSAGE_EXISTS_SQL: &str =
    r#"SELECT EXISTS(SELECT 1 FROM "messages" WHERE "threadId" = $1 AND "seq" < $2)"#;

fn clamp_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_sql_keeps_tenant_wall_and_ts_order() {
        let sql = list_bots_sql();
        assert!(sql.contains("FROM \"bots\" b"), "{sql}");
        assert!(sql.contains("b.\"spaceId\" = $1"), "{sql}");
        assert!(sql.contains("($3 OR b.\"archivedAt\" IS NULL)"), "{sql}");
        assert!(
            sql.contains(
                "ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC"
            ),
            "{sql}"
        );
        // Preview / unread / thread ride along for the DTO mapping.
        assert!(sql.contains("LEFT JOIN \"threads\""), "{sql}");
        assert!(sql.contains("LEFT JOIN \"thread_reads\""), "{sql}");
        assert!(sql.contains("LATERAL"), "{sql}");
    }

    #[test]
    fn get_sql_adds_id_inside_space() {
        let sql = get_bot_sql();
        assert!(sql.contains("b.\"spaceId\" = $1"), "{sql}");
        assert!(sql.contains("b.\"id\" = $4"), "{sql}");
    }

    #[test]
    fn insert_sql_covers_bot_columns_and_position() {
        assert!(INSERT_BOT_SQL.contains("\"position\""), "{INSERT_BOT_SQL}");
        assert!(INSERT_BOT_SQL.contains("$7::jsonb"), "{INSERT_BOT_SQL}");
        assert!(INSERT_BOT_SQL.contains("$34"), "{INSERT_BOT_SQL}");
        assert!(
            INSERT_THREAD_SQL.contains("\"botId\""),
            "{INSERT_THREAD_SQL}"
        );
    }

    #[test]
    fn message_page_sql_bounds_by_thread_and_seq() {
        let before = thread_messages_before_sql();
        assert!(before.contains("m.\"threadId\" = $1"), "{before}");
        assert!(before.contains("m.\"seq\" < $2"), "{before}");
        assert!(
            before.contains("ORDER BY m.\"seq\" DESC LIMIT $3"),
            "{before}"
        );
        assert!(before.contains("LEFT JOIN \"user\""), "{before}");
        let around = thread_messages_around_sql();
        assert!(around.contains("m.\"seq\" >= $2"), "{around}");
        assert!(around.contains("m.\"seq\" <= $3"), "{around}");
        assert!(
            around.contains("ORDER BY m.\"seq\" ASC LIMIT $4"),
            "{around}"
        );
    }

    #[test]
    fn mark_read_sql_conflict_and_clear_flag() {
        assert!(
            UPSERT_READ_STATE_SQL.contains("ON CONFLICT"),
            "{UPSERT_READ_STATE_SQL}"
        );
        assert!(
            UPSERT_READ_STATE_SQL.contains("$6"),
            "{UPSERT_READ_STATE_SQL}"
        );
        assert!(
            READ_STATE_SQL.contains("\"threadId\" = $1"),
            "{READ_STATE_SQL}"
        );
        assert!(LATEST_SEQ_SQL.contains("MAX(\"seq\")"), "{LATEST_SEQ_SQL}");
    }

    #[test]
    fn error_display_and_clamp() {
        assert_eq!(PgStoreError::NotFound.to_string(), "not found");
        assert_eq!(clamp_i32(-5), -5);
        assert_eq!(clamp_i32(i64::MAX), i32::MAX);
        let a = new_id("bot");
        let b = new_id("bot");
        assert!(a.starts_with("bot_pg_") && a != b);
        assert_eq!(
            iso_of(DateTime::<Utc>::from_timestamp(0, 0).unwrap()),
            "1970-01-01T00:00:00.000Z"
        );
    }
}

/// Gated Postgres integration test: passes as skipped when
/// `TEST_DATABASE_URL` is unset (the `queue_pg_postgres.rs` pattern).
/// Installs only the base-schema subset these queries touch
/// (`CREATE TABLE IF NOT EXISTS`, no-op on a migrated database) and
/// drives create -> get/list (spawn-key replay) -> messages -> markRead
/// under a unique space id.
#[cfg(test)]
mod pg_tests {
    use super::*;
    use rakazo_contracts::{
        ids::Id,
        threads::ThreadTarget,
        threads_rpc::{MarkReadInput, ThreadMessagesInput},
    };
    use sqlx::postgres::PgPoolOptions;

    const SUBSET_DDL: &[&str] = &[
        r#"CREATE TABLE IF NOT EXISTS "bots" (
          "id" TEXT PRIMARY KEY, "spaceId" TEXT NOT NULL, "userId" TEXT NOT NULL,
          "name" TEXT NOT NULL, "description" TEXT NOT NULL DEFAULT '',
          "instructions" TEXT NOT NULL DEFAULT '',
          "instructionHistory" JSONB NOT NULL DEFAULT '[]'::jsonb,
          "color" TEXT NOT NULL, "avatarSet" TEXT NOT NULL DEFAULT 'organic',
          "avatarSetPinned" BOOLEAN NOT NULL DEFAULT FALSE,
          "notifyOnFinish" BOOLEAN NOT NULL DEFAULT TRUE,
          "pinned" BOOLEAN NOT NULL DEFAULT FALSE,
          "position" INTEGER NOT NULL DEFAULT 0, "sectionId" TEXT,
          "archivedAt" TIMESTAMPTZ, "parentBotId" TEXT, "spawnKey" TEXT,
          "memoryScope" TEXT, "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "updatedAt" TIMESTAMPTZ NOT NULL, "voiceId" TEXT,
          "autoSpeak" BOOLEAN NOT NULL DEFAULT FALSE, "modelProvider" TEXT,
          "modelId" TEXT, "modelCredentialId" TEXT, "thinkingLevel" TEXT,
          "disabledBuiltinTools" TEXT[] NOT NULL DEFAULT ARRAY[]::TEXT[],
          "teamChatAmbientEnabled" BOOLEAN NOT NULL DEFAULT FALSE,
          "teamChatRules" TEXT NOT NULL DEFAULT '',
          "crossSpaceCommunication" BOOLEAN NOT NULL DEFAULT TRUE,
          "dailyCheckIns" BOOLEAN NOT NULL DEFAULT TRUE,
          "fleetManagement" BOOLEAN NOT NULL DEFAULT TRUE,
          "replyMode" TEXT NOT NULL DEFAULT 'chat',
          "conversationMode" TEXT NOT NULL DEFAULT 'shared',
          CONSTRAINT "bots_spaceId_spawnKey_key" UNIQUE ("spaceId", "spawnKey"))"#,
        r#"CREATE TABLE IF NOT EXISTS "threads" (
          "id" TEXT PRIMARY KEY, "spaceId" TEXT NOT NULL, "botId" TEXT UNIQUE,
          "groupId" TEXT UNIQUE, "userId" TEXT NOT NULL,
          "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          "nextMessageSeq" INTEGER NOT NULL DEFAULT 0)"#,
        r#"CREATE TABLE IF NOT EXISTS "messages" (
          "id" TEXT PRIMARY KEY, "threadId" TEXT NOT NULL, "seq" INTEGER NOT NULL,
          "role" TEXT NOT NULL, "blocks" JSONB NOT NULL, "botId" TEXT,
          "authorUserId" TEXT, "replyToMessageId" TEXT, "replyQuote" TEXT,
          "replyQuotes" JSONB, "runId" TEXT, "clientNonce" TEXT,
          "searchTokens" INTEGER[] NOT NULL,
          "createdAt" TIMESTAMPTZ NOT NULL DEFAULT now(),
          CONSTRAINT "messages_threadId_seq_key" UNIQUE ("threadId", "seq"))"#,
        r#"CREATE TABLE IF NOT EXISTS "thread_reads" (
          "threadId" TEXT NOT NULL, "userId" TEXT NOT NULL, "spaceId" TEXT NOT NULL,
          "unread" BOOLEAN NOT NULL DEFAULT FALSE,
          "lastReadSeq" INTEGER NOT NULL DEFAULT -1, "snoozedUntil" TIMESTAMPTZ,
          PRIMARY KEY ("threadId", "userId"))"#,
        r#"CREATE TABLE IF NOT EXISTS "chat_groups" (
          "id" TEXT PRIMARY KEY, "spaceId" TEXT NOT NULL, "archivedAt" TIMESTAMPTZ)"#,
        r#"CREATE TABLE IF NOT EXISTS "user" (
          "id" TEXT PRIMARY KEY, "email" TEXT NOT NULL UNIQUE)"#,
    ];

    fn actor(space: &str, user: &str) -> Actor {
        Actor {
            user_id: Id::new(user.to_owned()).unwrap(),
            space_id: Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    #[tokio::test]
    async fn pg_bots_threads_roundtrip() {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipping: TEST_DATABASE_URL unset");
            return;
        };
        if url.trim().is_empty() {
            eprintln!("skipping: TEST_DATABASE_URL empty");
            return;
        }
        let pool = PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .expect("connect TEST_DATABASE_URL");
        for ddl in SUBSET_DDL {
            sqlx::query(*ddl).execute(&pool).await.expect("subset DDL");
        }
        let store = PgStore::new(pool.clone());
        let nonce = new_id("pgtest");
        let space = format!("space-{nonce}");
        let user = format!("user-{nonce}");
        let act = actor(&space, &user);

        let cleanup = |pool: PgPool, space: String| async move {
            let _ = sqlx::query(
                "DELETE FROM \"messages\" WHERE \"threadId\" IN \
                 (SELECT \"id\" FROM \"threads\" WHERE \"spaceId\" = $1)",
            )
            .bind(&space)
            .execute(&pool)
            .await;
            let _ = sqlx::query("DELETE FROM \"thread_reads\" WHERE \"spaceId\" = $1")
                .bind(&space)
                .execute(&pool)
                .await;
            let _ = sqlx::query("DELETE FROM \"threads\" WHERE \"spaceId\" = $1")
                .bind(&space)
                .execute(&pool)
                .await;
            let _ = sqlx::query("DELETE FROM \"bots\" WHERE \"spaceId\" = $1")
                .bind(&space)
                .execute(&pool)
                .await;
        };
        cleanup(pool.clone(), space.clone()).await;

        let input = CreateBotInput {
            name: "Pg Bot".into(),
            spawn_key: Some(format!("onboarding:{nonce}")),
            ..CreateBotInput::default()
        };
        let bot = store.create_bot(&act, &input).await.expect("create_bot");
        assert_eq!(bot.name, "Pg Bot");
        assert_eq!(bot.space_id, space);
        assert!(!bot.thread_id.is_empty(), "thread row linked: {bot:?}");
        assert_eq!(
            bot.avatar_set,
            Some(rakazo_contracts::bots_avatar::BotAvatarSet::Organic)
        );

        // Spawn-key replay returns the same bot; tenant wall hides others.
        let replay = store.create_bot(&act, &input).await.expect("spawn replay");
        assert_eq!(replay.id, bot.id);
        let other = actor(&format!("space-other-{nonce}"), &user);
        assert!(matches!(
            store.get_bot(&other, &bot.id).await,
            Err(PgStoreError::NotFound)
        ));
        let listed = store.list_bots(&act).await.expect("list_bots");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, bot.id);

        // Two messages straight into the base table shape.
        for (seq, role, text) in [(1, "user", "hello"), (2, "bot", "hi there")] {
            sqlx::query(
                "INSERT INTO \"messages\" (\"id\", \"threadId\", \"seq\", \"role\", \
                 \"blocks\", \"botId\", \"authorUserId\", \"searchTokens\") \
                 VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, ARRAY[]::INTEGER[])",
            )
            .bind(format!("msg-{nonce}-{seq}"))
            .bind(&bot.thread_id)
            .bind(seq)
            .bind(role)
            .bind(serde_json::json!([{"kind": "text", "text": text}]).to_string())
            .bind(&bot.id)
            .bind(if role == "user" {
                Some(user.as_str())
            } else {
                None
            })
            .execute(&pool)
            .await
            .expect("insert message");
        }
        let page = store
            .thread_messages(
                &act,
                &ThreadMessagesInput {
                    target: ThreadTarget {
                        bot_id: Some(bot.id.clone()),
                        group_id: None,
                    },
                    before: None,
                    include_peer_runs: None,
                    include_peer_receipts: None,
                    around: None,
                },
            )
            .await
            .expect("thread_messages");
        assert_eq!(page.messages.len(), 2);
        assert_eq!(page.messages[0].seq, 1);
        assert_eq!(page.messages[1].seq, 2);
        assert_eq!(page.older_cursor, None);
        let fetched = store
            .get_bot(&act, &bot.id)
            .await
            .expect("get after messages");
        assert_eq!(fetched.preview, "hi there");

        // markRead: unread row at seq 0 of 2; displayed cap 1 keeps unread.
        sqlx::query(
            "INSERT INTO \"thread_reads\" (\"threadId\", \"userId\", \"spaceId\", \"unread\", \"lastReadSeq\") \
             VALUES ($1, $2, $3, TRUE, 0)",
        )
        .bind(&bot.thread_id)
        .bind(&user)
        .bind(&space)
        .execute(&pool)
        .await
        .expect("insert read row");
        let mark = |displayed: i64| MarkReadInput {
            target: ThreadTarget {
                bot_id: Some(bot.id.clone()),
                group_id: None,
            },
            displayed_seq: Some(displayed),
        };
        let out = store
            .mark_read(&act, &mark(1))
            .await
            .expect("mark_read cap");
        assert_eq!(out.unread_after_seq, Some(0));
        let state = store
            .read_state(&bot.thread_id, &user)
            .await
            .expect("read_state")
            .expect("row");
        assert_eq!(state.last_read_seq, 1);
        assert!(state.unread, "cap below latest keeps unread");
        let out = store
            .mark_read(&act, &mark(99))
            .await
            .expect("mark_read all");
        assert_eq!(out.unread_after_seq, Some(1));
        let state = store
            .read_state(&bot.thread_id, &user)
            .await
            .expect("read_state")
            .expect("row");
        assert_eq!(state.last_read_seq, 2);
        assert!(!state.unread, "caught up clears unread");

        cleanup(pool.clone(), space.clone()).await;
        pool.close().await;
    }
}
