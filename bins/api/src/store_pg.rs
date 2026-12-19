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
//! in-memory store stays the default. Every `rpc_bts` procedure has a
//! twin here (bots list/get/create/update/remove/reorder, spaces
//! list/get/create, threads messages/send/markRead/markUnread).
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
//! - Spaces have no auto-provisioned actor row and no `member` count
//!   cache: `spaces.list` reads `space_members` + `spaces` and answers
//!   `NotFound` when the actor is not a member of their current space
//!   (TS `homeOrganizationId` / `IsolationError`); `spaces.create`
//!   resolves the organization from that membership (guest members
//!   fall back to their owned organization, mirroring TS) and answers
//!   `NotFound` when the user belongs nowhere yet. Group/external rows
//!   derive like bots do (preview from the latest message, unread from
//!   the actor's `thread_reads`); external conversations stay empty,
//!   as in memory. The memory store's always-true `canRename` /
//!   `canDelete` simplification carries over.
//! - `bots.remove` hard-deletes like TS `destroyBot` (bot row goes,
//!   plus a `bot_deletions` tombstone): the bot's thread, its messages
//!   and read rows, and every group the deletion leaves with fewer
//!   than two active bots (TS `groupsDissolvedByRemovingBot`). The
//!   TS teardown around it (artifacts, computers, runs, memory
//!   providers) has no twin here, mirroring the in-memory removal.
//! - `bots.update` mirrors the in-memory field set exactly: the
//!   optimistic-lock conflicts (`expectedInstructions`,
//!   `expectedDisabledBuiltinTools`, `expectedColor`) and the
//!   instruction-history append on change. TS-only guards with no
//!   memory counterpart (`expectedAvatarSet` / `expectedSettings`
//!   compare-and-swap, model-policy locks, run-idle mode switches)
//!   are not reimplemented; `followDefaultAvatarSet` resolves through
//!   the owner's `"user"."botAvatarSet"` because `avatarSet` is
//!   `NOT NULL` here instead of the memory store's `null`.
//!
//! JSONB columns are read/written as text (`::text` casts, `$n::jsonb`
//! binds) and parsed with serde in Rust, so this module needs no sqlx
//! `json` feature.

use std::ffi::OsString;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::{DateTime, Utc};
use rakazo_auth::content_rows::{ContentKeyRing, master_keys_from_env};
use rakazo_contracts::{
    bots::{
        Bot, ComputerMode, CreateBotInput, InstructionVersion, ReorderBotsInput, UpdateBotInput,
        validate_distinct_ids, validate_reserved_bot_id, validate_update_model_pair,
    },
    bots_avatar::{resolve_bot_avatar_set, validate_bot_avatar_value},
    bots_memory::MemoryScopeSchema,
    bots_rpc::{RemoveBotInput, RemoveBotOutput},
    ids::{Actor, ConversationMode, Id, ReplyMode, ThinkingLevel},
    spaces::{
        Group, GroupMember, Space, SpaceBot, SpaceGroup, SpaceIdInput,
        SpaceNavigation, SpaceNavigationCurrent,
    },
    threads::{
        MessageAuthor, ThreadMessage, ThreadMessagePage, ThreadSendInput, ThreadSendOutput,
        send_has_content, thread_target_problem,
    },
    threads_message_blocks::{MessageBlock, MessageRole},
    threads_rpc::{MarkReadInput, MarkReadOutput, MarkUnreadInput, OkOutput, ThreadMessagesInput},
};
use rakazo_db::public_tasks::{
    PublicTaskStatus, TaskPoll, TaskSnapshot, TaskViewer, poll_public_task, read_public_task,
};
use sqlx::{PgConnection, PgPool, Row};

use crate::conversation_scope::{
    bot_chat_sql, conversation_visible_sql, ensure_member_threads, group_chat_sql, lock_chat,
    lock_membership, resolve_chat, space_member_sql,
};
use tokio::sync::OnceCell;

use crate::public_api::{PublicFailure, SeedBot};

use crate::pg_timestamp::{optional_utc_timestamp, utc_timestamp};
use crate::store::{
    BOT_MODE_FORBIDDEN, BOT_SETTINGS_FORBIDDEN, BotNameSource, ReadAdvance, ReadState,
    SPACE_OWNER_REQUIRED, THREAD_MESSAGE_PAGE_SIZE, resolve_mark_read_advance,
};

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
    /// The caller sees the bot, but this change is not theirs to make.
    Forbidden(&'static str),
    Db(String),
}

impl std::fmt::Display for PgStoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PgStoreError::NotFound => f.write_str("not found"),
            PgStoreError::Conflict(m) => write!(f, "conflict: {m}"),
            PgStoreError::BadRequest(m) => write!(f, "bad request: {m}"),
            PgStoreError::ChatMoved => f.write_str("chat moved"),
            PgStoreError::Forbidden(m) => write!(f, "forbidden: {m}"),
            PgStoreError::Db(m) => write!(f, "database error: {m}"),
        }
    }
}

impl std::error::Error for PgStoreError {}

impl From<sqlx::Error> for PgStoreError {
    fn from(err: sqlx::Error) -> Self {
        if err.as_database_error().and_then(|db| db.code()).as_deref() == Some("23505") {
            PgStoreError::Conflict("A record already exists".into())
        } else {
            db_err(err)
        }
    }
}

pub type PgStoreResult<T> = Result<T, PgStoreError>;

/// Keep the class of a failure for the log. The server's text can quote stored values.
pub(crate) fn db_err(err: sqlx::Error) -> PgStoreError {
    PgStoreError::Db(match &err {
        sqlx::Error::Database(error) => error
            .code()
            .map_or_else(|| "database error".into(), |code| format!("SQLSTATE {code}")),
        sqlx::Error::ColumnDecode { index, .. } => format!("column {index} could not be read"),
        sqlx::Error::ColumnNotFound(column) => format!("column {column} is missing"),
        sqlx::Error::PoolTimedOut => "no connection became free in time".into(),
        sqlx::Error::PoolClosed => "connection pool is closed".into(),
        sqlx::Error::Io(error) => format!("connection failed: {:?}", error.kind()),
        sqlx::Error::Configuration(_) => "database configuration".into(),
        sqlx::Error::InvalidArgument(_) => "invalid database argument".into(),
        sqlx::Error::Tls(_) => "database TLS".into(),
        sqlx::Error::Protocol(_) => "database protocol".into(),
        sqlx::Error::RowNotFound => "expected database row missing".into(),
        sqlx::Error::TypeNotFound { .. } => "database type missing".into(),
        sqlx::Error::ColumnIndexOutOfBounds { .. } => "database column index out of bounds".into(),
        sqlx::Error::Encode(_) => "database encode".into(),
        sqlx::Error::Decode(_) => "database decode".into(),
        sqlx::Error::AnyDriverError(_) => "database driver".into(),
        sqlx::Error::WorkerCrashed => "database worker crashed".into(),
        sqlx::Error::BeginFailed | sqlx::Error::InvalidSavePointStatement => {
            "database transaction start".into()
        }
        _ => "database operation failed".into(),
    })
}

/// Everyone in the space changes a shared bot. The mode, and a private bot, belong to its
/// creator or a space owner.
pub(crate) fn assert_can_change_bot(
    row: &sqlx::postgres::PgRow,
    requested_mode: Option<&str>,
) -> PgStoreResult<()> {
    if row.try_get("may_manage")? {
        return Ok(());
    }
    let mode: String = row.try_get("mode")?;
    if requested_mode.is_some_and(|requested| requested != mode) {
        Err(PgStoreError::Forbidden(BOT_MODE_FORBIDDEN))
    } else if mode == "private" {
        Err(PgStoreError::Forbidden(BOT_SETTINGS_FORBIDDEN))
    } else {
        Ok(())
    }
}

fn not_found<T>() -> PgStoreResult<T> {
    Err(PgStoreError::NotFound)
}

/// Wire timestamp in the fixtures' format (mirrors `store::now_iso`).
pub fn iso_of(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// `bot_pg_<128-bit random hex>` ids for durable rows the twin
/// creates. OS-random (getrandom): per-process counters plus PID are
/// NOT unique across replicas or restarts (review C1), so durable
/// primary keys must never derive from them. Counter/time remain only
/// as a fallback if the OS RNG is unavailable.
pub(crate) fn unique_id(prefix: &str) -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_ok() {
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        return format!("{prefix}_pg_{hex}");
    }
    let n = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() % 1_000_000_000)
        .unwrap_or(0);
    format!("{prefix}_pg_{}_{nanos}_{n}", std::process::id())
}

