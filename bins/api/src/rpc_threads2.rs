//! threads RPC procedures missing from `rpc_bts` (Wave 7 gap inventory,
//! `docs/wave7-contract-gaps.md` section `threads`), ported from TS:
//! - `apps/api/src/routes/threads.ts` handlers + helpers in
//!   `apps/api/src/threads/{thread-target,thread-snapshot,thread-pins,
//!   thread-reactions,thread-images,thread-retry,thread-stop,
//!   thread-read-state,chat-moved}.ts`.
//! - Call settlement and native-calendar flows in
//!   `packages/adapters/src/calls/call-request.ts` and
//!   `packages/adapters/src/personal-calendar/native-calendar.ts`.
//!
//! Procedures implemented here (the `Missing` rows only; `messages`/`send`/
//! `markRead`/`markUnread` stay in `rpc_bts`, `subscribe` stays in
//! `threads_stream`): head, get, pins, setPin, react, skipImage, stop,
//! stopHelper, retry, followUp, endCall, answerCall, clear, answer,
//! answerToolQuestion, snooze, sendWithRoutines, nativeCalendarPending,
//! nativeCalendarClaim, nativeCalendarResult.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC `{"json": ...}`
//! envelope; errors reuse `rpc::RpcError`. All procedures are `signedIn`
//! in TS: mount with [`router_with_guard`] (or [`router`], where every
//! handler answers typed 401 without an actor extension, mirroring
//! `rpc_bts`). State is the seeded in-memory [`Threads2Store`] in this
//! module (the Postgres swap replaces it behind the same seams; the
//! shared `store.rs` store is untouched).
//!
//! Deliberate in-memory simplifications vs TS (documented seams):
//! - Teaching/model gates (`assertTeachingSendAllowed`, `modelSetup` on
//!   react) are not modeled: seeded bots are always sendable.
//! - `threads.get` computer status and live progress/subagent projection
//!   are `null`/absent; group member status reads `idle`.
//! - Secret answers are not sealed to a run secret writer and tool
//!   answers are not sealed to the waiting call's key (a
//!   `sealed:`-prefixed JSON placeholder stands in); no secret is stored.
//! - Native-calendar device digest is the raw device key compared
//!   in-memory (TS stores its SHA-256 hex); run lease/session liveness
//!   checks from `privateRun` are relaxed to owner+bot matching.
//! - Routine prompt skill-reference expansion is skipped (no skills
//!   store here); the routine's stored prompt runs as-is.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::post,
};
use chrono::Utc;
use rakazo_contracts::{
    ids::{Actor, RunStatus},
    runs::{Run, RunTrigger},
    threads::{
        MessageAuthor, PinnedMessage, ThreadMessage, ThreadSendOutput, ThreadSnapshot,
        ThreadTarget, is_uuid, thread_target_problem, truncate_reply_quote,
    },
    threads_message_blocks::{
        AskStatus, CallRequestStatus, MessageBlock, MessageRole, ToolQuestionStatus,
    },
    threads_rpc::{
        AnswerCallInput, AnswerCallOutput, AnswerToolQuestionAction, AnswerToolQuestionInput,
        EndCallInput, FollowUpInput, MESSAGE_REACTIONS, MessageReaction, NativeCalendarClaimInput,
        NativeCalendarPendingInput, NativeCalendarResultInput, NativeCalendarResultOutput,
        OkOutput, ReactInput, ReactOutput, RetryInput, RetryOutput, SendWithRoutinesOutput,
        SetPinInput, SkipImageInput, SnoozeInput, StopHelperInput, ThreadAnswerInput,
        ThreadHeadOutput,
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

/// TS `THREAD_MESSAGE_PAGE_SIZE` (routes/shared.ts), the snapshot page.
pub const THREAD_MESSAGE_PAGE_SIZE: usize = 100;
/// TS `maxPins` (thread-pins.ts).
pub const MAX_PINS: usize = 20;
/// TS `MAX_SNOOZE_MS` (thread-read-state.ts): 366 days.
pub const MAX_SNOOZE_MS: i64 = 366 * 24 * 60 * 60 * 1000;
/// TS `REACTION_TURN_COOLDOWN_MS` (thread-reactions.ts).
pub const REACTION_TURN_COOLDOWN_MS: i64 = 30_000;
/// TS `BOT_SECRET_VALUE_MAX_LENGTH` (contracts bot-secrets.ts).
pub const BOT_SECRET_VALUE_MAX_LENGTH: usize = 16_384;
/// TS `NATIVE_CALENDAR_WINDOW_MS` (personal-calendar contract).
pub const NATIVE_CALENDAR_WINDOW_MS: i64 = 90_000;
/// TS `HANG_UP_PROMPT` (bots/hidden-turns.prompt.ts).
pub const HANG_UP_PROMPT: &str = "The voice call just ended because the user hung up. First call end_call with a short title for the call (leave farewell empty). Then, if anything the user asked for during the call is still unfinished, complete it now as a normal chat reply with full formatting. If nothing is pending, reply with one short sentence.";
/// TS `CALL_CLIENT_NONCE_PREFIX` (core calls/call-nonce.ts).
pub const CALL_CLIENT_NONCE_PREFIX: &str = "call:";

/// Failure classes of the in-memory store, mapped to typed RPC errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    NotFound,
    Conflict(String),
    BadRequest(String),
    /// `expectedThreadId` mismatch (TS `CHAT_MOVED`, chat-moved.ts).
    ChatMoved,
    Forbidden(&'static str),
    /// Storage failure behind the PG-backed procedures (H8).
    Storage(String),
}

impl From<crate::store::StoreError> for StoreError {
    fn from(error: crate::store::StoreError) -> Self {
        match error {
            crate::store::StoreError::NotFound => Self::NotFound,
            crate::store::StoreError::Conflict(message) => Self::Conflict(message),
            crate::store::StoreError::BadRequest(message) => Self::BadRequest(message),
            crate::store::StoreError::ChatMoved => Self::ChatMoved,
            crate::store::StoreError::Forbidden(message) => Self::Forbidden(message),
        }
    }
}

pub type StoreResult<T> = Result<T, StoreError>;

fn not_found<T>() -> StoreResult<T> {
    Err(StoreError::NotFound)
}

fn store_error(err: StoreError) -> RpcError {
    match err {
        StoreError::NotFound => RpcError {
            code: "NOT_FOUND",
            message: "Not found".into(),
            status: 404,
        },
        StoreError::Conflict(message) => RpcError {
            code: "CONFLICT",
            message,
            status: 409,
        },
        StoreError::BadRequest(message) => RpcError::bad_request(message),
        StoreError::Forbidden(message) => RpcError::forbidden(message),
        StoreError::ChatMoved => RpcError {
            code: "CHAT_MOVED",
            message: "This chat moved. Refresh and try again.".into(),
            status: 409,
        },
        StoreError::Storage(message) => RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message,
            status: 500,
        },
    }
}

pub fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Parse an RFC 3339 timestamp to epoch millis (`None` when invalid).
fn iso_to_ms(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

// -- store records --------------------------------------------------------

#[derive(Debug, Clone)]
struct BotRecord {
    space_id: String,
    name: String,
    thread_id: String,
    archived_at: Option<String>,
    color: String,
    avatar_set: Option<String>,
}

#[derive(Debug, Clone)]
struct GroupRecord {
    space_id: String,
    name: String,
    thread_id: String,
    member_bot_ids: Vec<String>,
    archived_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
struct NonceRecord {
    message_id: Option<String>,
    send_output: Option<ThreadSendOutput>,
    run_ids: Vec<String>,
}

#[derive(Debug, Clone)]
struct ThreadRecord {
    space_id: String,
    messages: Vec<ThreadMessage>,
    next_seq: i64,
    /// Latest event seq for `head`/`get` cursors; -1 until the first event.
    event_cursor: i64,
    /// (clientNonce) -> accepted submission replay (TS unique index).
    nonces: BTreeMap<String, NonceRecord>,
    /// messageId -> pin order (higher is pinned later).
    pins: BTreeMap<String, i64>,
    /// userId -> snoozed-until ISO instant (absent or None = awake).
    snoozed: BTreeMap<String, Option<String>>,
}

impl ThreadRecord {
    fn new(space_id: &str) -> Self {
        Self {
            space_id: space_id.to_owned(),
            messages: Vec::new(),
            next_seq: 0,
            event_cursor: -1,
            nonces: BTreeMap::new(),
            pins: BTreeMap::new(),
            snoozed: BTreeMap::new(),
        }
    }

    fn bump_event(&mut self) -> i64 {
        self.event_cursor += 1;
        self.event_cursor
    }
}

#[derive(Debug, Clone)]
struct RunRecord {
    id: String,
    task_id: String,
    prompt: String,
    space_id: String,
    bot_id: String,
    thread_id: String,
    user_id: String,
    status: RunStatus,
    trigger: RunTrigger,
    routine_id: Option<String>,
    routine_name: Option<String>,
    source_message_id: Option<String>,
    retry_of_run_id: Option<String>,
    client_nonce: Option<String>,
    /// The latest `run.failed` event carried `retryable: true`.
    retryable_failure: bool,
    error: Option<String>,
    created_at: String,
    created_at_ms: i64,
    completed_at: Option<String>,
}

impl RunRecord {
    fn is_active(&self) -> bool {
        matches!(
            self.status,
            RunStatus::Queued
                | RunStatus::Leased
                | RunStatus::Running
                | RunStatus::WaitingInput
                | RunStatus::WaitingTakeover
        )
    }

    fn dto(&self, retryable: Option<bool>) -> Run {
        Run {
            id: self.id.clone(),
            user_id: Some(self.user_id.clone()),
            bot_id: self.bot_id.clone(),
            thread_id: self.thread_id.clone(),
            task_id: self.task_id.clone(),
            status: self.status,
            trigger: self.trigger,
            routine_id: self.routine_id.clone(),
            routine_name: self.routine_name.clone().map(Some),
            model_provider: None,
            model_id: None,
            error: self.error.clone(),
            retryable,
            started_at: None,
            completed_at: self.completed_at.clone(),
            created_at: self.created_at.clone(),
        }
    }
}

#[derive(Debug, Clone)]
struct RoutineRecord {
    space_id: String,
    bot_id: String,
    prompt: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CalendarStatus {
    Pending,
    Claimed,
    Finished,
}

#[derive(Debug, Clone)]
struct CalendarRecord {
    id: String,
    run_id: String,
    space_id: String,
    user_id: String,
    session_id: String,
    /// Raw device key (TS stores its SHA-256 hex digest).
    device_key: String,
    operation: Value,
    status: CalendarStatus,
    expires_at_ms: i64,
    result: Option<Value>,
}

#[derive(Default)]
struct Inner {
    bots: BTreeMap<String, BotRecord>,
    groups: BTreeMap<String, GroupRecord>,
    threads: BTreeMap<String, ThreadRecord>,
    runs: BTreeMap<String, RunRecord>,
    routines: BTreeMap<String, RoutineRecord>,
    calendar: Vec<CalendarRecord>,
    counter: u64,
    pin_counter: i64,
}

impl Inner {
    fn next_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}_mem_{}", self.counter)
    }

    fn ensure_thread(&mut self, space_id: &str, thread_id: &str) {
        self.threads
            .entry(thread_id.to_owned())
            .or_insert_with(|| ThreadRecord::new(space_id));
    }
}

/// Seed shape for [`Threads2Store::seed_run`].
#[derive(Debug, Clone, Default)]
pub struct SeedRun {
    pub id: Option<String>,
    pub prompt: String,
    pub source_message_id: Option<String>,
    pub retry_of_run_id: Option<String>,
    pub client_nonce: Option<String>,
    pub routine_id: Option<String>,
    pub routine_name: Option<String>,
    pub retryable_failure: bool,
    pub error: Option<String>,
}

/// Seeded in-memory store for the Wave-9 threads procedures. Clone the
/// `Arc<Threads2Store>` into router state; all methods lock. The Postgres
/// swap replaces this store behind the handler seams later.
pub struct Threads2Store {
    inner: Mutex<Inner>,
    /// Postgres store for pins (H8): when attached, `threads.pins` and
    /// `threads.setPin` run the TS thread-pins transaction against the
    /// shared tables; other procedures stay on the fixture map.
    pg: Option<Arc<crate::store_pg::PgStore>>,
    memory: Option<Arc<crate::store::InMemoryStore>>,
}

impl Default for Threads2Store {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedKind {
    Bot {
        bot_id: String,
    },
    Group {
        group_id: String,
        group_name: String,
        member_bot_ids: Vec<String>,
    },
}

#[derive(Debug, Clone)]
struct Resolved {
    kind: ResolvedKind,
    thread_id: String,
}

impl Resolved {
    fn first_bot_id(&self) -> Option<String> {
        match &self.kind {
            ResolvedKind::Bot { bot_id } => Some(bot_id.clone()),
            ResolvedKind::Group { member_bot_ids, .. } => member_bot_ids.first().cloned(),
        }
    }
}

impl Threads2Store {
    /// A store seeded with the `rpc_bts` fixture bots
    /// (`bot_fixture_chief`/`thread_fixture_chief`,
    /// `bot_fixture_helper`/`thread_fixture_helper` in `space_fixture`).
    pub fn new() -> Self {
        let store = Self {
            inner: Mutex::new(Inner::default()),
            pg: None,
            memory: None,
        };
        store.seed_bot(
            "space_fixture",
            "bot_fixture_chief",
            "Chief",
            "thread_fixture_chief",
        );
        store.seed_bot(
            "space_fixture",
            "bot_fixture_helper",
            "Helper",
            "thread_fixture_helper",
        );
        store
    }

    /// Attach the Postgres store for the pins procedures (H8).
    pub fn with_pg(mut self, pg: Arc<crate::store_pg::PgStore>) -> Self {
        self.pg = Some(pg);
        self
    }

    pub fn with_memory(mut self, store: Arc<crate::store::InMemoryStore>) -> Self {
        self.memory = Some(store);
        self
    }

    pub fn has_pg(&self) -> bool {
        self.pg.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("store lock poisoned")
    }

    /// Seed/upsert a bot and its thread (tests, scripted boot).
    pub fn seed_bot(&self, space_id: &str, bot_id: &str, name: &str, thread_id: &str) {
        let mut inner = self.lock();
        inner.bots.insert(
            bot_id.to_owned(),
            BotRecord {
                space_id: space_id.to_owned(),
                name: name.to_owned(),
                thread_id: thread_id.to_owned(),
                archived_at: None,
                color: "#2563eb".into(),
                avatar_set: None,
            },
        );
        inner.ensure_thread(space_id, thread_id);
    }

    /// Seed/upsert a group (member bots should be seeded first for names).
    pub fn seed_group(
        &self,
        space_id: &str,
        group_id: &str,
        name: &str,
        thread_id: &str,
        member_bot_ids: &[&str],
    ) {
        let mut inner = self.lock();
        inner.groups.insert(
            group_id.to_owned(),
            GroupRecord {
                space_id: space_id.to_owned(),
                name: name.to_owned(),
                thread_id: thread_id.to_owned(),
                member_bot_ids: member_bot_ids.iter().map(|s| (*s).to_owned()).collect(),
                archived_at: None,
            },
        );
        inner.ensure_thread(space_id, thread_id);
    }

    /// Append a seeded message to a thread, recording its client nonce.
    pub fn seed_message(
        &self,
        thread_id: &str,
        role: MessageRole,
        bot_id: Option<&str>,
        author_user_id: Option<&str>,
        blocks: Vec<MessageBlock>,
        client_nonce: Option<&str>,
    ) -> ThreadMessage {
        let mut inner = self.lock();
        let space_id = inner
            .threads
            .get(thread_id)
            .map(|t| t.space_id.clone())
            .unwrap_or_else(|| "space_fixture".into());
        inner.ensure_thread(&space_id, thread_id);
        let author = author_user_id.map(|user| MessageAuthor {
            id: user.to_owned(),
            name: format!("{user}@example.com"),
        });
        let message = Self::append_message_locked(
            &mut inner,
            thread_id,
            role,
            blocks,
            bot_id.map(str::to_owned),
            author,
            None,
            None,
        );
        if let Some(nonce) = client_nonce
            && let Some(thread) = inner.threads.get_mut(thread_id)
        {
            thread.nonces.insert(
                nonce.to_owned(),
                NonceRecord {
                    message_id: Some(message.id.clone()),
                    send_output: None,
                    run_ids: Vec::new(),
                },
            );
        }
        message
    }

    /// Seed a run in a thread and return its id.
    #[allow(clippy::too_many_arguments)]
    pub fn seed_run(
        &self,
        space_id: &str,
        thread_id: &str,
        bot_id: &str,
        user_id: &str,
        status: RunStatus,
        trigger: RunTrigger,
        seed: SeedRun,
    ) -> String {
        let mut inner = self.lock();
        let run = Self::create_run_locked(
            &mut inner, space_id, thread_id, bot_id, user_id, status, trigger, seed,
        );
        run.id
    }

    /// Seed a routine usable by `threads.sendWithRoutines`.
    pub fn seed_routine(&self, space_id: &str, routine_id: &str, bot_id: &str, prompt: &str) {
        self.lock().routines.insert(
            routine_id.to_owned(),
            RoutineRecord {
                space_id: space_id.to_owned(),
                bot_id: bot_id.to_owned(),
                prompt: prompt.to_owned(),
            },
        );
    }

    /// Seed a pending native-calendar request for a device session.
    #[allow(clippy::too_many_arguments)]
    pub fn seed_calendar_request(
        &self,
        space_id: &str,
        user_id: &str,
        session_id: &str,
        device_key: &str,
        id: &str,
        run_id: &str,
        operation: Value,
        expires_in_ms: i64,
    ) {
        self.lock().calendar.push(CalendarRecord {
            id: id.to_owned(),
            run_id: run_id.to_owned(),
            space_id: space_id.to_owned(),
            user_id: user_id.to_owned(),
            session_id: session_id.to_owned(),
            device_key: device_key.to_owned(),
            operation,
            status: CalendarStatus::Pending,
            expires_at_ms: now_ms() + expires_in_ms,
            result: None,
        });
    }

    /// Current event cursor of a thread (`-1` before any event).
    pub fn thread_cursor(&self, thread_id: &str) -> i64 {
        self.lock()
            .threads
            .get(thread_id)
            .map(|t| t.event_cursor)
            .unwrap_or(-1)
    }

    /// The actor's snoozed-until instant for a thread, when set.
    pub fn snoozed_until(&self, thread_id: &str, user_id: &str) -> Option<Option<String>> {
        self.lock()
            .threads
            .get(thread_id)
            .and_then(|t| t.snoozed.get(user_id).cloned())
    }

    /// Status of a run by id (tests/diagnostics).
    pub fn run_status(&self, run_id: &str) -> Option<RunStatus> {
        self.lock().runs.get(run_id).map(|r| r.status)
    }

    /// Messages currently in a thread (tests/diagnostics).
    pub fn thread_messages_snapshot(&self, thread_id: &str) -> Vec<ThreadMessage> {
        self.lock()
            .threads
            .get(thread_id)
            .map(|t| t.messages.clone())
            .unwrap_or_default()
    }
}

// -- shared lock-held helpers ----------------------------------------------

fn author_of(actor: &Actor) -> MessageAuthor {
    MessageAuthor {
        id: actor.user_id.as_str().to_owned(),
        name: actor.email.clone(),
    }
}

/// Whether a message is exactly one reaction emoji (TS `messageReaction`).
/// What a pinned row means to the list and to the pin limit.
enum PgPin {
    Preview(PinnedMessage),
    /// Hidden or damaged for good: its slot can be reused.
    Invisible,
    /// Sealed with a key this server cannot open now. The pin stays.
    Locked,
}

/// One `messages` row as the PG pins procedures read it (blocks still
/// in stored text form; opened per row through the store's located
/// reader so sealed rows unwrap exactly like thread reads).
#[derive(Clone)]
#[allow(dead_code)] // seq rides along for TS ordering parity/debugging
struct PgPinRow {
    id: String,
    role: String,
    blocks: Value,
    trigger: Option<String>,
    pinned: bool,
}

impl PgPinRow {
    fn from_row(row: &sqlx::postgres::PgRow) -> StoreResult<Self> {
        use sqlx::Row;
        let storage = |_| pg_pin_storage_error();
        Ok(Self {
            id: row.try_get("id").map_err(storage)?,
            role: row.try_get("role").map_err(storage)?,
            blocks: row.try_get("blocks").map_err(storage)?,
            trigger: row.try_get("trigger").map_err(storage)?,
            pinned: row.try_get("pinned").map_err(storage)?,
        })
    }
}

fn pg_pin_storage_error() -> StoreError {
    StoreError::Storage("Internal Server Error".into())
}

fn is_reaction_message(message: &ThreadMessage) -> bool {
    message.blocks.len() == 1
        && matches!(&message.blocks[0], MessageBlock::Text { text, .. }
            if MESSAGE_REACTIONS.contains(&text.as_str()))
}

/// TS `canPinMessage` + `pinPreview` over the in-memory blocks.
pub(crate) fn pin_preview(message: &ThreadMessage, _pin_order: i64) -> Option<PinnedMessage> {
    pin_preview_parts(&message.id, &message.role, &message.blocks)
}

fn pin_preview_parts(
    id: &str,
    role: &MessageRole,
    blocks: &[MessageBlock],
) -> Option<PinnedMessage> {
    if id.starts_with("progress:") || id.starts_with("subagent:") {
        return None;
    }
    let is_reaction = blocks.first().is_some_and(|b| {
        matches!(b, MessageBlock::Text { text, .. } if MESSAGE_REACTIONS.contains(&text.as_str()))
    });
    if *role == MessageRole::System || is_reaction {
        return None;
    }
    if blocks
        .iter()
        .any(|b| matches!(b, MessageBlock::Delivery))
    {
        return None;
    }
    let has_content = blocks.iter().any(|b| match b {
        MessageBlock::Text { text, .. } => !text.trim().is_empty(),
        MessageBlock::Image { .. } | MessageBlock::File { .. } => true,
        _ => false,
    });
    if !has_content {
        return None;
    }
    let caption: Vec<&str> = blocks
        .iter()
        .filter_map(|b| match b {
            MessageBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text = truncate_reply_quote(caption.join(" ").trim());
    let has_image = blocks
        .iter()
        .any(|b| matches!(b, MessageBlock::Image { .. }));
    Some(PinnedMessage {
        message_id: id.to_owned(),
        text,
        image: has_image.then_some(true),
    })
}

fn reaction_string(reaction: MessageReaction) -> String {
    serde_json::to_value(reaction)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

impl Threads2Store {
    fn resolve(
        inner: &Inner,
        actor: &Actor,
        target: &ThreadTarget,
        include_archived: bool,
    ) -> StoreResult<Resolved> {
        if let Some(bot_id) = &target.bot_id {
            let bot = inner
                .bots
                .get(bot_id)
                .filter(|b| b.space_id == actor.space_id.as_str())
                .filter(|b| include_archived || b.archived_at.is_none())
                .ok_or(StoreError::NotFound)?;
            if !inner.threads.contains_key(&bot.thread_id) {
                return not_found();
            }
            return Ok(Resolved {
                kind: ResolvedKind::Bot {
                    bot_id: bot_id.clone(),
                },
                thread_id: bot.thread_id.clone(),
            });
        }
        let group_id = target.group_id.as_deref().ok_or(StoreError::NotFound)?;
        let group = inner
            .groups
            .get(group_id)
            .filter(|g| g.space_id == actor.space_id.as_str())
            .filter(|g| include_archived || g.archived_at.is_none())
            .ok_or(StoreError::NotFound)?;
        if !inner.threads.contains_key(&group.thread_id) {
            return not_found();
        }
        Ok(Resolved {
            kind: ResolvedKind::Group {
                group_id: group_id.to_owned(),
                group_name: group.name.clone(),
                member_bot_ids: group.member_bot_ids.clone(),
            },
            thread_id: group.thread_id.clone(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn append_message_locked(
        inner: &mut Inner,
        thread_id: &str,
        role: MessageRole,
        blocks: Vec<MessageBlock>,
        bot_id: Option<String>,
        author: Option<MessageAuthor>,
        reply_to_message_id: Option<String>,
        call_id: Option<String>,
    ) -> ThreadMessage {
        let id = inner.next_id("msg");
        let Some(thread) = inner.threads.get_mut(thread_id) else {
            return ThreadMessage {
                id,
                thread_id: thread_id.to_owned(),
                seq: 0,
                role,
                blocks,
                bot_id,
                author,
                reply_to_message_id,
                reply_quote: None,
                reply_quotes: None,
                reply_preview: None,
                run_id: None,
                call_id,
                created_at: now_iso(),
            };
        };
        let seq = thread.next_seq;
        thread.next_seq += 1;
        thread.bump_event();
        let message = ThreadMessage {
            id,
            thread_id: thread_id.to_owned(),
            seq,
            role,
            blocks,
            bot_id,
            author,
            reply_to_message_id,
            reply_quote: None,
            reply_quotes: None,
            reply_preview: None,
            run_id: None,
            call_id,
            created_at: now_iso(),
        };
        thread.messages.push(message.clone());
        message
    }

    #[allow(clippy::too_many_arguments)]
    fn create_run_locked(
        inner: &mut Inner,
        space_id: &str,
        thread_id: &str,
        bot_id: &str,
        user_id: &str,
        status: RunStatus,
        trigger: RunTrigger,
        seed: SeedRun,
    ) -> RunRecord {
        let id = seed.id.clone().unwrap_or_else(|| inner.next_id("run"));
        let run = RunRecord {
            task_id: inner.next_id("task"),
            prompt: seed.prompt,
            id: id.clone(),
            space_id: space_id.to_owned(),
            bot_id: bot_id.to_owned(),
            thread_id: thread_id.to_owned(),
            user_id: user_id.to_owned(),
            status,
            trigger,
            routine_id: seed.routine_id,
            routine_name: seed.routine_name,
            source_message_id: seed.source_message_id,
            retry_of_run_id: seed.retry_of_run_id,
            client_nonce: seed.client_nonce,
            retryable_failure: seed.retryable_failure,
            error: seed.error,
            created_at: now_iso(),
            created_at_ms: now_ms(),
            completed_at: None,
        };
        inner.runs.insert(id.clone(), run.clone());
        run
    }

    fn message_mut<'a>(
        inner: &'a mut Inner,
        thread_id: &str,
        message_id: &str,
    ) -> Option<&'a mut ThreadMessage> {
        inner
            .threads
            .get_mut(thread_id)?
            .messages
            .iter_mut()
            .find(|m| m.id == message_id)
    }

    /// Mark the first unanswered ask block of a message answered.
    fn mark_ask_answered(
        message: &mut ThreadMessage,
        recorded_answer: &str,
        dismissed: bool,
    ) -> bool {
        for block in &mut message.blocks {
            if let MessageBlock::Ask {
                status,
                answer,
                dismissed: dismissed_flag,
                ..
            } = block
                && status != &Some(AskStatus::Answered)
            {
                *status = Some(AskStatus::Answered);
                *answer = Some(recorded_answer.to_owned());
                if dismissed {
                    *dismissed_flag = Some(true);
                }
                return true;
            }
        }
        false
    }

    /// TS `findRetryableReplySource`: the failed run's source message,
    /// while nothing newer was asked and the bot is free.
    fn retryable_source(inner: &Inner, run: &RunRecord, viewer_id: &str) -> Option<String> {
        if run.status != RunStatus::Failed || run.user_id != viewer_id || !run.retryable_failure {
            return None;
        }
        let source_id = run.source_message_id.clone()?;
        let thread = inner.threads.get(&run.thread_id)?;
        let source = thread.messages.iter().find(|m| {
            m.id == source_id
                && m.role == MessageRole::User
                && m.author.as_ref().is_some_and(|a| a.id == viewer_id)
        })?;
        let newer_asked = thread
            .messages
            .iter()
            .any(|m| m.seq > source.seq && m.role == MessageRole::User && !is_reaction_message(m));
        let busy = inner
            .runs
            .values()
            .any(|r| r.thread_id == run.thread_id && r.bot_id == run.bot_id && r.is_active());
        (!newer_asked && !busy).then_some(source.id.clone())
    }

    fn runs_in_thread<'a>(inner: &'a Inner, thread_id: &str) -> Vec<&'a RunRecord> {
        let mut runs: Vec<&RunRecord> = inner
            .runs
            .values()
            .filter(|r| r.thread_id == thread_id)
            .collect();
        runs.sort_by(|a, b| {
            b.created_at_ms
                .cmp(&a.created_at_ms)
                .then_with(|| b.id.cmp(&a.id))
        });
        runs
    }
}

// -- procedures -------------------------------------------------------------

impl Threads2Store {
    /// `threads.head` (thread-target.ts `threadHead`): latest event seq.
    pub fn thread_head(
        &self,
        actor: &Actor,
        target: &ThreadTarget,
    ) -> StoreResult<ThreadHeadOutput> {
        let inner = self.lock();
        let resolved = Self::resolve(&inner, actor, target, false)?;
        let cursor = inner
            .threads
            .get(&resolved.thread_id)
            .map(|t| t.event_cursor)
            .unwrap_or(-1);
        Ok(ThreadHeadOutput {
            thread_id: resolved.thread_id,
            cursor,
        })
    }

    /// `threads.get` (thread-snapshot.ts): latest page plus the primary
    /// run. Archived chats stay readable here (route passes
    /// `includeArchived: true`).
    pub fn thread_get(&self, actor: &Actor, target: &ThreadTarget) -> StoreResult<ThreadSnapshot> {
        let inner = self.lock();
        let resolved = Self::resolve(&inner, actor, target, true)?;
        let thread = inner
            .threads
            .get(&resolved.thread_id)
            .ok_or(StoreError::NotFound)?;
        let total = thread.messages.len();
        let skip = total.saturating_sub(THREAD_MESSAGE_PAGE_SIZE);
        let messages: Vec<ThreadMessage> = thread.messages.iter().skip(skip).cloned().collect();
        let older_cursor = if skip > 0 {
            messages.first().map(|m| m.seq)
        } else {
            None
        };
        let cursor = thread.event_cursor;
        let runs = Self::runs_in_thread(&inner, &resolved.thread_id);
        let active: Vec<&RunRecord> = runs.iter().copied().filter(|r| r.is_active()).collect();
        let viewer = actor.user_id.as_str();
        let primary: Option<&RunRecord> = match &resolved.kind {
            ResolvedKind::Bot { .. } => active
                .iter()
                .copied()
                .find(|r| r.status == RunStatus::WaitingTakeover)
                .or_else(|| {
                    active
                        .iter()
                        .copied()
                        .find(|r| r.status == RunStatus::Running)
                })
                .or_else(|| {
                    active
                        .iter()
                        .copied()
                        .find(|r| r.status == RunStatus::Leased)
                })
                .or_else(|| active.first().copied())
                .or_else(|| runs.first().copied()),
            ResolvedKind::Group { .. } => {
                let failed_latest_terminal = runs.iter().copied().find(|r| {
                    matches!(
                        r.status,
                        RunStatus::Failed | RunStatus::Completed | RunStatus::Cancelled
                    )
                });
                let failed = failed_latest_terminal
                    .filter(|r| r.status == RunStatus::Failed)
                    .filter(|failed| {
                        !active
                            .iter()
                            .any(|a| a.retry_of_run_id.as_deref() == Some(&failed.id))
                    });
                failed.or_else(|| {
                    active
                        .iter()
                        .copied()
                        .find(|r| {
                            matches!(
                                r.status,
                                RunStatus::WaitingInput | RunStatus::WaitingTakeover
                            )
                        })
                        .or_else(|| active.first().copied())
                })
            }
        };
        // A stale failure (a newer terminal run exists) does not surface.
        let primary = match primary {
            Some(run) if run.status == RunStatus::Failed => {
                let newest_terminal = runs.iter().find(|r| {
                    matches!(
                        r.status,
                        RunStatus::Failed | RunStatus::Completed | RunStatus::Cancelled
                    )
                });
                match newest_terminal {
                    Some(newest) if newest.id == run.id => Some(run),
                    _ => None,
                }
            }
            other => other,
        };
        let primary_dto = primary.map(|run| {
            let retryable = Self::retryable_source(&inner, run, viewer).is_some();
            run.dto(retryable.then_some(true))
        });
        let active_dtos: Vec<Run> = active.iter().map(|r| r.dto(None)).collect();
        let (bot_id, group_id, group_name, members) = match &resolved.kind {
            ResolvedKind::Bot { bot_id } => (Some(bot_id.clone()), None, None, None),
            ResolvedKind::Group {
                group_id,
                group_name,
                member_bot_ids,
            } => {
                let members: Vec<Value> = member_bot_ids
                    .iter()
                    .map(|member_id| {
                        let bot = inner.bots.get(member_id);
                        json!({
                            "botId": member_id,
                            "name": bot.map(|b| b.name.clone()).unwrap_or_else(|| member_id.clone()),
                            "color": bot.map(|b| b.color.clone()).unwrap_or_else(|| "#2563eb".into()),
                            "avatarSet": bot.and_then(|b| b.avatar_set.clone()),
                            "status": "idle",
                        })
                    })
                    .collect();
                (
                    None,
                    Some(group_id.clone()),
                    Some(group_name.clone()),
                    Some(members),
                )
            }
        };
        Ok(ThreadSnapshot {
            thread_id: resolved.thread_id.clone(),
            space_id: Some(actor.space_id.as_str().to_owned()),
            cursor,
            messages,
            older_cursor,
            bot_id,
            group_id,
            group_name,
            members,
            run: primary_dto,
            active_runs: Some(active_dtos),
            computer: None,
        })
    }

    /// `threads.pins` (thread-pins.ts `listMessagePins`): visible pins,
    /// newest first, at most 20.
    pub fn thread_pins(
        &self,
        actor: &Actor,
        target: &ThreadTarget,
    ) -> StoreResult<Vec<PinnedMessage>> {
        if let Some(memory) = &self.memory {
            return memory.thread_pins(actor, target).map_err(StoreError::from);
        }
        let inner = self.lock();
        let resolved = Self::resolve(&inner, actor, target, true)?;
        let thread = inner
            .threads
            .get(&resolved.thread_id)
            .ok_or(StoreError::NotFound)?;
        let mut pinned: Vec<(&ThreadMessage, i64)> = thread
            .pins
            .iter()
            .filter_map(|(message_id, order)| {
                thread
                    .messages
                    .iter()
                    .find(|m| &m.id == message_id)
                    .map(|m| (m, *order))
            })
            .collect();
        pinned.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0.seq.cmp(&a.0.seq)));
        Ok(pinned
            .into_iter()
            .take(MAX_PINS)
            .filter_map(|(message, order)| pin_preview(message, order))
            .collect())
    }

    /// `threads.setPin` (thread-pins.ts `setMessagePin`): unpin is a
    /// no-op for unknown messages; pinning one needs a pinnable message
    /// and a free slot under the 20-pin cap.
    pub fn thread_set_pin(&self, actor: &Actor, input: &SetPinInput) -> StoreResult<OkOutput> {
        if let Some(memory) = &self.memory {
            return memory
                .thread_set_pin(actor, input)
                .map_err(StoreError::from);
        }
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        let thread_id = resolved.thread_id.clone();
        if !input.pinned {
            if let Some(thread) = inner.threads.get_mut(&thread_id) {
                thread.pins.remove(&input.message_id);
            }
            return Ok(OkOutput { ok: true });
        }
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        let message = thread
            .messages
            .iter()
            .find(|m| m.id == input.message_id)
            .ok_or(StoreError::NotFound)?;
        if pin_preview(message, 0).is_none() {
            return Err(StoreError::NotFound);
        }
        if thread.pins.contains_key(&input.message_id) {
            return Ok(OkOutput { ok: true });
        }
        let visible = thread
            .pins
            .keys()
            .filter_map(|id| thread.messages.iter().find(|m| &m.id == id))
            .filter(|m| pin_preview(m, 0).is_some())
            .count();
        if visible >= MAX_PINS {
            return Err(StoreError::Conflict(
                "Unpin a message before adding another.".into(),
            ));
        }
        inner.pin_counter += 1;
        let order = inner.pin_counter;
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.pins.insert(input.message_id.clone(), order);
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }

    // -- Postgres pins (H8; TS thread-pins.ts) -----------------------------

    // (PgPinRow is declared at module scope below the store impl.)

    async fn pg_resolve_thread(
        &self,
        actor: &Actor,
        target: &ThreadTarget,
        include_archived: bool,
    ) -> StoreResult<(&crate::store_pg::PgStore, String)> {
        let pg = self.pg.as_deref().ok_or_else(pg_pin_storage_error)?;
        let thread_id = pg
            .resolve_thread_id(
                actor,
                target.bot_id.as_deref(),
                target.group_id.as_deref(),
                include_archived,
            )
            .await
            .map_err(|err| match err {
                crate::store_pg::PgStoreError::NotFound => StoreError::NotFound,
                _ => pg_pin_storage_error(),
            })?;
        Ok((pg, thread_id))
    }

    /// Suppress background chatter and peer traffic outside the supported pin content.
    async fn pg_pin_preview(
        pg: &crate::store_pg::PgStore,
        source: rakazo_db::content_read::ContentSource<'_>,
        space_id: &str,
        thread_id: &str,
        row: &PgPinRow,
    ) -> StoreResult<PgPin> {
        use rakazo_db::content_read::ContentReadError;
        let unreadable = || {
            tracing::warn!(message_id = %row.id, "skipping unreadable pinned message");
            Ok(PgPin::Invisible)
        };
        let opened = match pg.open_json_value(
            source,
            space_id,
            &rakazo_auth::content_crypto::ContentLocation {
                table: "messages".into(),
                column: "blocks".into(),
                row_id: row.id.clone(),
                owner: thread_id.to_owned(),
            },
            row.blocks.clone(),
        ).await {
            Ok(value) => value,
            Err(ContentReadError::Unreadable) => return unreadable(),
            Err(ContentReadError::MissingKeyRing) => {
                tracing::warn!(message_id = %row.id, "pinned message key is unavailable");
                return Ok(PgPin::Locked);
            }
            Err(ContentReadError::Storage) => return Err(pg_pin_storage_error()),
        };
        let Ok(blocks) = <Vec<MessageBlock> as serde::Deserialize>::deserialize(&opened) else {
            return unreadable();
        };
        let Ok(role) = serde_json::from_value(Value::String(row.role.clone())) else {
            return unreadable();
        };
        let kinds = opened.as_array().into_iter().flatten()
            .filter_map(|block| block.get("kind").and_then(Value::as_str));
        if let Some(trigger) = row.trigger.as_deref() {
            let allowed: &[&str] = if rakazo_core::runs::is_background_run_trigger(Some(trigger)) {
                &["ask", "computer", "mcp_approval", "app_connect", "tool_question"]
            } else if trigger == "bot_message" {
                &["bot_message_sent", "bot_message_received", "ask", "app", "text",
                  "file", "image", "chart", "products", "page"]
            } else {
                &[]
            };
            if !allowed.is_empty() && !kinds.into_iter().any(|kind| allowed.contains(&kind)) {
                return Ok(PgPin::Invisible);
            }
        }
        Ok(pin_preview_parts(&row.id, &role, &blocks).map_or(PgPin::Invisible, PgPin::Preview))
    }

    async fn pg_load_pin_rows<'e>(
        executor: impl sqlx::PgExecutor<'e>,
        actor: &Actor,
        thread_id: &str,
        message_id: Option<&str>,
        include_archived: bool,
    ) -> StoreResult<Vec<PgPinRow>> {
        use crate::conversation_scope::conversation_visible_sql;
        let rows = sqlx::query(concat!(
            r#"SELECT m.id, m.role, m.blocks, m."pinnedAt" IS NOT NULL AS pinned, r.trigger
               FROM messages m JOIN threads t ON t.id = m."threadId"
               LEFT JOIN runs r ON r.id = m."runId" AND r."threadId" = t.id AND r."spaceId" = t."spaceId"
               WHERE t.id = $1 AND (($2::text IS NULL AND m."pinnedAt" IS NOT NULL) OR m.id = $2)
                 AND "#, conversation_visible_sql!("$3", "$4", "$5"),
            r#" ORDER BY m."pinnedAt" DESC, m.seq DESC LIMIT $6"#,
        ))
        .bind(thread_id)
        .bind(message_id)
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .bind(include_archived)
        .bind(MAX_PINS as i64)
        .fetch_all(executor)
        .await
        .map_err(|_| pg_pin_storage_error())?;
        rows.iter().map(PgPinRow::from_row).collect()
    }

    /// `threads.pins` over Postgres (visible pins, newest first, ≤20).
    pub async fn pg_thread_pins(
        &self,
        actor: &Actor,
        target: &ThreadTarget,
    ) -> StoreResult<Vec<PinnedMessage>> {
        let (pg, thread_id) = self.pg_resolve_thread(actor, target, true).await?;
        let space_id = actor.space_id.as_str();
        let rows = Self::pg_load_pin_rows(pg.pool(), actor, &thread_id, None, true).await?;
        let mut out = Vec::new();
        for row in &rows {
            let source = rakazo_db::content_read::ContentSource::Pool(pg.pool());
            if let PgPin::Preview(preview) = Self::pg_pin_preview(pg, source, space_id, &thread_id, row).await? {
                out.push(preview);
            }
        }
        Ok(out)
    }

    /// `threads.setPin` over Postgres (TS `setMessagePin` transaction:
    /// thread row locked `FOR NO KEY UPDATE`, invisible slots cleared
    /// at capacity, repeated pin/unpin idempotent). No chat event is
    /// emitted for a pin (TS parity).
    pub async fn pg_thread_set_pin(
        &self,
        actor: &Actor,
        input: &SetPinInput,
    ) -> StoreResult<OkOutput> {
        use crate::conversation_scope::{lock_chat, lock_membership};
        let (pg, thread_id) = self.pg_resolve_thread(actor, &input.target, false).await?;
        let space_id = actor.space_id.as_str();
        let storage = |_| pg_pin_storage_error();
        let mut tx = pg.pool().begin().await.map_err(storage)?;
        if lock_membership(&mut tx, actor)
            .await
            .map_err(storage)?
            .is_none()
            || !lock_chat(&mut tx, actor, &thread_id, false)
                .await
                .map_err(storage)?
        {
            return Err(StoreError::NotFound);
        }
        if !input.pinned {
            sqlx::query(
                r#"UPDATE messages SET "pinnedAt" = NULL WHERE id = $1 AND "threadId" = $2"#,
            )
            .bind(&input.message_id)
            .bind(&thread_id)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
            tx.commit().await.map_err(storage)?;
            return Ok(OkOutput { ok: true });
        }
        let pin_row =
            Self::pg_load_pin_rows(&mut *tx, actor, &thread_id, Some(&input.message_id), false)
                .await?
                .pop()
                .ok_or(StoreError::NotFound)?;
        use rakazo_db::content_read::ContentSource;
        match Self::pg_pin_preview(pg, ContentSource::Transaction(&mut tx), space_id, &thread_id, &pin_row)
            .await?
        {
            PgPin::Preview(_) => {}
            PgPin::Invisible => return Err(StoreError::NotFound),
            PgPin::Locked => return Err(pg_pin_storage_error()),
        }
        if pin_row.pinned {
            tx.commit().await.map_err(storage)?;
            return Ok(OkOutput { ok: true });
        }
        let pins = Self::pg_load_pin_rows(&mut *tx, actor, &thread_id, None, false).await?;
        if pins.len() >= MAX_PINS {
            let mut invisible_ids = Vec::new();
            for row in &pins {
                if matches!(
                    Self::pg_pin_preview(pg, ContentSource::Transaction(&mut tx), space_id, &thread_id, row).await?,
                    PgPin::Invisible
                ) {
                    invisible_ids.push(row.id.as_str());
                }
            }
            if invisible_ids.is_empty() {
                return Err(StoreError::Conflict("Unpin a message before adding another.".into()));
            }
            sqlx::query(
                r#"UPDATE messages SET "pinnedAt" = NULL WHERE "threadId" = $1 AND id = ANY($2)"#,
            )
            .bind(&thread_id)
            .bind(&invisible_ids)
            .execute(&mut *tx)
            .await
            .map_err(storage)?;
        }
        let done = sqlx::query(
            r#"UPDATE messages SET "pinnedAt" = now() WHERE id = $1 AND "threadId" = $2"#,
        )
        .bind(&input.message_id)
        .bind(&thread_id)
        .execute(&mut *tx)
        .await
        .map_err(storage)?;
        if done.rows_affected() == 0 {
            tx.rollback().await.map_err(storage)?;
            return Err(StoreError::NotFound);
        }
        tx.commit().await.map_err(storage)?;
        Ok(OkOutput { ok: true })
    }

    /// `threads.skipImage` (thread-images.ts): flags a model image on
    /// the actor's own message skipped; already-skipped is a no-op.
    pub fn thread_skip_image(
        &self,
        actor: &Actor,
        input: &SkipImageInput,
    ) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        let thread_id = resolved.thread_id.clone();
        let user_id = actor.user_id.as_str().to_owned();
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        let message = thread
            .messages
            .iter()
            .find(|m| {
                m.id == input.message_id
                    && m.role == MessageRole::User
                    && m.author.as_ref().is_some_and(|a| a.id == user_id)
            })
            .ok_or(StoreError::NotFound)?;
        let has_image = message.blocks.iter().any(|b| {
            matches!(b, MessageBlock::Image { artifact_id, .. } if artifact_id == &input.artifact_id)
        });
        let already_skipped = message.blocks.iter().any(|b| {
            matches!(b, MessageBlock::Image { artifact_id, skip_model, .. }
                if artifact_id == &input.artifact_id && skip_model == &Some(true))
        });
        if !has_image {
            return Err(StoreError::NotFound);
        }
        if already_skipped {
            return Ok(OkOutput { ok: true });
        }
        let bot_id = resolved.first_bot_id().ok_or(StoreError::NotFound)?;
        let _ = bot_id;
        if let Some(message) = Self::message_mut(&mut inner, &thread_id, &input.message_id) {
            for block in &mut message.blocks {
                if let MessageBlock::Image {
                    artifact_id,
                    skip_model,
                    ..
                } = block
                    && artifact_id == &input.artifact_id
                    && skip_model != &Some(true)
                {
                    *skip_model = Some(true);
                }
            }
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }

    fn cancel_runs(
        inner: &mut Inner,
        actor: &Actor,
        resolved: &Resolved,
        scope_message_id: Option<&str>,
    ) {
        let now = now_iso();
        let ids: Vec<String> = inner
            .runs
            .values()
            .filter(|r| {
                r.space_id == actor.space_id.as_str()
                    && r.is_active()
                    && match scope_message_id {
                        // stopHelper: background helpers this message started.
                        Some(message_id) => {
                            r.trigger == RunTrigger::Helper
                                && r.source_message_id.as_deref() == Some(message_id)
                        }
                        None => r.thread_id == resolved.thread_id,
                    }
            })
            .map(|r| r.id.clone())
            .collect();
        for id in &ids {
            if let Some(run) = inner.runs.get_mut(id) {
                run.status = RunStatus::Cancelled;
                run.completed_at = Some(now.clone());
            }
        }
        if !ids.is_empty()
            && let Some(thread) = inner.threads.get_mut(&resolved.thread_id)
        {
            thread.bump_event();
        }
    }

    /// `threads.stop` (thread-stop.ts): cancel the chat's active runs.
    pub fn thread_stop(&self, actor: &Actor, target: &ThreadTarget) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, target, false)?;
        Self::cancel_runs(&mut inner, actor, &resolved, None);
        Ok(OkOutput { ok: true })
    }

    /// `threads.stopHelper` (thread-stop.ts scoped): cancel the helper
    /// runs the named message started.
    pub fn thread_stop_helper(
        &self,
        actor: &Actor,
        input: &StopHelperInput,
    ) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        Self::cancel_runs(&mut inner, actor, &resolved, Some(&input.message_id));
        Ok(OkOutput { ok: true })
    }

    /// `threads.retry` (thread-retry.ts): re-run a failed reply once
    /// from its source message; a repeat returns the same run, a stale
    /// source conflicts.
    pub fn thread_retry(&self, actor: &Actor, input: &RetryInput) -> StoreResult<RetryOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        let user_id = actor.user_id.as_str().to_owned();
        if let Some(existing) = inner
            .runs
            .values()
            .find(|r| r.retry_of_run_id.as_deref() == Some(input.run_id.as_str()))
            .cloned()
        {
            if existing.thread_id != resolved.thread_id || existing.user_id != user_id {
                return not_found();
            }
            if existing.status == RunStatus::Cancelled {
                return Err(StoreError::Conflict(
                    "This reply can no longer be retried.".into(),
                ));
            }
            if let ResolvedKind::Group { member_bot_ids, .. } = &resolved.kind
                && !member_bot_ids.contains(&existing.bot_id)
            {
                return Err(StoreError::Conflict(
                    "This reply can no longer be retried.".into(),
                ));
            }
            return Ok(RetryOutput {
                run_id: existing.id,
            });
        }
        let failed = inner
            .runs
            .get(&input.run_id)
            .filter(|r| r.space_id == actor.space_id.as_str() && r.thread_id == resolved.thread_id)
            .cloned()
            .ok_or(StoreError::NotFound)?;
        if let ResolvedKind::Group { member_bot_ids, .. } = &resolved.kind
            && !member_bot_ids.contains(&failed.bot_id)
        {
            return Err(StoreError::Conflict(
                "This reply can no longer be retried.".into(),
            ));
        }
        let source_id = Self::retryable_source(&inner, &failed, &user_id)
            .ok_or_else(|| StoreError::Conflict("This reply can no longer be retried.".into()))?;
        let run = Self::create_run_locked(
            &mut inner,
            actor.space_id.as_str(),
            &resolved.thread_id,
            &failed.bot_id,
            &user_id,
            RunStatus::Queued,
            failed.trigger,
            SeedRun {
                prompt: failed.prompt.clone(),
                source_message_id: Some(source_id.clone()),
                retry_of_run_id: Some(failed.id.clone()),
                routine_id: failed.routine_id.clone(),
                routine_name: failed.routine_name.clone(),
                ..Default::default()
            },
        );
        if let Some(source) = Self::message_mut(&mut inner, &resolved.thread_id, &source_id)
            && source.run_id.as_deref() == Some(failed.id.as_str())
        {
            source.run_id = Some(run.id.clone());
        }
        if let Some(thread) = inner.threads.get_mut(&resolved.thread_id) {
            thread.bump_event();
        }
        Ok(RetryOutput { run_id: run.id })
    }

    /// `threads.react` (thread-reactions.ts): appends the emoji reply;
    /// a reaction to the bot's latest message may start a turn (thumbs
    /// answer a pending ordinary ask; busy bots and the 30s cooldown
    /// stay quiet). Nonce replays return the original run ids.
    pub fn thread_react(&self, actor: &Actor, input: &ReactInput) -> StoreResult<ReactOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        let thread_id = resolved.thread_id.clone();
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        if let Some(replay) = thread.nonces.get(&input.client_nonce) {
            return Ok(ReactOutput {
                ok: true,
                run_ids: Some(replay.run_ids.clone()),
            });
        }
        let parent = thread
            .messages
            .iter()
            .find(|m| m.id == input.message_id)
            .cloned()
            .ok_or(StoreError::NotFound)?;
        // The bot that may wake: thread bot, or the parent message's bot
        // in a group (TS `reactedBotId` / `reactionReplyBotId`).
        let member_bot_ids: Vec<String> = match &resolved.kind {
            ResolvedKind::Bot { bot_id } => vec![bot_id.clone()],
            ResolvedKind::Group { member_bot_ids, .. } => member_bot_ids.clone(),
        };
        let reply_bot_id = if parent.role == MessageRole::Bot
            && parent
                .bot_id
                .as_ref()
                .is_some_and(|b| member_bot_ids.contains(b))
        {
            let newer: Vec<&ThreadMessage> = thread
                .messages
                .iter()
                .filter(|m| m.seq > parent.seq)
                .collect();
            if newer.len() <= 50 && newer.iter().all(|m| is_reaction_message(m)) {
                parent.bot_id.clone()
            } else {
                None
            }
        } else {
            None
        };
        let emoji = reaction_string(input.reaction);
        let message = Self::append_message_locked(
            &mut inner,
            &thread_id,
            MessageRole::User,
            vec![MessageBlock::Text {
                text: emoji.clone(),
                peer_inline: None,
            }],
            reply_bot_id.clone().or_else(|| resolved.first_bot_id()),
            Some(author_of(actor)),
            Some(parent.id.clone()),
            None,
        );
        let mut run_ids: Vec<String> = Vec::new();
        if let Some(bot_id) = &reply_bot_id {
            run_ids = Self::start_reaction_turn(
                &mut inner,
                actor,
                &thread_id,
                bot_id,
                &parent,
                &message,
                input.reaction,
            );
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
            thread.nonces.insert(
                input.client_nonce.clone(),
                NonceRecord {
                    message_id: Some(message.id.clone()),
                    send_output: None,
                    run_ids: run_ids.clone(),
                },
            );
        }
        Ok(ReactOutput {
            ok: true,
            run_ids: Some(run_ids),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn start_reaction_turn(
        inner: &mut Inner,
        actor: &Actor,
        thread_id: &str,
        bot_id: &str,
        parent: &ThreadMessage,
        message: &ThreadMessage,
        reaction: MessageReaction,
    ) -> Vec<String> {
        let user_id = actor.user_id.as_str();
        let active: Vec<RunRecord> = inner
            .runs
            .values()
            .filter(|r| r.thread_id == thread_id && r.bot_id == bot_id && r.is_active())
            .cloned()
            .collect();
        let parent_run_id = parent.run_id.clone();
        let active_run = active
            .iter()
            .find(|r| Some(&r.id) == parent_run_id.as_ref())
            .or_else(|| active.iter().find(|r| r.status != RunStatus::WaitingInput));
        if let Some(run) = active_run {
            // Thumbs answer an ordinary pending ask from the run's owner.
            if matches!(
                reaction,
                MessageReaction::ThumbsUp | MessageReaction::ThumbsDown
            ) && run.status == RunStatus::WaitingInput
                && parent_run_id.as_deref() == Some(run.id.as_str())
                && run.user_id == user_id
            {
                let answer = if reaction == MessageReaction::ThumbsUp {
                    "yes"
                } else {
                    "no"
                };
                let answered = Self::message_mut(inner, thread_id, &parent.id)
                    .is_some_and(|m| Self::mark_ask_answered(m, answer, false));
                if answered {
                    if let Some(record) = inner.runs.get_mut(&run.id) {
                        record.status = RunStatus::Queued;
                    }
                    if let Some(m) = Self::message_mut(inner, thread_id, &message.id) {
                        m.run_id = Some(run.id.clone());
                    }
                    return vec![run.id.clone()];
                }
                return Vec::new();
            }
            if active.iter().any(|r| r.status != RunStatus::WaitingInput) {
                return Vec::new();
            }
        }
        let cooldown = inner.runs.values().any(|r| {
            r.thread_id == thread_id
                && r.bot_id == bot_id
                && r.trigger == RunTrigger::Reaction
                && r.status != RunStatus::Cancelled
                && now_ms() - r.created_at_ms < REACTION_TURN_COOLDOWN_MS
        });
        if cooldown {
            return Vec::new();
        }
        let emoji = reaction_string(reaction);
        let run = Self::create_run_locked(
            inner,
            actor.space_id.as_str(),
            thread_id,
            bot_id,
            user_id,
            RunStatus::Queued,
            RunTrigger::Reaction,
            SeedRun {
                prompt: emoji,
                source_message_id: Some(message.id.clone()),
                client_nonce: Some(format!("send:{}", message.id)),
                ..Default::default()
            },
        );
        if let Some(m) = Self::message_mut(inner, thread_id, &message.id) {
            m.run_id = Some(run.id.clone());
        }
        vec![run.id]
    }

    fn assert_shown(resolved: &Resolved, expected: Option<&str>) -> StoreResult<()> {
        if let Some(expected) = expected
            && expected != resolved.thread_id
        {
            return Err(StoreError::ChatMoved);
        }
        Ok(())
    }

    /// `threads.followUp` (routes/threads.ts): a mid-run user turn. Bot
    /// chats go through the send path, group chats steer the first
    /// member's active run or start one; nonce replays are no-ops.
    pub fn thread_follow_up(&self, actor: &Actor, input: &FollowUpInput) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        Self::assert_shown(&resolved, input.expected_thread_id.as_deref())?;
        let thread_id = resolved.thread_id.clone();
        let user_id = actor.user_id.as_str().to_owned();
        if let Some(nonce) = &input.client_nonce
            && inner
                .threads
                .get(&thread_id)
                .is_some_and(|t| t.nonces.contains_key(nonce))
        {
            return Ok(OkOutput { ok: true });
        }
        let bot_id = resolved.first_bot_id().ok_or(StoreError::NotFound)?;
        let message = Self::append_message_locked(
            &mut inner,
            &thread_id,
            MessageRole::User,
            vec![MessageBlock::Text {
                text: input.text.clone(),
                peer_inline: None,
            }],
            Some(bot_id.clone()),
            Some(author_of(actor)),
            None,
            None,
        );
        let steered = inner.runs.values().any(|r| {
            r.thread_id == thread_id
                && r.bot_id == bot_id
                && r.user_id == user_id
                && r.is_active()
                && r.status != RunStatus::WaitingInput
        });
        if steered {
            let steered_run_id = inner
                .runs
                .values()
                .find(|r| {
                    r.thread_id == thread_id
                        && r.bot_id == bot_id
                        && r.user_id == user_id
                        && r.is_active()
                        && r.status != RunStatus::WaitingInput
                })
                .map(|r| r.id.clone());
            if let Some(m) = Self::message_mut(&mut inner, &thread_id, &message.id) {
                m.run_id = steered_run_id;
            }
        } else {
            let run = Self::create_run_locked(
                &mut inner,
                actor.space_id.as_str(),
                &thread_id,
                &bot_id,
                &user_id,
                RunStatus::Queued,
                RunTrigger::FollowUp,
                SeedRun {
                    prompt: input.text.clone(),
                    source_message_id: Some(message.id.clone()),
                    client_nonce: input.client_nonce.clone(),
                    ..Default::default()
                },
            );
            if let Some(m) = Self::message_mut(&mut inner, &thread_id, &message.id) {
                m.run_id = Some(run.id);
            }
        }
        if let Some(nonce) = &input.client_nonce
            && let Some(thread) = inner.threads.get_mut(&thread_id)
        {
            thread.nonces.insert(
                nonce.clone(),
                NonceRecord {
                    message_id: Some(message.id.clone()),
                    send_output: None,
                    run_ids: Vec::new(),
                },
            );
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }

    /// `threads.clear` (db `clearThread`): empties the chat, cancels its
    /// active runs and read/snooze state; message seqs keep climbing.
    pub fn thread_clear(&self, actor: &Actor, target: &ThreadTarget) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, target, false)?;
        if resolved.first_bot_id().is_none() {
            return not_found();
        }
        Self::cancel_runs(&mut inner, actor, &resolved, None);
        if let Some(thread) = inner.threads.get_mut(&resolved.thread_id) {
            thread.messages.clear();
            thread.pins.clear();
            thread.nonces.clear();
            thread.snoozed.clear();
            thread.event_cursor = -1;
        }
        Ok(OkOutput { ok: true })
    }

    /// `threads.snooze` (thread-read-state.ts `setThreadSnooze`):
    /// `until` must be within the next 366 days; null wakes now.
    pub fn thread_snooze(&self, actor: &Actor, input: &SnoozeInput) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        if let Some(until) = &input.until {
            let wake = iso_to_ms(until)
                .ok_or_else(|| StoreError::BadRequest("Pick a time within the next year".into()))?;
            let now = now_ms();
            if wake <= now || wake - now > MAX_SNOOZE_MS {
                return Err(StoreError::BadRequest(
                    "Pick a time within the next year".into(),
                ));
            }
        }
        if let Some(thread) = inner.threads.get_mut(&resolved.thread_id) {
            thread
                .snoozed
                .insert(actor.user_id.as_str().to_owned(), input.until.clone());
        }
        Ok(OkOutput { ok: true })
    }

    /// `threads.answer` (routes/threads.ts `answerCard` over db
    /// `answerRunInput`): only the waiting run's owner answers a pending
    /// ask; anything else conflicts. The run resumes (`queued`).
    pub fn thread_answer(&self, actor: &Actor, input: &ThreadAnswerInput) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        Self::assert_shown(&resolved, input.expected_thread_id.as_deref())?;
        let thread_id = resolved.thread_id.clone();
        let user_id = actor.user_id.as_str();
        let conflict =
            || StoreError::Conflict("This prompt is no longer awaiting an answer".into());
        let run = inner
            .runs
            .get(&input.answer.run_id)
            .filter(|r| {
                r.space_id == actor.space_id.as_str()
                    && r.thread_id == thread_id
                    && r.status == RunStatus::WaitingInput
                    && r.user_id == user_id
            })
            .cloned()
            .ok_or_else(conflict)?;
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        let message = thread
            .messages
            .iter()
            .find(|m| {
                m.id == input.answer.message_id
                    && m.run_id.as_deref() == Some(run.id.as_str())
                    && m.role == MessageRole::Bot
            })
            .cloned()
            .ok_or_else(conflict)?;
        let (is_secret, is_login, _expired) = {
            let mut found = (false, false, false);
            for block in &message.blocks {
                if let MessageBlock::Ask {
                    status,
                    input: ask_input,
                    credential,
                    expired,
                    ..
                } = block
                    && status != &Some(AskStatus::Answered)
                {
                    found.0 = *ask_input
                        == Some(rakazo_contracts::threads_message_blocks::AskInputKind::Secret);
                    found.1 = credential.is_some();
                    found.2 = expired.unwrap_or(false);
                    break;
                }
            }
            found
        };
        let dismiss = input.answer.dismiss == Some(true);
        if dismiss && (!is_secret || !input.answer.answer.is_empty()) {
            return Err(conflict());
        }
        if is_secret && !dismiss && input.answer.answer.len() > BOT_SECRET_VALUE_MAX_LENGTH {
            return Err(StoreError::BadRequest("The answer is too long".into()));
        }
        let login_fields_given = input.answer.fields.is_some() || input.answer.username.is_some();
        if is_login {
            if input.answer.fields.is_none() && input.answer.username.is_none() && !dismiss {
                // `fields`/`username` shape is enforced by the contract
                // refine; a login card answered with plain text is not.
                if !is_secret {
                    return Err(conflict());
                }
            }
        } else if login_fields_given || input.answer.remember.is_some() {
            return Err(conflict());
        }
        let recorded = if is_secret || dismiss {
            ""
        } else {
            input.answer.answer.as_str()
        };
        let answered = Self::message_mut(&mut inner, &thread_id, &message.id)
            .is_some_and(|m| Self::mark_ask_answered(m, recorded, dismiss));
        if !answered {
            return Err(conflict());
        }
        if let Some(record) = inner.runs.get_mut(&run.id) {
            record.status = RunStatus::Queued;
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }

    /// `threads.answerToolQuestion` (db `answerToolQuestion`): only the
    /// run's owner, only while the card is pending, unexpired and its
    /// run is running. Accept seals the checked values (placeholder
    /// here); decline just closes the card.
    pub fn thread_answer_tool_question(
        &self,
        actor: &Actor,
        input: &AnswerToolQuestionInput,
    ) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        let thread_id = resolved.thread_id.clone();
        let user_id = actor.user_id.as_str().to_owned();
        let conflict = || StoreError::Conflict("This question is no longer open".into());
        let thread = inner.threads.get(&thread_id).ok_or(StoreError::NotFound)?;
        let message = thread
            .messages
            .iter()
            .find(|m| m.id == input.message_id && m.role == MessageRole::Bot && m.run_id.is_some())
            .cloned()
            .ok_or_else(conflict)?;
        let Some(run_id) = message.run_id.clone() else {
            return Err(conflict());
        };
        let question_value: Value = {
            let mut value = Value::Null;
            for block in &message.blocks {
                if let MessageBlock::ToolQuestion { question, .. } = block {
                    value = question.clone();
                    break;
                }
            }
            value
        };
        if question_value.is_null() {
            return Err(conflict());
        }
        let run = inner
            .runs
            .get(&run_id)
            .filter(|r| r.space_id == actor.space_id.as_str())
            .cloned()
            .ok_or_else(conflict)?;
        if run.user_id != user_id || run.status != RunStatus::Running {
            return Err(conflict());
        }
        // Pending + unexpired check against the stored block.
        let (status, expires_at) = {
            let mut pair = (None, String::new());
            for block in &message.blocks {
                if let MessageBlock::ToolQuestion {
                    status, expires_at, ..
                } = block
                {
                    pair = (Some(*status), expires_at.clone());
                    break;
                }
            }
            pair
        };
        if status != Some(ToolQuestionStatus::Pending) {
            return Err(conflict());
        }
        match iso_to_ms(&expires_at) {
            Some(expires) if expires > now_ms() => {}
            _ => return Err(conflict()),
        }
        let sealed: Option<String> = match input.action {
            AnswerToolQuestionAction::Accept => {
                let fields = question_value
                    .get("fields")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let values: BTreeMap<String, Value> = input.values.clone().unwrap_or_default();
                let checked =
                    check_tool_question_values(&fields, &values).map_err(StoreError::BadRequest)?;
                Some(format!(
                    "sealed:{}",
                    serde_json::to_string(&checked).unwrap_or_default()
                ))
            }
            AnswerToolQuestionAction::Decline => None,
        };
        let next_status = match input.action {
            AnswerToolQuestionAction::Accept => ToolQuestionStatus::Accepted,
            AnswerToolQuestionAction::Decline => ToolQuestionStatus::Declined,
        };
        if let Some(m) = Self::message_mut(&mut inner, &thread_id, &input.message_id) {
            for block in &mut m.blocks {
                if let MessageBlock::ToolQuestion {
                    status,
                    sealed_values,
                    ..
                } = block
                {
                    *status = next_status;
                    *sealed_values = sealed.clone();
                }
            }
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }
}

/// TS `checkToolQuestionValues` (contracts tool-question.ts): every
/// required field present and well-typed, nothing unasked-for.
fn check_tool_question_values(
    fields: &[Value],
    values: &BTreeMap<String, Value>,
) -> Result<BTreeMap<String, Value>, String> {
    let known: BTreeSet<String> = fields
        .iter()
        .filter_map(|f| f.get("name").and_then(Value::as_str).map(str::to_owned))
        .collect();
    for name in values.keys() {
        if !known.contains(name) {
            return Err(format!("Unknown field {name}"));
        }
    }
    let mut out = BTreeMap::new();
    for field in fields {
        let Some(name) = field.get("name").and_then(Value::as_str) else {
            continue;
        };
        let label = field.get("label").and_then(Value::as_str).unwrap_or(name);
        let required = field
            .get("required")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let value = values.get(name);
        let empty = match value {
            None | Some(Value::Null) => true,
            Some(Value::String(s)) => s.is_empty(),
            Some(_) => false,
        };
        if empty {
            if required {
                return Err(format!("{} is required", label));
            }
            continue;
        }
        let value = value.expect("non-empty");
        if let Some(problem) = tool_question_field_problem(field, value) {
            return Err(format!("{label}: {problem}"));
        }
        out.insert(name.to_owned(), value.clone());
    }
    Ok(out)
}