fn new_id(prefix: &str) -> String {
    unique_id(prefix)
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

/// TS `rosterAvatarFile`: a picture color becomes its avatar
/// file URL; anything else stays as-is (shared by navigation
/// and ACC-26 bootstrap archived lists).
pub(crate) fn roster_avatar_file(space_id: &str, bot_id: &str, color: &str) -> String {
    if !color.starts_with("data:image/")
        || !rakazo_contracts::bots_avatar::is_bot_avatar_value(color)
    {
        return color.to_owned();
    }
    let version = sha256_hex32(color);
    rakazo_contracts::bots_avatar::bot_avatar_file_url(space_id, bot_id, &version)
        .unwrap_or_else(|| color.to_owned())
}

/// First 32 hex chars of the SHA-256 digest (TS `computerHomeKey` slice).
fn sha256_hex32(text: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(text.as_bytes());
    digest[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// TS `computerScopeKey` (computers.ts) for the two `setComputer` modes:
/// the Space's one team computer per owner, or one dedicated per bot.
pub fn computer_scope_key(
    mode: ComputerMode,
    space_id: &str,
    user_id: &str,
    bot_id: &str,
) -> String {
    match mode {
        ComputerMode::Team => format!("team:{space_id}:{user_id}"),
        ComputerMode::Dedicated => format!("bot:{bot_id}"),
    }
}

/// TS `computerHomeKey` for a team computer: a fixed-length digest of
/// space + owner, distinct per Space/user.
pub fn team_computer_home_key(space_id: &str, user_id: &str) -> String {
    format!("team-{}", sha256_hex32(&format!("{space_id}:{user_id}")))
}

/// TS `availableHomeKey` fallback: another computer already holds the
/// canonical team home key, so this one gets a randomised digest.
fn fallback_team_home_key(space_id: &str, user_id: &str) -> String {
    format!(
        "team-{}",
        sha256_hex32(&format!("{space_id}:{user_id}:{}", new_id("home")))
    )
}

/// TS `newComputerKind` for a freshly linked computer: the current
/// computer's kind wins on a switch (`setBotComputer` passes it
/// through); with no current computer the deployment host decides
/// (`this-mac` -> `desktop`), else the sandbox provider env, else
/// `docker` (the TS create-path default).
pub fn new_computer_kind(
    current_kind: Option<&str>,
    computer_host: Option<&str>,
    env_kind: Option<&str>,
) -> String {
    if let Some(kind) = current_kind.filter(|k| !k.is_empty()) {
        return kind.to_owned();
    }
    if computer_host == Some("this-mac") {
        return "desktop".to_owned();
    }
    env_kind
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .unwrap_or("docker")
        .to_owned()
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
macro_rules! bot_select {
    ($extra:literal) => {
        $crate::store_pg::bot_select!($extra, r#"b."instructionHistory"::text"#)
    };
    ($extra:literal, $history:literal) => {
        concat!(
    r#"SELECT b."id" AS id, b."spaceId" AS space_id, b."userId" AS owner_id,
  b."name" AS name, b."description" AS description, b."instructions" AS instructions,
  "#,
  $history,
  r#" AS instruction_history_text,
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
  b."disabledBuiltinTools" AS disabled_builtin_tools, "#,
            $extra,
            r#"t."id" AS thread_id, lm."blocks" AS latest_blocks, lm."id" AS latest_message_id,
  COALESCE(tr."unread", FALSE) AS read_unread, tr."snoozedUntil" AS read_snoozed_until
  FROM "bots" b
  LEFT JOIN "threads" t ON COALESCE(t."botId", t."memberBotId") = b.id
    AND "#,
    $crate::conversation_scope::bot_chat_sql!("$2"),
    r#"
  LEFT JOIN "thread_reads" tr ON tr."threadId" = t."id" AND tr."spaceId" = t."spaceId" AND tr."userId" = $2
  LEFT JOIN LATERAL (
    SELECT m."blocks", m."id", m."createdAt" FROM "messages" m WHERE m."threadId" = t."id"
    ORDER BY m."seq" DESC LIMIT 1
  ) lm ON TRUE"#
        )
    };
}
pub(crate) use bot_select;

pub const BOT_SELECT: &str = bot_select!("");

/// `bots.list` (+ get with the id clause): tenant wall on `spaceId`,
/// archived hidden unless $3, TS order pinned/position/createdAt/id.
pub fn list_bots_sql() -> String {
    format!(
        "{} WHERE b.\"spaceId\" = $1 AND ($3 OR b.\"archivedAt\" IS NULL) AND {} \
         ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC",
        bot_select!("", "NULL::text"),
        space_member_sql!("$1", "$2"),
    )
}

/// `spaces.list` bot read across the listed spaces (ORG-8):
/// non-archived bots of every listed space in roster order,
/// with the newest message time for `rosterUpdatedAt`. The
/// caller binds only membership-derived ids ($1) and its
/// own user id ($2); there is no per-space tenant wall.
pub fn list_space_bots_sql() -> String {
    format!(
        "{} WHERE b.\"spaceId\" = ANY($1) AND b.\"archivedAt\" IS NULL \
         ORDER BY b.\"pinned\" DESC, b.\"position\" ASC, b.\"createdAt\" ASC, b.\"id\" ASC",
        bot_select!("lm.\"createdAt\" AS latest_created_at,")
    )
}

/// `bots.get`: same select, one bot by id inside the actor's space.
pub fn get_bot_sql() -> String {
    format!(
        "{BOT_SELECT} WHERE b.\"spaceId\" = $1 AND b.\"id\" = $4 \
         AND ($3 OR b.\"archivedAt\" IS NULL) AND {}",
        space_member_sql!("$1", "$2"),
    )
}

/// Idempotent-create replay probe (`spawnKey` unique within a space).
pub const BOT_BY_SPAWN_KEY_SQL: &str =
    r#"SELECT "id" FROM "bots" WHERE "spaceId" = $1 AND "spawnKey" = $2"#;

/// Next free list position for a created bot.
pub const BOT_MAX_POSITION_SQL: &str =
    r#"SELECT COALESCE(MAX("position"), -1) FROM "bots" WHERE "spaceId" = $1"#;

pub(crate) const DEFAULT_BOT_COLOR: &str = "#2563eb";

/// Insert the bot's thread (threads."botId" references the bot).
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

macro_rules! space_owner_role_sql {
    () => {
        "EXISTS (SELECT 1 FROM regexp_split_to_table(sm.role, ',') AS assigned(value)
                 WHERE btrim(assigned.value) = 'owner')"
    };
}

pub(crate) use space_owner_role_sql;

macro_rules! bot_manager_sql {
    ($user:literal) => {
        concat!(
            "(b.\"userId\" = ",
            $user,
            " OR ",
            $crate::store_pg::space_owner_role_sql!(),
            ") AS may_manage"
        )
    };
}

pub(crate) use bot_manager_sql;

/// Row-lock one bot inside its space (update/remove transactions).
pub const LOCK_BOT_SQL: &str = concat!(
    r#"SELECT b."conversationMode" AS mode, "#,
    bot_manager_sql!("$3"),
    r#" FROM bots b JOIN space_members sm ON sm."spaceId" = b."spaceId"
       WHERE b.id = $1 AND b."spaceId" = $2 AND sm."userId" = $3 AND b."archivedAt" IS NULL
       FOR UPDATE OF b"#,
);

/// `bots.update` full-row write (every mutable column; the caller folds
/// the input onto the locked current row in Rust, mirroring the
/// in-memory record mutation). $6 carries `instructionHistory` as
/// JSONB text; $27 is `updatedAt`.
pub const UPDATE_BOT_SQL: &str = r#"UPDATE "bots" SET
  "name" = $3, "description" = $4, "instructions" = $5,
  "instructionHistory" = $6::jsonb, "color" = $7, "avatarSet" = $8,
  "notifyOnFinish" = $9, "pinned" = $10, "sectionId" = $11,
  "voiceId" = $12, "autoSpeak" = $13, "modelProvider" = $14,
  "modelId" = $15, "modelCredentialId" = $16, "thinkingLevel" = $17,
  "teamChatAmbientEnabled" = $18, "teamChatRules" = $19,
  "crossSpaceCommunication" = $20, "dailyCheckIns" = $21,
  "fleetManagement" = $22, "replyMode" = $23, "conversationMode" = $24,
  "disabledBuiltinTools" = $25, "memoryScope" = $26, "updatedAt" = $27
  WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#;

/// Section existence inside the actor's space (`bots.update` sectionId
/// rule, mirroring the in-memory `sections` map probe).
pub const BOT_SECTION_EXISTS_SQL: &str =
    r#"SELECT EXISTS(SELECT 1 FROM "bot_sections" WHERE "id" = $1 AND "spaceId" = $2)"#;

/// Owner's default avatar set (`followDefaultAvatarSet` resolution).
pub const USER_AVATAR_SET_SQL: &str =
    r#"SELECT "botAvatarSet" AS avatar_set FROM "user" WHERE "id" = $1"#;

/// `bots.reorder` current active order (pinned/position/createdAt/id,
/// the `bots.list` order).
pub const ACTIVE_BOT_ORDER_SQL: &str = r#"SELECT "id" FROM "bots"
  WHERE "spaceId" = $1 AND "archivedAt" IS NULL
  ORDER BY "pinned" DESC, "position" ASC, "createdAt" ASC, "id" ASC"#;

/// `bots.reorder` single position write.
pub const UPDATE_BOT_POSITION_SQL: &str =
    r#"UPDATE "bots" SET "position" = $2 WHERE "id" = $1 AND "spaceId" = $3"#;

/// `bots.remove` load (archived included, inside the actor's space).
pub const BOT_FOR_REMOVAL_SQL: &str = concat!(
    "SELECT b.name, ",
    bot_manager_sql!("$3"),
    r#" FROM bots b JOIN space_members sm ON sm."spaceId" = b."spaceId"
       WHERE b.id = $1 AND b."spaceId" = $2 AND sm."userId" = $3 FOR UPDATE OF b"#,
);

/// The removal access read without the row lock: the
/// destroy transaction locks the bot itself (ORG-22
/// D4), so a concurrent second removal loads fine and
/// answers alreadyRemoved there, while a sequential
/// repeat finds no bot here (404).
pub const BOT_FOR_REMOVAL_READ_SQL: &str = concat!(
    "SELECT b.name, ",
    bot_manager_sql!("$3"),
    r#" FROM bots b JOIN space_members sm ON sm."spaceId" = b."spaceId"
       WHERE b.id = $1 AND b."spaceId" = $2 AND sm."userId" = $3"#,
);

#[allow(dead_code)]
const GROUPS_LEFT_TOO_SMALL_SQL: &str = r#"SELECT g.id FROM chat_groups g
    WHERE g.id = ANY($1) AND g."spaceId" = $2
      AND (SELECT count(*) FROM chat_group_members m JOIN bots b ON b.id = m."botId"
           WHERE m."groupId" = g.id AND b."spaceId" = g."spaceId"
             AND b.id <> $3 AND b."archivedAt" IS NULL) < $4
    ORDER BY g.id"#;

/// Hard-delete cascade for `bots.remove` (the base schema carries no
/// FK cascades, so every row goes explicitly).
pub const DELETE_GROUP_MEMBERSHIPS_SQL: &str =
    r#"DELETE FROM "chat_group_members" WHERE "botId" = $1"#;
pub const DELETE_THREAD_MESSAGES_SQL: &str = r#"DELETE FROM "messages" WHERE "threadId" = $1"#;
pub const DELETE_THREAD_READS_SQL: &str = r#"DELETE FROM "thread_reads" WHERE "threadId" = $1"#;
pub const DELETE_THREAD_SQL: &str = r#"DELETE FROM "threads" WHERE "id" = $1"#;
pub const DELETE_GROUP_SQL: &str = r#"DELETE FROM "chat_groups" WHERE "id" = $1"#;
pub const DELETE_BOT_SQL: &str = r#"DELETE FROM "bots" WHERE "id" = $1 AND "spaceId" = $2"#;
pub const DELETE_GROUP_MEMBER_ROWS_SQL: &str =
    r#"DELETE FROM "chat_group_members" WHERE "groupId" = $1"#;


/// `bots.setComputer` switch lock (TS `lockBotForSettings`): the bot
/// row inside the actor's space, non-archived, held for the switch.
pub const BOT_FOR_SWITCH_SQL: &str = concat!(
    r#"SELECT b."userId" AS owner_id, b."computerId" AS computer_id,
         b."computerSwitching" AS computer_switching, b."conversationMode" AS mode, "#,
    bot_manager_sql!("$3"),
    r#" FROM bots b JOIN space_members sm ON sm."spaceId" = b."spaceId"
       WHERE b.id = $1 AND b."spaceId" = $2 AND sm."userId" = $3 AND b."archivedAt" IS NULL
       FOR UPDATE OF b"#,
);

/// Current computer row lock (TS `SELECT ... FROM computers FOR UPDATE`
/// in the claim transaction).
pub const CURRENT_COMPUTER_SQL: &str = r#"SELECT "id" AS id, "scope" AS scope,
  "kind" AS kind, "controlHolder" AS control_holder,
  "controlLeaseId" AS control_lease_id,
  "controlLeaseExpiresAt" AS control_lease_expires_at,
  "controlBotId" AS control_bot_id, "maintenanceId" AS maintenance_id
  FROM "computers" WHERE "id" = $1 FOR UPDATE"#;

/// Switch claim (TS `bot.updateMany`): refused while another switch
/// runs or the current computer is in maintenance. Zero rows is the
/// `CONFLICT` busy answer.
pub const CLAIM_BOT_COMPUTER_SWITCH_SQL: &str = r#"UPDATE "bots"
  SET "computerSwitching" = TRUE
  WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL
    AND "computerSwitching" = FALSE
    AND NOT EXISTS (
      SELECT 1 FROM "computers" c
      WHERE c."id" = "bots"."computerId" AND c."maintenanceId" IS NOT NULL
    )"#;

/// Active computer-using run probe (TS `ACTIVE_RUN_STATUSES` +
/// `computerUsingRuns`: non-helper triggers always count; a helper
/// counts only while its computer lease is live). $2 statuses, $3 now.
pub const ACTIVE_COMPUTER_RUN_SQL: &str = r#"SELECT EXISTS(
  SELECT 1 FROM "runs" r
  WHERE r."botId" = $1 AND r."status" = ANY($2::text[])
    AND (r."trigger" <> 'helper'
      OR (r."computerUseStartedAt" IS NOT NULL
        AND r."leaseExpiresAt" IS NOT NULL AND r."leaseExpiresAt" > $3))
) AS active"#;

/// Space owner the team computer is kept for (TS
/// `teamComputerUserId`: role containing `owner`, oldest first).
pub const TEAM_COMPUTER_OWNER_SQL: &str = concat!(
    r#"SELECT sm."userId" FROM space_members sm WHERE sm."spaceId" = $1 AND "#,
    space_owner_role_sql!(),
    r#" ORDER BY sm."createdAt" ASC, sm.id ASC LIMIT 1"#,
);

/// Deployment host for `new_computer_kind` when no computer is linked.
pub const DEPLOYMENT_COMPUTER_HOST_SQL: &str =
    r#"SELECT "computerHost" AS computer_host FROM "deployment_settings" WHERE "id" = 'default'"#;

/// Existing computer by scope key (the upsert's reuse probe).
pub const COMPUTER_BY_SCOPE_KEY_SQL: &str =
    r#"SELECT "id" AS id FROM "computers" WHERE "scopeKey" = $1"#;

/// Scope key holding a home key (the `availableHomeKey` probe).
pub const COMPUTER_HOME_HOLDER_SQL: &str =
    r#"SELECT "scopeKey" AS scope_key FROM "computers" WHERE "homeKey" = $1"#;

/// Insert one computer row unless its scope/home key is taken (the
/// upsert's create half; the caller re-reads by scope key on a miss).
pub const INSERT_COMPUTER_SQL: &str = r#"INSERT INTO "computers"
  ("id", "spaceId", "userId", "scope", "scopeKey", "homeKey", "kind",
   "createdAt", "updatedAt")
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $8)
  ON CONFLICT DO NOTHING RETURNING "id""#;

/// Link the ensured computer and clear the switch claim (+ touch).
pub const LINK_BOT_COMPUTER_SQL: &str = r#"UPDATE "bots"
  SET "computerId" = $3, "computerSwitching" = FALSE, "updatedAt" = $4
  WHERE "id" = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#;

/// TS `destroyBot` tombstone (`bot_deletions` row, `id` is the bot id).
pub const INSERT_BOT_DELETION_SQL: &str = r#"INSERT INTO "bot_deletions"
  ("id", "spaceId", "name", "deletedByUserId", "memoriesPreserved", "deletedAt")
  VALUES ($1, $2, $3, $4, $5, $6)
  ON CONFLICT ("id") DO NOTHING"#;

/// `spaces.list` memberships joined to their spaces (TS order:
/// membership `createdAt` asc).
pub const SPACE_MEMBERSHIPS_SQL: &str = r#"SELECT sm."spaceId" AS space_id,
  sm."role" AS role, s."name" AS name, s."isDefault" AS is_default
  FROM "space_members" sm
  JOIN "spaces" s ON s."id" = sm."spaceId"
  WHERE sm."userId" = $1
  ORDER BY sm."createdAt" ASC, sm."spaceId" ASC"#;

/// One membership + space row (`spaces.get` tenant wall).
pub const SPACE_FOR_MEMBER_SQL: &str = r#"SELECT sm."spaceId" AS space_id,
  sm."role" AS role, s."name" AS name, s."isDefault" AS is_default
  FROM "space_members" sm
  JOIN "spaces" s ON s."id" = sm."spaceId"
  WHERE sm."spaceId" = $1 AND sm."userId" = $2"#;

/// Member count of one space (`Space.shared` is count > 1).
pub const SPACE_MEMBER_COUNT_SQL: &str =
    r#"SELECT COUNT(*) AS member_count FROM "space_members" WHERE "spaceId" = $1"#;

/// Group rows of one space with thread, preview blocks and the
/// actor's read state (the `BOT_SELECT` derivations for groups).
pub const SPACE_GROUPS_SQL: &str = concat!(
    r#"SELECT g."id" AS id, g."name" AS name,
  g."pinned" AS pinned, g."sectionId" AS section_id,
  g."createdAt" AS created_at, g."updatedAt" AS updated_at,
  g."spaceId" AS space_id, t."id" AS thread_id, lm."blocks" AS latest_blocks,
  lm."id" AS latest_message_id,
  COALESCE((
    SELECT jsonb_agg(jsonb_build_object(
      'botId', b.id, 'name', b.name, 'color', b.color, 'avatarSet', b."avatarSet", 'status', 'idle'
    ) ORDER BY m."createdAt", m."botId")
    FROM "chat_group_members" m JOIN "bots" b
      ON b."id" = m."botId" AND b."spaceId" = g."spaceId" AND b."archivedAt" IS NULL
    WHERE m."groupId" = g.id
  ), '[]'::jsonb) AS members,
  COALESCE(tr."unread", FALSE) AS read_unread, tr."snoozedUntil" AS read_snoozed_until
  FROM "chat_groups" g
  JOIN "threads" t ON "#,
    group_chat_sql!(),
    r#"
  LEFT JOIN "thread_reads" tr ON tr."threadId" = t."id" AND tr."spaceId" = t."spaceId" AND tr."userId" = $2
  LEFT JOIN LATERAL (
    SELECT m."blocks", m."id" FROM "messages" m WHERE m."threadId" = t."id"
    ORDER BY m."seq" DESC LIMIT 1
  ) lm ON TRUE
  WHERE g."spaceId" = $1 AND ($3::text IS NULL OR g.id = $3) AND "#,
    space_member_sql!("$1", "$2"),
    r#"
  ORDER BY g."id" ASC"#
);

/// Bot sections of one space (position order).
pub const SPACE_SECTIONS_SQL: &str = r#"SELECT "id" AS id, "name" AS name,
  "position" AS position, "createdAt" AS created_at, "updatedAt" AS updated_at
  FROM "bot_sections" WHERE "spaceId" = $1
  ORDER BY "position" ASC, "createdAt" ASC, "id" ASC"#;

const PUBLIC_SEND_THREAD_SCOPE_SQL: &str = concat!(
    r#"SELECT t.id FROM threads t JOIN bots b ON t."botId" = b.id
       WHERE b.id = $1 AND b."archivedAt" IS NULL AND b."conversationMode" = 'shared' AND "#,
    bot_chat_sql!("$3"),
    " AND t.\"spaceId\" = $2 AND ",
    space_member_sql!("$2", "$3"),
);

/// Message rows with author email resolved. $5..$7 are the page window
/// bounds built by the caller (before/around), kept in one select shape.
pub const MESSAGE_SELECT: &str = r#"SELECT m."id" AS id, m."threadId" AS thread_id, t."spaceId" AS space_id,
  m."seq" AS seq, m."role" AS role, m."blocks"::text AS blocks_text,
  m."botId" AS bot_id, m."authorUserId" AS author_id,
  COALESCE(u."email", m."authorUserId") AS author_name,
  m."replyToMessageId" AS reply_to_message_id, m."replyQuote" AS reply_quote,
  m."replyQuotes"::text AS reply_quotes_text, m."runId" AS run_id,
  m."createdAt" AS created_at
  FROM "messages" m
  JOIN "threads" t ON t."id" = m."threadId"
  LEFT JOIN "user" u ON u."id" = m."authorUserId""#;

/// `threads.messages` before-page: newest first, one extra row so the
/// caller can compute `olderCursor` exactly like the in-memory page.
pub fn thread_messages_before_sql() -> String {
    format!(
        "{MESSAGE_SELECT} WHERE m.\"threadId\" = $1 AND ($2::integer IS NULL OR m.\"seq\" < $2)
         AND {} ORDER BY m.\"seq\" DESC LIMIT $3",
        conversation_visible_sql!("$4", "$5", "TRUE"),
    )
}

/// `threads.messages` around-page window (ascending). Params: $1
/// threadId, $2 minSeq, $3 maxSeq, $4 limit.
pub fn thread_messages_around_sql() -> String {
    format!(
        "{MESSAGE_SELECT} WHERE m.\"threadId\" = $1 AND m.\"seq\" >= $2 AND m.\"seq\" <= $3
         AND {} ORDER BY m.\"seq\" ASC LIMIT $4",
        conversation_visible_sql!("$5", "$6", "TRUE"),
    )
}
/// Around lookup: seq for a message id inside the thread.
const MESSAGE_SEQ_BY_ID_SQL: &str = concat!(
    r#"SELECT m.seq FROM messages m JOIN threads t ON t.id = m."threadId"
       WHERE m.id = $1 AND t.id = $2 AND "#,
    conversation_visible_sql!("$3", "$4", "$5"),
);

/// Latest seq in a thread (-1 when empty: TS seqs are zero-based),
/// for markRead caps.
pub const LATEST_SEQ_SQL: &str =
    r#"SELECT COALESCE(MAX("seq"), -1) FROM "messages" WHERE "threadId" = $1"#;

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

/// Seq allocation step 1 (TS `nextMessageSeq` counter): read the
/// counter and the current max seq under the thread lock. TS seqs are
/// zero-based (counter starts at 0, message seq is counter-1 after
/// increment). The max-seq guard keeps threads written by the older
/// one-based Rust allocator from ever reissuing a seq.
pub const SEQ_COUNTER_SQL: &str = r#"SELECT "nextMessageSeq" AS counter,
  (SELECT COALESCE(MAX("seq"), -1) FROM "messages" WHERE "threadId" = $1) AS max_seq
  FROM "threads" WHERE "id" = $1"#;

/// Seq allocation step 2: store counter = allocated seq + 1 and
/// return the allocated (zero-based) seq.
pub const ALLOC_SEQ_SQL: &str =
    r#"UPDATE "threads" SET "nextMessageSeq" = $2 WHERE "id" = $1 RETURNING "nextMessageSeq" - 1 AS seq"#;

/// Append one user message. $5 carries blocks as JSONB text; reply
/// quotes ride the TS column as NULL (the in-memory detailed send also
/// drops `replyQuotes` — see `send_message_detailed`).
pub const INSERT_MESSAGE_SQL: &str = r#"INSERT INTO "messages"
  ("id", "threadId", "seq", "role", "blocks", "botId", "authorUserId",
   "replyToMessageId", "replyQuote", "replyQuotes", "runId", "clientNonce",
   "searchTokens", "createdAt")
  VALUES ($1, $2, $3, $4, $5::jsonb, $6, $7, $8, $9, $10::jsonb, $11, $12,
   $13, $14)"#;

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

/// Session-resolver membership probes (PG twin of
/// `InMemoryStore::space_membership`): no space row reads as `None`.
pub const SPACE_EXISTS_SQL: &str = r#"SELECT EXISTS(SELECT 1 FROM "spaces" WHERE "id" = $1)"#;
pub const SPACE_MEMBER_EXISTS_SQL: &str = r#"SELECT EXISTS(
  SELECT 1 FROM "space_members" WHERE "spaceId" = $1 AND "userId" = $2)"#;

// ---------------------------------------------------------------------------
// PgStore
// ---------------------------------------------------------------------------

pub(crate) struct PublicDispatch<'a> {
    pub key_id: Option<&'a str>,
    pub follow_task_id: Option<&'a str>,
    pub model: (&'a str, &'a str),
}

enum SendFailure {
    Store(PgStoreError),
    Denied(PublicFailure),
}

impl From<PgStoreError> for SendFailure {
    fn from(error: PgStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<sqlx::Error> for SendFailure {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error.into())
    }
}

// A grant or pause change waits for an admitted public send to commit.
async fn lock_public_send_scope(conn: &mut PgConnection, actor: &Actor) -> Result<(), SendFailure> {
    let paused = lock_membership(conn, actor).await?;
    match paused {
        Some(false) => Ok(()),
        Some(true) => Err(SendFailure::Denied(PublicFailure::space_paused())),
        None => Err(SendFailure::Denied(PublicFailure::task_not_found())),
    }
}

pub(crate) fn public_storage_failure(
    operation: &'static str,
    class: &'static str,
) -> PublicFailure {
    tracing::warn!(operation, class, "public task storage failure");
    PublicFailure::storage_unavailable()
}

struct SentMessage {
    receipt: ThreadSendOutput,
    message: Option<ThreadMessage>,
    task: Option<TaskSnapshot>,
}

impl SentMessage {
    fn replay(receipt: ThreadSendOutput) -> Self {
        Self {
            receipt,
            message: None,
            task: None,
        }
    }
}

fn configured_send_keyring(
    key: Option<OsString>,
    masters: Option<OsString>,
) -> Result<Option<Arc<ContentKeyRing>>, ()> {
    let Some(key) = key else {
        return Ok(None);
    };
    let key = key.into_string().map_err(|_| ())?;
    if key.trim().is_empty() {
        return Ok(None);
    }
    let masters = masters
        .map(OsString::into_string)
        .transpose()
        .map_err(|_| ())?;
    let keys = master_keys_from_env(&|name| match name {
        "ENCRYPTION_KEY" => Some(key.clone()),
        "ENCRYPTION_MASTER_KEYS" => masters.clone(),
        _ => None,
    })
    .map_err(|_| ())?;
    Ok(Some(Arc::new(ContentKeyRing::new(keys))))
}

/// Postgres-backed twin over the base-schema tables, mirroring the
/// `InMemoryStore` hot-path method shapes (async, `PgStoreResult`).
#[derive(Clone)]
pub struct PgStore {
    pool: PgPool,
    runs_schema: Arc<OnceCell<()>>,
    /// The deployment's content key ring. Only an absent key enables plaintext sends.
    content_ring: Option<Arc<ContentKeyRing>>,
    bad_encryption_config: bool,
    /// The computer supervisor bot teardown runs through
    /// (ORG-22); env-selected like the app mount's.
    supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
}

impl PgStore {
    pub fn new(pool: PgPool) -> Self {
        let configured = configured_send_keyring(
            std::env::var_os("ENCRYPTION_KEY"),
            std::env::var_os("ENCRYPTION_MASTER_KEYS"),
        );
        Self {
            pool,
            runs_schema: Arc::default(),
            bad_encryption_config: configured.is_err(),
            content_ring: configured.ok().flatten(),
            supervisor: match crate::rpc_computer2::HttpComputerSupervisor::from_env() {
                Some(supervisor) => Arc::new(supervisor),
                None => Arc::new(crate::rpc_computer2::FakeSupervisor::new()),
            },
        }
    }

    /// Replace the computer supervisor (ORG-22 teardown;
    /// tests pass the fake that records its calls).
    pub fn with_supervisor(
        mut self,
        supervisor: Arc<dyn crate::rpc_computer2::ComputerSupervisor>,
    ) -> Self {
        self.supervisor = supervisor;
        self
    }

    /// The supervisor bot teardown runs through.
    pub fn supervisor(&self) -> &Arc<dyn crate::rpc_computer2::ComputerSupervisor> {
        &self.supervisor
    }

    // OPS-2 S2: the Rust tables ship in migration 0010 and the
    // PostgreSQL start refuses an outdated database (M6), so these
    // are no-ops kept as call-site seams. The runtime creators in
    // rakazo-db stay for tests and memory mode.
    pub(crate) async fn ensure_runs_schema(&self) -> PgStoreResult<()> {
        Ok(())
    }