fn tool_question_field_problem(field: &Value, value: &Value) -> Option<String> {
    match field.get("type").and_then(Value::as_str) {
        Some("text") => {
            let Some(text) = value.as_str() else {
                return Some("expected text".into());
            };
            if let Some(max) = field.get("maxLength").and_then(Value::as_i64)
                && (text.chars().count() as i64) > max
            {
                return Some("too long".into());
            }
            if let Some(min) = field.get("minLength").and_then(Value::as_i64)
                && (text.chars().count() as i64) < min
            {
                return Some("too short".into());
            }
            match field.get("format").and_then(Value::as_str) {
                Some("email") if !(text.contains('@') && !text.starts_with('@')) => {
                    Some("not a valid email".into())
                }
                Some("uri") if !text.contains("://") => Some("not a valid uri".into()),
                Some("date") => chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .ok()
                    .map_or_else(|| Some("not a valid date".into()), |_| None),
                Some("date-time") if iso_to_ms(text).is_none() => {
                    Some("not a valid date-time".into())
                }
                _ => None,
            }
        }
        Some("number") => {
            let Some(number) = value.as_f64() else {
                return Some("expected a number".into());
            };
            if !number.is_finite() {
                return Some("expected a number".into());
            }
            if field.get("integer").and_then(Value::as_bool) == Some(true) && number.fract() != 0.0
            {
                return Some("expected a whole number".into());
            }
            if let Some(min) = field.get("minimum").and_then(Value::as_f64)
                && number < min
            {
                return Some("too small".into());
            }
            if let Some(max) = field.get("maximum").and_then(Value::as_f64)
                && number > max
            {
                return Some("too large".into());
            }
            None
        }
        Some("boolean") => {
            if value.is_boolean() {
                None
            } else {
                Some("expected yes or no".into())
            }
        }
        Some("choice") => {
            let Some(text) = value.as_str() else {
                return Some("not one of the options".into());
            };
            let options = field
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let ok = options
                .iter()
                .any(|o| o.get("value").and_then(Value::as_str) == Some(text));
            if value.is_string() && ok {
                None
            } else {
                Some("not one of the options".into())
            }
        }
        _ => None,
    }
}

// -- calls, send-with-routines, native calendar ------------------------------

/// Find the call-request card for `call_id` in a thread (TS
/// `callRequestBlock` over the `call:<id>:request` message).
fn find_call_message(inner: &Inner, thread_id: &str, call_id: &str) -> Option<String> {
    let thread = inner.threads.get(thread_id)?;
    thread
        .messages
        .iter()
        .find(|m| {
            m.blocks.iter().any(
                |b| matches!(b, MessageBlock::CallRequest { call_id: id, .. } if id == call_id),
            )
        })
        .map(|m| m.id.clone())
}

impl Threads2Store {
    fn resolve_bot_thread(
        inner: &Inner,
        actor: &Actor,
        bot_id: &str,
    ) -> StoreResult<(String, String)> {
        let bot = inner
            .bots
            .get(bot_id)
            .filter(|b| b.space_id == actor.space_id.as_str() && b.archived_at.is_none())
            .ok_or(StoreError::NotFound)?;
        if !inner.threads.contains_key(&bot.thread_id) {
            return not_found();
        }
        Ok((bot_id.to_owned(), bot.thread_id.clone()))
    }

    /// `threads.answerCall` (routes/threads.ts over `settleCallRequest`
    /// from `ringing`): an expired ring settles as missed and conflicts.
    pub fn thread_answer_call(
        &self,
        actor: &Actor,
        input: &AnswerCallInput,
    ) -> StoreResult<AnswerCallOutput> {
        let mut inner = self.lock();
        let (bot_id, thread_id) = Self::resolve_bot_thread(&inner, actor, &input.bot_id)?;
        let _ = bot_id;
        let conflict = || StoreError::Conflict("This call is no longer ringing.".into());
        let message_id =
            find_call_message(&inner, &thread_id, &input.call_id).ok_or_else(conflict)?;
        let (status, expires_at, opening, reason, answer_key) = {
            let thread = inner.threads.get(&thread_id).expect("thread");
            let message = thread
                .messages
                .iter()
                .find(|m| m.id == message_id)
                .expect("call message");
            let mut found = (
                CallRequestStatus::Missed,
                String::new(),
                String::new(),
                String::new(),
                None,
            );
            for block in &message.blocks {
                if let MessageBlock::CallRequest {
                    call_id,
                    reason,
                    opening,
                    status,
                    expires_at,
                    answer_key,
                    ..
                } = block
                    && call_id == &input.call_id
                {
                    found = (
                        *status,
                        expires_at.clone(),
                        opening.clone(),
                        reason.clone(),
                        answer_key.clone(),
                    );
                    break;
                }
            }
            found
        };
        let expired = iso_to_ms(&expires_at).is_none_or(|expires| expires <= now_ms());
        if status != CallRequestStatus::Ringing || expired {
            if expired
                && status == CallRequestStatus::Ringing
                && let Some(message) = Self::message_mut(&mut inner, &thread_id, &message_id)
            {
                for block in &mut message.blocks {
                    if let MessageBlock::CallRequest {
                        call_id, status, ..
                    } = block
                        && call_id == &input.call_id
                    {
                        *status = CallRequestStatus::Missed;
                    }
                }
            }
            return Err(conflict());
        }
        let stored_key = match &input.answer_key {
            Some(key) => Some(key.clone()),
            None => answer_key,
        };
        if let Some(message) = Self::message_mut(&mut inner, &thread_id, &message_id) {
            for block in &mut message.blocks {
                if let MessageBlock::CallRequest {
                    call_id,
                    status,
                    answer_key,
                    ..
                } = block
                    && call_id == &input.call_id
                {
                    *status = CallRequestStatus::Answered;
                    *answer_key = stored_key.clone();
                }
            }
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
        }
        Ok(AnswerCallOutput {
            opening,
            reason,
            answer_key: stored_key,
        })
    }