    pub(crate) async fn ensure_queue_schema(&self) -> PgStoreResult<()> {
        Ok(())
    }

    pub(crate) async fn read_public_task(
        &self,
        user_id: &str,
        task_id: &str,
        key_id: Option<&str>,
    ) -> Result<TaskSnapshot, PublicFailure> {
        let read = tokio::time::timeout(rakazo_db::error::CHECKOUT_TIMEOUT, async {
            self.ensure_runs_schema().await?;
            // S5: the read joins rakazo_runs, which carries tenant
            // RLS from 0010; a public-task read is cross-space server
            // work, so it runs in a system transaction.
            let mut tx = rakazo_db::system_tx::begin(
                &self.pool,
                "read a public task snapshot",
                rakazo_db::system_tx::Isolation::ReadCommitted,
            )
            .await
            .map_err(db_err)?;
            let read = read_public_task(&mut *tx, task_id, user_id, key_id)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(read)
        })
        .await
        .map_err(|_| public_storage_failure("read", "timeout"))?
        .map_err(|_: PgStoreError| public_storage_failure("read", "database"))?;
        PublicFailure::scoped_task(read)
    }

    pub(crate) async fn poll_public_task(
        &self,
        task_id: &str,
        viewers: &[TaskViewer<'_>],
        version: Option<&serde_json::Value>,
    ) -> Result<TaskPoll, PublicFailure> {
        tokio::time::timeout(rakazo_db::error::CHECKOUT_TIMEOUT, async {
            self.ensure_runs_schema().await?;
            // S5: same system-transaction read as read_public_task.
            let mut tx = rakazo_db::system_tx::begin(
                &self.pool,
                "poll a public task snapshot",
                rakazo_db::system_tx::Isolation::ReadCommitted,
            )
            .await
            .map_err(db_err)?;
            let poll = poll_public_task(&mut *tx, task_id, viewers, version)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            Ok(poll)
        })
        .await
        .map_err(|_| public_storage_failure("poll", "timeout"))?
        .map_err(|_: PgStoreError| public_storage_failure("poll", "database"))
    }

    pub(crate) async fn list_public_bots(&self, user_id: &str) -> PgStoreResult<Vec<SeedBot>> {
        let rows = sqlx::query(
            r#"SELECT b.id, b.name, s.id AS space_id, s.name AS space_name,
                      s."pausedAt" IS NOT NULL AS paused
               FROM space_members m
               JOIN spaces s ON s.id = m."spaceId"
               JOIN bots b ON b."spaceId" = s.id
               WHERE m."userId" = $1 AND s."deletingAt" IS NULL AND b."archivedAt" IS NULL
                 AND b."conversationMode" = 'shared'
               ORDER BY s."isDefault" DESC, m."createdAt", s.id,
                        b.pinned DESC, b.position, b."createdAt", b.id"#,
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        rows.into_iter()
            .map(|row| {
                Ok(SeedBot {
                    id: row.try_get("id")?,
                    name: row.try_get("name")?,
                    space_id: row.try_get("space_id")?,
                    space_name: row.try_get("space_name")?,
                    space_paused: row.try_get("paused")?,
                    owner_user_id: user_id.to_owned(),
                })
            })
            .collect()
    }

    /// Override the content key ring (tests inject a fixed master key).
    pub fn with_content_ring(
        mut self,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        self.content_ring = ring;
        self.bad_encryption_config = false;
        self
    }

    /// Load (and cache) every space-key row for one space.
    async fn load_space_keys(&self, space_id: &str) -> PgStoreResult<i64> {
        let Some(ring) = &self.content_ring else {
            return Ok(0);
        };
        let rows = sqlx::query(
            r#"SELECT "id", "version", "masterKeyId", "wrappedKey"
               FROM "space_keys" WHERE "spaceId" = $1 ORDER BY "version" ASC"#,
        )
        .bind(space_id)
        .fetch_all(&self.pool)
        .await?;
        let mut max_version: i64 = 0;
        for row in &rows {
            let id: String = row.try_get("id").map_err(db_err)?;
            let version: i32 = row.try_get("version").map_err(db_err)?;
            max_version = max_version.max(i64::from(version));
            let master_key_id: String = row.try_get("masterKeyId").map_err(db_err)?;
            let wrapped_key: String = row.try_get("wrappedKey").map_err(db_err)?;
            ring.register_record(&id, space_id, i64::from(version), &master_key_id, &wrapped_key)
                .map_err(PgStoreError::Db)?;
        }
        Ok(max_version)
    }

    /// Current space key for writes, minting+persisting the first key when
    /// the space has none (TS `ContentKeyRing.current`).
    pub(crate) async fn ensure_current_key(
        &self,
        space_id: &str,
    ) -> PgStoreResult<Option<rakazo_auth::content_crypto::DataKey>> {
        if self.bad_encryption_config {
            return Err(PgStoreError::Db("Message encryption is unavailable".into()));
        }
        let Some(ring) = &self.content_ring else {
            return Ok(None);
        };
        if let Some(key) = ring.current_for_space(space_id) {
            return Ok(Some(key));
        }
        let max_version = self.load_space_keys(space_id).await?;
        if let Some(key) = ring.current_for_space(space_id) {
            return Ok(Some(key));
        }
        let version = max_version + 1;
        let id = new_id("key");
        let (key, master_key_id, wrapped) = ring.mint_space_key(&id, space_id, version);
        let inserted = sqlx::query(
            r#"INSERT INTO "space_keys" ("id", "spaceId", "version", "masterKeyId", "wrappedKey")
               VALUES ($1, $2, $3, $4, $5) ON CONFLICT DO NOTHING"#,
        )
        .bind(&id)
        .bind(space_id)
        .bind(version as i32)
        .bind(&master_key_id)
        .bind(&wrapped)
        .execute(&self.pool)
        .await?;
        if inserted.rows_affected() == 0 {
            // Lost a concurrent mint race: load the winner's rows.
            self.load_space_keys(space_id).await?;
        }
        Ok(Some(ring.current_for_space(space_id).unwrap_or(key)))
    }

    /// Open one sealed JSON column text; plaintext passes through. Bad key
    /// or authentication fails the read (never substituted empty content).
    pub(crate) async fn open_json_column(
        &self,
        space_id: &str,
        table: &str,
        column: &str,
        row_id: &str,
        owner: &str,
        text: &str,
    ) -> PgStoreResult<String> {
        let value = serde_json::from_str(text)
            .map_err(|_| PgStoreError::Db("stored content is not valid JSON".into()))?;
        let location = rakazo_auth::content_crypto::ContentLocation {
            table: table.to_owned(),
            column: column.to_owned(),
            row_id: row_id.to_owned(),
            owner: owner.to_owned(),
        };
        let opened = self.open_json_value(
            rakazo_db::content_read::ContentSource::Pool(&self.pool),
            space_id,
            &location,
            value,
        )
        .await
        .map_err(|error| PgStoreError::Db(error.to_string()))?;
        serde_json::to_string(&opened)
            .map_err(|_| PgStoreError::Db("stored content could not be encoded".into()))
    }

    pub(crate) async fn open_json_value(
        &self,
        source: rakazo_db::content_read::ContentSource<'_>,
        space_id: &str,
        location: &rakazo_auth::content_crypto::ContentLocation,
        value: serde_json::Value,
    ) -> Result<serde_json::Value, rakazo_db::content_read::ContentReadError> {
        rakazo_db::content_read::open_json(
            source, self.content_ring.as_deref(), space_id, location, value,
        )
        .await
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    async fn preview_from_row(
        &self,
        row: &sqlx::postgres::PgRow,
        source: rakazo_db::content_read::ContentSource<'_>,
    ) -> PgStoreResult<String> {
        let Some(blocks) = row.try_get::<Option<serde_json::Value>, _>("latest_blocks")? else {
            return Ok(String::new());
        };
        let location = rakazo_auth::content_crypto::ContentLocation {
            table: "messages".into(),
            column: "blocks".into(),
            row_id: row.try_get("latest_message_id")?,
            owner: row.try_get("thread_id")?,
        };
        let space_id: &str = row.try_get("space_id")?;
        use rakazo_db::content_read::ContentReadError;

        let unreadable = || {
            tracing::warn!(message_id = %location.row_id, "stored message preview is unreadable");
            Ok(String::new())
        };
        let blocks = match self
            .open_json_value(source, space_id, &location, blocks)
            .await
        {
            Ok(value) => value,
            Err(ContentReadError::Unreadable) => return unreadable(),
            Err(ContentReadError::MissingKeyRing) => {
                tracing::warn!(message_id = %location.row_id, "message preview key is unavailable");
                return Ok(String::new());
            }
            Err(error @ ContentReadError::Storage) => {
                return Err(PgStoreError::Db(error.to_string()));
            }
        };
        let Ok(blocks) = serde_json::from_value::<Vec<MessageBlock>>(blocks) else {
            return unreadable();
        };
        Ok(blocks
            .into_iter()
            .find_map(|block| match block {
                MessageBlock::Text { text, .. } => Some(text),
                _ => None,
            })
            .unwrap_or_default())
    }

    pub(crate) fn bot_row_has_chat(row: &sqlx::postgres::PgRow) -> PgStoreResult<bool> {
        let has_chat = row
            .try_get::<Option<&str>, _>("thread_id")?
            .is_some_and(|id| !id.is_empty());
        if !has_chat {
            tracing::warn!(
                bot_id = row.try_get::<&str, _>("id")?,
                "omitting bot without a chat"
            );
        }
        Ok(has_chat)
    }

    /// Decode one bot row selected by [`BOT_SELECT`].
    async fn row_to_bot(&self, row: &sqlx::postgres::PgRow) -> PgStoreResult<Bot> {
        self.row_to_bot_with_source(
            row,
            rakazo_db::content_read::ContentSource::Pool(&self.pool),
        )
        .await
    }

    pub(crate) async fn row_to_bot_with_source(
        &self,
        row: &sqlx::postgres::PgRow,
        source: rakazo_db::content_read::ContentSource<'_>,
    ) -> PgStoreResult<Bot> {
        let get_str = |name: &str| row.try_get::<String, _>(name).map_err(db_err);
        let get_opt = |name: &str| row.try_get::<Option<String>, _>(name).map_err(db_err);
        let get_ts = |name: &str| optional_utc_timestamp(row, name).map_err(db_err);
        let history_text: Option<String> = row.try_get("instruction_history_text")?;
        let instruction_history = match history_text.as_deref().map(str::trim) {
            None | Some("[]") => None,
            Some(text) => serde_json::from_str(text)
                .map_err(|_| PgStoreError::Db("stored instruction history is invalid".into()))?,
        };
        let avatar_text: String = row.try_get("avatar_set").map_err(db_err)?;
        let tools: Vec<String> = row.try_get("disabled_builtin_tools").map_err(db_err)?;
        let preview = self.preview_from_row(row, source).await?;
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

    async fn row_to_message(&self, row: &sqlx::postgres::PgRow) -> PgStoreResult<ThreadMessage> {
        let blocks_text: String = row.try_get("blocks_text").map_err(db_err)?;
        let message_id: String = row.try_get("id").map_err(db_err)?;
        let thread_id: String = row.try_get("thread_id").map_err(db_err)?;
        let space_id: String = row.try_get("space_id").map_err(db_err)?;
        let blocks_text = self
            .open_json_column(&space_id, "messages", "blocks", &message_id, &thread_id, &blocks_text)
            .await?;
        let blocks: Vec<MessageBlock> = serde_json::from_str(&blocks_text)
            .map_err(|_| PgStoreError::Db("stored message blocks are invalid".into()))?;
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
        let quotes_text = match &quotes_text {
            Some(t) if t.trim() != "null" => Some(
                self.open_json_column(
                    &space_id,
                    "messages",
                    "replyQuotes",
                    &message_id,
                    &thread_id,
                    t,
                )
                .await?,
            ),
            other => other.clone(),
        };
        let reply_quotes = match quotes_text {
            Some(t) if t.trim() != "null" => Some(
                serde_json::from_str(&t)
                    .map_err(|_| PgStoreError::Db("stored reply quotes are invalid".into()))?,
            ),
            _ => None,
        };
        let created = optional_utc_timestamp(row, "created_at").map_err(db_err)?;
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

    /// History search over decoded message text in the actor's space
    /// (bounded latest-1000 scan; indexed token matching is the memory
    /// twin's path — same word-prefix semantics on opened text).
    pub async fn search_thread_messages(
        &self,
        actor: &Actor,
        query: &str,
    ) -> PgStoreResult<Vec<rakazo_contracts::threads_search::SearchHit>> {
        use rakazo_contracts::threads_search::{SearchHit, SearchHitKind};
        let terms = rakazo_auth::content_rows::search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(concat!(
            r#"SELECT m."id" AS id, m."threadId" AS thread_id, m."seq" AS seq,
                      m."blocks"::text AS blocks_text, b.id AS bot_id,
                      b."name" AS bot_name, t."groupId" AS group_id,
                      g."name" AS group_name
               FROM "messages" m
               JOIN "threads" t ON t."id" = m."threadId"
               LEFT JOIN "bots" b ON b.id = COALESCE(t."botId", t."memberBotId")
               LEFT JOIN "chat_groups" g ON g."id" = t."groupId"
               WHERE "#,
            conversation_visible_sql!("$1", "$2", "FALSE"),
            r#"
                 AND NOT (m.blocks @> '[{"kind": "delivery"}]'::jsonb)
               ORDER BY m."createdAt" DESC, m."seq" DESC
               LIMIT 1000"#,
        ))
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        let mut hits = Vec::new();
        for row in &rows {
            let message_id: String = row.try_get("id").map_err(db_err)?;
            let thread_id: String = row.try_get("thread_id").map_err(db_err)?;
            let blocks_text: String = row.try_get("blocks_text").map_err(db_err)?;
            let opened = self
                .open_json_column(
                    actor.space_id.as_str(),
                    "messages",
                    "blocks",
                    &message_id,
                    &thread_id,
                    &blocks_text,
                )
                .await?;
            let Ok(blocks) = serde_json::from_str::<serde_json::Value>(&opened) else {
                continue;
            };
            if blocks.as_array().is_some_and(|blocks| {
                blocks
                    .iter()
                    .any(|block| block["kind"].as_str() == Some("delivery"))
            }) {
                continue;
            }
            let text = rakazo_auth::content_rows::history_search_text(&blocks);
            if !rakazo_auth::content_rows::message_matches_search(&text, &terms) {
                continue;
            }
            let bot_id: Option<String> = row.try_get("bot_id").map_err(db_err)?;
            let bot_name: Option<String> = row.try_get("bot_name").map_err(db_err)?;
            let group_id: Option<String> = row.try_get("group_id").map_err(db_err)?;
            let group_name: Option<String> = row.try_get("group_name").map_err(db_err)?;
            let title = bot_name
                .clone()
                .or_else(|| group_name.clone())
                .unwrap_or_default();
            hits.push(SearchHit {
                kind: SearchHitKind::Message,
                bot_id,
                bot_name,
                group_id,
                group_name,
                title,
                snippet: rakazo_auth::content_rows::search_snippet(&text, &terms),
                message_id: Some(message_id),
                seq: Some(i64::from(row.try_get::<i32, _>("seq").map_err(db_err)?)),
                artifact_id: None,
                routine_id: None,
                url: None,
            });
        }
        Ok(hits)
    }

    /// `bots.list`: non-archived bots of the actor's space, TS order.
    pub async fn list_bots(&self, actor: &Actor) -> PgStoreResult<Vec<Bot>> {
        let mut tx = self.pool.begin().await?;
        crate::auth_home_pg::set_workspace_tenant(
            &mut tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?;
        ensure_member_threads(
            &mut *tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            None,
            false,
        )
        .await?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(list_bots_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(false)
            .fetch_all(&mut *tx)
            .await?;
        let mut bots = Vec::with_capacity(rows.len());
        for row in &rows {
            if Self::bot_row_has_chat(row)? {
                bots.push(
                    self.row_to_bot_with_source(
                        row,
                        rakazo_db::content_read::ContentSource::Transaction(&mut tx),
                    )
                    .await?,
                );
            }
        }
        tx.commit().await?;
        Ok(bots)
    }

    /// `bots.get`: one non-archived bot in the actor's space.
    pub async fn get_bot(&self, actor: &Actor, bot_id: &str) -> PgStoreResult<Bot> {
        let mut tx = self.pool.begin().await?;
        crate::auth_home_pg::set_workspace_tenant(
            &mut tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?;
        ensure_member_threads(
            &mut *tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
            Some(bot_id),
            false,
        )
        .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(get_bot_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(false)
            .bind(bot_id)
            .fetch_optional(&mut *tx)
            .await?;
        tx.commit().await?;
        match row.as_ref() {
            Some(row) => self.row_to_bot(row).await,
            None => not_found(),
        }
    }

    /// `bots.create`: same validation and spawn-key idempotency as the
    /// in-memory store; inserts the thread + bot rows in one transaction.
    pub async fn create_bot(&self, actor: &Actor, input: &CreateBotInput) -> PgStoreResult<Bot> {
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none() {
            return not_found();
        }
        crate::auth_home_pg::set_workspace_tenant(
            &mut tx,
            actor.space_id.as_str(),
            actor.user_id.as_str(),
        )
        .await?;
        let id = self
            .create_bot_on(&mut tx, actor, input, BotNameSource::Request)
            .await?;
        let row = sqlx::query(sqlx::AssertSqlSafe(get_bot_sql()))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .bind(true)
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
        let bot = self
            .row_to_bot_with_source(
                &row,
                rakazo_db::content_read::ContentSource::Transaction(&mut tx),
            )
            .await?;
        tx.commit().await?;
        Ok(bot)
    }

    /// Insert inside a transaction that already holds the actor's membership.
    pub(crate) async fn create_bot_on(
        &self,
        conn: &mut sqlx::PgConnection,
        actor: &Actor,
        input: &CreateBotInput,
        name_source: BotNameSource,
    ) -> PgStoreResult<String> {
        check_len("name", &input.name, name_source.min_len(), 80)?;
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
        if let Some(key) = &spawn_key {
            let existing = sqlx::query(BOT_BY_SPAWN_KEY_SQL)
                .bind(space_id)
                .bind(key)
                .fetch_optional(&mut *conn)
                .await?;
            if let Some(row) = existing {
                let existing_id: String = row.try_get("id").map_err(db_err)?;
                ensure_member_threads(
                    &mut *conn,
                    space_id,
                    actor.user_id.as_str(),
                    Some(&existing_id),
                    true,
                )
                .await?;
                return Ok(existing_id);
            }
        }
        let bot_id = input.id.clone().unwrap_or_else(|| new_id("bot"));
        let thread_id = new_id("thread");
        let now = Utc::now();
        let max_pos: i32 = sqlx::query(BOT_MAX_POSITION_SQL)
            .bind(space_id)
            .fetch_one(&mut *conn)
            .await?
            .try_get(0)
            .map_err(db_err)?;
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
            .bind(input.color.as_deref().unwrap_or(DEFAULT_BOT_COLOR))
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
            .execute(&mut *conn)
            .await
            .map_err(|e| match e {
                sqlx::Error::Database(ref db) if db.code().as_deref() == Some("23505") => {
                    PgStoreError::Conflict("Bot id already exists".into())
                }
                other => db_err(other),
            })?;
        sqlx::query(INSERT_THREAD_SQL)
            .bind(&thread_id)
            .bind(space_id)
            .bind(&bot_id)
            .bind(actor.user_id.as_str())
            .bind(now)
            .execute(&mut *conn)
            .await?;
        ensure_member_threads(
            &mut *conn,
            space_id,
            actor.user_id.as_str(),
            Some(&bot_id),
            false,
        )
        .await?;
        Ok(bot_id)
    }

    /// `bots.update`: mirrors `InMemoryStore::update_bot` exactly —
    /// model-pair validation and length/color checks first, section
    /// must exist in the space, bot must be active in the space, then
    /// the three optimistic-lock conflicts in memory order
    /// (instructions, disabled tools, color), then the field fold with
    /// an instruction-history append when instructions change. The
    /// row is locked for the read+write so the conflicts cannot race.
    pub async fn update_bot(&self, actor: &Actor, input: &UpdateBotInput) -> PgStoreResult<Bot> {
        validate_update_model_pair(input).map_err(|_| {
            PgStoreError::BadRequest("model provider and id must be set together".into())
        })?;
        if let Some(name) = &input.name {
            check_len("name", name, 1, 80)?;
        }
        if let Some(v) = &input.description {
            check_len("description", v, 0, 4000)?;
        }
        if let Some(v) = &input.instructions {
            check_len("instructions", v, 0, 20000)?;
        }
        if let Some(color) = &input.color {
            validate_bot_avatar_value(color)
                .map_err(|_| PgStoreError::BadRequest("color is not a bot color".into()))?;
        }
        let space_id = actor.space_id.as_str();
        if let Some(Some(section_id)) = &input.section_id {
            let row = sqlx::query(BOT_SECTION_EXISTS_SQL)
                .bind(section_id)
                .bind(space_id)
                .fetch_one(&self.pool)
                .await?;
            if !row.try_get::<bool, _>(0).map_err(db_err)? {
                return not_found();
            }
        }
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none() {
            return not_found();
        }
        let requested_mode = input.conversation_mode.as_ref().and_then(enum_to_text);
        let locked = sqlx::query(LOCK_BOT_SQL)
            .bind(&input.bot_id)
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(PgStoreError::NotFound)?;
        assert_can_change_bot(&locked, requested_mode.as_deref())?;
        let current_row = sqlx::query(sqlx::AssertSqlSafe(get_bot_sql()))
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .bind(false)
            .bind(&input.bot_id)
            .fetch_optional(&mut *tx)
            .await?;
        let current = match current_row.as_ref() {
            Some(row) => self.row_to_bot(row).await?,
            None => return not_found(),
        };
        if let Some(expected) = &input.expected_instructions
            && *expected != current.instructions
        {
            return Err(PgStoreError::Conflict(
                "Instructions changed. Refresh and try again.".into(),
            ));
        }
        if let Some(expected_tools) = &input.expected_disabled_builtin_tools {
            let current_tools: std::collections::HashSet<&str> = current
                .disabled_builtin_tools
                .iter()
                .map(String::as_str)
                .collect();
            if expected_tools.len() != current_tools.len()
                || expected_tools
                    .iter()
                    .any(|t| !current_tools.contains(t.as_str()))
            {
                return Err(PgStoreError::Conflict(
                    "Tool settings changed. Try again.".into(),
                ));
            }
        }
        if let Some(expected_color) = &input.expected_color
            && *expected_color != current.color
        {
            return Err(PgStoreError::Conflict(
                "Bot color changed. Refresh and try again.".into(),
            ));
        }
        // Field fold in the in-memory store's order.
        let mut next = current.clone();
        if let Some(name) = &input.name {
            next.name = name.clone();
        }
        if let Some(v) = &input.description {
            next.description = v.clone();
        }
        let mut history = current.instruction_history.clone();
        if let Some(v) = &input.instructions
            && *v != current.instructions
        {
            history
                .get_or_insert_with(Vec::new)
                .push(InstructionVersion {
                    id: format!("instr_{}", current.id),
                    instructions: current.instructions.clone(),
                    reason: String::new(),
                    created_at: current.updated_at.clone(),
                });
            next.instructions = v.clone();
        }
        let history_text = serde_json::to_string(&history.unwrap_or_default())
            .map_err(|e| PgStoreError::Db(format!("instructionHistory: {e}")))?;
        if let Some(v) = input.notify_on_finish {
            next.notify_on_finish = v;
        }
        if let Some(color) = &input.color {
            next.color = color.clone();
        }
        let avatar_text: String = if input.follow_default_avatar_set == Some(true) {
            let owner_default = match &current.owner_id {
                Some(owner_id) => {
                    let row = sqlx::query(USER_AVATAR_SET_SQL)
                        .bind(owner_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                    row.and_then(|r| r.try_get::<Option<String>, _>("avatar_set").ok().flatten())
                }
                None => None,
            };
            enum_to_text(&resolve_bot_avatar_set(owner_default.as_deref()))
                .unwrap_or_else(|| "organic".into())
        } else if let Some(set) = &input.avatar_set {
            enum_to_text(set).unwrap_or_else(|| "organic".into())
        } else {
            current
                .avatar_set
                .and_then(|s| enum_to_text(&s))
                .unwrap_or_else(|| "organic".into())
        };
        if let Some(v) = input.pinned {
            next.pinned = v;
        }
        if let Some(v) = &input.section_id {
            next.section_id = v.clone();
        }
        if let Some(v) = &input.voice_id {
            next.voice_id = v.clone();
        }
        if let Some(v) = input.auto_speak {
            next.auto_speak = v;
        }
        if let Some(v) = &input.model_provider {
            next.model_provider = v.clone();
        }
        if let Some(v) = &input.model_id {
            next.model_id = v.clone();
        }
        if let Some(v) = &input.model_credential_id {
            next.model_credential_id = Some(v.clone());
        }
        if let Some(v) = &input.thinking_level {
            next.thinking_level = *v;
        }
        if let Some(v) = input.team_chat_ambient_enabled {
            next.team_chat_ambient_enabled = v;
        }
        if let Some(v) = &input.team_chat_rules {
            next.team_chat_rules = v.clone();
        }
        if let Some(v) = input.cross_space_communication {
            next.cross_space_communication = Some(v);
        }
        if let Some(v) = input.daily_check_ins {
            next.daily_check_ins = Some(v);
        }
        if let Some(v) = input.fleet_management {
            next.fleet_management = v;
        }
        if let Some(v) = input.reply_mode {
            next.reply_mode = v;
        }
        if let Some(v) = input.conversation_mode {
            next.conversation_mode = v;
        }
        if let Some(v) = &input.disabled_builtin_tools {
            next.disabled_builtin_tools = v.clone();
        }
        if let Some(v) = &input.memory_scope {
            next.memory_scope = *v;
        }
        let now = Utc::now();
        let thinking_text = next.thinking_level.and_then(|level| enum_to_text(&level));
        let memory_text = next.memory_scope.and_then(|scope| enum_to_text(&scope));
        let written = sqlx::query(UPDATE_BOT_SQL)
            .bind(&input.bot_id)
            .bind(space_id)
            .bind(&next.name)
            .bind(&next.description)
            .bind(&next.instructions)
            .bind(&history_text)
            .bind(&next.color)
            .bind(&avatar_text)
            .bind(next.notify_on_finish)
            .bind(next.pinned)
            .bind(&next.section_id)
            .bind(&next.voice_id)
            .bind(next.auto_speak)
            .bind(&next.model_provider)
            .bind(&next.model_id)
            .bind(next.model_credential_id.clone().flatten())
            .bind(&thinking_text)
            .bind(next.team_chat_ambient_enabled)
            .bind(&next.team_chat_rules)
            .bind(next.cross_space_communication.unwrap_or(true))
            .bind(next.daily_check_ins.unwrap_or(true))
            .bind(next.fleet_management)
            .bind(enum_to_text(&next.reply_mode).unwrap_or_else(|| "chat".into()))
            .bind(enum_to_text(&next.conversation_mode).unwrap_or_else(|| "shared".into()))
            .bind(&next.disabled_builtin_tools)
            .bind(&memory_text)
            .bind(now)
            .execute(&mut *tx)
            .await?;
        if written.rows_affected() == 0 {
            return not_found();
        }
        tx.commit().await?;
        self.get_bot(actor, &input.bot_id).await
    }

    /// `bots.setComputer` real switch (TS `switchBotComputer` +
    /// `setBotComputer`, schema-backed half): claim the switch
    /// (`computerSwitching`, refused while the current computer is in
    /// maintenance), refuse while the bot has an active computer-using
    /// run or holds live user control of its computer, ensure the
    /// target computer row (team: the Space owner's shared row;
    /// dedicated: this bot's own row) and link it, clearing the claim.
    /// One transaction: a refusal rolls the claim back, which is the
    /// state TS's `finally` restores. The provider checkpoint/stop of
    /// a leaving dedicated computer and the per-user computer quota
    /// have no twin in this binary (see the module doc), so a linked
    /// computer row is the provisioned state here. A bot with no
    /// linked computer yet (PG-created) switches by provisioning its
    /// first row instead of TS's `IsolationError`.
    pub async fn set_bot_computer(
        &self,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> PgStoreResult<()> {
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none() {
            return not_found();
        }
        self.set_bot_computer_on(&mut tx, actor, bot_id, mode)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Switch inside a transaction that already holds the actor's membership.
    pub(crate) async fn set_bot_computer_on(
        &self,
        conn: &mut sqlx::PgConnection,
        actor: &Actor,
        bot_id: &str,
        mode: ComputerMode,
    ) -> PgStoreResult<()> {
        let space_id = actor.space_id.as_str();
        let now = Utc::now();
        let bot_row = sqlx::query(BOT_FOR_SWITCH_SQL)
            .bind(bot_id)
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .fetch_optional(&mut *conn)
            .await?
            .ok_or(PgStoreError::NotFound)?;
        assert_can_change_bot(&bot_row, None)?;
        let owner_id: Option<String> = bot_row.try_get("owner_id").map_err(db_err)?;
        let owner_id = owner_id.unwrap_or_else(|| actor.user_id.as_str().to_owned());
        let current_computer_id: Option<String> = bot_row.try_get("computer_id").map_err(db_err)?;

        // Current computer facts (kind for the ensure, control guard).
        let mut current_kind: Option<String> = None;
        let mut controlled_by_bot = false;
        if let Some(computer_id) = current_computer_id.as_deref() {
            let row = sqlx::query(CURRENT_COMPUTER_SQL)
                .bind(computer_id)
                .fetch_optional(&mut *conn)
                .await?;
            if let Some(row) = row {
                current_kind = row.try_get::<Option<String>, _>("kind").map_err(db_err)?;
                let holder: String = row.try_get("control_holder").map_err(db_err)?;
                let lease_id: Option<String> = row.try_get("control_lease_id").map_err(db_err)?;
                let lease_expires =
                    optional_utc_timestamp(&row, "control_lease_expires_at").map_err(db_err)?;
                let control_bot: Option<String> = row.try_get("control_bot_id").map_err(db_err)?;
                controlled_by_bot = holder == "user"
                    && lease_id.is_some()
                    && lease_expires.is_some_and(|t| t > now)
                    && control_bot.as_deref() == Some(bot_id);
            }
        }

        let claimed = sqlx::query(CLAIM_BOT_COMPUTER_SWITCH_SQL)
            .bind(bot_id)
            .bind(space_id)
            .execute(&mut *conn)
            .await?;
        if claimed.rows_affected() != 1 {
            return Err(PgStoreError::Conflict(
                "The computer is busy; try again in a moment.".into(),
            ));
        }

        let statuses: Vec<&str> = vec![
            "queued",
            "leased",
            "running",
            "waiting_input",
            "waiting_takeover",
        ];
        let active: bool = sqlx::query(ACTIVE_COMPUTER_RUN_SQL)
            .bind(bot_id)
            .bind(&statuses)
            .bind(now)
            .fetch_one(&mut *conn)
            .await?
            .try_get("active")
            .map_err(db_err)?;
        if active {
            return Err(PgStoreError::BadRequest("Stop the bot first".into()));
        }
        if controlled_by_bot {
            return Err(PgStoreError::BadRequest(
                "Release the computer first".into(),
            ));
        }

        let target_user_id = match mode {
            ComputerMode::Team => sqlx::query_scalar(TEAM_COMPUTER_OWNER_SQL)
                .bind(space_id)
                .fetch_optional(&mut *conn)
                .await?
                .unwrap_or_else(|| owner_id.clone()),
            ComputerMode::Dedicated => owner_id.clone(),
        };
        let kind = if current_kind.is_some() {
            new_computer_kind(current_kind.as_deref(), None, None)
        } else {
            let host: Option<String> =
                sqlx::query_scalar::<_, Option<String>>(DEPLOYMENT_COMPUTER_HOST_SQL)
                    .fetch_optional(&mut *conn)
                    .await?
                    .flatten();
            new_computer_kind(
                None,
                host.as_deref(),
                std::env::var("SANDBOX_PROVIDER").ok().as_deref(),
            )
        };
        let scope_key = computer_scope_key(mode, space_id, &target_user_id, bot_id);
        let scope_text = enum_to_text(&mode).unwrap_or_else(|| "team".into());
        let mut home_key = match mode {
            ComputerMode::Team => team_computer_home_key(space_id, &target_user_id),
            ComputerMode::Dedicated => bot_id.to_owned(),
        };
        let mut computer_id: Option<String> = None;
        for _ in 0..3 {
            let inserted = sqlx::query(INSERT_COMPUTER_SQL)
                .bind(new_id("computer"))
                .bind(space_id)
                .bind(&target_user_id)
                .bind(&scope_text)
                .bind(&scope_key)
                .bind(&home_key)
                .bind(&kind)
                .bind(now)
                .fetch_optional(&mut *conn)
                .await?;
            if let Some(row) = inserted {
                computer_id = Some(row.try_get::<String, _>("id").map_err(db_err)?);
                break;
            }
            let existing = sqlx::query(COMPUTER_BY_SCOPE_KEY_SQL)
                .bind(&scope_key)
                .fetch_optional(&mut *conn)
                .await?;
            if let Some(row) = existing {
                computer_id = Some(row.try_get::<String, _>("id").map_err(db_err)?);
                break;
            }
            // The home key is held by a different computer: TS hands
            // this one a fresh home (team) — mirror with a new digest.
            let holder = sqlx::query(COMPUTER_HOME_HOLDER_SQL)
                .bind(&home_key)
                .fetch_optional(&mut *conn)
                .await?;
            if holder.is_none() {
                break;
            }
            home_key = match mode {
                ComputerMode::Team => fallback_team_home_key(space_id, &target_user_id),
                ComputerMode::Dedicated => format!("{}-{}", bot_id, new_id("home")),
            };
        }
        let Some(computer_id) = computer_id else {
            return Err(PgStoreError::Db(
                "could not allocate a computer for the bot".into(),
            ));
        };
        let linked = sqlx::query(LINK_BOT_COMPUTER_SQL)
            .bind(bot_id)
            .bind(space_id)
            .bind(&computer_id)
            .bind(now)
            .execute(&mut *conn)
            .await?;
        if linked.rows_affected() == 0 {
            return not_found();
        }
        Ok(())
    }

    /// `bots.reorder` (bot-repository.ts): `expectedBotIds` must equal
    /// the current active order (409 otherwise); `botIds` must be
    /// exactly the active set (404 otherwise). Positions are rewritten
    /// in one transaction.
    pub async fn reorder_bots(&self, actor: &Actor, input: &ReorderBotsInput) -> PgStoreResult<()> {
        if input.bot_ids.is_empty() {
            return Err(PgStoreError::BadRequest("botIds must not be empty".into()));
        }
        validate_distinct_ids(&input.bot_ids)
            .map_err(|_| PgStoreError::BadRequest("botIds must be distinct".into()))?;
        let space_id = actor.space_id.as_str();
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none() {
            return not_found();
        }
        let rows = sqlx::query(ACTIVE_BOT_ORDER_SQL)
            .bind(space_id)
            .fetch_all(&mut *tx)
            .await?;
        let mut current: Vec<String> = Vec::with_capacity(rows.len());
        for row in &rows {
            current.push(row.try_get::<String, _>(0).map_err(db_err)?);
        }
        if let Some(expected) = &input.expected_bot_ids
            && *expected != current
        {
            return Err(PgStoreError::Conflict(
                "The bot order changed. Refresh and try again.".into(),
            ));
        }
        let existing: std::collections::HashSet<&str> =
            current.iter().map(String::as_str).collect();
        if existing.len() != input.bot_ids.len()
            || input
                .bot_ids
                .iter()
                .any(|id| !existing.contains(id.as_str()))
        {
            return not_found();
        }
        for (position, bot_id) in input.bot_ids.iter().enumerate() {
            sqlx::query(UPDATE_BOT_POSITION_SQL)
                .bind(bot_id)
                .bind(position as i32)
                .bind(space_id)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// `bots.remove`: hard delete like TS `destroyBot` (and the
    /// in-memory removal): the bot row goes with a `bot_deletions`
    /// tombstone, its thread/messages/read rows go, and every group
    /// left with fewer than two active bots is dissolved (its thread
    /// and member rows go too). Missing bot in the space is
    /// `NotFound` (archived bots are removable, as in memory).
    pub async fn remove_bot(
        &self,
        actor: &Actor,
        input: &RemoveBotInput,
    ) -> PgStoreResult<RemoveBotOutput> {
        let space_id = actor.space_id.as_str();
        let (bot, shared_as_template) = {
            let mut tx = self.pool.begin().await?;
            if lock_membership(&mut tx, actor).await?.is_none() {
                return not_found();
            }
            let bot_row = sqlx::query(BOT_FOR_REMOVAL_READ_SQL)
                .bind(&input.bot_id)
                .bind(space_id)
                .bind(actor.user_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
            let bot_row = bot_row.ok_or(PgStoreError::NotFound)?;
            if !bot_row.try_get::<bool, _>("may_manage")? {
                return Err(PgStoreError::Forbidden(SPACE_OWNER_REQUIRED));
            }
            let bot_name: String = bot_row.try_get("name")?;
            let fields = sqlx::query(
                r#"SELECT "userId", "archivedAt", "computerId", "webhookSecretId"
                   FROM bots WHERE id = $1"#,
            )
            .bind(&input.bot_id)
            .fetch_one(&mut *tx)
            .await?;
            let bot = rakazo_db::bot_lifecycle::LifecycleBot {
                id: input.bot_id.clone(),
                space_id: space_id.to_owned(),
                user_id: fields.try_get("userId")?,
                name: bot_name,
                archived_at: fields.try_get("archivedAt")?,
                computer_id: fields.try_get("computerId")?,
                webhook_secret_id: fields.try_get("webhookSecretId")?,
            };
            // B5: read before deleting; the bot's shares
            // go with it.
            let shared = rakazo_db::groups::any_shared_as_template(
                &self.pool,
                std::slice::from_ref(&input.bot_id),
            )
            .await
            .unwrap_or(false);
            tx.commit().await?;
            (bot, shared)
        };
        let data_dir = crate::bot_teardown::data_dir();
        let deps = crate::bot_teardown::TeardownDeps {
            pool: &self.pool,
            supervisor: self.supervisor.as_ref(),
            data_dir: Some(&data_dir),
        };
        let outcome = crate::bot_teardown::destroy_bot(
            &deps,
            &bot,
            actor.user_id.as_str(),
            crate::bot_teardown::DestroyOptions {
                delete_memories: input.delete_memories,
                strict: false,
            },
        )
        .await
        .map_err(|error| match error {
            crate::bot_teardown::TeardownError::Database(inner) => {
                PgStoreError::Db(inner.to_string())
            }
            crate::bot_teardown::TeardownError::Lifecycle(
                rakazo_db::bot_lifecycle::LifecycleError::Database(inner),
            ) => PgStoreError::Db(inner.to_string()),
            other => PgStoreError::Db(other.to_string()),
        })?;
        if shared_as_template {
            rakazo_db::space_changes::publish(
                &self.pool,
                "deployment:model",
                rakazo_contracts::spaces::SpaceChangeKind::BotTemplates,
            )
            .await;
        }
        Ok(RemoveBotOutput {
            ok: true,
            removed_group_ids: Some(outcome.removed_group_ids),
            already_removed: outcome.already_removed.then_some(true),
        })
    }

    /// Delete one thread's messages, read rows and thread row inside
    /// an open transaction (removal cascade; no FKs in the base schema).
    /// Resolve a thread target inside the actor's space (bot via
    /// `threads."botId"`, group via `threads."groupId"`).
    pub async fn resolve_thread_id(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        include_archived: bool,
    ) -> PgStoreResult<String> {
        resolve_chat(&self.pool, actor, bot_id, group_id, None, include_archived)
            .await?
            .map(|chat| chat.thread_id)
            .ok_or(PgStoreError::NotFound)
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
                    .bind(actor.space_id.as_str())
                    .bind(actor.user_id.as_str())
                    .bind(true)
                    .fetch_optional(&self.pool)
                    .await?;
                target_seq = row
                    .map(|row| row.try_get::<i32, _>(0))
                    .transpose()?
                    .map(i64::from);
            }
            if let Some(target) = target_seq {
                let half = THREAD_MESSAGE_PAGE_SIZE as i64 / 2;
                let min_seq = (target - half).max(0);
                let max_seq = target.saturating_add(half);
                let rows = sqlx::query(sqlx::AssertSqlSafe(thread_messages_around_sql()))
                    .bind(&thread_id)
                    .bind(clamp_i32(min_seq))
                    .bind(clamp_i32(max_seq))
                    .bind(THREAD_MESSAGE_PAGE_SIZE as i32)
                    .bind(actor.space_id.as_str())
                    .bind(actor.user_id.as_str())
                    .fetch_all(&self.pool)
                    .await?;
                let mut page: Vec<ThreadMessage> = Vec::with_capacity(rows.len());
                for row in &rows {
                    page.push(self.row_to_message(row).await?);
                }
                let truncated = page.len() >= THREAD_MESSAGE_PAGE_SIZE;
                let covered_through_seq = if truncated {
                    page.last().map(|m| m.seq).unwrap_or(max_seq)
                } else {
                    max_seq
                };
                let older_cursor = match page.first() {
                    Some(first) if self.has_older(actor, &thread_id, first.seq).await? => {
                        Some(first.seq)
                    }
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
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await?;
        let mut page: Vec<ThreadMessage> = Vec::with_capacity(rows.len());
        for row in &rows {
            page.push(self.row_to_message(row).await?);
        }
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

    async fn has_older(&self, actor: &Actor, thread_id: &str, seq: i64) -> PgStoreResult<bool> {
        let row = sqlx::query(OLDER_MESSAGE_EXISTS_SQL)
            .bind(thread_id)
            .bind(clamp_i32(seq))
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_one(&self.pool)
            .await?;
        row.try_get::<bool, _>(0).map_err(db_err)
    }

    async fn read_state_in<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        thread_id: &str,
        user_id: &str,
    ) -> PgStoreResult<Option<ReadState>> {
        let row = sqlx::query(READ_STATE_SQL)
            .bind(thread_id)
            .bind(user_id)
            .fetch_optional(executor)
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
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none()
            || !lock_chat(&mut tx, actor, &thread_id, false).await?
        {
            return not_found();
        }
        let latest_row = sqlx::query(LATEST_SEQ_SQL)
            .bind(&thread_id)
            .fetch_one(&mut *tx)
            .await?;
        let latest_seq = i64::from(latest_row.try_get::<i32, _>(0).map_err(db_err)?);
        let current = Self::read_state_in(&mut *tx, &thread_id, actor.user_id.as_str()).await?;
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
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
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
    /// Resolve send attachments in request order (TS
    /// `resolveSendAttachments` / `resolveGroupSendAttachments`).
    async fn resolve_send_artifacts_pg(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
        thread_id: &str,
    ) -> PgStoreResult<Vec<rakazo_contracts::threads::SendArtifactRef>> {
        let max_count = std::env::var("MAX_ATTACHMENTS_PER_MESSAGE")
            .ok()
            .and_then(|v| v.trim().parse::<usize>().ok())
            .filter(|n| *n > 0)
            .map(|n| n.min(rakazo_contracts::threads_attachments::ATTACHMENT_COUNT_CEILING))
            .unwrap_or(10);
        let ids = rakazo_contracts::threads::normalize_attachment_ids(
            input.artifact_ids.as_deref(),
            max_count,
        )
        .map_err(PgStoreError::BadRequest)?;
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(concat!(
            r#"SELECT a.id, a.name, a."mimeType", a.size
               FROM threads t JOIN artifacts a ON a."spaceId" = t."spaceId"
               WHERE t.id = $1 AND a.id = ANY($2) AND "#,
            conversation_visible_sql!("$3", "$4", "FALSE"),
            r#" AND (a."memberUserId" IS NULL OR a."memberUserId" = t."memberUserId")
                AND ((t."groupId" IS NULL AND a."groupId" IS NULL
                      AND a."botId" = COALESCE(t."botId", t."memberBotId"))
                     OR (t."groupId" IS NOT NULL AND (a."groupId" = t."groupId"
                         OR (a."groupId" IS NULL AND EXISTS (
                             SELECT 1 FROM chat_group_members gm JOIN bots b ON b.id = gm."botId"
                             WHERE gm."groupId" = t."groupId" AND gm."botId" = a."botId"
                               AND b."spaceId" = t."spaceId" AND b."archivedAt" IS NULL
                         )))))"#,
        ))
        .bind(thread_id)
        .bind(&ids)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_all(&self.pool)
        .await?;
        if rows.len() != ids.len() {
            return Err(PgStoreError::NotFound);
        }
        let mut by_id: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for (index, row) in rows.iter().enumerate() {
            let id: String = row.try_get("id").map_err(db_err)?;
            by_id.insert(id, index);
        }
        let mut out = Vec::with_capacity(ids.len());
        for id in &ids {
            let row = by_id
                .get(id)
                .map(|index| &rows[*index])
                .ok_or(PgStoreError::NotFound)?;
            out.push(rakazo_contracts::threads::SendArtifactRef {
                id: row.try_get::<String, _>("id").map_err(db_err)?,
                name: row.try_get::<String, _>("name").map_err(db_err)?,
                mime_type: row.try_get::<String, _>("mimeType").map_err(db_err)?,
                size: i64::from(row.try_get::<i32, _>("size").map_err(db_err)?),
                transcript: None,
            });
        }
        Ok(out)
    }

    /// M1 winner-receipt recovery (TS `replayExistingSend` in
    /// thread-target.ts): the message carrying `nonce`, its latest
    /// `thread.message.created` event (payload opened when sealed),
    /// and the ordered runs the event names — filtered to runs that
    /// exist — falling back to the message's linked run. Returns the
    /// receipt output plus the ordered `(run_id, status)` pairs for
    /// wake repair. `None` when no message carries the nonce or no
    /// run can be linked (the caller then proceeds to insert, or
    /// propagates the original constraint failure).
    async fn load_send_receipt(
        &self,
        conn: &mut PgConnection,
        actor: &Actor,
        thread_id: &str,
        nonce: &str,
    ) -> PgStoreResult<Option<(ThreadSendOutput, Vec<(String, String)>)>> {
        let message = sqlx::query(concat!(
            r#"SELECT m.id, m.seq, m."runId" FROM messages m JOIN threads t ON t.id = m."threadId"
               WHERE t.id = $1 AND m."clientNonce" = $2 AND "#,
            conversation_visible_sql!("$3", "$4", "FALSE"),
        ))
        .bind(thread_id)
        .bind(nonce)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_optional(&mut *conn)
        .await
        .map_err(db_err)?;
        let Some(message) = message else {
            return Ok(None);
        };
        let message_id: String = message.try_get("id").map_err(db_err)?;
        let seq: i64 = i64::from(message.try_get::<i32, _>("seq").map_err(db_err)?);
        let linked_run_id: Option<String> = message.try_get("runId").map_err(db_err)?;

        // Latest creation events first; payloads may be sealed, so the
        // messageId match happens after opening (bounded scan).
        let events = sqlx::query(concat!(
            r#"SELECT e.id, e.payload, e."runId" AS event_run_id
               FROM events e JOIN threads t ON t.id = e."threadId" AND t."spaceId" = e."spaceId"
               WHERE t.id = $1 AND e.type = 'thread.message.created' AND "#,
            conversation_visible_sql!("$2", "$3", "FALSE"),
            " ORDER BY e.seq DESC LIMIT 20",
        ))
        .bind(thread_id)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_all(&mut *conn)
        .await
        .map_err(db_err)?;
        let mut receipt_run_ids: Vec<String> = Vec::new();
        let mut receipt_event_run_id: Option<String> = None;
        for event in &events {
            let event_id: String = event.try_get("id").map_err(db_err)?;
            let payload = rakazo_db::content_read::open_json(
                rakazo_db::content_read::ContentSource::Transaction(&mut *conn),
                self.content_ring.as_deref(),
                actor.space_id.as_str(),
                &rakazo_auth::content_crypto::ContentLocation {
                    table: "events".into(),
                    column: "payload".into(),
                    row_id: event_id,
                    owner: thread_id.into(),
                },
                event.try_get("payload")?,
            )
            .await
            .map_err(|error| PgStoreError::Db(error.to_string()))?;
            if payload.get("messageId").and_then(serde_json::Value::as_str) != Some(message_id.as_str()) {
                continue;
            }
            if let Some(ids) = payload.get("runIds").and_then(serde_json::Value::as_array) {
                receipt_run_ids = ids
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
            receipt_event_run_id = event.try_get("event_run_id")?;
            break;
        }

        // Which named/linked runs actually exist (rakazo_runs is
        // created lazily by the send transaction; absent = no runs).
        let mut wanted: Vec<String> = receipt_run_ids.clone();
        for candidate in [&linked_run_id, &receipt_event_run_id] {
            if let Some(id) = candidate
                && !wanted.contains(id)
            {
                wanted.push(id.clone());
            }
        }
        let mut existing: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        if !wanted.is_empty()
            && (self.runs_schema.get().is_some()
                || sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.rakazo_runs') IS NOT NULL")
                    .fetch_one(&mut *conn)
                    .await?)
        {
            let rows = sqlx::query(concat!(
                r#"SELECT r.run_id, r.status FROM public.rakazo_runs r
                   JOIN threads t ON t.id = r.thread_id AND (r.space_id IS NULL OR r.space_id = t."spaceId")
                   WHERE r.run_id = ANY($1) AND t.id = $2 AND "#,
                conversation_visible_sql!("$3", "$4", "FALSE"),
            ))
            .bind(&wanted)
            .bind(thread_id)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_all(&mut *conn)
            .await?;
            for row in rows {
                existing.insert(row.try_get("run_id")?, row.try_get("status")?);
            }
        }
        let mut ordered: Vec<(String, String)> = receipt_run_ids
            .iter()
            .filter_map(|id| existing.get(id).map(|status| (id.clone(), status.clone())))
            .collect();
        if ordered.is_empty() {
            for candidate in [&linked_run_id, &receipt_event_run_id] {
                if let Some(id) = candidate
                    && let Some(status) = existing.get(id)
                {
                    ordered.push((id.clone(), status.clone()));
                    break;
                }
            }
        }
        if ordered.is_empty() {
            return Ok(None);
        }
        let run_ids: Vec<String> = ordered.iter().map(|(id, _)| id.clone()).collect();
        let first = run_ids[0].clone();
        Ok(Some((
            ThreadSendOutput {
                task_id: first.clone(),
                run_id: first,
                seq,
                run_ids: if run_ids.len() > 1 { Some(run_ids) } else { None },
            },
            ordered,
        )))
    }

    async fn replay_send(
        &self,
        actor: &Actor,
        thread_id: &str,
        nonce: &str,
    ) -> PgStoreResult<Option<SentMessage>> {
        let receipt = {
            let mut conn = self.pool.acquire().await?;
            self.load_send_receipt(&mut conn, actor, thread_id, nonce).await?
        };
        let Some((receipt, runs)) = receipt else {
            return Ok(None);
        };
        self.repair_receipt_wakes(thread_id, &runs).await?;
        Ok(Some(SentMessage::replay(receipt)))
    }

    /// M1 replay side effects (TS `enqueueRunsNeedingContinue` +
    /// latest-cursor notify): queued runs get their wake enqueued
    /// (replace-key coalescing never resets a live lease), then
    /// subscribers are re-signalled at the thread's latest event seq.
    /// Best-effort after the receipt is known; runs on the pool.
    async fn repair_receipt_wakes(
        &self,
        thread_id: &str,
        runs: &[(String, String)],
    ) -> PgStoreResult<()> {
        for (run_id, status) in runs {
            if status != "queued" {
                continue;
            }
            sqlx::query(rakazo_db::ENQUEUE_JOB_SQL)
                .bind("run.continue")
                .bind(serde_json::json!({ "runId": run_id }))
                .bind(None::<String>)
                .bind(None::<chrono::DateTime<chrono::Utc>>)
                .bind(None::<i32>)
                .bind(Some(format!("run:{run_id}")))
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
        }
        let latest: Option<Option<i32>> = sqlx::query_scalar(
            r#"SELECT MAX("seq") FROM "events" WHERE "threadId" = $1"#,
        )
        .bind(thread_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        if let Some(Some(cursor)) = latest {
            let notify_payload = serde_json::json!({
                "topic": format!("thread:{thread_id}"),
                "payload": serde_json::json!({ "cursor": cursor }).to_string(),
            })
            .to_string();
            sqlx::query("SELECT pg_notify('rakazo_events', $1)")
                .bind(&notify_payload)
                .execute(&self.pool)
                .await
                .map_err(db_err)?;
        }
        Ok(())
    }

    pub async fn send_message_detailed(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
    ) -> PgStoreResult<(ThreadSendOutput, Option<ThreadMessage>)> {
        let sent = self
            .send_message(actor, input, None, "user")
            .await
            .map_err(|error| match error {
                SendFailure::Store(error) => error,
                SendFailure::Denied(failure) => PgStoreError::BadRequest(failure.message),
            })?;
        Ok((sent.receipt, sent.message))
    }

    pub(crate) async fn send_public_message(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
        dispatch: PublicDispatch<'_>,
    ) -> Result<TaskSnapshot, PublicFailure> {
        match self.send_message(actor, input, Some(dispatch), "user").await {
            Ok(sent) => sent
                .task
                .ok_or_else(|| public_storage_failure("dispatch", "missing_snapshot")),
            Err(SendFailure::Denied(failure)) => Err(failure),
            Err(SendFailure::Store(error)) => Err(match error {
                PgStoreError::NotFound => PublicFailure::bot_not_found(),
                PgStoreError::ChatMoved => PublicFailure::new(409, "The bot's chat moved"),
                PgStoreError::Forbidden(message) => PublicFailure::new(403, message),
                PgStoreError::BadRequest(_) => PublicFailure::bad_request("Invalid message"),
                PgStoreError::Db(_) if self.bad_encryption_config => {
                    public_storage_failure("dispatch", "invalid_encryption_configuration")
                }
                PgStoreError::Db(_) => public_storage_failure("dispatch", "database"),
                PgStoreError::Conflict(_) => {
                    public_storage_failure("dispatch", "database_conflict")
                }
            }),
        }
    }

    /// Send one follow-up to a bot chat (TS `threads.followUp`
    /// bot path): the normal send with trigger `follow_up`.
    pub(crate) async fn send_follow_up_message(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
    ) -> PgStoreResult<ThreadSendOutput> {
        let sent = self
            .send_message(actor, input, None, "follow_up")
            .await
            .map_err(|error| match error {
                SendFailure::Store(error) => error,
                SendFailure::Denied(failure) => PgStoreError::BadRequest(failure.message),
            })?;
        Ok(sent.receipt)
    }

    async fn send_message(
        &self,
        actor: &Actor,
        input: &ThreadSendInput,
        public: Option<PublicDispatch<'_>>,
        user_trigger: &str,
    ) -> Result<SentMessage, SendFailure> {
        if self.bad_encryption_config && public.is_none() {
            return Err(PgStoreError::Db("Message encryption is unavailable".into()).into());
        }
        if let Some(problem) = thread_target_problem(&input.target.bot_id, &input.target.group_id) {
            return Err(PgStoreError::BadRequest(problem.into()).into());
        }
        if !send_has_content(input) {
            return Err(PgStoreError::BadRequest(
                "Provide text, at least one attachment, or a quote".into(),
            )
            .into());
        }
        if let Some(text) = &input.text {
            check_len("text", text, 0, 100_000)?;
        }
        let thread_id = if public.is_some() {
            sqlx::query_scalar(PUBLIC_SEND_THREAD_SCOPE_SQL)
                .bind(input.target.bot_id.as_deref())
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .fetch_optional(&self.pool)
                .await?
                .ok_or(PgStoreError::NotFound)?
        } else {
            self.resolve_thread_id(
                actor,
                input.target.bot_id.as_deref(),
                input.target.group_id.as_deref(),
                false,
            )
            .await?
        };
        if self.bad_encryption_config {
            return Err(PgStoreError::Db("Message encryption is unavailable".into()).into());
        }
        if let Some(expected) = &input.expected_thread_id
            && *expected != thread_id
        {
            return Err(PgStoreError::ChatMoved.into());
        }
        if input.target.bot_id.is_some() {
            self.ensure_runs_schema().await?;
            self.ensure_queue_schema().await?;
        }
        if public.is_none()
            && let Some(nonce) = &input.client_nonce
            && let Some(replay) = self.replay_send(actor, &thread_id, nonce).await?
        {
            return Ok(replay);
        }
        // H2: resolve attachments and quoted passages before writing.
        let artifacts = self
            .resolve_send_artifacts_pg(actor, input, &thread_id)
            .await?;
        let has_attachments = !artifacts.is_empty();
        // Load candidate parents (picked quotes + single parent) opened.
        let mut parent_ids: Vec<String> = Vec::new();
        if let Some(requested) = &input.reply_quotes {
            parent_ids.extend(requested.iter().map(|q| q.message_id.clone()));
        }
        if let Some(single) = &input.reply_to_message_id {
            parent_ids.push(single.clone());
        }
        parent_ids.dedup();
        let mut parent_rows: Vec<(String, MessageRole, Vec<MessageBlock>)> = Vec::new();
        if !parent_ids.is_empty() {
            let rows = sqlx::query(concat!(
                r#"SELECT m.id, m.role, m.blocks::text AS blocks_text
                   FROM messages m JOIN threads t ON t.id = m."threadId"
                   WHERE t.id = $1 AND m.id = ANY($2) AND "#,
                conversation_visible_sql!("$3", "$4", "FALSE"),
            ))
            .bind(&thread_id)
            .bind(&parent_ids)
            .bind(actor.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_all(&self.pool)
            .await?;
            for row in &rows {
                let parent_id: String = row.try_get("id")?;
                let blocks_text: String = row.try_get("blocks_text")?;
                let opened = self
                    .open_json_column(
                        actor.space_id.as_str(),
                        "messages",
                        "blocks",
                        &parent_id,
                        &thread_id,
                        &blocks_text,
                    )
                    .await?;
                let blocks = serde_json::from_str(&opened)
                    .map_err(|_| PgStoreError::Db("Invalid stored message blocks".into()))?;
                let role = text_to_enum(&row.try_get::<String, _>("role")?)
                    .ok_or_else(|| PgStoreError::Db("Invalid stored message role".into()))?;
                parent_rows.push((parent_id, role, blocks));
            }
        }
        let (resolved_text, picked_quotes) = match &input.reply_quotes {
            Some(requested) => {
                let picked = rakazo_contracts::threads::pick_reply_quotes(
                    &parent_rows,
                    requested,
                    input.text.as_deref(),
                    has_attachments,
                )
                .map_err(PgStoreError::BadRequest)?;
                (picked.text, Some(picked.quotes))
            }
            None => (input.text.clone().unwrap_or_default(), None),
        };
        // Single-parent reply derivation (TS rules; see memory twin).
        let requested_parent: Option<String> = match &picked_quotes {
            Some(quotes) => quotes
                .first()
                .map(|q| q.message_id.clone())
                .or_else(|| {
                    input
                        .reply_quotes
                        .as_ref()
                        .and_then(|q| q.first())
                        .map(|q| q.message_id.clone())
                }),
            None => input.reply_to_message_id.clone(),
        };
        let (reply_to, reply_quote): (Option<String>, Option<String>) = match &requested_parent {
            None => (None, None),
            Some(parent_id) => {
                match parent_rows.iter().find(|(id, _, _)| id == parent_id) {
                    None => (None, Some(String::new())),
                    Some((_, role, blocks)) => {
                        let preview = rakazo_contracts::threads::message_reply_preview(
                            blocks,
                            *role,
                            None,
                            None,
                        );
                        let quote = if let Some(quotes) = &picked_quotes {
                            quotes.first().map(|q| q.quote.clone())
                        } else if let Some(requested) = input
                            .reply_quote
                            .as_deref()
                            .map(str::trim)
                            .filter(|q| !q.is_empty())
                        {
                            rakazo_contracts::threads::derive_message_quote(
                                blocks,
                                requested,
                                if *role == MessageRole::User {
                                    rakazo_contracts::threads::QuoteTextFormat::PlainText
                                } else {
                                    rakazo_contracts::threads::QuoteTextFormat::Markdown
                                },
                            )
                        } else if preview.attachment.is_none()
                            && !(input.from_page == Some(true) && preview.page == Some(true))
                            && !preview.text.is_empty()
                        {
                            Some(preview.text.clone())
                        } else {
                            None
                        };
                        (Some(parent_id.clone()), quote)
                    }
                }
            }
        };
        let attachment_blocks = rakazo_contracts::threads::apply_image_handling(
            &artifacts
                .iter()
                .map(rakazo_contracts::threads::attachment_block)
                .collect::<Vec<_>>(),
            &artifacts,
            input.image_handling,
        );
        let blocks = rakazo_contracts::threads::build_user_message_blocks(
            Some(&resolved_text),
            attachment_blocks,
        );
        let prompt = rakazo_contracts::threads::build_send_prompt(Some(&resolved_text), &artifacts);
        let message_id = new_id("msg");
        // Content codec: seal blocks + derive search tokens under the
        // space key when encryption is configured; plaintext mode leaves
        // tokens empty exactly like TS plain writes. Key minting commits
        // on its own pool path, before this transaction begins.
        let blocks_value = serde_json::to_value(&blocks)
            .map_err(|e| PgStoreError::Db(format!("message blocks: {e}")))?;
        let content_key = self.ensure_current_key(actor.space_id.as_str()).await?;
        let (blocks_text, search_tokens): (String, Vec<i32>) = match &content_key {
            Some(key) => {
                let location = rakazo_auth::content_crypto::ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: message_id.clone(),
                    owner: thread_id.clone(),
                };
                let sealed =
                    rakazo_auth::content_rows::seal_message_blocks(key, &location, &blocks_value);
                let quotes_value = picked_quotes
                    .as_ref()
                    .filter(|q| !q.is_empty())
                    .map(serde_json::to_value)
                    .transpose()
                    .map_err(|e| PgStoreError::Db(format!("replyQuotes: {e}")))?;
                let tokens = rakazo_auth::content_rows::message_search_tokens(
                    key,
                    &blocks_value,
                    quotes_value.as_ref(),
                );
                (
                    serde_json::to_string(&sealed)
                        .map_err(|e| PgStoreError::Db(format!("message blocks: {e}")))?,
                    tokens,
                )
            }
            None => (
                serde_json::to_string(&blocks)
                    .map_err(|e| PgStoreError::Db(format!("message blocks: {e}")))?,
                Vec::new(),
            ),
        };
        let reply_quotes_text: Option<String> = match &picked_quotes {
            Some(quotes) if !quotes.is_empty() => {
                let quotes_value = serde_json::to_value(quotes)
                    .map_err(|e| PgStoreError::Db(format!("replyQuotes: {e}")))?;
                let stored_quotes = match &content_key {
                    Some(key) => {
                        let location = rakazo_auth::content_crypto::ContentLocation {
                            table: "messages".to_owned(),
                            column: "replyQuotes".to_owned(),
                            row_id: message_id.clone(),
                            owner: thread_id.clone(),
                        };
                        rakazo_auth::content_rows::seal_reply_quotes(key, &location, &quotes_value)
                    }
                    None => quotes_value,
                };
                Some(
                    serde_json::to_string(&stored_quotes)
                        .map_err(|e| PgStoreError::Db(format!("replyQuotes: {e}")))?,
                )
            }
            _ => None,
        };
        let mut run_id = new_id("run");
        let mut joined_prompt = None;
        let appended_event_seq: Option<i32>;
        let mut tx = self.pool.begin().await?;
        if public.is_some() {
            lock_public_send_scope(&mut tx, actor).await?;
            if !lock_chat(&mut tx, actor, &thread_id, true).await? {
                return Err(SendFailure::Denied(PublicFailure::bot_not_found()));
            }
            let locked: Option<String> = sqlx::query_scalar(PUBLIC_SEND_THREAD_SCOPE_SQL)
                .bind(input.target.bot_id.as_deref())
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .fetch_optional(&mut *tx)
                .await?;
            if locked.as_deref() != Some(thread_id.as_str()) {
                return Err(SendFailure::Denied(PublicFailure::bot_not_found()));
            }
        } else if lock_membership(&mut tx, actor).await?.is_none()
            || !lock_chat(&mut tx, actor, &thread_id, input.target.bot_id.is_some()).await?
        {
            return Err(PgStoreError::NotFound.into());
        }
        // M1: recheck the nonce under the thread lock — the pre-lock
        // probe above races a concurrent retry with the same nonce,
        // which would otherwise double-insert (review M1).
        if public.is_none()
            && let Some(nonce) = &input.client_nonce
            && let Some((receipt, runs)) = self.load_send_receipt(&mut tx, actor, &thread_id, nonce).await?
        {
            tx.commit().await?;
            self.repair_receipt_wakes(&thread_id, &runs).await?;
            return Ok(SentMessage::replay(receipt));
        }
        let mut now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&mut *tx)
            .await?;
        let mut task_id = run_id.clone();
        if let Some(dispatch) = &public
            && let Some(source_id) = dispatch.follow_task_id
        {
            let prior = PublicFailure::scoped_task(
                read_public_task(&mut *tx, source_id, actor.user_id.as_str(), dispatch.key_id)
                    .await?,
            )
            .map_err(SendFailure::Denied)?;
            if prior.space_id != actor.space_id.as_str()
                || input.target.bot_id.as_deref() != Some(prior.bot_id.as_str())
            {
                return Err(SendFailure::Denied(PublicFailure::task_not_found()));
            }
            let newest = sqlx::query(
                "SELECT status, COALESCE(created_at, updated_at) AS created_at,
                        CASE WHEN status = 'queued' AND trigger = 'api' THEN prompt END AS queued_prompt
                 FROM public.rakazo_runs WHERE run_id = $1 FOR UPDATE",
            )
            .bind(&prior.latest_run_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| SendFailure::Denied(PublicFailure::task_not_found()))?;
            let newest_status = PublicTaskStatus::from_run_status(newest.try_get("status")?)?;
            let task_status = if !newest_status.accepts_follow_up()
                && prior.status == PublicTaskStatus::Working
            {
                PublicFailure::scoped_task(
                    read_public_task(&mut *tx, source_id, actor.user_id.as_str(), dispatch.key_id)
                        .await?,
                )
                .map_err(SendFailure::Denied)?
                .status
            } else {
                newest_status
            };
            if task_status.accepts_follow_up() {
                if prior.thread_id != thread_id {
                    return Err(SendFailure::Denied(PublicFailure::new(
                        409,
                        "The bot's chat moved",
                    )));
                }
                // A legacy task adopts the first sender who extends it, so that
                // new output does not inherit the legacy bot-wide grant.
                sqlx::query(
                    "UPDATE public.rakazo_runs
                     SET user_id = $2, space_id = $3, created_at = COALESCE(created_at, updated_at)
                     WHERE run_id = $1 AND user_id IS NULL AND (task_id IS NULL OR task_id = $1)",
                )
                .bind(source_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .execute(&mut *tx)
                .await?;
                let prior_created_at: DateTime<Utc> = newest.try_get("created_at")?;
                now = now.max(prior_created_at + chrono::TimeDelta::microseconds(1));
                task_id = prior.id;
                if let Some(queued_prompt) = newest.try_get::<Option<String>, _>("queued_prompt")? {
                    // A claim must see either both prompts or just its original input.
                    let idle = sqlx::query(
                        "SELECT id FROM public.rakazo_jobs WHERE key = $1 AND task = 'run.continue'
                           AND attempts = 0 AND locked_by IS NULL FOR UPDATE",
                    )
                    .bind(format!("run:{}", prior.latest_run_id))
                    .fetch_optional(&mut *tx)
                    .await?;
                    if idle.is_some() {
                        run_id = prior.latest_run_id;
                        now = now.max(
                            sqlx::query_scalar("SELECT clock_timestamp()")
                                .fetch_one(&mut *tx)
                                .await?,
                        );
                        joined_prompt = Some(queued_prompt);
                    }
                }
            }
        }
        let counter_row = sqlx::query(SEQ_COUNTER_SQL)
            .bind(&thread_id)
            .fetch_one(&mut *tx)
            .await?;
        let counter: i32 = counter_row.try_get("counter").map_err(db_err)?;
        let max_seq: i32 = counter_row.try_get("max_seq").map_err(db_err)?;
        let next_counter = counter.max(max_seq + 1) + 1;
        let alloc_row = sqlx::query(ALLOC_SEQ_SQL)
            .bind(&thread_id)
            .bind(next_counter)
            .fetch_one(&mut *tx)
            .await?;
        let seq_i32: i32 = alloc_row.try_get("seq").map_err(db_err)?;
        let role = enum_to_text(&MessageRole::User).unwrap_or_else(|| "user".into());
        let insert_result = sqlx::query(INSERT_MESSAGE_SQL)
            .bind(&message_id)
            .bind(&thread_id)
            .bind(seq_i32)
            .bind(&role)
            .bind(&blocks_text)
            .bind(input.target.bot_id.as_deref())
            .bind(actor.user_id.as_str())
            .bind(reply_to.as_deref())
            .bind(reply_quote.as_deref())
            .bind(&reply_quotes_text)
            .bind(&run_id)
            .bind(input.client_nonce.as_deref())
            .bind(&search_tokens)
            .bind(now)
            .execute(&mut *tx)
            .await;
        // M1: an unlocked writer (TS-format) may have committed the
        // same nonce between our probe and insert. On the nonce
        // unique constraint, roll back and return the winner's
        // receipt; a missing winner propagates the original error.
        if let Err(err) = insert_result {
            let nonce_clash = matches!(
                &err,
                sqlx::Error::Database(db)
                    if db.code().as_deref() == Some("23505")
                        && db.constraint() == Some("messages_threadId_clientNonce_key")
            );
            if nonce_clash
                && public.is_none()
                && let Some(nonce) = &input.client_nonce
            {
                tx.rollback().await?;
                if let Some(replay) = self.replay_send(actor, &thread_id, nonce).await? {
                    return Ok(replay);
                }
            }
            return Err(db_err(err).into());
        }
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
        // TOOL-11 (T11-15/T11-16): a typed message may
        // answer or retire the sender's waiting question
        // instead of starting a run. The message is
        // already stored above and becomes the answer's
        // answerMessageId; no new run of its own is made.
        let mut answered_existing = false;
        if public.is_none() {
            let outcome = rakazo_db::run_input::text_answer::handle_text_send_in(
                &mut tx,
                self.content_ring.as_ref(),
                &rakazo_db::run_input::text_answer::TextSendInput {
                    space_id: actor.space_id.as_str(),
                    thread_id: &thread_id,
                    bot_id: input.target.bot_id.as_deref(),
                    answered_by: actor.user_id.as_str(),
                    answer: &resolved_text,
                    answer_message_id: &message_id,
                    before_message_seq: seq_i32,
                    reply_to_message_id: reply_to.as_deref(),
                },
            )
            .await
            .map_err(|error| PgStoreError::Db(error.to_string()))?;
            if let Some(answered) = outcome.answered {
                sqlx::query("UPDATE messages SET \"runId\" = $1 WHERE id = $2")
                    .bind(&answered.run_id)
                    .bind(&message_id)
                    .execute(&mut *tx)
                    .await?;
                task_id = answered.task_id;
                run_id = answered.run_id;
                answered_existing = true;
            }
        }
        // Keep the run and its wake atomic with the chat message.
        if !answered_existing
            && let Some(bot_id) = &input.target.bot_id
        {
            let location = rakazo_auth::content_crypto::ContentLocation {
                table: "rakazo_runs".to_owned(),
                column: "prompt".to_owned(),
                row_id: run_id.clone(),
                owner: thread_id.clone(),
            };
            let joining = joined_prompt.is_some();
            let prompt = match joined_prompt {
                Some(prior) => {
                    let prior = match &self.content_ring {
                        Some(ring) => {
                            rakazo_auth::content_rows::open_mirror_prompt(ring, &location, &prior)
                                .map_err(|_| {
                                PgStoreError::Db("Queued prompt could not be opened".into())
                            })?
                        }
                        None if rakazo_auth::content_crypto::is_ciphertext(&prior) => {
                            return Err(PgStoreError::Db(
                                "Queued prompt encryption is unavailable".into(),
                            )
                            .into());
                        }
                        None => prior,
                    };
                    format!("{prior}\n\n{prompt}")
                }
                None => prompt,
            };
            let sealed_prompt = match &content_key {
                Some(key) => rakazo_auth::content_rows::seal_mirror_prompt(key, &location, &prompt),
                None => prompt,
            };
            if joining {
                sqlx::query(
                    "UPDATE public.rakazo_runs SET prompt=$2, updated_at=GREATEST(updated_at, $3)
                     WHERE run_id=$1",
                )
                .bind(&run_id)
                .bind(&sealed_prompt)
                .bind(now)
                .execute(&mut *tx)
                .await?;
            } else {
                sqlx::query(
                    "INSERT INTO public.rakazo_runs
                     (run_id, bot_id, thread_id, prompt, model_provider, model_id, status, status_history,
                      task_id, space_id, user_id, created_at, updated_at, trigger)
                     VALUES ($1,$2,$3,$4,$5,$6,'queued','[\"queued\"]'::jsonb,$7,$8,$9,$10,$10,$11)",
                )
                .bind(&run_id)
                .bind(bot_id)
                .bind(&thread_id)
                .bind(&sealed_prompt)
                .bind(public.as_ref().map(|dispatch| dispatch.model.0))
                .bind(public.as_ref().map(|dispatch| dispatch.model.1))
                .bind(&task_id)
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .bind(now)
                .bind(if public.is_some() { "api" } else { user_trigger })
                .execute(&mut *tx)
                .await?;
                if public.is_none() {
                    sqlx::query(
                        "UPDATE public.rakazo_runs
                         SET status='cancelled', status_history = status_history || '\"cancelled\"'::jsonb,
                             updated_at=GREATEST(updated_at, clock_timestamp())
                         WHERE thread_id=$1 AND bot_id=$2 AND user_id=$3 AND space_id=$4
                           AND status='queued' AND trigger IN ('user', 'reaction') AND run_id <> $5",
                    )
                    .bind(&thread_id)
                    .bind(bot_id)
                    .bind(actor.user_id.as_str())
                    .bind(actor.space_id.as_str())
                    .bind(&run_id)
                    .execute(&mut *tx)
                    .await?;
                }
                sqlx::query(rakazo_db::ENQUEUE_JOB_SQL)
                    .bind("run.continue")
                    .bind(serde_json::json!({ "runId": run_id }))
                    .bind(None::<String>)
                    .bind(now)
                    .bind(None::<i32>)
                    .bind(Some(format!("run:{run_id}")))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        // H8: durable thread event in the same transaction (TS
        // `appendEventInTransaction` on send). Seq allocates from the
        // thread counter with the legacy max-seq guard, mirroring the
        // message seq allocation above; the row is locked by
        // the chat admission query. Payload seals under the events spec when a
        // key is configured (H1b helpers).
        {
            let seq_row = sqlx::query(
                r#"SELECT GREATEST(t."nextEventSeq", COALESCE((SELECT MAX(seq) + 1 FROM events WHERE "threadId" = $1), 0)) AS next_seq,
                          t."botId" AS thread_bot_id
                   FROM threads t WHERE t.id = $1"#,
            )
            .bind(&thread_id)
            .fetch_one(&mut *tx)
            .await?;
            let event_seq: i32 = seq_row.try_get("next_seq").map_err(db_err)?;
            appended_event_seq = Some(event_seq);
            sqlx::query(r#"UPDATE threads SET "nextEventSeq" = $2 WHERE id = $1"#)
                .bind(&thread_id)
                .bind(event_seq + 1)
                .execute(&mut *tx)
                .await?;
            let event_id = new_id("evt");
            let event_bot_id = input
                .target
                .bot_id
                .clone()
                .or_else(|| seq_row.try_get("thread_bot_id").ok().flatten())
                .unwrap_or_else(|| thread_id.clone());
            let mut payload_value = serde_json::json!({
                "messageId": message_id,
                "role": "user",
                "blocks": serde_json::to_value(&blocks).unwrap_or(serde_json::Value::Null),
                "author": {
                    "id": actor.user_id.as_str(),
                    "name": actor.email.clone(),
                },
            });
            if input.target.bot_id.is_some()
                && let Some(obj) = payload_value.as_object_mut()
            {
                obj.insert("runIds".to_owned(), serde_json::json!([run_id]));
            }
            let payload_value = match &content_key {
                Some(key) => rakazo_auth::content_rows::seal_event_payload(
                    key,
                    &rakazo_auth::content_crypto::ContentLocation {
                        table: "events".to_string(),
                        column: "payload".to_string(),
                        row_id: event_id.clone(),
                        owner: thread_id.clone(),
                    },
                    &payload_value,
                ),
                None => payload_value,
            };
            sqlx::query(
                r#"INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId", "createdAt")
                   VALUES ($1,$2,$3,$4,$5,'thread.message.created',$6,$7,$8)"#,
            )
            .bind(&event_id)
            .bind(actor.space_id.as_str())
            .bind(&thread_id)
            .bind(&event_bot_id)
            .bind(event_seq)
            .bind(&payload_value)
            .bind(if input.target.bot_id.is_some() {
                Some(run_id.as_str())
            } else {
                None
            })
            .bind(now)
            .execute(&mut *tx)
            .await?;
        }
        let task = if let Some(dispatch) = public {
            let snapshot =
                read_public_task(&mut *tx, &task_id, actor.user_id.as_str(), dispatch.key_id)
                    .await?;
            Some(PublicFailure::scoped_task(snapshot).map_err(SendFailure::Denied)?)
        } else {
            None
        };
        tx.commit().await?;
        // TOOL-11: the answered waiting run resumes.
        if answered_existing {
            rakazo_db::chat_blocks::wake_run(&self.pool, &run_id).await;
        }
        // H8: wake subscribers after commit (TS `notifyRealtime`); a
        // lost notification is recoverable from the persisted cursor.
        if let Some(event_seq) = appended_event_seq {
            let notify_payload = serde_json::json!({
                "topic": format!("thread:{thread_id}"),
                "payload": serde_json::json!({ "cursor": event_seq }).to_string(),
            })
            .to_string();
            let pool = self.pool.clone();
            let notify = async move {
                let query = sqlx::query("SELECT pg_notify('rakazo_events', $1)")
                    .bind(&notify_payload)
                    .execute(&pool);
                if !matches!(
                    tokio::time::timeout(rakazo_db::error::CHECKOUT_TIMEOUT, query).await,
                    Ok(Ok(_))
                ) {
                    tracing::warn!(
                        class = "notification",
                        "thread realtime notification failed"
                    );
                }
            };
            if task.is_some() {
                tokio::spawn(notify);
            } else {
                notify.await;
            }
        }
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
            reply_to_message_id: reply_to,
            reply_quote,
            reply_quotes: picked_quotes.filter(|quotes| !quotes.is_empty()),
            reply_preview: None,
            run_id: None,
            call_id: None,
            created_at: iso_of(now),
        };
        Ok(SentMessage {
            receipt: ThreadSendOutput {
                task_id,
                run_id,
                seq,
                run_ids: None,
            },
            message: Some(message),
            task,
        })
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
        let mut tx = self.pool.begin().await?;
        if lock_membership(&mut tx, actor).await?.is_none()
            || !lock_chat(&mut tx, actor, &thread_id, false).await?
        {
            return not_found();
        }
        if let Some(message_id) = &input.message_id {
            let row = sqlx::query(MESSAGE_SEQ_BY_ID_SQL)
                .bind(message_id)
                .bind(&thread_id)
                .bind(actor.space_id.as_str())
                .bind(actor.user_id.as_str())
                .bind(false)
                .fetch_optional(&mut *tx)
                .await?;
            let seq_row = spi_ok(row)?;
            let seq: i32 = seq_row.try_get(0).map_err(db_err)?;
            sqlx::query(MARK_UNREAD_WITH_MESSAGE_SQL)
                .bind(&thread_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(seq - 1)
                .execute(&mut *tx)
                .await?;
        } else {
            let latest_row = sqlx::query(LATEST_SEQ_SQL)
                .bind(&thread_id)
                .fetch_one(&mut *tx)
                .await?;
            let latest: i32 = latest_row.try_get(0).map_err(db_err)?;
            sqlx::query(MARK_UNREAD_PLAIN_SQL)
                .bind(&thread_id)
                .bind(actor.user_id.as_str())
                .bind(actor.space_id.as_str())
                .bind(latest)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(OkOutput { ok: true })
    }

    /// Resolve a live target in the caller's current space, retaining SQL errors.
    pub async fn resolve_subscribe_thread(
        &self,
        actor: &Actor,
        bot_id: Option<&str>,
        group_id: Option<&str>,
        thread_id: Option<&str>,
    ) -> Result<Option<(String, String, String)>, sqlx::Error> {
        Ok(
            resolve_chat(&self.pool, actor, bot_id, group_id, thread_id, false)
                .await?
                .map(|chat| {
                    (
                        chat.thread_id,
                        chat.bot_id,
                        actor.space_id.as_str().to_owned(),
                    )
                }),
        )
    }

    /// `spaces.list` (TS `spaceNavigationDto` over the membership
    /// rows): every space the actor belongs to, the actor's current
    /// space as `current`. Not a member of the current space reads
    /// `NotFound` (TS `IsolationError`); there is no auto-provisioned
    /// actor row on PG.
    /// `spaces.list` over Postgres (ORG-8): the caller's
    /// home-organization memberships plus guest memberships
    /// elsewhere, every query bound to those ids, one
    /// repeatable-read transaction for the whole list.
    pub async fn list_spaces(
        &self,
        actor: &Actor,
        avatar_files: bool,
    ) -> PgStoreResult<SpaceNavigation> {
        use rakazo_db::system_tx::{Isolation, begin};
        let user_id = actor.user_id.as_str();
        let actor_space = actor.space_id.as_str();
        // Phase A: home organization and the listed
        // memberships (system transaction, ids by caller).
        let memberships = {
            let mut tx = begin(&self.pool, "list a member's spaces", Isolation::ReadCommitted)
                .await
                .map_err(db_err)?;
            let organization_id = rakazo_db::organizations::home_organization_id(
                &mut tx,
                user_id,
                actor_space,
            )
            .await
            .map_err(|error| match error {
                rakazo_db::organization_members::OrgError::NotFound => PgStoreError::NotFound,
                rakazo_db::organization_members::OrgError::Database(error) => db_err(error),
                _ => PgStoreError::Db("home organization lookup failed".into()),
            })?;
            let rows = rakazo_db::space_navigation::memberships(&mut tx, user_id, &organization_id)
                .await
                .map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            rows
        };
        let space_ids: Vec<String> = memberships.iter().map(|m| m.space_id.clone()).collect();
        let current_membership = memberships
            .iter()
            .find(|m| m.space_id == actor_space)
            .ok_or(PgStoreError::NotFound)?;
        let current_name = current_membership.name.clone();
        // Viewer threads are ensured before the read-only
        // snapshot (it writes).
        for space_id in &space_ids {
            ensure_member_threads(&self.pool, space_id, user_id, None, false).await?;
        }
        // Phase B: one repeatable-read, read-only system
        // transaction for every fact of the answer.
        let mut tx = self
            .pool
            .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .await
            .map_err(db_err)?;
        {
            use sqlx::ConnectOptions;
            rakazo_db::system_tx::apply_system_context(
                &mut tx,
                self.pool.connect_options().to_url_lossy().as_str(),
                "list a member's spaces",
            )
            .await
            .map_err(db_err)?;
        }
        let facts = rakazo_db::space_navigation::facts(&mut tx, &space_ids)
            .await
            .map_err(db_err)?;
        let sections = rakazo_db::space_navigation::sections(&mut tx, &space_ids)
            .await
            .map_err(db_err)?;
        let channels =
            rakazo_db::space_navigation::channels(&mut tx, &space_ids, user_id)
                .await
                .map_err(db_err)?;
        let group_rows = rakazo_db::group_rows::group_rows(
            &mut tx,
            &space_ids,
            user_id,
            rakazo_db::group_rows::GroupFilter::Open,
        )
        .await
        .map_err(|error| match error {
            rakazo_db::groups::GroupError::Database(inner) => db_err(inner),
            other => PgStoreError::Db(other.to_string()),
        })?;
        // Bots of every listed space in one query: full
        // rows for the current space, short form elsewhere
        // (and for the current space inside `spaces[]`).
        let bot_rows = sqlx::query(sqlx::AssertSqlSafe(list_space_bots_sql()))
            .bind(&space_ids)
            .bind(user_id)
            .fetch_all(&mut *tx)
            .await?;
        let mut full_bots: Vec<Bot> = Vec::new();
        let mut short_bots: Vec<SpaceBot> = Vec::new();
        for row in &bot_rows {
            if !Self::bot_row_has_chat(row)? {
                continue;
            }
            let bot = self
                .row_to_bot_with_source(
                    row,
                    rakazo_db::content_read::ContentSource::Transaction(&mut tx),
                )
                .await?;
            let mut short = Self::space_bot_dto(&bot);
            // TS `rosterUpdatedAt`: newest message wins.
            if let Some(latest) = optional_utc_timestamp(row, "latest_created_at").map_err(db_err)? {
                short.updated_at = iso_of(latest);
            }
            if bot.space_id == actor_space {
                full_bots.push(bot);
            }
            short_bots.push(short);
        }
        let listed_have_content = space_ids
            .iter()
            .any(|id| facts.get(id).is_some_and(|f| f.has_content()));
        let first_bot_due = if listed_have_content {
            false
        } else {
            !rakazo_db::space_navigation::person_has_chats(&mut tx, user_id, actor_space)
                .await
                .map_err(db_err)?
        };
        tx.commit().await.map_err(db_err)?;

        let stale_claim_before = Utc::now() - chrono::Duration::minutes(5);
        let mut spaces: Vec<Space> = Vec::with_capacity(memberships.len());
        let mut paused_spaces: std::collections::HashSet<String> = std::collections::HashSet::new();
        for membership in &memberships {
            let space_facts = facts.get(&membership.space_id).copied().unwrap_or_default();
            let owner = rakazo_db::lifecycle_mail::is_owner_role(&membership.role);
            if membership.paused_at.is_some() {
                paused_spaces.insert(membership.space_id.clone());
            }
            spaces.push(Space {
                id: pg_id(&membership.space_id),
                name: membership.name.clone(),
                is_default: membership.is_default && owner,
                has_content: space_facts.has_content(),
                can_rename: Some(owner && membership.deleting_at.is_none()),
                can_delete: Some(
                    owner
                        && !membership.is_default
                        && memberships.len() > 1
                        && membership
                            .deleting_at
                            .is_none_or(|deleting| deleting < stale_claim_before),
                ),
                shared: Some(space_facts.member_count > 1),
                has_guests: Some(space_facts.has_guests),
                bot_count: Some(space_facts.bot_count),
                bots: short_bots
                    .iter()
                    .filter(|bot| bot.space_id.as_str() == membership.space_id)
                    .cloned()
                    .collect(),
                groups: group_rows
                    .iter()
                    .filter(|group| group.space_id == membership.space_id)
                    .map(Self::nav_space_group)
                    .collect(),
                external_conversations: channels
                    .iter()
                    .filter(|c| c.space_id.as_str() == membership.space_id)
                    .cloned()
                    .collect(),
                bot_sections: sections
                    .get(&membership.space_id)
                    .cloned()
                    .unwrap_or_default(),
            });
        }
        let mut navigation = SpaceNavigation {
            current: SpaceNavigationCurrent {
                id: pg_id(actor_space),
                name: current_name,
                bots: full_bots
                    .iter()
                    .map(|bot| serde_json::to_value(bot).expect("Bot serializes"))
                    .collect(),
                groups: group_rows
                    .iter()
                    .filter(|group| group.space_id == actor_space)
                    .map(Self::nav_group)
                    .collect(),
                external_conversations: channels
                    .iter()
                    .filter(|c| c.space_id.as_str() == actor_space)
                    .cloned()
                    .collect(),
                bot_sections: sections.get(actor_space).cloned().unwrap_or_default(),
            },
            spaces,
            first_bot_due,
        };
        if avatar_files {
            Self::with_avatar_files(&mut navigation, &paused_spaces);
        }
        Ok(navigation)
    }

    /// One group row in the full `Group` form (N4).
    fn nav_group(row: &rakazo_db::group_rows::GroupRow) -> Group {
        Group {
            id: pg_id(&row.id),
            space_id: pg_id(&row.space_id),
            name: row.name.clone(),
            pinned: row.pinned,
            section_id: row.section_id.as_deref().map(pg_id),
            archived_at: row.archived_at.map(iso_of),
            members: row.members.iter().map(Self::nav_member).collect(),
            thread_id: pg_id(&row.thread_id),
            preview: row.preview.clone(),
            unread: row.unread,
            snoozed_until: Some(row.snoozed_until.map(iso_of)),
            updated_at: iso_of(row.updated_at),
            created_at: iso_of(row.created_at),
        }
    }

    /// One group row in the short `SpaceGroup` form (N5).
    fn nav_space_group(row: &rakazo_db::group_rows::GroupRow) -> SpaceGroup {
        SpaceGroup {
            id: pg_id(&row.id),
            space_id: pg_id(&row.space_id),
            name: row.name.clone(),
            pinned: row.pinned,
            section_id: row.section_id.as_deref().map(pg_id),
            members: row.members.iter().map(Self::nav_member).collect(),
            preview: row.preview.clone(),
            unread: row.unread,
            snoozed_until: Some(row.snoozed_until.map(iso_of)),
            updated_at: iso_of(row.updated_at),
        }
    }

    fn nav_member(member: &rakazo_db::group_rows::GroupMemberRow) -> GroupMember {
        GroupMember {
            bot_id: pg_id(&member.bot_id),
            name: member.name.clone(),
            color: member.color.clone(),
            avatar_set: member.avatar_set.clone(),
            status: Some(member.status.clone()),
        }
    }

    /// TS `withAvatarFiles` (N9/N10): picture colors become
    /// file URLs, except in paused spaces.
    fn with_avatar_files(
        navigation: &mut SpaceNavigation,
        paused_spaces: &std::collections::HashSet<String>,
    ) {
        fn roster(space_id: &str, bot_id: &str, color: &str) -> String {
            crate::store_pg::roster_avatar_file(space_id, bot_id, color)
        }
        fn group_members(space_id: &str, group: &mut Group) {
            for member in &mut group.members {
                member.color = roster(space_id, member.bot_id.as_str(), &member.color.clone());
            }
        }
        let current_id = navigation.current.id.as_str().to_owned();
        if !paused_spaces.contains(&current_id) {
            for bot in &mut navigation.current.bots {
                if let Some(object) = bot.as_object_mut() {
                    let bot_id = object
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_owned();
                    if let Some(color) = object.get("color").and_then(serde_json::Value::as_str) {
                        let replaced = roster(&current_id, &bot_id, color);
                        object.insert("color".into(), serde_json::Value::String(replaced));
                    }
                }
            }
            for group in &mut navigation.current.groups {
                group_members(&current_id.clone(), group);
            }
        }
        for space in &mut navigation.spaces {
            let space_id = space.id.as_str().to_owned();
            if paused_spaces.contains(&space_id) {
                continue;
            }
            for bot in &mut space.bots {
                bot.color = roster(&space_id, bot.id.as_str(), &bot.color.clone());
            }
            for group in &mut space.groups {
                for member in &mut group.members {
                    member.color =
                        roster(&space_id, member.bot_id.as_str(), &member.color.clone());
                }
            }
        }
    }

    /// `spaces.get` store lookup (no TS procedure by this name; same
    /// `Space` schema `spaces.create` returns). Membership required.
    pub async fn get_space(&self, actor: &Actor, input: &SpaceIdInput) -> PgStoreResult<Space> {
        let row = sqlx::query(SPACE_FOR_MEMBER_SQL)
            .bind(input.space_id.as_str())
            .bind(actor.user_id.as_str())
            .fetch_optional(&self.pool)
            .await?;
        let Some(row) = row else {
            return not_found();
        };
        let space_id: String = row.try_get("space_id").map_err(db_err)?;
        let name: String = row.try_get("name").map_err(db_err)?;
        let is_default: bool = row.try_get("is_default").map_err(db_err)?;
        let parts = self.space_parts(actor, &space_id).await?;
        Ok(Self::space_from_parts(&space_id, name, is_default, parts))
    }

    /// One space's bots (SpaceBot DTOs), groups, sections and member
    /// count — the shared assembly behind list/get/create.
    async fn space_parts(&self, actor: &Actor, space_id: &str) -> PgStoreResult<SpaceParts> {
        ensure_member_threads(&self.pool, space_id, actor.user_id.as_str(), None, false).await?;
        let bot_rows = sqlx::query(sqlx::AssertSqlSafe(list_bots_sql()))
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .bind(false)
            .fetch_all(&self.pool)
            .await?;
        let mut bots: Vec<SpaceBot> = Vec::with_capacity(bot_rows.len());
        for row in &bot_rows {
            if Self::bot_row_has_chat(row)? {
                bots.push(Self::space_bot_dto(&self.row_to_bot(row).await?));
            }
        }
        let groups = self.space_groups(actor, space_id).await?;
        let section_rows = sqlx::query(SPACE_SECTIONS_SQL)
            .bind(space_id)
            .fetch_all(&self.pool)
            .await?;
        let mut sections: Vec<rakazo_contracts::spaces::BotSection> =
            Vec::with_capacity(section_rows.len());
        for row in &section_rows {
            let created = optional_utc_timestamp(row, "created_at").map_err(db_err)?;
            let updated = optional_utc_timestamp(row, "updated_at").map_err(db_err)?;
            sections.push(rakazo_contracts::spaces::BotSection {
                id: pg_id(&row.try_get::<String, _>("id").map_err(db_err)?),
                name: row.try_get("name").map_err(db_err)?,
                position: i64::from(row.try_get::<i32, _>("position").map_err(db_err)?),
                created_at: created.map(iso_of).unwrap_or_default(),
                updated_at: updated.map(iso_of).unwrap_or_default(),
            });
        }
        let count_row = sqlx::query(SPACE_MEMBER_COUNT_SQL)
            .bind(space_id)
            .fetch_one(&self.pool)
            .await?;
        let member_count: i64 = count_row.try_get("member_count").map_err(db_err)?;
        Ok(SpaceParts {
            bots,
            groups,
            sections,
            member_count,
        })
    }

    /// Group drafts of one space (non-archived, id order like the
    /// in-memory map iteration), preview/unread derived like bots.
    async fn space_groups(&self, actor: &Actor, space_id: &str) -> PgStoreResult<Vec<GroupDraft>> {
        let mut conn = self.pool.acquire().await?;
        self.space_groups_on(&mut conn, actor, space_id, None).await
    }

    pub(crate) async fn active_groups_on(
        &self,
        conn: &mut sqlx::PgConnection,
        actor: &Actor,
        group_id: Option<&str>,
    ) -> PgStoreResult<Vec<Group>> {
        let drafts = self
            .space_groups_on(conn, actor, actor.space_id.as_str(), group_id)
            .await?;
        Ok(drafts.iter().map(GroupDraft::to_group).collect())
    }

    async fn space_groups_on(
        &self,
        conn: &mut sqlx::PgConnection,
        actor: &Actor,
        space_id: &str,
        group_id: Option<&str>,
    ) -> PgStoreResult<Vec<GroupDraft>> {
        let rows = sqlx::query(SPACE_GROUPS_SQL)
            .bind(space_id)
            .bind(actor.user_id.as_str())
            .bind(group_id)
            .fetch_all(&mut *conn)
            .await?;
        let mut drafts: Vec<GroupDraft> = Vec::with_capacity(rows.len());
        for row in &rows {
            let stored_id = |id: String| {
                Id::new(id)
                    .map_err(|_| PgStoreError::Db("stored group identifier is invalid".into()))
            };
            let preview = self
                .preview_from_row(
                    row,
                    rakazo_db::content_read::ContentSource::Transaction(&mut *conn),
                )
                .await?;
            let snoozed = optional_utc_timestamp(row, "read_snoozed_until").map_err(db_err)?;
            let sqlx::types::Json(mut members) =
                row.try_get::<sqlx::types::Json<Vec<GroupMember>>, _>("members")?;
            for member in &mut members {
                member.avatar_set =
                    enum_to_text(&resolve_bot_avatar_set(member.avatar_set.as_deref()));
            }
            let created = utc_timestamp(row, "created_at").map_err(db_err)?;
            let updated = utc_timestamp(row, "updated_at").map_err(db_err)?;
            drafts.push(GroupDraft {
                id: stored_id(row.try_get("id")?)?,
                space_id: stored_id(row.try_get("space_id")?)?,
                name: row.try_get("name").map_err(db_err)?,
                pinned: row.try_get::<bool, _>("pinned").map_err(db_err)?,
                section_id: row
                    .try_get::<Option<String>, _>("section_id")?
                    .map(stored_id)
                    .transpose()?,
                thread_id: stored_id(row.try_get("thread_id")?)?,
                preview,
                unread: row.try_get::<bool, _>("read_unread").map_err(db_err)?,
                snoozed_until: snoozed.map(|ts| Some(iso_of(ts))),
                updated_at: iso_of(updated),
                created_at: iso_of(created),
                members,
            });
        }
        Ok(drafts)
    }

    /// `Space` DTO from assembled parts (mirrors the in-memory
    /// `space_dto` flags: rename/delete always allowed, guests never,
    /// shared = more than one member).
    fn space_from_parts(
        space_id: &str,
        name: String,
        is_default: bool,
        parts: SpaceParts,
    ) -> Space {
        let has_content = !parts.bots.is_empty() || !parts.groups.is_empty();
        Space {
            id: pg_id(space_id),
            name,
            is_default,
            has_content,
            can_rename: Some(true),
            can_delete: Some(true),
            shared: Some(parts.member_count > 1),
            has_guests: Some(false),
            bot_count: Some(parts.bots.len() as i64),
            bots: parts.bots,
            groups: parts
                .groups
                .iter()
                .map(GroupDraft::to_space_group)
                .collect(),
            external_conversations: Vec::new(),
            bot_sections: parts.sections,
        }
    }

    /// `SpaceBot` pick of a full bot row (mirrors `store::space_bot_dto`).
    fn space_bot_dto(bot: &Bot) -> SpaceBot {
        SpaceBot {
            id: pg_id(&bot.id),
            space_id: pg_id(&bot.space_id),
            name: bot.name.clone(),
            title: bot.title.clone(),
            color: bot.color.clone(),
            avatar_set: bot.avatar_set.and_then(|s| enum_to_text(&s)),
            notify_on_finish: bot.notify_on_finish,
            pinned: bot.pinned,
            section_id: bot.section_id.as_deref().map(pg_id),
            unread: bot.unread,
            snoozed_until: bot.snoozed_until.clone(),
            parent_bot_id: bot.parent_bot_id.as_deref().map(pg_id),
            preview: bot.preview.clone(),
            status: bot.status.clone(),
            thread_status: bot.thread_status.clone(),
            run_error_id: bot.run_error_id.as_deref().map(pg_id),
            updated_at: bot.updated_at.clone(),
            conversation_mode: bot.conversation_mode,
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
const OLDER_MESSAGE_EXISTS_SQL: &str = concat!(
    r#"SELECT EXISTS (SELECT 1 FROM messages m JOIN threads t ON t.id = m."threadId"
       WHERE t.id = $1 AND m.seq < $2 AND "#,
    conversation_visible_sql!("$3", "$4", "TRUE"),
    ")",
);

fn clamp_i32(v: i64) -> i32 {
    i32::try_from(v).unwrap_or(i32::MAX)
}

/// Wire id for space DTOs (mirrors `store::id_of`).
fn pg_id(value: &str) -> Id {
    Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("unknown").expect("non-empty"))
}

/// Assembled pieces of one `Space` DTO before flag folding.
#[derive(Clone)]
struct SpaceParts {
    bots: Vec<SpaceBot>,
    groups: Vec<GroupDraft>,
    sections: Vec<rakazo_contracts::spaces::BotSection>,
    member_count: i64,
}

/// One group row folded into both DTO flavors (`SpaceGroup` inside
/// `Space`, full `Group` inside navigation `current`).
#[derive(Clone)]
struct GroupDraft {
    id: Id,
    space_id: Id,
    name: String,
    pinned: bool,
    section_id: Option<Id>,
    thread_id: Id,
    preview: String,
    unread: bool,
    snoozed_until: Option<Option<String>>,
    updated_at: String,
    created_at: String,
    members: Vec<GroupMember>,
}

impl GroupDraft {
    fn to_space_group(&self) -> SpaceGroup {
        SpaceGroup {
            id: self.id.clone(),
            space_id: self.space_id.clone(),
            name: self.name.clone(),
            pinned: self.pinned,
            section_id: self.section_id.clone(),
            members: self.members.clone(),
            preview: self.preview.clone(),
            unread: self.unread,
            snoozed_until: self.snoozed_until.clone(),
            updated_at: self.updated_at.clone(),
        }
    }

    fn to_group(&self) -> Group {
        Group {
            id: self.id.clone(),
            space_id: self.space_id.clone(),
            name: self.name.clone(),
            pinned: self.pinned,
            section_id: self.section_id.clone(),
            archived_at: None,
            members: self.members.clone(),
            thread_id: self.thread_id.clone(),
            preview: self.preview.clone(),
            unread: self.unread,
            snoozed_until: self.snoozed_until.clone(),
            updated_at: self.updated_at.clone(),
            created_at: self.created_at.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_encryption_requires_valid_master_keys() {
        let ring = configured_send_keyring(
            Some("fixture encryption key".into()),
            Some("invalid master key entry".into()),
        );
        assert!(
            ring.is_err(),
            "invalid material must not select plaintext mode"
        );
        let disabled = configured_send_keyring(None, None);
        assert!(matches!(disabled, Ok(None)));
    }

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
    fn computer_switch_keys_match_ts_derivations() {
        // TS computerScopeKey / computerHomeKey (computers.ts).
        assert_eq!(
            computer_scope_key(ComputerMode::Team, "space_1", "user_1", "bot_1"),
            "team:space_1:user_1"
        );
        assert_eq!(
            computer_scope_key(ComputerMode::Dedicated, "space_1", "user_1", "bot_1"),
            "bot:bot_1"
        );
        // sha256("space_1:user_1")[..32]
        assert_eq!(
            team_computer_home_key("space_1", "user_1"),
            "team-5d127f194c584a8e03b01b8f60fffd2a"
        );
        let fallback = fallback_team_home_key("space_1", "user_1");
        assert!(fallback.starts_with("team-"), "{fallback}");
        assert_eq!(fallback.len(), "team-".len() + 32, "{fallback}");
        assert_ne!(fallback, team_computer_home_key("space_1", "user_1"));
    }

    #[test]
    fn new_computer_kind_prefers_current_then_host_then_env() {
        assert_eq!(
            new_computer_kind(Some("cloud"), Some("this-mac"), Some("docker")),
            "cloud"
        );
        assert_eq!(
            new_computer_kind(None, Some("this-mac"), Some("docker")),
            "desktop"
        );
        assert_eq!(
            new_computer_kind(None, Some("docker"), Some("podman")),
            "podman"
        );
        assert_eq!(new_computer_kind(None, None, Some("  ")), "docker");
        assert_eq!(new_computer_kind(None, None, None), "docker");
    }

    #[test]
    fn computer_switch_sql_pins_claim_guards_and_link() {
        assert!(
            BOT_FOR_SWITCH_SQL.contains("FOR UPDATE"),
            "{BOT_FOR_SWITCH_SQL}"
        );
        assert!(
            BOT_FOR_SWITCH_SQL.contains("\"spaceId\" = $2"),
            "{BOT_FOR_SWITCH_SQL}"
        );
        assert!(
            CLAIM_BOT_COMPUTER_SWITCH_SQL.contains("\"computerSwitching\" = FALSE"),
            "{CLAIM_BOT_COMPUTER_SWITCH_SQL}"
        );
        assert!(
            CLAIM_BOT_COMPUTER_SWITCH_SQL.contains("\"maintenanceId\" IS NOT NULL"),
            "{CLAIM_BOT_COMPUTER_SWITCH_SQL}"
        );
        assert!(
            ACTIVE_COMPUTER_RUN_SQL.contains("\"trigger\" <> 'helper'"),
            "{ACTIVE_COMPUTER_RUN_SQL}"
        );
        assert!(
            ACTIVE_COMPUTER_RUN_SQL.contains("\"leaseExpiresAt\" > $3"),
            "{ACTIVE_COMPUTER_RUN_SQL}"
        );
        assert!(
            TEAM_COMPUTER_OWNER_SQL.contains(space_owner_role_sql!()),
            "{TEAM_COMPUTER_OWNER_SQL}"
        );
        assert!(
            INSERT_COMPUTER_SQL.contains("ON CONFLICT DO NOTHING"),
            "{INSERT_COMPUTER_SQL}"
        );
        assert!(
            LINK_BOT_COMPUTER_SQL.contains("\"computerSwitching\" = FALSE"),
            "{LINK_BOT_COMPUTER_SQL}"
        );
        assert!(
            LINK_BOT_COMPUTER_SQL.contains("\"spaceId\" = $2"),
            "{LINK_BOT_COMPUTER_SQL}"
        );
    }

    #[test]
    fn update_sql_covers_mutable_columns_inside_space() {
        assert!(
            UPDATE_BOT_SQL.contains("\"instructionHistory\" = $6::jsonb"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(
            UPDATE_BOT_SQL.contains("\"disabledBuiltinTools\" = $25"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(
            UPDATE_BOT_SQL.contains("\"memoryScope\" = $26"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(
            UPDATE_BOT_SQL.contains("\"updatedAt\" = $27"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(
            UPDATE_BOT_SQL.contains("\"spaceId\" = $2"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(
            UPDATE_BOT_SQL.contains("\"archivedAt\" IS NULL"),
            "{UPDATE_BOT_SQL}"
        );
        assert!(LOCK_BOT_SQL.contains("FOR UPDATE"), "{LOCK_BOT_SQL}");
        assert!(
            BOT_SECTION_EXISTS_SQL.contains("\"bot_sections\""),
            "{BOT_SECTION_EXISTS_SQL}"
        );
    }

    #[test]
    fn reorder_sql_pins_active_order_and_position_write() {
        assert!(
            ACTIVE_BOT_ORDER_SQL.contains(
                "ORDER BY \"pinned\" DESC, \"position\" ASC, \"createdAt\" ASC, \"id\" ASC"
            ),
            "{ACTIVE_BOT_ORDER_SQL}"
        );
        assert!(
            ACTIVE_BOT_ORDER_SQL.contains("\"archivedAt\" IS NULL"),
            "{ACTIVE_BOT_ORDER_SQL}"
        );
        assert!(
            UPDATE_BOT_POSITION_SQL.contains("\"position\" = $2"),
            "{UPDATE_BOT_POSITION_SQL}"
        );
        assert!(
            UPDATE_BOT_POSITION_SQL.contains("\"spaceId\" = $3"),
            "{UPDATE_BOT_POSITION_SQL}"
        );
    }

    #[test]
    fn remove_sql_hard_deletes_with_tombstone() {
        assert!(
            BOT_FOR_REMOVAL_SQL.contains("FOR UPDATE"),
            "{BOT_FOR_REMOVAL_SQL}"
        );
        assert!(
            INSERT_BOT_DELETION_SQL.contains("\"bot_deletions\""),
            "{INSERT_BOT_DELETION_SQL}"
        );
        assert!(
            INSERT_BOT_DELETION_SQL.contains("ON CONFLICT"),
            "{INSERT_BOT_DELETION_SQL}"
        );
        assert!(
            DELETE_BOT_SQL.contains("\"spaceId\" = $2"),
            "{DELETE_BOT_SQL}"
        );
        assert!(
            DELETE_THREAD_MESSAGES_SQL.contains("\"messages\""),
            "{DELETE_THREAD_MESSAGES_SQL}"
        );
    }

    #[test]
    fn spaces_sql_keeps_membership_walls_and_ts_order() {
        assert!(
            SPACE_MEMBERSHIPS_SQL.contains("\"space_members\""),
            "{SPACE_MEMBERSHIPS_SQL}"
        );
        assert!(
            SPACE_MEMBERSHIPS_SQL.contains("ORDER BY sm.\"createdAt\" ASC"),
            "{SPACE_MEMBERSHIPS_SQL}"
        );
        assert!(
            SPACE_FOR_MEMBER_SQL.contains("sm.\"spaceId\" = $1"),
            "{SPACE_FOR_MEMBER_SQL}"
        );
        assert!(
            SPACE_FOR_MEMBER_SQL.contains("sm.\"userId\" = $2"),
            "{SPACE_FOR_MEMBER_SQL}"
        );
        assert!(
            SPACE_MEMBER_COUNT_SQL.contains("COUNT(*)"),
            "{SPACE_MEMBER_COUNT_SQL}"
        );
        assert!(
            SPACE_GROUPS_SQL.contains("g.\"archivedAt\" IS NULL"),
            "{SPACE_GROUPS_SQL}"
        );
        assert!(SPACE_GROUPS_SQL.contains("LATERAL"), "{SPACE_GROUPS_SQL}");
        assert!(
            SPACE_GROUPS_SQL.contains("\"chat_group_members\""),
            "{SPACE_GROUPS_SQL}"
        );
        assert!(
            SPACE_SECTIONS_SQL.contains("\"position\""),
            "{SPACE_SECTIONS_SQL}"
        );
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
    fn actor(space: &str, user: &str) -> Actor {
        Actor {
            user_id: Id::new(user.to_owned()).unwrap(),
            space_id: Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_bots_threads_roundtrip() {
        crate::pg_test_schema::with_schema(async |pool| {
        let store = PgStore::new(pool.clone()).with_content_ring(None);
        let nonce = new_id("pgtest");
        let space = format!("space-{nonce}");
        let user = format!("user-{nonce}");
        let act = actor(&space, &user);
        sqlx::query(r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
            .bind(&space).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1, $1, $2, now())"#)
            .bind(&user).bind(format!("{user}@example.com")).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("member-{user}")).bind(&space).bind(&user).execute(&pool).await.unwrap();
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $1, $1)"#)
            .bind(&space).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
               VALUES ($1, $2, $2, $1, now())"#,
        ).bind(&user).bind(&space).execute(&pool).await.unwrap();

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

        // Two messages straight into the base table shape (TS-written
        // rows are zero-based: seq 0, 1).
        for (seq, role, text) in [(0, "user", "hello"), (1, "bot", "hi there")] {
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
        assert_eq!(page.messages[0].seq, 0);
        assert_eq!(page.messages[1].seq, 1);
        assert_eq!(page.older_cursor, None);
        let fetched = store
            .get_bot(&act, &bot.id)
            .await
            .expect("get after messages");
        assert_eq!(fetched.preview, "hi there");

        // markRead: unread row before seq 0 of 1; displayed cap 0 keeps unread.
        sqlx::query(
            "INSERT INTO \"thread_reads\" (\"threadId\", \"userId\", \"spaceId\", \"unread\", \"lastReadSeq\") \
             VALUES ($1, $2, $3, TRUE, -1)",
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
            .mark_read(&act, &mark(0))
            .await
            .expect("mark_read cap");
        assert_eq!(out.unread_after_seq, Some(-1));
        let state = PgStore::read_state_in(&pool, &bot.thread_id, &user)
            .await
            .expect("read_state")
            .expect("row");
        assert_eq!(state.last_read_seq, 0);
        assert!(state.unread, "cap below latest keeps unread");
        let out = store
            .mark_read(&act, &mark(99))
            .await
            .expect("mark_read all");
        assert_eq!(out.unread_after_seq, Some(0));
        let state = PgStore::read_state_in(&pool, &bot.thread_id, &user)
            .await
            .expect("read_state")
            .expect("row");
        assert_eq!(state.last_read_seq, 1);
        assert!(!state.unread, "caught up clears unread");

        }).await;
    }
}