    /// `threads.endCall` (routes/threads.ts): settles the answered call
    /// card with the measured duration, then — only when the user spoke
    /// during the call — posts the hang-up marker and queues the
    /// `call_end` run. The marker nonce makes repeats no-ops.
    pub fn thread_end_call(&self, actor: &Actor, input: &EndCallInput) -> StoreResult<OkOutput> {
        let mut inner = self.lock();
        let (bot_id, thread_id) = Self::resolve_bot_thread(&inner, actor, &input.bot_id)?;
        let user_id = actor.user_id.as_str().to_owned();
        if let Some(message_id) = find_call_message(&inner, &thread_id, &input.call_id)
            && let Some(message) = Self::message_mut(&mut inner, &thread_id, &message_id)
        {
            for block in &mut message.blocks {
                if let MessageBlock::CallRequest {
                    call_id,
                    status,
                    duration_seconds,
                    ..
                } = block
                    && call_id == &input.call_id
                    && *status == CallRequestStatus::Answered
                    && let Some(duration) = input.duration_seconds
                {
                    *duration_seconds = Some(duration);
                }
            }
        }
        let marker_nonce = format!("{CALL_CLIENT_NONCE_PREFIX}{}:marker", input.call_id);
        let prefix = format!("{CALL_CLIENT_NONCE_PREFIX}{}:", input.call_id);
        let has_utterance = {
            let thread = inner.threads.get(&thread_id).expect("thread");
            thread
                .nonces
                .keys()
                .any(|nonce| nonce.starts_with(&prefix) && nonce != &marker_nonce)
                || thread.messages.iter().any(|m| {
                    m.role == MessageRole::User
                        && m.call_id.as_deref() == Some(input.call_id.as_str())
                })
        };
        if !has_utterance {
            return Ok(OkOutput { ok: true });
        }
        let already_marked = inner
            .threads
            .get(&thread_id)
            .is_some_and(|t| t.nonces.contains_key(&marker_nonce));
        if already_marked {
            return Ok(OkOutput { ok: true });
        }
        let blocks = vec![MessageBlock::VoiceCall {
            call_id: Some(input.call_id.clone()),
            title: String::new(),
            farewell: String::new(),
            duration_seconds: input.duration_seconds,
        }];
        let marker = Self::append_message_locked(
            &mut inner,
            &thread_id,
            MessageRole::Bot,
            blocks,
            Some(bot_id.clone()),
            None,
            None,
            Some(input.call_id.clone()),
        );
        let run = Self::create_run_locked(
            &mut inner,
            actor.space_id.as_str(),
            &thread_id,
            &bot_id,
            &user_id,
            RunStatus::Queued,
            RunTrigger::CallEnd,
            SeedRun {
                prompt: HANG_UP_PROMPT.into(),
                source_message_id: Some(marker.id.clone()),
                client_nonce: Some(format!("call:{}", input.call_id)),
                ..Default::default()
            },
        );
        if let Some(m) = Self::message_mut(&mut inner, &thread_id, &marker.id) {
            m.run_id = Some(run.id.clone());
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.nonces.insert(
                marker_nonce,
                NonceRecord {
                    message_id: Some(marker.id.clone()),
                    send_output: None,
                    run_ids: vec![run.id],
                },
            );
            thread.bump_event();
        }
        Ok(OkOutput { ok: true })
    }

    /// `threads.sendWithRoutines` (routes/threads.ts): resolves every
    /// routine first, then commits the message (when it has content)
    /// and the routine test runs together under the client nonce; a
    /// replay returns the saved runs and send output.
    pub fn thread_send_with_routines(
        &self,
        actor: &Actor,
        input: &rakazo_contracts::threads::ThreadSendWithRoutinesInput,
    ) -> StoreResult<SendWithRoutinesOutput> {
        let mut inner = self.lock();
        let resolved = Self::resolve(&inner, actor, &input.target, false)?;
        Self::assert_shown(&resolved, input.expected_thread_id.as_deref())?;
        let user_id = actor.user_id.as_str().to_owned();
        // Deduped routine targets, resolved before anything is written.
        let mut unique_ids: Vec<String> = Vec::new();
        for id in &input.routine_ids {
            if !unique_ids.contains(id) {
                unique_ids.push(id.clone());
            }
        }
        let mut targets: Vec<(String, String, String)> = Vec::new();
        for routine_id in &unique_ids {
            let routine = inner
                .routines
                .get(routine_id)
                .filter(|r| r.space_id == actor.space_id.as_str())
                .ok_or(StoreError::NotFound)?;
            let (_, bot_thread) = {
                let bot = inner
                    .bots
                    .get(&routine.bot_id)
                    .filter(|b| b.space_id == actor.space_id.as_str() && b.archived_at.is_none())
                    .ok_or(StoreError::NotFound)?;
                (routine.bot_id.clone(), bot.thread_id.clone())
            };
            targets.push((routine_id.clone(), routine.bot_id.clone(), bot_thread));
        }
        let run_nonce = |routine_id: &str| {
            format!(
                "routine-run:{user_id}:routine-mention:{}:{routine_id}",
                input.client_nonce
            )
        };
        let saved_run_ids: Vec<String> = targets
            .iter()
            .filter_map(|(routine_id, _, _)| {
                inner
                    .runs
                    .values()
                    .filter(|r| r.client_nonce.as_deref() == Some(run_nonce(routine_id).as_str()))
                    .min_by_key(|r| r.created_at_ms)
                    .map(|r| r.id.clone())
            })
            .collect();
        let thread_id = resolved.thread_id.clone();
        let replay_send = inner
            .threads
            .get(&thread_id)
            .and_then(|t| t.nonces.get(&input.client_nonce))
            .and_then(|record| record.send_output.clone());
        if !saved_run_ids.is_empty() || replay_send.is_some() {
            return Ok(SendWithRoutinesOutput {
                routine_run_ids: saved_run_ids,
                send: replay_send,
            });
        }
        let has_content = input.text.as_ref().is_some_and(|t| !t.trim().is_empty())
            || input.artifact_ids.as_ref().is_some_and(|a| !a.is_empty())
            || input.reply_quotes.as_ref().is_some_and(|q| !q.is_empty());
        let mut send_output: Option<ThreadSendOutput> = None;
        if has_content {
            let text = input.text.clone().unwrap_or_default();
            let message = Self::append_message_locked(
                &mut inner,
                &thread_id,
                MessageRole::User,
                vec![MessageBlock::Text {
                    text,
                    peer_inline: None,
                }],
                input
                    .target
                    .bot_id
                    .clone()
                    .or_else(|| resolved.first_bot_id()),
                Some(author_of(actor)),
                input.reply_to_message_id.clone(),
                None,
            );
            let send_bot_id = resolved.first_bot_id().unwrap_or_default();
            let run = Self::create_run_locked(
                &mut inner,
                actor.space_id.as_str(),
                &thread_id,
                &send_bot_id,
                &user_id,
                RunStatus::Queued,
                RunTrigger::User,
                SeedRun {
                    prompt: input.text.clone().unwrap_or_default(),
                    source_message_id: Some(message.id.clone()),
                    client_nonce: Some(input.client_nonce.clone()),
                    ..Default::default()
                },
            );
            if let Some(m) = Self::message_mut(&mut inner, &thread_id, &message.id) {
                m.run_id = Some(run.id.clone());
            }
            send_output = Some(ThreadSendOutput {
                task_id: run.task_id.clone(),
                run_id: run.id.clone(),
                seq: message.seq,
                run_ids: None,
            });
            if let Some(thread) = inner.threads.get_mut(&thread_id) {
                thread.nonces.insert(
                    input.client_nonce.clone(),
                    NonceRecord {
                        message_id: Some(message.id.clone()),
                        send_output: send_output.clone(),
                        run_ids: Vec::new(),
                    },
                );
            }
        }
        let mut routine_run_ids = Vec::new();
        for (routine_id, bot_id, bot_thread) in &targets {
            let prompt = inner
                .routines
                .get(routine_id)
                .map(|r| r.prompt.clone())
                .unwrap_or_default();
            let run = Self::create_run_locked(
                &mut inner,
                actor.space_id.as_str(),
                bot_thread,
                bot_id,
                &user_id,
                RunStatus::Queued,
                RunTrigger::Routine,
                SeedRun {
                    prompt,
                    client_nonce: Some(run_nonce(routine_id)),
                    routine_id: Some(routine_id.clone()),
                    ..Default::default()
                },
            );
            routine_run_ids.push(run.id);
        }
        if let Some(thread) = inner.threads.get_mut(&thread_id) {
            thread.bump_event();
        }
        Ok(SendWithRoutinesOutput {
            routine_run_ids,
            send: send_output,
        })
    }

    fn calendar_dto(record: &CalendarRecord, thread_id: &str) -> Value {
        let remaining = (record.expires_at_ms - now_ms()).clamp(0, NATIVE_CALENDAR_WINDOW_MS);
        json!({
            "id": record.id,
            "runId": record.run_id,
            "threadId": thread_id,
            "remainingMs": remaining,
            "operation": record.operation,
        })
    }

    fn calendar_session<'a>(
        actor: &'a Actor,
        native_session_id: Option<&'a str>,
        device_key: &str,
    ) -> Option<(String, String, String, String)> {
        let session_id = native_session_id?;
        Some((
            actor.space_id.as_str().to_owned(),
            actor.user_id.as_str().to_owned(),
            session_id.to_owned(),
            device_key.to_owned(),
        ))
    }

    /// `threads.nativeCalendarPending` (native-calendar.ts): pending
    /// requests for this device session and bot, soonest expiry first.
    /// Without a native session the route answers an empty list.
    pub fn native_calendar_pending(
        &self,
        actor: &Actor,
        native_session_id: Option<&str>,
        input: &NativeCalendarPendingInput,
    ) -> Vec<Value> {
        let Some((space_id, user_id, session_id, device_key)) =
            Self::calendar_session(actor, native_session_id, &input.device_key)
        else {
            return Vec::new();
        };
        let inner = self.lock();
        let now = now_ms();
        let mut rows: Vec<&CalendarRecord> = inner
            .calendar
            .iter()
            .filter(|r| {
                r.space_id == space_id
                    && r.user_id == user_id
                    && r.session_id == session_id
                    && r.device_key == device_key
                    && r.status == CalendarStatus::Pending
                    && r.expires_at_ms > now
                    && inner
                        .runs
                        .get(&r.run_id)
                        .is_some_and(|run| run.bot_id == input.bot_id && run.user_id == user_id)
            })
            .collect();
        rows.sort_by_key(|r| r.expires_at_ms);
        rows.truncate(8);
        rows.iter()
            .filter_map(|record| {
                let run = inner.runs.get(&record.run_id)?;
                Some(Self::calendar_dto(record, &run.thread_id.clone()))
            })
            .collect()
    }

    /// `threads.nativeCalendarClaim`: pending -> claimed, returning the
    /// request DTO; anything else answers null.
    pub fn native_calendar_claim(
        &self,
        actor: &Actor,
        native_session_id: Option<&str>,
        input: &NativeCalendarClaimInput,
    ) -> Option<Value> {
        let (space_id, user_id, session_id, device_key) =
            Self::calendar_session(actor, native_session_id, &input.device_key)?;
        let mut inner = self.lock();
        let now = now_ms();
        let run_thread_id = inner
            .runs
            .get(&input.run_id)
            .filter(|run| run.thread_id == input.thread_id)
            .map(|run| run.thread_id.clone())?;
        let record = inner.calendar.iter_mut().find(|r| {
            r.space_id == space_id
                && r.user_id == user_id
                && r.session_id == session_id
                && r.device_key == device_key
                && r.id == input.id
                && r.run_id == input.run_id
                && r.status == CalendarStatus::Pending
                && r.expires_at_ms > now
        })?;
        record.status = CalendarStatus::Claimed;
        Some(Self::calendar_dto(record, &run_thread_id))
    }

    /// `threads.nativeCalendarResult`: finishes a claimed request when
    /// the response targets the operation it claimed.
    pub fn native_calendar_result(
        &self,
        actor: &Actor,
        native_session_id: Option<&str>,
        input: &NativeCalendarResultInput,
    ) -> NativeCalendarResultOutput {
        let rejected = NativeCalendarResultOutput { accepted: false };
        let Some((space_id, user_id, session_id, device_key)) =
            Self::calendar_session(actor, native_session_id, &input.device_key)
        else {
            return rejected;
        };
        let mut inner = self.lock();
        let now = now_ms();
        let Some(record) = inner.calendar.iter_mut().find(|r| {
            r.space_id == space_id
                && r.user_id == user_id
                && r.session_id == session_id
                && r.device_key == device_key
                && r.id == input.id
                && r.run_id == input.run_id
                && r.status == CalendarStatus::Claimed
                && r.expires_at_ms > now
        }) else {
            return rejected;
        };
        if input.response.get("status").and_then(Value::as_str) == Some("ok")
            && !calendar_result_matches(&record.operation, input.response.get("data"))
        {
            return rejected;
        }
        record.status = CalendarStatus::Finished;
        record.result = Some(input.response.clone());
        record.operation = Value::Null;
        NativeCalendarResultOutput { accepted: true }
    }
}

/// TS `matchesNativeTarget` (native-calendar.ts), reduced to the
/// calendar-reference checks; other actions accept well-formed data.
fn calendar_result_matches(operation: &Value, data: Option<&Value>) -> bool {
    let Some(data) = data else {
        return false;
    };
    match operation.get("action").and_then(Value::as_str) {
        Some("create_calendar_event") => {
            let want = operation.pointer("/input/calendar");
            let got = data.get("calendar");
            want.is_some() && got.is_some() && calendar_ref_matches(want, got)
        }
        Some("list_calendar_events") => {
            let want = operation.pointer("/input/calendar");
            let events = data.get("events").and_then(Value::as_array);
            match (want, events) {
                (Some(want), Some(events)) => events
                    .iter()
                    .all(|e| calendar_ref_matches(Some(want), e.get("calendar"))),
                _ => false,
            }
        }
        Some("list_calendars") => {
            let account = operation
                .pointer("/input/accountId")
                .and_then(Value::as_str);
            match data.get("calendars").and_then(Value::as_array) {
                Some(calendars) => calendars.iter().all(|c| {
                    c.get("source").and_then(Value::as_str) == Some("device")
                        && account.is_none_or(|account| {
                            c.get("accountId").and_then(Value::as_str) == Some(account)
                        })
                }),
                None => false,
            }
        }
        _ => data.is_object(),
    }
}

fn calendar_ref_matches(want: Option<&Value>, got: Option<&Value>) -> bool {
    let (Some(want), Some(got)) = (want, got) else {
        return false;
    };
    ["source", "accountId", "calendarId"]
        .iter()
        .all(|field| want.get(*field) == got.get(*field))
}

// -- router + handlers --------------------------------------------------------

/// Axum state for the threads2 router.
#[derive(Clone)]
pub struct Threads2State {
    pub store: Arc<Threads2Store>,
}

/// Router without the auth guard: handlers see no actor extension and
/// answer typed 401 (mirroring `rpc_bts`).
pub fn router(store: Arc<Threads2Store>) -> Router {
    build_router(Threads2State { store }, None, true, true, true, true)
}

/// Router without the head/get reads: in Postgres mode
/// the thread-reads mount serves them over the real
/// tables (ORG-31), so the seeded reads must not shadow.
pub fn router_without_reads(store: Arc<Threads2Store>) -> Router {
    build_router(Threads2State { store }, None, false, true, true, true)
}

/// Router without the reads, without stop/stopHelper/
/// retry, and without answer: in Postgres mode the
/// thread-runs mount serves those over the real tables
/// (ORG-15) and the thread-answers mount serves answer
/// (TOOL-11).
pub fn router_without_reads_runs(store: Arc<Threads2Store>) -> Router {
    build_router(Threads2State { store }, None, false, false, false, true)
}

/// Router without the reads, the runs, the answer, and
/// react/skipImage/followUp: in Postgres mode the reactions
/// mount serves those three over the real tables (TOOL-35).
pub fn router_without_reads_runs_reactions(store: Arc<Threads2Store>) -> Router {
    build_router(Threads2State { store }, None, false, false, false, false)
}

/// Router with the `signedIn` guard layered over these procedures only.
pub fn router_with_guard(store: Arc<Threads2Store>, guard: SignedInGuard) -> Router {
    build_router(Threads2State { store }, Some(guard), true, true, true, true)
}

fn build_router(
    state: Threads2State,
    guard: Option<SignedInGuard>,
    include_reads: bool,
    include_runs: bool,
    include_answers: bool,
    include_reactions: bool,
) -> Router {
    let mut router = Router::new();
    if include_reads {
        router = router
            .route("/rpc/threads/head", post(threads_head))
            .route("/rpc/threads/get", post(threads_get));
    }
    if include_runs {
        router = router
            .route("/rpc/threads/stop", post(threads_stop))
            .route("/rpc/threads/stopHelper", post(threads_stop_helper))
            .route("/rpc/threads/retry", post(threads_retry));
    }
    if include_answers {
        router = router.route("/rpc/threads/answer", post(threads_answer));
    }
    if include_reactions {
        router = router
            .route("/rpc/threads/react", post(threads_react))
            .route("/rpc/threads/skipImage", post(threads_skip_image))
            .route("/rpc/threads/followUp", post(threads_follow_up));
    }
    let router = router
        .route("/rpc/threads/pins", post(threads_pins))
        .route("/rpc/threads/setPin", post(threads_set_pin))
        .route("/rpc/threads/endCall", post(threads_end_call))
        .route("/rpc/threads/answerCall", post(threads_answer_call))
        .route("/rpc/threads/clear", post(threads_clear))
        .route(
            "/rpc/threads/answerToolQuestion",
            post(threads_answer_tool_question),
        )
        .route("/rpc/threads/snooze", post(threads_snooze))
        .route(
            "/rpc/threads/sendWithRoutines",
            post(threads_send_with_routines),
        )
        .route(
            "/rpc/threads/nativeCalendarPending",
            post(threads_native_calendar_pending),
        )
        .route(
            "/rpc/threads/nativeCalendarClaim",
            post(threads_native_calendar_claim),
        )
        .route(
            "/rpc/threads/nativeCalendarResult",
            post(threads_native_calendar_result),
        )
        .with_state(state);
    match guard {
        Some(guard) => router.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => router,
    }
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

fn require_actor(actor: &Option<Extension<ActorContext>>) -> Result<ActorContext, RpcError> {
    actor
        .as_ref()
        .map(|Extension(ctx)| ctx.clone())
        .ok_or_else(unauthorized)
}

fn envelope_input(body: &Bytes) -> Result<Value, RpcError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice::<Value>(body)
        .map(|value| value.get("json").cloned().unwrap_or(value))
        .map_err(|err| RpcError::bad_request(format!("Request body is not valid JSON: {err}")))
}

fn parse<T: DeserializeOwned>(body: &Bytes, procedure: &str) -> Result<T, RpcError> {
    let input = envelope_input(body)?;
    serde_json::from_value(input)
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

/// Input validation without the `validator` crate (not an api-crate
/// dependency): the checks the contracts' `Validate` derives encode,
/// using the contracts' own helper fns where they exist.
trait ValidateInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError>;
}

fn bad_input(procedure: &str, problem: &str) -> RpcError {
    RpcError::bad_request(format!("{procedure} input is invalid: {problem}"))
}

fn len_ok(value: &str, min: usize, max: usize) -> bool {
    let len = value.chars().count();
    (min..=max).contains(&len)
}

fn check_call_id(value: &str, procedure: &str) -> Result<(), RpcError> {
    if len_ok(value, 1, 200) && !value.contains(':') {
        Ok(())
    } else {
        Err(bad_input(procedure, "callId"))
    }
}

impl ValidateInput for FollowUpInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if self.text.is_empty() {
            return Err(bad_input(procedure, "text must not be empty"));
        }
        if let Some(nonce) = &self.client_nonce
            && !len_ok(nonce, 1, 200)
        {
            return Err(bad_input(procedure, "clientNonce length"));
        }
        Ok(())
    }
}

impl ValidateInput for EndCallInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        check_call_id(&self.call_id, procedure)?;
        if self
            .duration_seconds
            .is_some_and(|d| !(0..=604_800).contains(&d))
        {
            return Err(bad_input(procedure, "durationSeconds range"));
        }
        Ok(())
    }
}

impl ValidateInput for AnswerCallInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        check_call_id(&self.call_id, procedure)?;
        if self.answer_key.as_deref().is_some_and(|k| !is_uuid(k)) {
            return Err(bad_input(procedure, "answerKey must be a uuid"));
        }
        Ok(())
    }
}

impl ValidateInput for ReactInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if !len_ok(&self.client_nonce, 1, 200) {
            return Err(bad_input(procedure, "clientNonce length"));
        }
        Ok(())
    }
}

impl ValidateInput for AnswerToolQuestionInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if let Some(values) = &self.values
            && rakazo_contracts::threads_rpc::validate_tool_question_values(values).is_err()
        {
            return Err(bad_input(procedure, "values"));
        }
        Ok(())
    }
}

impl ValidateInput for SnoozeInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if let Some(until) = &self.until
            && rakazo_contracts::threads_rpc::validate_iso_datetime_offset(until).is_err()
        {
            return Err(bad_input(procedure, "until must be an ISO datetime"));
        }
        Ok(())
    }
}

impl ValidateInput for NativeCalendarPendingInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if !is_uuid(&self.device_key) {
            return Err(bad_input(procedure, "deviceKey must be a uuid"));
        }
        Ok(())
    }
}

impl ValidateInput for NativeCalendarClaimInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if !is_uuid(&self.device_key) {
            return Err(bad_input(procedure, "deviceKey must be a uuid"));
        }
        Ok(())
    }
}

impl ValidateInput for NativeCalendarResultInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if !is_uuid(&self.device_key) {
            return Err(bad_input(procedure, "deviceKey must be a uuid"));
        }
        Ok(())
    }
}

impl ValidateInput for rakazo_contracts::threads::ThreadSendWithRoutinesInput {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        if !len_ok(&self.client_nonce, 1, 200) {
            return Err(bad_input(procedure, "clientNonce length"));
        }
        if self.routine_ids.is_empty() || self.routine_ids.len() > 64 {
            return Err(bad_input(procedure, "routineIds length"));
        }
        if self
            .text
            .as_deref()
            .is_some_and(|t| t.chars().count() > 100_000)
        {
            return Err(bad_input(procedure, "text too long"));
        }
        Ok(())
    }
}

impl ValidateInput for rakazo_contracts::threads_rpc::CardAnswer {
    fn validate_input(&self, procedure: &str) -> Result<(), RpcError> {
        use rakazo_contracts::threads_rpc::{
            CARD_ANSWER_FIELDS_MAX, card_answer_answers_or_dismisses, card_answer_saves_login,
        };
        if let Some(nonce) = &self.client_nonce
            && !len_ok(nonce, 1, 200)
        {
            return Err(bad_input(procedure, "clientNonce length"));
        }
        if let Some(fields) = &self.fields
            && (fields.is_empty() || fields.len() > CARD_ANSWER_FIELDS_MAX)
        {
            return Err(bad_input(procedure, "fields length"));
        }
        if let Some(username) = &self.username
            && !len_ok(username, 1, 512)
        {
            return Err(bad_input(procedure, "username length"));
        }
        if self.remember == Some(true) || self.dismiss == Some(false) {
            return Err(bad_input(procedure, "remember/dismiss literal"));
        }
        if !card_answer_saves_login(self) {
            return Err(bad_input(
                procedure,
                "Only a website login can be used without saving it",
            ));
        }
        if !card_answer_answers_or_dismisses(self) {
            return Err(bad_input(procedure, "Send either an answer or a dismissal"));
        }
        Ok(())
    }
}

fn parse_validated<T: DeserializeOwned + ValidateInput>(
    body: &Bytes,
    procedure: &str,
) -> Result<T, RpcError> {
    let parsed: T = parse(body, procedure)?;
    parsed.validate_input(procedure)?;
    Ok(parsed)
}

fn check_target(target: &ThreadTarget, procedure: &str) -> Result<(), RpcError> {
    match thread_target_problem(&target.bot_id, &target.group_id) {
        Some(problem) => Err(RpcError::bad_request(format!(
            "{procedure} input is invalid: {problem}"
        ))),
        None => Ok(()),
    }
}

fn respond<T: serde::Serialize>(output: T) -> Result<Response, RpcError> {
    let value = serde_json::to_value(output)
        .map_err(|err| RpcError::bad_request(format!("output is not serializable: {err}")))?;
    Ok(Json(json!({ "json": value })).into_response())
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

type RpcResult = Result<Response, RpcError>;

fn run_rpc<F>(f: F) -> Response
where
    F: FnOnce() -> RpcResult,
{
    match f() {
        Ok(response) => response,
        Err(err) => error_response(err),
    }
}

async fn threads_head(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTarget = parse(&body, "threads.head")?;
        check_target(&input, "threads.head")?;
        let output = state
            .store
            .thread_head(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_get(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTarget = parse(&body, "threads.get")?;
        check_target(&input, "threads.get")?;
        let output = state
            .store
            .thread_get(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_pins(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    if state.store.has_pg() {
        let ctx = match require_actor(&actor) {
            Ok(ctx) => ctx,
            Err(err) => return error_response(err),
        };
        let input: ThreadTarget = match parse(&body, "threads.pins") {
            Ok(input) => input,
            Err(err) => return error_response(err),
        };
        if let Err(err) = check_target(&input, "threads.pins") {
            return error_response(err);
        }
        return match state.store.pg_thread_pins(&ctx.actor, &input).await {
            Ok(output) => respond(output).unwrap_or_else(error_response),
            Err(err) => error_response(store_error(err)),
        };
    }
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTarget = parse(&body, "threads.pins")?;
        check_target(&input, "threads.pins")?;
        let output = state
            .store
            .thread_pins(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_set_pin(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    if state.store.has_pg() {
        let ctx = match require_actor(&actor) {
            Ok(ctx) => ctx,
            Err(err) => return error_response(err),
        };
        let input: SetPinInput = match parse(&body, "threads.setPin") {
            Ok(input) => input,
            Err(err) => return error_response(err),
        };
        if let Err(err) = check_target(&input.target, "threads.setPin") {
            return error_response(err);
        }
        return match state.store.pg_thread_set_pin(&ctx.actor, &input).await {
            Ok(output) => respond(output).unwrap_or_else(error_response),
            Err(err) => error_response(store_error(err)),
        };
    }
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SetPinInput = parse(&body, "threads.setPin")?;
        check_target(&input.target, "threads.setPin")?;
        let output = state
            .store
            .thread_set_pin(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_react(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ReactInput = parse_validated(&body, "threads.react")?;
        check_target(&input.target, "threads.react")?;
        let output = state
            .store
            .thread_react(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_skip_image(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SkipImageInput = parse(&body, "threads.skipImage")?;
        check_target(&input.target, "threads.skipImage")?;
        let output = state
            .store
            .thread_skip_image(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_stop(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTarget = parse(&body, "threads.stop")?;
        check_target(&input, "threads.stop")?;
        let output = state
            .store
            .thread_stop(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_stop_helper(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: StopHelperInput = parse(&body, "threads.stopHelper")?;
        check_target(&input.target, "threads.stopHelper")?;
        let output = state
            .store
            .thread_stop_helper(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_retry(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: RetryInput = parse(&body, "threads.retry")?;
        check_target(&input.target, "threads.retry")?;
        let output = state
            .store
            .thread_retry(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_follow_up(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: FollowUpInput = parse_validated(&body, "threads.followUp")?;
        check_target(&input.target, "threads.followUp")?;
        let output = state
            .store
            .thread_follow_up(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_end_call(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: EndCallInput = parse_validated(&body, "threads.endCall")?;
        let output = state
            .store
            .thread_end_call(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_answer_call(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AnswerCallInput = parse_validated(&body, "threads.answerCall")?;
        let output = state
            .store
            .thread_answer_call(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_clear(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadTarget = parse(&body, "threads.clear")?;
        check_target(&input, "threads.clear")?;
        let output = state
            .store
            .thread_clear(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_answer(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: ThreadAnswerInput = parse(&body, "threads.answer")?;
        check_target(&input.target, "threads.answer")?;
        input.answer.validate_input("threads.answer")?;
        let output = state
            .store
            .thread_answer(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_answer_tool_question(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: AnswerToolQuestionInput = parse_validated(&body, "threads.answerToolQuestion")?;
        check_target(&input.target, "threads.answerToolQuestion")?;
        let output = state
            .store
            .thread_answer_tool_question(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_snooze(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: SnoozeInput = parse_validated(&body, "threads.snooze")?;
        check_target(&input.target, "threads.snooze")?;
        let output = state
            .store
            .thread_snooze(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_send_with_routines(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: rakazo_contracts::threads::ThreadSendWithRoutinesInput =
            parse_validated(&body, "threads.sendWithRoutines")?;
        let output = state
            .store
            .thread_send_with_routines(&ctx.actor, &input)
            .map_err(store_error)?;
        respond(output)
    })
}

async fn threads_native_calendar_pending(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: NativeCalendarPendingInput =
            parse_validated(&body, "threads.nativeCalendarPending")?;
        let output = state.store.native_calendar_pending(
            &ctx.actor,
            ctx.native_session_id.as_deref(),
            &input,
        );
        respond(output)
    })
}

async fn threads_native_calendar_claim(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: NativeCalendarClaimInput =
            parse_validated(&body, "threads.nativeCalendarClaim")?;
        let output =
            state
                .store
                .native_calendar_claim(&ctx.actor, ctx.native_session_id.as_deref(), &input);
        respond(output)
    })
}

async fn threads_native_calendar_result(
    State(state): State<Threads2State>,
    actor: Option<Extension<ActorContext>>,
    body: Bytes,
) -> Response {
    run_rpc(|| {
        let ctx = require_actor(&actor)?;
        let input: NativeCalendarResultInput =
            parse_validated(&body, "threads.nativeCalendarResult")?;
        let output = state.store.native_calendar_result(
            &ctx.actor,
            ctx.native_session_id.as_deref(),
            &input,
        );
        respond(output)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use rakazo_contracts::ids::Id;
    use tower::ServiceExt;

    use crate::auth_guard::ActorResolver;

    const SPACE: &str = "space_1";
    const USER: &str = "user_1";
    const BOT: &str = "bot_1";
    const THREAD: &str = "thread_1";
    const DEVICE_KEY: &str = "11111111-2222-4333-8444-555555555555";

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: Id::new(user).unwrap(),
            space_id: Id::new(space).unwrap(),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn context(user: &str, space: &str, native: Option<&str>) -> ActorContext {
        ActorContext {
            actor: actor(user, space),
            session_id: Some("session_1".into()),
            space_paused: Some(false),
            user_labs: vec![],
            browser_session_cookie: None,
            native_session_id: native.map(str::to_owned),
        }
    }

    fn guarded_app() -> (Router, Arc<Threads2Store>) {
        let store = Arc::new(Threads2Store::new());
        store.seed_bot(SPACE, BOT, "Chief", THREAD);
        store.seed_bot(SPACE, "bot_2", "Helper", "thread_2");
        store.seed_group(SPACE, "group_1", "Team", "thread_group_1", &[BOT, "bot_2"]);
        let mut tokens = HashMap::new();
        tokens.insert("tok1".to_owned(), context(USER, SPACE, Some("session_1")));
        tokens.insert("tok2".to_owned(), context("user_2", "space_2", None));
        tokens.insert("tok3".to_owned(), context(USER, SPACE, None));
        let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
        (router_with_guard(store.clone(), guard), store)
    }

    async fn call(
        app: &Router,
        path: &str,
        token: Option<&str>,
        space: Option<&str>,
        body: Value,
    ) -> (StatusCode, Value) {
        let mut builder = Request::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        if let Some(space) = space {
            builder = builder.header("x-rakazo-space-id", space);
        }
        let response = app
            .clone()
            .oneshot(
                builder
                    .body(Body::from(body.to_string()))
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read body");
        let value = serde_json::from_slice(&bytes).expect("body is JSON");
        (status, value)
    }

    async fn call1(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
        call(app, path, Some("tok1"), Some(SPACE), body).await
    }

    fn text_block(text: &str) -> MessageBlock {
        serde_json::from_value(json!({"kind": "text", "text": text})).expect("text block")
    }

    fn set_message_run_id(store: &Threads2Store, thread_id: &str, message_id: &str, run_id: &str) {
        let mut inner = store.lock();
        if let Some(message) = Threads2Store::message_mut(&mut inner, thread_id, message_id) {
            message.run_id = Some(run_id.to_owned());
        }
    }

    fn future_iso(offset_ms: i64) -> String {
        chrono::DateTime::from_timestamp_millis(now_ms() + offset_ms)
            .expect("timestamp")
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    }

    #[tokio::test]
    async fn head_get_paging_pins_and_validation() {
        let (app, store) = guarded_app();

        // Empty thread: head cursor is -1, get is an empty snapshot.
        let (status, body) =
            call1(&app, "/rpc/threads/head", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["threadId"], THREAD);
        assert_eq!(body["json"]["cursor"], -1);

        let bot_msg = store.seed_message(
            THREAD,
            MessageRole::Bot,
            Some(BOT),
            None,
            vec![text_block("hello there")],
            None,
        );
        let (status, body) = call1(&app, "/rpc/threads/get", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["botId"], BOT);
        assert_eq!(body["json"]["spaceId"], SPACE);
        assert_eq!(
            body["json"]["messages"].as_array().expect("messages").len(),
            1
        );
        assert!(body["json"]["olderCursor"].is_null());

        // 105 messages in thread_2: get returns the latest 100 and the
        // older cursor points at the first seq on the page.
        for i in 0..105 {
            store.seed_message(
                "thread_2",
                MessageRole::Bot,
                Some("bot_2"),
                None,
                vec![text_block(&format!("msg {i}"))],
                None,
            );
        }
        let (status, body) = call1(
            &app,
            "/rpc/threads/get",
            json!({"json": {"botId": "bot_2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let messages = body["json"]["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), THREAD_MESSAGE_PAGE_SIZE);
        assert_eq!(messages[0]["seq"], 5);
        assert_eq!(body["json"]["olderCursor"], 5);
        let head_cursor = body["json"]["cursor"].as_i64().expect("cursor");
        let (status, head) = call1(
            &app,
            "/rpc/threads/head",
            json!({"json": {"botId": "bot_2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(head["json"]["cursor"], head_cursor);

        // Pins: pin the bot message, list it, unpin it; unknown pins 404
        // on pin but unpin is a no-op.
        let (status, body) =
            call1(&app, "/rpc/threads/pins", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().expect("pins").len(), 0);

        let (status, body) = call1(
            &app,
            "/rpc/threads/setPin",
            json!({"json": {"botId": BOT, "messageId": "msg_missing", "pinned": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["code"], "NOT_FOUND");

        let (status, body) = call1(
            &app,
            "/rpc/threads/setPin",
            json!({"json": {"botId": BOT, "messageId": bot_msg.id.clone(), "pinned": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body) =
            call1(&app, "/rpc/threads/pins", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pins = body["json"].as_array().expect("pins");
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0]["messageId"], bot_msg.id);
        assert_eq!(pins[0]["text"], "hello there");

        let (status, body) = call1(
            &app,
            "/rpc/threads/setPin",
            json!({"json": {"botId": BOT, "messageId": "msg_missing", "pinned": false}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Validation and isolation: both targets, neither target,
        // unknown bot, and another space's bot.
        for (path, payload) in [
            (
                "/rpc/threads/get",
                json!({"botId": BOT, "groupId": "group_1"}),
            ),
            ("/rpc/threads/get", json!({})),
            ("/rpc/threads/get", json!({"botId": "bot_missing"})),
        ] {
            let (status, body) = call1(&app, path, json!({"json": payload})).await;
            assert_eq!(
                status,
                if payload.get("botId").is_some()
                    && payload.as_object().is_some_and(|o| o.len() == 1)
                {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_REQUEST
                },
                "{body}"
            );
        }
        let (status, body) = call(
            &app,
            "/rpc/threads/get",
            Some("tok2"),
            Some("space_2"),
            json!({"json": {"botId": BOT}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Unguarded mount answers typed 401.
        let open = router(Arc::new(Threads2Store::new()));
        let (status, body) = call(
            &open,
            "/rpc/threads/head",
            None,
            None,
            json!({"json": {"botId": BOT}}),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], "UNAUTHORIZED");
    }

    #[tokio::test]
    async fn react_skip_image_stop_and_retry() {
        let (app, store) = guarded_app();
        let bot_msg = store.seed_message(
            THREAD,
            MessageRole::Bot,
            Some(BOT),
            None,
            vec![text_block("What do you think?")],
            None,
        );

        // Reaction to the latest bot message starts a turn; the nonce
        // replay returns the same run ids without a second message.
        let (status, body) = call1(
            &app,
            "/rpc/threads/react",
            json!({"json": {"botId": BOT, "messageId": bot_msg.id.clone(), "reaction": "👍", "clientNonce": "react-1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["ok"], true);
        let run_ids = body["json"]["runIds"].as_array().expect("runIds").clone();
        assert_eq!(run_ids.len(), 1);
        let count_after_react = store.thread_messages_snapshot(THREAD).len();
        let (status, body) = call1(
            &app,
            "/rpc/threads/react",
            json!({"json": {"botId": BOT, "messageId": bot_msg.id.clone(), "reaction": "👍", "clientNonce": "react-1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["runIds"], json!(run_ids));
        assert_eq!(
            store.thread_messages_snapshot(THREAD).len(),
            count_after_react
        );

        // Unknown parent message is NOT_FOUND.
        let (status, body) = call1(
            &app,
            "/rpc/threads/react",
            json!({"json": {"botId": BOT, "messageId": "msg_missing", "reaction": "❤️", "clientNonce": "react-2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // skipImage: only the author's own model image can be skipped.
        let image_block: MessageBlock = serde_json::from_value(json!({
            "kind": "image", "artifactId": "art_1", "mimeType": "image/png", "name": "shot.png"
        }))
        .expect("image block");
        let user_msg = store.seed_message(
            THREAD,
            MessageRole::User,
            None,
            Some(USER),
            vec![image_block.clone(), text_block("look")],
            None,
        );
        let (status, body) = call1(
            &app,
            "/rpc/threads/skipImage",
            json!({"json": {"botId": BOT, "messageId": user_msg.id.clone(), "artifactId": "art_1"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored = store.thread_messages_snapshot(THREAD);
        let skipped = stored
            .iter()
            .find(|m| m.id == user_msg.id)
            .expect("user message")
            .blocks
            .iter()
            .any(|b| {
                matches!(
                    b,
                    MessageBlock::Image {
                        skip_model: Some(true),
                        ..
                    }
                )
            });
        assert!(skipped, "image marked skipModel");
        let (status, body) = call1(
            &app,
            "/rpc/threads/skipImage",
            json!({"json": {"botId": BOT, "messageId": user_msg.id.clone(), "artifactId": "art_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // stop cancels the thread's active runs (fresh thread_2 run).
        let run_id = store.seed_run(
            SPACE,
            "thread_2",
            "bot_2",
            USER,
            RunStatus::Running,
            RunTrigger::User,
            SeedRun::default(),
        );
        let (status, body) = call1(
            &app,
            "/rpc/threads/stop",
            json!({"json": {"botId": "bot_2"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.run_status(&run_id), Some(RunStatus::Cancelled));

        // stopHelper only cancels helpers started by the named message.
        let helper_run = store.seed_run(
            SPACE,
            "thread_2",
            "bot_2",
            USER,
            RunStatus::Running,
            RunTrigger::Helper,
            SeedRun {
                source_message_id: Some("source_msg".into()),
                ..Default::default()
            },
        );
        let (status, body) = call1(
            &app,
            "/rpc/threads/stopHelper",
            json!({"json": {"botId": "bot_2", "messageId": "other_msg"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.run_status(&helper_run), Some(RunStatus::Running));
        let (status, body) = call1(
            &app,
            "/rpc/threads/stopHelper",
            json!({"json": {"botId": "bot_2", "messageId": "source_msg"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.run_status(&helper_run), Some(RunStatus::Cancelled));

        // Retry: a failed reply whose sender asks again, once.
        store.seed_bot(SPACE, "bot_3", "Retry", "thread_3");
        let source = store.seed_message(
            "thread_3",
            MessageRole::User,
            None,
            Some(USER),
            vec![text_block("please fix it")],
            None,
        );
        let failed = store.seed_run(
            SPACE,
            "thread_3",
            "bot_3",
            USER,
            RunStatus::Failed,
            RunTrigger::User,
            SeedRun {
                prompt: "please fix it".into(),
                source_message_id: Some(source.id.clone()),
                retryable_failure: true,
                ..Default::default()
            },
        );
        let (status, body) = call1(
            &app,
            "/rpc/threads/retry",
            json!({"json": {"botId": "bot_3", "runId": failed.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let new_run = body["json"]["runId"].as_str().expect("runId").to_owned();
        assert_ne!(new_run, failed);
        assert_eq!(store.run_status(&new_run), Some(RunStatus::Queued));
        // Repeat returns the same retry run.
        let (status, body) = call1(
            &app,
            "/rpc/threads/retry",
            json!({"json": {"botId": "bot_3", "runId": failed}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["runId"], new_run);

        // Unknown run is NOT_FOUND.
        let (status, body) = call1(
            &app,
            "/rpc/threads/retry",
            json!({"json": {"botId": "bot_3", "runId": "run_missing"}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn follow_up_answer_tool_question_snooze_and_clear() {
        let (app, store) = guarded_app();

        // followUp: empty text is refused, a moved chat conflicts, a
        // normal turn lands and its nonce replay is a no-op.
        let (status, body) = call1(
            &app,
            "/rpc/threads/followUp",
            json!({"json": {"botId": BOT, "text": ""}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/followUp",
            json!({"json": {"botId": BOT, "text": "hi", "expectedThreadId": "thread_elsewhere"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "CHAT_MOVED");

        let payload = json!({"botId": BOT, "text": "and also this", "clientNonce": "fu-1"});
        let (status, body) = call1(
            &app,
            "/rpc/threads/followUp",
            json!({"json": payload.clone()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let count = store.thread_messages_snapshot(THREAD).len();
        let (status, body) = call1(&app, "/rpc/threads/followUp", json!({"json": payload})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.thread_messages_snapshot(THREAD).len(), count);

        // answer: the waiting run's owner answers a pending ask once.
        let waiting_run = store.seed_run(
            SPACE,
            THREAD,
            BOT,
            USER,
            RunStatus::WaitingInput,
            RunTrigger::User,
            SeedRun::default(),
        );
        let ask_block: MessageBlock = serde_json::from_value(json!({
            "kind": "ask", "text": "Proceed?", "status": "pending"
        }))
        .expect("ask block");
        let ask_msg = store.seed_message(
            THREAD,
            MessageRole::Bot,
            Some(BOT),
            None,
            vec![ask_block],
            None,
        );
        set_message_run_id(&store, THREAD, &ask_msg.id, &waiting_run);

        // CardAnswer refines: dismiss carrying an answer is refused.
        let (status, body) = call1(
            &app,
            "/rpc/threads/answer",
            json!({"json": {"botId": BOT, "runId": waiting_run.clone(), "messageId": ask_msg.id.clone(), "answer": "yes", "dismiss": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/answer",
            json!({"json": {"botId": BOT, "runId": waiting_run.clone(), "messageId": ask_msg.id.clone(), "answer": "yes"}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.run_status(&waiting_run), Some(RunStatus::Queued));

        // Second answer: the prompt no longer awaits one.
        let (status, body) = call1(
            &app,
            "/rpc/threads/answer",
            json!({"json": {"botId": BOT, "runId": waiting_run.clone(), "messageId": ask_msg.id.clone(), "answer": "yes again"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "CONFLICT");

        // answerToolQuestion: owner + running + pending + checked values.
        let running = store.seed_run(
            SPACE,
            THREAD,
            BOT,
            USER,
            RunStatus::Running,
            RunTrigger::User,
            SeedRun::default(),
        );
        let make_question = |store: &Threads2Store| {
            let block: MessageBlock = serde_json::from_value(json!({
                "kind": "tool_question",
                "question": {
                    "source": "Forms", "message": "Where?",
                    "fields": [{"name": "city", "label": "City", "type": "text", "required": true, "maxLength": 50}]
                },
                "status": "pending",
                "expiresAt": future_iso(60_000),
                "publicKey": "pk_1"
            }))
            .expect("tool question block");
            let msg =
                store.seed_message(THREAD, MessageRole::Bot, Some(BOT), None, vec![block], None);
            set_message_run_id(store, THREAD, &msg.id, &running);
            msg
        };
        let question_msg = make_question(&store);
        let (status, body) = call1(
            &app,
            "/rpc/threads/answerToolQuestion",
            json!({"json": {"botId": BOT, "messageId": question_msg.id.clone(), "action": "accept", "values": {}}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/answerToolQuestion",
            json!({"json": {"botId": BOT, "messageId": question_msg.id.clone(), "action": "accept", "values": {"nope": "x"}}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/answerToolQuestion",
            json!({"json": {"botId": BOT, "messageId": question_msg.id.clone(), "action": "accept", "values": {"city": "Oslo"}}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stored = store.thread_messages_snapshot(THREAD);
        let accepted = stored
            .iter()
            .find(|m| m.id == question_msg.id)
            .expect("question message")
            .blocks
            .iter()
            .any(|b| {
                matches!(
                    b,
                    MessageBlock::ToolQuestion {
                        status: ToolQuestionStatus::Accepted,
                        sealed_values: Some(_),
                        ..
                    }
                )
            });
        assert!(accepted, "accepted card holds sealed values");

        // Already answered: no longer open.
        let (status, body) = call1(
            &app,
            "/rpc/threads/answerToolQuestion",
            json!({"json": {"botId": BOT, "messageId": question_msg.id.clone(), "action": "decline"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        // snooze: past and far-future times are refused, a near time
        // sticks, and null wakes the chat again.
        let (status, body) = call1(
            &app,
            "/rpc/threads/snooze",
            json!({"json": {"botId": BOT, "until": future_iso(-60_000)}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let until = future_iso(24 * 60 * 60 * 1000);
        let (status, body) = call1(
            &app,
            "/rpc/threads/snooze",
            json!({"json": {"botId": BOT, "until": until.clone()}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.snoozed_until(THREAD, USER), Some(Some(until)));

        let (status, body) = call1(
            &app,
            "/rpc/threads/snooze",
            json!({"json": {"botId": BOT, "until": null}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.snoozed_until(THREAD, USER), Some(None));

        // clear empties the chat and resets the head cursor.
        pin_message(&app, &store).await;
        let (status, body) =
            call1(&app, "/rpc/threads/clear", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(store.thread_messages_snapshot(THREAD).is_empty());
        assert_eq!(store.thread_cursor(THREAD), -1);
        let (status, body) =
            call1(&app, "/rpc/threads/pins", json!({"json": {"botId": BOT}})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().expect("pins").len(), 0);
    }

    async fn pin_message(app: &Router, store: &Arc<Threads2Store>) {
        let msg = store.seed_message(
            THREAD,
            MessageRole::Bot,
            Some(BOT),
            None,
            vec![text_block("pin me then clear")],
            None,
        );
        let (status, body) = call1(
            app,
            "/rpc/threads/setPin",
            json!({"json": {"botId": BOT, "messageId": msg.id, "pinned": true}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    fn call_card(
        store: &Threads2Store,
        thread_id: &str,
        bot_id: &str,
        call_id: &str,
        expires_ms: i64,
    ) -> String {
        let block: MessageBlock = serde_json::from_value(json!({
            "kind": "call_request",
            "callId": call_id,
            "reason": "Your report is ready",
            "opening": "Hi, your report is ready.",
            "status": "ringing",
            "expiresAt": future_iso(expires_ms)
        }))
        .expect("call block");
        store
            .seed_message(
                thread_id,
                MessageRole::Bot,
                Some(bot_id),
                None,
                vec![block],
                None,
            )
            .id
    }

    #[tokio::test]
    async fn calls_send_with_routines_and_native_calendar() {
        let (app, store) = guarded_app();
        let answer_key = "22222222-3333-4444-8555-666666666666";

        // answerCall: ringing -> answered with the bot's opening; a
        // second pickup conflicts, and an expired ring settles missed.
        call_card(&store, THREAD, BOT, "call-1", 60_000);
        let (status, body) = call1(
            &app,
            "/rpc/threads/answerCall",
            json!({"json": {"botId": BOT, "callId": "bad:call", "answerKey": answer_key}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/answerCall",
            json!({"json": {"botId": BOT, "callId": "call-1", "answerKey": answer_key}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["opening"], "Hi, your report is ready.");
        assert_eq!(body["json"]["reason"], "Your report is ready");
        assert_eq!(body["json"]["answerKey"], answer_key);

        let (status, body) = call1(
            &app,
            "/rpc/threads/answerCall",
            json!({"json": {"botId": BOT, "callId": "call-1", "answerKey": answer_key}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");

        call_card(&store, "thread_2", "bot_2", "call-9", -60_000);
        let (status, body) = call1(
            &app,
            "/rpc/threads/answerCall",
            json!({"json": {"botId": "bot_2", "callId": "call-9"}}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let missed = store.thread_messages_snapshot("thread_2").iter().any(|m| {
            m.blocks.iter().any(|b| {
                matches!(
                    b,
                    MessageBlock::CallRequest {
                        status: CallRequestStatus::Missed,
                        ..
                    }
                )
            })
        });
        assert!(missed, "expired ring settles as missed");

        // endCall: with no user utterance it is a harmless no-op; after
        // one (nonce `call:<id>:<uuid>`), the marker + call_end run land
        // exactly once.
        let (status, body) = call1(
            &app,
            "/rpc/threads/endCall",
            json!({"json": {"botId": BOT, "callId": "call-1", "durationSeconds": 42}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let markers = |store: &Threads2Store| {
            store
                .thread_messages_snapshot(THREAD)
                .iter()
                .filter(|m| {
                    m.blocks
                        .iter()
                        .any(|b| matches!(b, MessageBlock::VoiceCall { .. }))
                })
                .count()
        };
        assert_eq!(markers(&store), 0);

        store.seed_message(
            THREAD,
            MessageRole::User,
            None,
            Some(USER),
            vec![text_block("thanks, that helps")],
            Some("call:call-1:utterance-1"),
        );
        let (status, body) = call1(
            &app,
            "/rpc/threads/endCall",
            json!({"json": {"botId": BOT, "callId": "call-1", "durationSeconds": 42}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(markers(&store), 1);
        let (status, body) = call1(
            &app,
            "/rpc/threads/endCall",
            json!({"json": {"botId": BOT, "callId": "call-1", "durationSeconds": 42}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(markers(&store), 1, "marker nonce is the idempotency key");
        let call_end_runs = store
            .lock()
            .runs
            .values()
            .filter(|r| r.trigger == RunTrigger::CallEnd)
            .count();
        assert_eq!(call_end_runs, 1);

        // sendWithRoutines: message + routine runs commit together and
        // replay by nonce; an unknown routine writes nothing.
        store.seed_routine(SPACE, "routine_1", BOT, "Summarize the inbox");
        let payload = json!({"botId": BOT, "text": "run this too", "clientNonce": "swr-1", "routineIds": ["routine_1"]});
        let (status, body) = call1(
            &app,
            "/rpc/threads/sendWithRoutines",
            json!({"json": payload.clone()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let routine_run_ids = body["json"]["routineRunIds"]
            .as_array()
            .expect("routineRunIds")
            .clone();
        assert_eq!(routine_run_ids.len(), 1);
        assert!(body["json"]["send"]["seq"].is_number());
        let send_seq = body["json"]["send"]["seq"].clone();
        let count = store.thread_messages_snapshot(THREAD).len();

        let mut replay = payload.clone();
        replay["text"] = json!("different text, same nonce");
        let (status, body) = call1(
            &app,
            "/rpc/threads/sendWithRoutines",
            json!({"json": replay}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["routineRunIds"], json!(routine_run_ids));
        assert_eq!(body["json"]["send"]["seq"], send_seq);
        assert_eq!(store.thread_messages_snapshot(THREAD).len(), count);

        let (status, body) = call1(
            &app,
            "/rpc/threads/sendWithRoutines",
            json!({"json": {"botId": BOT, "clientNonce": "swr-2", "routineIds": ["routine_1"]}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["json"].get("send").is_none(),
            "routines-only send has no message: {body}"
        );
        assert_eq!(
            body["json"]["routineRunIds"].as_array().expect("ids").len(),
            1
        );

        let count = store.thread_messages_snapshot(THREAD).len();
        let (status, body) = call1(
            &app,
            "/rpc/threads/sendWithRoutines",
            json!({"json": {"botId": BOT, "text": "hi", "clientNonce": "swr-3", "routineIds": ["routine_missing"]}}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(store.thread_messages_snapshot(THREAD).len(), count);

        // Native calendar: pending -> claim -> result for the device
        // session; no native session answers empty/refused.
        let run_id = store.seed_run(
            SPACE,
            THREAD,
            BOT,
            USER,
            RunStatus::Running,
            RunTrigger::User,
            SeedRun::default(),
        );
        let operation = json!({
            "action": "create_calendar_event",
            "input": {
                "calendar": {"source": "device", "accountId": "acc_1", "calendarId": "cal_1"},
                "event": {"title": "Dentist"}
            }
        });
        store.seed_calendar_request(
            SPACE,
            USER,
            "session_1",
            DEVICE_KEY,
            "calreq_1",
            &run_id,
            operation,
            60_000,
        );

        let (status, body) = call(
            &app,
            "/rpc/threads/nativeCalendarPending",
            Some("tok3"),
            Some(SPACE),
            json!({"json": {"botId": BOT, "deviceKey": DEVICE_KEY}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"].as_array().expect("pending").len(), 0);

        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarPending",
            json!({"json": {"botId": BOT, "deviceKey": "not-a-uuid"}}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarPending",
            json!({"json": {"botId": BOT, "deviceKey": DEVICE_KEY}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let pending = body["json"].as_array().expect("pending");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0]["id"], "calreq_1");
        assert_eq!(pending[0]["threadId"], THREAD);
        let remaining = pending[0]["remainingMs"].as_i64().expect("remainingMs");
        assert!((0..=NATIVE_CALENDAR_WINDOW_MS).contains(&remaining));

        let claim = json!({"id": "calreq_1", "runId": run_id.clone(), "threadId": THREAD, "deviceKey": DEVICE_KEY});
        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarClaim",
            json!({"json": claim.clone()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["id"], "calreq_1");
        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarClaim",
            json!({"json": claim.clone()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["json"].is_null(), "second claim answers null: {body}");

        let mut result = claim;
        result["response"] = json!({
            "status": "ok",
            "data": {"id": "evt_1", "calendar": {"source": "device", "accountId": "acc_1", "calendarId": "cal_1"}}
        });
        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarResult",
            json!({"json": result.clone()}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["accepted"], true);
        let (status, body) = call1(
            &app,
            "/rpc/threads/nativeCalendarResult",
            json!({"json": result}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["accepted"], false);
    }
}
