//! TS sources: ~/projects/rakazo/apps/api/src/bot-access/public-api-routes.ts
//! (mount + SSE framing), bot-access.ts (`createBotAccess`: key auth,
//! bot resolution, task create/read/follow), openai-compat.ts (chat shapes)
//! and openapi.ts (`/api/v1/openapi.json`). Contract shapes:
//! packages/contracts/src/bot-access/bot-access.ts (`PublicTask`,
//! `CreateTaskInput`, `TaskMessageInput`), mirrored field-for-field by
//! bins/cli/src/client.rs — that module has no `rakazo-contracts` twin yet,
//! so the wire structs live here until the contracts crate grows them.
//!
//! Behavior: `Bearer rkz_…` (or `x-api-key`) verified through
//! `rakazo-auth`'s hash-only key store (60 requests/minute per key -> 429
//! with `Retry-After`); each key acts only for its person and sees only
//! that person's bots/tasks. Turns run on `ScriptedAgentRuntime` events:
//! `Text` appends to the task output, `Ask` parks the task at
//! `needs_input`, `Done` completes it, a terminal runtime error fails it.
//! Task callbacks are recorded and their secret returned once; delivery
//! itself is the worker's `taskCallbackJob` (TS), not ported here.
//! Live wiring (`app.rs::live_router`): bots/users resolve through
//! the same in-memory (or Postgres) stores the session RPCs use, task
//! messages append to bot threads, and with a PG pool turns dispatch
//! as worker `run.continue` jobs over `rakazo_runs` (see
//! [`PublicApiState::live`]). Standalone `empty()`/seeded states keep
//! the scripted in-memory behavior for tests. Still deferred:
//! `taskCallbackSecret`'s HMAC derivation in `@rakazo/adapters`
//! (no Rust twin yet; the in-memory secret derives from the same
//! inputs via the auth crate's hash) and callback delivery itself.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{
        Arc, Mutex as SyncMutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::{get, post},
};
use futures_util::{Stream, StreamExt, stream};
use rakazo_adapters::{AgentRunRequest, AgentRuntime, AgentRuntimeEvent, ScriptedAgentRuntime};
use rakazo_auth::{
    API_KEY_RATE_LIMIT, SlidingWindowRateLimiter, StoredApiKey, VerifiedApiKey, create_api_key,
    hash_api_key, verify_api_key_record,
};
use rakazo_contracts::{
    ids::ConversationMode,
    threads::{THREAD_MESSAGE_TEXT_MAX_LENGTH, ThreadSendInput, ThreadTarget},
};
use rakazo_db::public_tasks::{
    PublicTaskStatus, TASK_FAILURE_MESSAGE, TaskAccess, TaskRead, TaskSnapshot, TaskViewer,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::Digest as _;
use tokio::sync::{Mutex, broadcast};

use crate::store_pg::{PgStore, PublicDispatch, public_storage_failure};

/// TS `MAX_PUBLIC_API_BODY_BYTES`: 1 MiB, applied to chat/task writes.
pub const MAX_PUBLIC_API_BODY_BYTES: usize = 1024 * 1024;
pub use rakazo_db::public_tasks::CREATE_RUNS_TABLE_SQL;
/// TS `NON_STREAMING_WAIT_MS`: a non-streaming chat waits 15 minutes.
pub const NON_STREAMING_WAIT_MS: u64 = 15 * 60_000;
/// TS `MAX_OPEN_FOLLOWS_PER_KEY`: live task streams one key may hold.
pub const MAX_OPEN_FOLLOWS_PER_KEY: usize = 20;
const MAX_OPEN_FOLLOWS_PER_USER: usize = MAX_OPEN_FOLLOWS_PER_KEY;
/// How often a task stream with nothing new says so (TS heartbeat ping).
const FOLLOW_PING_INTERVAL: Duration = Duration::from_secs(15);
const DURABLE_TASK_POLL_INTERVAL: Duration = Duration::from_millis(250);
const TASK_STORAGE_RETRY_AFTER_SECONDS: u64 = 1;

const SSE_HEADERS: [(&str, &str); 3] = [
    ("cache-control", "no-store"),
    ("connection", "keep-alive"),
    ("x-accel-buffering", "no"),
];

// ---------------------------------------------------------------------------
// Wire types (contracts bot-access.ts, field-for-field).

/// `TaskStatusSchema`: `taskSettled` is every state but `working`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Working,
    NeedsInput,
    Completed,
    Failed,
    Cancelled,
}

pub fn task_settled(status: TaskStatus) -> bool {
    status != TaskStatus::Working
}

/// `PublicTaskSchema`, as the CLI client deserializes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicTask {
    pub id: String,
    pub object: String,
    pub bot_id: String,
    pub status: TaskStatus,
    pub output: String,
    pub question: Option<String>,
    pub error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl From<TaskSnapshot> for PublicTask {
    fn from(snapshot: TaskSnapshot) -> Self {
        let status = match snapshot.status {
            PublicTaskStatus::Working => TaskStatus::Working,
            PublicTaskStatus::NeedsInput => TaskStatus::NeedsInput,
            PublicTaskStatus::Completed => TaskStatus::Completed,
            PublicTaskStatus::Failed => TaskStatus::Failed,
            PublicTaskStatus::Cancelled => TaskStatus::Cancelled,
        };
        Self {
            id: snapshot.id,
            object: "task".to_owned(),
            bot_id: snapshot.bot_id,
            status,
            output: snapshot.output,
            question: snapshot.question,
            error: (status == TaskStatus::Failed).then(|| TASK_FAILURE_MESSAGE.to_owned()),
            created_at: crate::store_pg::iso_of(snapshot.created_at),
            updated_at: crate::store_pg::iso_of(snapshot.updated_at),
        }
    }
}

/// `PublicBotSchema`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSpace {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicBot {
    pub id: String,
    pub name: String,
    pub space: PublicSpace,
}

/// `CreateTaskInputSchema` (validated in `validate_create_task`).
#[derive(Clone, Debug, Deserialize)]
pub struct CreateTaskInput {
    pub bot: String,
    pub input: String,
    pub callback_url: Option<String>,
}

/// `TaskMessageInputSchema`.
#[derive(Clone, Debug, Deserialize)]
pub struct TaskMessageInput {
    pub input: String,
}

/// `CreatedTask`: the task plus, only in this reply, the callback secret.
#[derive(Clone, Debug, Serialize)]
pub struct CreatedTask {
    #[serde(flatten)]
    pub task: PublicTask,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub callback_secret: Option<String>,
}

/// OpenAI `GET /models` list (`modelList`): each bot is a model owned by
/// its Space.
#[derive(Clone, Debug, Serialize)]
pub struct ModelEntry {
    pub id: String,
    pub object: &'static str,
    pub created: u64,
    pub owned_by: String,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelList {
    pub object: &'static str,
    pub data: Vec<ModelEntry>,
}

pub fn model_list(bots: &[PublicBot]) -> ModelList {
    ModelList {
        object: "list",
        data: bots
            .iter()
            .map(|bot| ModelEntry {
                id: bot.id.clone(),
                object: "model",
                created: 0,
                owned_by: bot.space.name.clone(),
                name: bot.name.clone(),
            })
            .collect(),
    }
}

/// Task-surface error: `{error:{message,status}}` (TS `taskError`).
#[derive(Clone, Debug, Serialize)]
pub struct TaskErrorBody {
    pub error: TaskErrorInner,
}

#[derive(Clone, Debug, Serialize)]
pub struct TaskErrorInner {
    pub message: String,
    pub status: u16,
}

/// OpenAI-surface error (`openAiError`); `param`/`code` are always null.
#[derive(Clone, Debug, Serialize)]
pub struct OpenAiErrorBody {
    pub error: OpenAiErrorInner,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenAiErrorInner {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: &'static str,
    pub param: Option<()>,
    pub code: Option<()>,
}

pub fn open_ai_error(status: u16, message: &str) -> OpenAiErrorBody {
    let error_type = match status {
        400 | 409 => "invalid_request_error",
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        _ => "api_error",
    };
    OpenAiErrorBody {
        error: OpenAiErrorInner {
            message: message.to_owned(),
            error_type,
            param: None,
            code: None,
        },
    }
}

/// Chat choice `finish_reason` (`finishReason`).
pub fn finish_reason(task: &PublicTask) -> &'static str {
    if task_settled(task.status) {
        "stop"
    } else {
        "length"
    }
}

pub fn completion_id(task: &PublicTask) -> String {
    format!("chatcmpl-{}", task.id)
}

/// The assistant text of a task, minus what `earlier_output` already said
/// before this request's message joined it (`taskAnswer`).
pub fn task_answer(task: &PublicTask, earlier_output: &str) -> String {
    let output = if !earlier_output.is_empty() && task.output.starts_with(earlier_output) {
        task.output[earlier_output.len()..]
            .strip_prefix("\n\n")
            .unwrap_or(&task.output[earlier_output.len()..])
    } else {
        &task.output
    };
    [output.to_owned(), task.question.clone().unwrap_or_default()]
        .iter()
        .filter(|part| !part.is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Text a stream has not sent yet (`unsentText`).
pub fn unsent_text(sent: &str, answer: &str) -> String {
    if let Some(rest) = answer.strip_prefix(sent) {
        return rest.to_owned();
    }
    let shared = sent
        .chars()
        .zip(answer.chars())
        .take_while(|(a, b)| a == b)
        .map(|(a, _)| a.len_utf8())
        .sum();
    let rest = answer[shared..].trim();
    if rest.is_empty() {
        String::new()
    } else {
        format!("\n\n{rest}")
    }
}

fn chat_content_delta(sent: &mut String, answer: String) -> ChatDelta {
    let content = unsent_text(sent, &answer);
    // A restarted run may rebuild text that this connection already sent.
    if !sent.starts_with(&answer) {
        *sent = answer;
    }
    ChatDelta {
        role: None,
        content: (!content.is_empty()).then_some(content),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatCompletion {
    pub id: String,
    pub object: &'static str,
    pub created: i64,
    pub model: String,
    pub choices: Vec<ChatCompletionChoice>,
    pub usage: ChatUsage,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatCompletionChoice {
    pub index: u32,
    pub message: ChatCompletionMessage,
    pub logprobs: Option<()>,
    pub finish_reason: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatCompletionMessage {
    pub role: &'static str,
    pub content: String,
    pub refusal: Option<()>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ChatUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
}

const NO_USAGE: ChatUsage = ChatUsage {
    prompt_tokens: 0,
    completion_tokens: 0,
    total_tokens: 0,
};

pub fn chat_completion(
    task: &PublicTask,
    model: &str,
    created: i64,
    earlier_output: &str,
) -> ChatCompletion {
    ChatCompletion {
        id: completion_id(task),
        object: "chat.completion",
        created,
        model: model.to_owned(),
        choices: vec![ChatCompletionChoice {
            index: 0,
            message: ChatCompletionMessage {
                role: "assistant",
                content: task_answer(task, earlier_output),
                refusal: None,
            },
            logprobs: None,
            finish_reason: finish_reason(task),
        }],
        usage: NO_USAGE,
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatCompletionChunk {
    pub id: String,
    pub object: &'static str,
    pub created: i64,
    pub model: String,
    pub choices: Vec<ChatChunkChoice>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ChatChunkChoice {
    pub index: u32,
    pub delta: ChatDelta,
    pub logprobs: Option<()>,
    pub finish_reason: Option<&'static str>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ChatDelta {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

pub fn chat_completion_chunk(
    task: &PublicTask,
    model: &str,
    created: i64,
    delta: ChatDelta,
    finish: Option<&'static str>,
) -> ChatCompletionChunk {
    ChatCompletionChunk {
        id: completion_id(task),
        object: "chat.completion.chunk",
        created,
        model: model.to_owned(),
        choices: vec![ChatChunkChoice {
            index: 0,
            delta,
            logprobs: None,
            finish_reason: finish,
        }],
    }
}

// ---------------------------------------------------------------------------
// Chat completion request (openai-compat.ts `ChatCompletionRequestSchema`).

#[derive(Clone, Debug, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<ChatContent>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum ChatContent {
    Text(String),
    Parts(Vec<ChatContentPart>),
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatContentPart {
    #[serde(rename = "type")]
    pub part_type: String,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChatCompletionRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub stream: Option<bool>,
}

/// The last user message's text, or the TS refusal (`latestUserText`).
pub fn latest_user_text(messages: &[ChatMessage]) -> Result<String, PublicFailure> {
    let bad =
        || PublicFailure::bad_request("messages: end with a user message with text".to_owned());
    let Some(last) = messages.last().filter(|message| message.role == "user") else {
        return Err(bad());
    };
    let text = match &last.content {
        Some(ChatContent::Text(text)) => text.clone(),
        Some(ChatContent::Parts(parts)) => parts
            .iter()
            .filter(|part| part.part_type == "text")
            .filter_map(|part| part.text.clone())
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
    .trim()
    .to_owned();
    if text.is_empty() {
        return Err(bad());
    }
    if rakazo_contracts::threads::utf16_len(&text) > THREAD_MESSAGE_TEXT_MAX_LENGTH {
        return Err(PublicFailure::bad_request(format!(
            "messages: the last user message is longer than {THREAD_MESSAGE_TEXT_MAX_LENGTH} characters"
        )));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// Failures, answered in the calling surface's own error shape.

/// A refusal before a bot is reached (`publicApiFailure`): HTTP status,
/// message, and the `Retry-After` seconds when the key is rate limited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublicFailure {
    pub status: u16,
    pub message: String,
    pub retry_after_seconds: Option<u64>,
}

impl PublicFailure {
    pub fn new(status: u16, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            retry_after_seconds: None,
        }
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(401, message)
    }

    pub fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, message)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, message)
    }

    pub fn too_many_requests(message: impl Into<String>) -> Self {
        Self::new(429, message)
    }

    pub fn with_retry_after(mut self, seconds: u64) -> Self {
        self.retry_after_seconds = Some(seconds.max(1));
        self
    }

    pub(crate) fn storage_unavailable() -> Self {
        Self::new(503, "Task storage is temporarily unavailable. Try again.")
            .with_retry_after(TASK_STORAGE_RETRY_AFTER_SECONDS)
    }

    pub(crate) fn task_not_found() -> Self {
        Self::not_found("No task with that id")
    }

    pub(crate) fn bot_not_found() -> Self {
        Self::not_found("No bot with that id or name")
    }

    pub(crate) fn space_paused() -> Self {
        Self::forbidden("This space is paused")
    }

    pub(crate) fn scoped_task(read: TaskRead) -> Result<TaskSnapshot, Self> {
        match read {
            TaskRead::Found(task) => Ok(task),
            TaskRead::Missing => Err(Self::task_not_found()),
            TaskRead::Paused => Err(Self::space_paused()),
            TaskRead::Revoked => Err(Self::unauthorized("Access has expired")),
        }
    }

    fn task_body(&self) -> TaskErrorBody {
        TaskErrorBody {
            error: TaskErrorInner {
                message: self.message.clone(),
                status: self.status,
            },
        }
    }

    fn task_response(&self) -> Response {
        self.respond(Json(self.task_body()))
    }

    fn open_ai_response(&self) -> Response {
        self.respond(Json(open_ai_error(self.status, &self.message)))
    }

    fn respond(&self, body: Json<impl Serialize>) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::BAD_REQUEST);
        let mut response = (status, body).into_response();
        if self.status == 401 {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer realm=\"rakazo\""),
            );
        }
        if let Some(seconds) = self.retry_after_seconds
            && let Ok(value) = header::HeaderValue::from_str(&seconds.to_string())
        {
            response.headers_mut().insert(header::RETRY_AFTER, value);
        }
        response
    }
}

// ---------------------------------------------------------------------------
// Key authentication (bot-access.ts `authenticate` / `presentedApiKey`).

/// The person a request's API key acts for (TS `KeyCaller`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyCaller {
    pub user_id: String,
    pub email: String,
    pub key_id: String,
    persisted_key: bool,
}

impl KeyCaller {
    fn persisted_key_id(&self) -> Option<&str> {
        self.persisted_key.then_some(self.key_id.as_str())
    }
}

/// `Authorization: Bearer <key>`, else `x-api-key` (as OpenAI clients send).
pub fn presented_api_key(headers: &HeaderMap) -> Option<String> {
    let get = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    if let Some(authorization) = get("authorization") {
        let trimmed = authorization.trim();
        if trimmed.len() > 6 && trimmed[..6].eq_ignore_ascii_case("bearer") {
            let rest = trimmed[6..].trim();
            let mut words = rest.split_whitespace();
            if let (Some(token), None) = (words.next(), words.next()) {
                return Some(token.to_owned());
            }
        }
    }
    get("x-api-key")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn now_secs() -> i64 {
    chrono::Utc::now().timestamp()
}

// ---------------------------------------------------------------------------
// Seed data: the in-memory twin of the TS Prisma reads.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedUser {
    pub user_id: String,
    pub email: String,
    pub deactivated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeedBot {
    pub id: String,
    pub name: String,
    pub space_id: String,
    pub space_name: String,
    pub space_paused: bool,
    pub owner_user_id: String,
}

impl SeedBot {
    pub fn public_bot(&self) -> PublicBot {
        PublicBot {
            id: self.id.clone(),
            name: self.name.clone(),
            space: PublicSpace {
                id: self.space_id.clone(),
                name: self.space_name.clone(),
            },
        }
    }
}

/// A contracts actor for `caller` in one space (TS `memberActor`).
fn actor_for(caller: &KeyCaller, space_id: &str) -> Option<rakazo_contracts::ids::Actor> {
    Some(rakazo_contracts::ids::Actor {
        user_id: rakazo_contracts::ids::Id::new(caller.user_id.clone()).ok()?,
        space_id: rakazo_contracts::ids::Id::new(space_id.to_owned()).ok()?,
        email: caller.email.clone(),
        is_deployment_owner: false,
    })
}

/// Bots visible through the app's in-memory stores.
fn shared_bots(shared: &SharedStores, caller: &KeyCaller) -> Vec<SeedBot> {
    let space_id = format!("space_{}", caller.user_id);
    let Some(actor) = actor_for(caller, &space_id) else {
        return Vec::new();
    };
    let navigation = shared.store.list_spaces(&actor);
    let mut bots = Vec::new();
    for space in &navigation.spaces {
        for bot in &space.bots {
            if bot.conversation_mode != ConversationMode::Shared {
                continue;
            }
            bots.push(SeedBot {
                id: bot.id.as_str().to_owned(),
                name: bot.name.clone(),
                space_id: space.id.as_str().to_owned(),
                space_name: space.name.clone(),
                space_paused: false,
                owner_user_id: caller.user_id.clone(),
            });
        }
    }
    bots
}

struct TaskInner {
    task: PublicTask,
    earlier_output: String,
}

struct TaskCell {
    owner_user_id: String,
    bot_id: String,
    space_id: String,
    space_paused: bool,
    callback_url: Option<String>,
    inner: Mutex<TaskInner>,
    tx: broadcast::Sender<()>,
}

impl TaskCell {
    fn new(
        owner_user_id: String,
        bot_id: String,
        space_id: String,
        space_paused: bool,
        callback_url: Option<String>,
        task: PublicTask,
    ) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            owner_user_id,
            bot_id,
            space_id,
            space_paused,
            callback_url,
            inner: Mutex::new(TaskInner {
                task,
                earlier_output: String::new(),
            }),
            tx,
        }
    }

    async fn snapshot(&self) -> PublicTask {
        self.inner.lock().await.task.clone()
    }

    async fn earlier_output(&self) -> String {
        self.inner.lock().await.earlier_output.clone()
    }

    fn subscribe(&self) -> broadcast::Receiver<()> {
        self.tx.subscribe()
    }

    async fn mutate<F: FnOnce(&mut PublicTask)>(&self, change: F) {
        {
            let mut inner = self.inner.lock().await;
            change(&mut inner.task);
            inner.task.updated_at = now_iso();
        }
        let _ = self.tx.send(());
    }
}

/// The live stores `live_router` builds (app.rs): the bots/threads
/// store behind `bots.*`/`threads.*`, the shared auth store behind
/// sessions, and optionally their Postgres twins. When present,
/// `/api/v1` reads bots from the same store a signed-in session
/// writes (TS `createBotAccess` routes every action through the app's
/// own procedures as the key's person), resolves users through the
/// auth store, appends task messages to bot threads, and — with a PG
/// pool — dispatches turns as `run.continue` jobs a worker drains
/// from `rakazo_runs` instead of running them inline.
struct SharedStores {
    store: Arc<crate::store::InMemoryStore>,
    auth: Option<crate::auth_routes::AuthStore>,
    pg_store: Option<Arc<PgStore>>,
    pg_pool: Option<sqlx::PgPool>,
}

struct Core {
    keys: Mutex<Vec<StoredApiKey>>,
    limiter: Mutex<SlidingWindowRateLimiter>,
    users: Mutex<HashMap<String, SeedUser>>,
    bots: Mutex<Vec<SeedBot>>,
    tasks: Mutex<HashMap<String, Arc<TaskCell>>>,
    runtime: Arc<ScriptedAgentRuntime>,

    open_follows: SyncMutex<FollowCounts>,
    task_pollers: SyncMutex<HashMap<String, Arc<TaskPoller>>>,
    requests_per_minute: u32,
    wait_timeout_ms: AtomicU64,
    ping_interval: Duration,
    callback_root_key: String,
    shared: Option<SharedStores>,
}

/// Scripted in-memory bot access: no database, no network. Seed it with
/// [`PublicApiState::add_user`], [`PublicApiState::add_api_key`] and
/// [`PublicApiState::add_bot`], or [`PublicApiState::seeded_for_tests`].
#[derive(Clone)]
pub struct PublicApiState {
    core: Arc<Core>,
}

impl PublicApiState {
    /// An empty store: every key is refused until seeded. Turns run on a
    /// scripted runtime.
    pub fn empty() -> Self {
        Self::from_shared(None)
    }

    /// The live wiring `live_router` mounts: bots/users resolve through
    /// the same stores the session RPCs use (see [`SharedStores`]).
    pub fn live(
        store: Arc<crate::store::InMemoryStore>,
        auth: crate::auth_routes::AuthStore,
        pg_store: Option<Arc<PgStore>>,
        pg_pool: Option<sqlx::PgPool>,
    ) -> Self {
        Self::from_shared(Some(SharedStores {
            store,
            auth: Some(auth),
            pg_store,
            pg_pool,
        }))
    }

    fn from_shared(shared: Option<SharedStores>) -> Self {
        Self {
            core: Arc::new(Core {
                keys: Mutex::new(Vec::new()),
                limiter: Mutex::new(SlidingWindowRateLimiter::new()),
                users: Mutex::new(HashMap::new()),
                bots: Mutex::new(Vec::new()),
                tasks: Mutex::new(HashMap::new()),
                runtime: Arc::new(ScriptedAgentRuntime::new()),

                open_follows: SyncMutex::default(),
                task_pollers: SyncMutex::default(),
                requests_per_minute: API_KEY_RATE_LIMIT.max_requests,
                wait_timeout_ms: AtomicU64::new(NON_STREAMING_WAIT_MS),
                ping_interval: FOLLOW_PING_INTERVAL,
                callback_root_key: "in-memory-callback-root".to_owned(),
                shared,
            }),
        }
    }

    /// Test seed: one user, one `rkz_` key (returned plaintext, shown
    /// once), and Chief + Helper bots in one unpaused space.
    pub fn seeded_for_tests() -> (Self, String) {
        let state = Self::empty();
        let now = now_ms();
        let created = create_api_key(
            "key_test_1",
            "user_1",
            "test key",
            &[7u8; rakazo_auth::API_KEY_ENTROPY_BYTES],
            now,
            None,
        )
        .expect("seed key creates");
        let plaintext = created.plaintext.clone();
        state.blocking_add_user(SeedUser {
            user_id: "user_1".to_owned(),
            email: "owner@example.com".to_owned(),
            deactivated: false,
        });
        state.blocking_add_api_key(created.record);
        state.blocking_add_bot(SeedBot {
            id: "bot_chief".to_owned(),
            name: "Chief".to_owned(),
            space_id: "space_1".to_owned(),
            space_name: "Home".to_owned(),
            space_paused: false,
            owner_user_id: "user_1".to_owned(),
        });
        state.blocking_add_bot(SeedBot {
            id: "bot_helper".to_owned(),
            name: "Helper".to_owned(),
            space_id: "space_1".to_owned(),
            space_name: "Home".to_owned(),
            space_paused: false,
            owner_user_id: "user_1".to_owned(),
        });
        (state, plaintext)
    }

    pub(crate) fn blocking_add_user(&self, user: SeedUser) {
        // Seed constructors run outside a runtime; `try_lock` keeps them
        // usable from synchronous test setup without blocking_on.
        if let Ok(mut users) = self.core.users.try_lock() {
            users.insert(user.user_id.clone(), user);
        }
    }

    pub(crate) fn blocking_add_api_key(&self, record: StoredApiKey) {
        if let Ok(mut keys) = self.core.keys.try_lock() {
            keys.push(record);
        }
    }

    /// Seed one API key from its plaintext (the env-seeded lifecycle
    /// key in `app.rs`): only the SHA-256 hash is kept, as for every
    /// key (TS better-auth `ApiKey` row).
    pub(crate) fn seed_api_key_plaintext_sync(
        &self,
        key_id: &str,
        user_id: &str,
        name: &str,
        plaintext: &str,
    ) {
        let start: String = plaintext.chars().take(8).collect();
        self.blocking_add_api_key(StoredApiKey {
            id: key_id.to_owned(),
            name: Some(name.to_owned()),
            start: Some(start),
            reference_id: user_id.to_owned(),
            prefix: Some("rkz_".to_owned()),
            key: hash_api_key(plaintext),
            enabled: Some(true),
            rate_limit_enabled: Some(true),
            rate_limit_time_window: None,
            rate_limit_max: None,
            request_count: Some(0),
            expires_at_ms: None,
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
            last_request_ms: None,
        });
    }

    pub(crate) fn blocking_add_bot(&self, bot: SeedBot) {
        if let Ok(mut bots) = self.core.bots.try_lock() {
            bots.push(bot);
        }
    }

    pub async fn add_user(&self, user: SeedUser) {
        self.core
            .users
            .lock()
            .await
            .insert(user.user_id.clone(), user);
    }

    pub async fn add_api_key(&self, record: StoredApiKey) {
        self.core.keys.lock().await.push(record);
    }

    pub async fn add_bot(&self, bot: SeedBot) {
        self.core.bots.lock().await.push(bot);
    }

    /// Sets the chat wait deadline (`NON_STREAMING_WAIT_MS` by default).
    pub fn with_wait_timeout(&self, timeout: Duration) -> Self {
        self.set_wait_timeout(timeout);
        self.clone()
    }

    pub fn set_wait_timeout(&self, timeout: Duration) {
        self.core
            .wait_timeout_ms
            .store(timeout.as_millis() as u64, Ordering::Relaxed);
    }

    fn wait_timeout(&self) -> Duration {
        Duration::from_millis(self.core.wait_timeout_ms.load(Ordering::Relaxed))
    }

    pub fn requests_per_minute(&self) -> u32 {
        self.core.requests_per_minute
    }
}

impl PublicApiState {
    async fn authenticate(&self, headers: &HeaderMap) -> Result<KeyCaller, PublicFailure> {
        let Some(key) = presented_api_key(headers) else {
            return Err(PublicFailure::unauthorized("Missing API key"));
        };
        // H9a: in live PG wiring the shared `api_keys` table is the
        // verification source (the same rows account issuance writes);
        // the in-memory seeded keys remain the fallback (env lifecycle
        // key, tests). A verified PG presentation also stamps
        // `lastRequest`/`requestCount` back onto the row.
        let mut verified = None;
        if let Some(pool) = self
            .core
            .shared
            .as_ref()
            .and_then(|shared| shared.pg_pool.clone())
        {
            let repo = rakazo_db::ApiKeyRepository::new(pool);
            let hex: String = sha2::Sha256::digest(key.as_bytes())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let record = repo
                .find_by_hashes(&[hash_api_key(&key), hex])
                .await
                .map_err(|_| public_storage_failure("authenticate", "database"))?;
            if let Some(record) = record {
                let now = now_ms();
                let result = {
                    let mut limiter = self.core.limiter.lock().await;
                    verify_api_key_record(&key, std::slice::from_ref(&record), &mut limiter, now)
                };
                if matches!(result, VerifiedApiKey::Ok { .. }) {
                    let count = record.request_count.unwrap_or(0) as i64 + 1;
                    if repo.touch(&record.id, count, now, now).await.is_err() {
                        tracing::warn!(class = "database", "api key touch failed");
                    }
                }
                verified = Some(result);
            }
        }
        let persisted_key = verified.is_some();
        let verified = match verified {
            Some(value) => value,
            None => {
                let records = self.core.keys.lock().await;
                let mut limiter = self.core.limiter.lock().await;
                verify_api_key_record(&key, &records, &mut limiter, now_ms())
            }
        };
        let (user_id, key_id) = match verified {
            VerifiedApiKey::Ok { user_id, key_id } => (user_id, key_id),
            VerifiedApiKey::RateLimited { retry_after_ms } => {
                return Err(
                    PublicFailure::too_many_requests("Too many requests for this API key")
                        .with_retry_after(retry_after_ms.div_ceil(1000)),
                );
            }
            VerifiedApiKey::Invalid => {
                return Err(PublicFailure::unauthorized("Invalid API key"));
            }
        };
        // The directory turned the account off: its keys stop with its sessions.
        let core_user = self.core.users.lock().await.get(&user_id).cloned();
        match core_user {
            Some(user) if !user.deactivated => {
                return Ok(KeyCaller {
                    user_id,
                    email: user.email,
                    key_id,
                    persisted_key,
                });
            }
            // A seeded deactivated account stays refused even when the
            // shared auth store also knows the user (same precedence as
            // the directory check in TS `authenticate`).
            Some(_) => return Err(PublicFailure::unauthorized("Invalid API key")),
            None => {}
        }
        if let Some(auth) = self
            .core
            .shared
            .as_ref()
            .and_then(|shared| shared.auth.as_ref())
        {
            let user = auth
                .get_user_by_id(&user_id)
                .await
                .map_err(|_| public_storage_failure("authenticate", "user_store"))?;
            if let Some(record) = user.filter(|record| !record.is_deactivated()) {
                return Ok(KeyCaller {
                    user_id,
                    email: record.email,
                    key_id,
                    persisted_key,
                });
            }
        }
        Err(PublicFailure::unauthorized("Invalid API key"))
    }

    fn pg_store(&self) -> Result<Option<&Arc<PgStore>>, PublicFailure> {
        match self.core.shared.as_ref() {
            Some(shared) if shared.pg_store.is_some() => Ok(shared.pg_store.as_ref()),
            Some(shared) if shared.pg_pool.is_some() => Err(PublicFailure::storage_unavailable()),
            _ => Ok(None),
        }
    }

    async fn list_bots(&self, caller: &KeyCaller) -> Result<Vec<SeedBot>, PublicFailure> {
        if let Some(store) = self.pg_store()? {
            return store
                .list_public_bots(&caller.user_id)
                .await
                .map_err(|_| public_storage_failure("list_bots", "database"));
        }
        let mut bots: Vec<SeedBot> = self
            .core
            .bots
            .lock()
            .await
            .iter()
            .filter(|bot| bot.owner_user_id == caller.user_id && !bot.space_paused)
            .cloned()
            .collect();
        if let Some(shared) = self.core.shared.as_ref() {
            for bot in shared_bots(shared, caller) {
                if !bots.iter().any(|existing| existing.id == bot.id) {
                    bots.push(bot);
                }
            }
        }
        Ok(bots)
    }

    /// A bot by id, or by a name only one of the caller's bots has.
    async fn resolve_bot(
        &self,
        caller: &KeyCaller,
        reference: &str,
    ) -> Result<SeedBot, PublicFailure> {
        let bots = self.list_bots(caller).await?;
        if let Some(bot) = bots
            .iter()
            .find(|bot| !bot.space_paused && bot.id == reference)
        {
            return Ok(bot.clone());
        }
        let mut named = bots
            .iter()
            .filter(|bot| !bot.space_paused && bot.name.eq_ignore_ascii_case(reference));
        if let Some(bot) = named.next() {
            if named.next().is_some() {
                return Err(PublicFailure::bad_request(
                    "More than one bot has that name; use its id",
                ));
            }
            return Ok(bot.clone());
        }
        let matches_paused = |bot: &SeedBot| {
            bot.space_paused && (bot.id == reference || bot.name.eq_ignore_ascii_case(reference))
        };
        if bots.iter().any(matches_paused)
            || (self.pg_store()?.is_none()
                && self
                    .core
                    .bots
                    .lock()
                    .await
                    .iter()
                    .any(|bot| bot.owner_user_id == caller.user_id && matches_paused(bot)))
        {
            return Err(PublicFailure::space_paused());
        }
        Err(PublicFailure::bot_not_found())
    }

    async fn own_memory_task(
        &self,
        caller: &KeyCaller,
        task_id: &str,
    ) -> Result<Arc<TaskCell>, PublicFailure> {
        let cell = self
            .core
            .tasks
            .lock()
            .await
            .get(task_id)
            .filter(|cell| cell.owner_user_id == caller.user_id)
            .cloned()
            .ok_or_else(PublicFailure::task_not_found)?;
        if cell.space_paused {
            return Err(PublicFailure::space_paused());
        }
        if let Some(shared) = &self.core.shared
            && let Some(actor) = actor_for(caller, &cell.space_id)
            && shared
                .store
                .get_bot_including_archived(&actor, &cell.bot_id)
                .is_ok_and(|bot| bot.conversation_mode == ConversationMode::Private)
        {
            return Err(PublicFailure::task_not_found());
        }
        Ok(cell)
    }

    async fn task_source(
        &self,
        caller: &KeyCaller,
        task_id: String,
    ) -> Result<TaskSource, PublicFailure> {
        match self.pg_store()? {
            Some(store) => Ok(TaskSource::postgres(store, caller, task_id)),
            None => self
                .own_memory_task(caller, &task_id)
                .await
                .map(TaskSource::Memory),
        }
    }

    fn acquire_follow(&self, caller: &KeyCaller) -> Result<FollowGuard, PublicFailure> {
        let mut follows = self.core.open_follows.lock().expect("follow counts");
        follows.check(caller)?;
        *follows.keys.entry(caller.key_id.clone()).or_default() += 1;
        *follows.users.entry(caller.user_id.clone()).or_default() += 1;
        Ok(FollowGuard {
            core: Arc::clone(&self.core),
            key_id: caller.key_id.clone(),
            user_id: caller.user_id.clone(),
        })
    }

    fn next_task_id(&self) -> String {
        crate::store_pg::unique_id("task")
    }

    fn callback_secret(&self, caller: &KeyCaller, callback_url: &str) -> String {
        // Stand-in for the adapters HMAC derivation (no Rust twin yet):
        // deterministic in (root, key, url), returned exactly once.
        hash_api_key(&format!(
            "{}:{}:{}",
            self.core.callback_root_key, caller.key_id, callback_url
        ))
    }

    /// Starts (or, while working, continues) a scripted turn for `text`.
    fn spawn_run(&self, cell: Arc<TaskCell>, text: String, thread_id: Option<String>) {
        let runtime = Arc::clone(&self.core.runtime);
        tokio::spawn(async move {
            let snapshot = cell.snapshot().await;
            let request = AgentRunRequest {
                bot_id: snapshot.bot_id.clone(),
                thread_id: thread_id.unwrap_or_else(|| format!("thread_{}", snapshot.bot_id)),
                run_id: snapshot.id.clone(),
                prompt: text,
                ..AgentRunRequest::default()
            };
            let mut events = runtime.run(request, None);
            while let Some(item) = events.next().await {
                match item {
                    Ok(AgentRuntimeEvent::Text { text }) => {
                        cell.mutate(|task| {
                            if !task.output.is_empty() && !task.output.ends_with('\n') {
                                task.output.push_str("\n\n");
                            }
                            task.output.push_str(&text);
                        })
                        .await;
                    }
                    Ok(AgentRuntimeEvent::Ask { text, .. }) => {
                        cell.mutate(|task| {
                            task.question = Some(text);
                            task.status = TaskStatus::NeedsInput;
                        })
                        .await;
                        return;
                    }
                    Ok(AgentRuntimeEvent::Done { text }) => {
                        cell.mutate(|task| {
                            if let Some(text) = text {
                                if task.output.is_empty() {
                                    task.output = text;
                                } else if !task.output.ends_with(&text) && !text.is_empty() {
                                    if !task.output.ends_with('\n') {
                                        task.output.push_str("\n\n");
                                    }
                                    task.output.push_str(&text);
                                }
                            }
                            task.question = None;
                            task.status = TaskStatus::Completed;
                        })
                        .await;
                        return;
                    }
                    Ok(_) => {}
                    Err(error) => {
                        let message = error.to_string();
                        cell.mutate(|task| {
                            task.error = Some(message);
                            task.status = TaskStatus::Failed;
                        })
                        .await;
                        return;
                    }
                }
            }
        });
    }

    /// Append to the memory chat before starting the scripted turn.
    async fn start_memory_turn(&self, cell: Arc<TaskCell>, bot: &SeedBot, text: String) {
        let thread_id = self.append_thread_message(&cell, bot, &text).await;
        self.spawn_run(cell, text, thread_id);
    }

    /// Append the task message to the bot's thread in the shared
    /// in-memory store (TS `threads.send` as the caller), returning
    /// the thread id for the run request. Best-effort: a bot that only
    /// exists as a seeded core bot has no thread row, and the turn
    /// still runs (the memory twin's previous behavior).
    async fn append_thread_message(
        &self,
        cell: &TaskCell,
        bot: &SeedBot,
        text: &str,
    ) -> Option<String> {
        let shared = self.core.shared.as_ref()?;
        let caller = KeyCaller {
            user_id: bot.owner_user_id.clone(),
            email: self
                .core
                .users
                .lock()
                .await
                .get(&bot.owner_user_id)
                .map(|user| user.email.clone())
                .unwrap_or_else(|| bot.owner_user_id.clone()),
            key_id: String::new(),
            persisted_key: false,
        };
        let actor = actor_for(&caller, &bot.space_id)?;
        let task_id = cell.snapshot().await.id;
        let input: rakazo_contracts::threads::ThreadSendInput =
            serde_json::from_value(serde_json::json!({
                "botId": bot.id,
                "text": text,
                "clientNonce": format!("api:{task_id}"),
            }))
            .ok()?;
        if shared
            .store
            .get_bot(&actor, &bot.id)
            .ok()?
            .conversation_mode
            != ConversationMode::Shared
        {
            return None;
        }
        if shared.store.send_message(&actor, &input).is_err() {
            tracing::debug!(bot_id = %bot.id, "public task: thread append skipped");
            return None;
        }
        shared
            .store
            .resolve_subscribe_thread(Some(&bot.id), None, None)
            .map(|(thread_id, _, _)| thread_id)
    }

    async fn send_durable_task(
        store: &Arc<PgStore>,
        caller: &KeyCaller,
        bot_id: String,
        space_id: &str,
        text: String,
        follow_task_id: Option<&str>,
    ) -> Result<StartedTask, PublicFailure> {
        let actor = actor_for(caller, space_id).ok_or_else(PublicFailure::storage_unavailable)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| PublicFailure::storage_unavailable())?;
        let nonce: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let input = ThreadSendInput {
            target: ThreadTarget {
                bot_id: Some(bot_id),
                group_id: None,
            },
            text: Some(text),
            client_nonce: Some(format!("api:{nonce}")),
            image_handling: None,
            artifact_ids: None,
            mentions: None,
            reply_to_message_id: None,
            reply_quote: None,
            reply_quotes: None,
            native_calendar_device_key: None,
            from_page: None,
            expected_thread_id: None,
        };
        let (provider, model_id) = deployment_model();
        let snapshot = store
            .send_public_message(
                &actor,
                &input,
                PublicDispatch {
                    key_id: caller.persisted_key_id(),
                    follow_task_id,
                    model: (&provider, &model_id),
                },
            )
            .await?;
        Ok(StartedTask {
            source: TaskSource::postgres(store, caller, snapshot.id.clone()),
            task: snapshot.into(),
            callback_secret: None,
        })
    }

    async fn new_task_cell(
        &self,
        caller: &KeyCaller,
        bot: &SeedBot,
        callback_url: Option<String>,
    ) -> Arc<TaskCell> {
        let now = now_iso();
        let task = PublicTask {
            id: self.next_task_id(),
            object: "task".to_owned(),
            bot_id: bot.id.clone(),
            status: TaskStatus::Working,
            output: String::new(),
            question: None,
            error: None,
            created_at: now.clone(),
            updated_at: now,
        };
        let cell = Arc::new(TaskCell::new(
            caller.user_id.clone(),
            bot.id.clone(),
            bot.space_id.clone(),
            bot.space_paused,
            callback_url,
            task,
        ));
        self.core
            .tasks
            .lock()
            .await
            .insert(cell.snapshot().await.id, Arc::clone(&cell));
        cell
    }

    /// `createTask`: resolve the bot, start its turn, and read the task.
    async fn create_task(
        &self,
        caller: &KeyCaller,
        bot_reference: &str,
        text: String,
        callback_url: Option<String>,
    ) -> Result<StartedTask, PublicFailure> {
        let bot = self.resolve_bot(caller, bot_reference).await?;
        if let Some(store) = self.pg_store()? {
            if callback_url.is_some() {
                return Err(PublicFailure::new(
                    503,
                    "Task callback delivery is unavailable",
                ));
            }
            return Self::send_durable_task(store, caller, bot.id, &bot.space_id, text, None).await;
        }
        let cell = self.new_task_cell(caller, &bot, callback_url.clone()).await;
        self.start_memory_turn(Arc::clone(&cell), &bot, text).await;
        let task = cell.snapshot().await;
        let callback_secret = callback_url
            .as_ref()
            .map(|url| self.callback_secret(caller, url));
        Ok(StartedTask {
            source: TaskSource::Memory(cell),
            task,
            callback_secret,
        })
    }

    /// `sendToTask`: a follow-up joins a live task; one sent after it
    /// settled starts (and returns) a new task for the same bot.
    async fn send_to_task(
        &self,
        caller: &KeyCaller,
        task_id: &str,
        text: String,
    ) -> Result<StartedTask, PublicFailure> {
        if let Some(store) = self.pg_store()? {
            let current = store
                .read_public_task(&caller.user_id, task_id, caller.persisted_key_id())
                .await?;
            return Self::send_durable_task(
                store,
                caller,
                current.bot_id,
                &current.space_id,
                text,
                Some(task_id),
            )
            .await;
        }
        let cell = self.own_memory_task(caller, task_id).await?;
        let current = cell.snapshot().await;
        if task_settled(current.status) {
            let bot = SeedBot {
                id: cell.bot_id.clone(),
                name: String::new(),
                space_id: cell.space_id.clone(),
                space_name: String::new(),
                space_paused: cell.space_paused,
                owner_user_id: caller.user_id.clone(),
            };
            let callback_url = cell.callback_url.clone();
            let fresh = self.new_task_cell(caller, &bot, callback_url).await;
            self.start_memory_turn(Arc::clone(&fresh), &bot, text).await;
            let task = fresh.snapshot().await;
            return Ok(StartedTask {
                source: TaskSource::Memory(fresh),
                task,
                callback_secret: None,
            });
        }
        {
            let mut inner = cell.inner.lock().await;
            inner.earlier_output = inner.task.output.clone();
            inner.task.question = None;
            inner.task.status = TaskStatus::Working;
            inner.task.updated_at = now_iso();
        }
        let _ = cell.tx.send(());
        self.spawn_run(Arc::clone(&cell), text, None);
        let task = cell.snapshot().await;
        Ok(StartedTask {
            source: TaskSource::Memory(cell),
            task,
            callback_secret: None,
        })
    }

    /// The task once it settles, or as it reads when the wait runs out
    /// (`waitForTask`); `wait` is the non-streaming chat wait.
    async fn wait_for_task(&self, started: StartedTask) -> Result<Arc<PublicTask>, PublicFailure> {
        let deadline = tokio::time::Instant::now() + self.wait_timeout();
        let mut updates = TaskUpdates::new(&self.core, started.source);
        let committed = Arc::new(started.task);
        let mut task = updates.starting_snapshot(&committed).await;
        let mut storage_unavailable = false;
        while !task_settled(task.status) {
            match tokio::time::timeout_at(deadline, updates.next()).await {
                Ok(Ok(next)) => {
                    task = next;
                    storage_unavailable = false;
                }
                Ok(Err(failure)) if failure.status == StatusCode::SERVICE_UNAVAILABLE.as_u16() => {
                    storage_unavailable = true
                }
                Ok(Err(failure)) => return Err(failure),
                Err(_) => return Ok(if storage_unavailable { committed } else { task }),
            }
        }
        Ok(task)
    }
}

/// The deployment model stamped on PG-dispatched runs
/// (`MODEL_PROVIDER`/`MODEL_ID`, the same env pair the worker boot
/// probe resolves; defaults mirror it: openrouter / openrouter/auto).
/// A worker run with no pinned model cannot resolve a provider, so
/// the API stamps the deployment default at dispatch (TS resolves the
/// bot's model connection at send time).
fn deployment_model() -> (String, String) {
    let provider = std::env::var("MODEL_PROVIDER")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "openrouter".to_owned());
    let id = std::env::var("MODEL_ID")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "openrouter/auto".to_owned());
    (provider, id)
}

enum TaskSource {
    Memory(Arc<TaskCell>),
    Postgres {
        store: Arc<PgStore>,
        user_id: String,
        key_id: Option<String>,
        task_id: String,
    },
}

impl TaskSource {
    fn postgres(store: &Arc<PgStore>, caller: &KeyCaller, task_id: String) -> Self {
        Self::Postgres {
            store: Arc::clone(store),
            user_id: caller.user_id.clone(),
            key_id: caller.persisted_key_id().map(str::to_owned),
            task_id,
        }
    }

    async fn read(&self) -> Result<PublicTask, PublicFailure> {
        match self {
            Self::Memory(cell) => Ok(cell.snapshot().await),
            Self::Postgres {
                store,
                user_id,
                key_id,
                task_id,
            } => store
                .read_public_task(user_id, task_id, key_id.as_deref())
                .await
                .map(PublicTask::from),
        }
    }

    async fn earlier_output(&self) -> String {
        match self {
            Self::Memory(cell) => cell.earlier_output().await,
            Self::Postgres { .. } => String::new(),
        }
    }
}

enum TaskUpdates {
    Memory {
        cell: Arc<TaskCell>,
        events: broadcast::Receiver<()>,
    },
    Postgres(PgTaskFollow),
}

impl TaskUpdates {
    fn new(core: &Arc<Core>, source: TaskSource) -> Self {
        match source {
            TaskSource::Memory(cell) => Self::Memory {
                events: cell.subscribe(),
                cell,
            },
            TaskSource::Postgres {
                store,
                user_id,
                key_id,
                task_id,
            } => Self::Postgres(PgTaskFollow::subscribe(
                core,
                store,
                task_id,
                (user_id, key_id),
            )),
        }
    }

    async fn starting_snapshot(&self, committed: &Arc<PublicTask>) -> Arc<PublicTask> {
        match self {
            Self::Memory { cell, .. } => Arc::new(cell.snapshot().await),
            Self::Postgres(_) => Arc::clone(committed),
        }
    }

    fn pool_closed(&self) -> bool {
        matches!(self, Self::Postgres(follow) if follow.poller.store.pool().is_closed())
    }

    async fn next(&mut self) -> Result<Arc<PublicTask>, PublicFailure> {
        match self {
            Self::Memory { cell, events } => {
                // A lagged receiver can still read the current snapshot.
                let _ = events.recv().await;
                Ok(Arc::new(cell.snapshot().await))
            }
            Self::Postgres(follow) => follow.next().await,
        }
    }
}

type TaskGrants = HashMap<u64, TaskAccess>;

struct TaskPollState {
    generation: u64,
    next_poll: tokio::time::Instant,
    grants: Result<TaskGrants, PublicFailure>,
    version: Option<serde_json::Value>,
    snapshot: Option<Arc<PublicTask>>,
}

struct TaskPoller {
    store: Arc<PgStore>,
    task_id: String,
    viewers: SyncMutex<HashMap<u64, (String, Option<String>)>>,
    next_slot: AtomicU64,
    state: Mutex<TaskPollState>,
}

impl TaskPoller {
    fn new(store: Arc<PgStore>, task_id: String) -> Self {
        Self {
            store,
            task_id,
            viewers: SyncMutex::default(),
            next_slot: AtomicU64::new(0),
            state: Mutex::new(TaskPollState {
                generation: 0,
                next_poll: tokio::time::Instant::now(),
                grants: Ok(TaskGrants::new()),
                version: None,
                snapshot: None,
            }),
        }
    }

    async fn refresh(&self, state: &mut TaskPollState) {
        let viewers: Vec<_> = self
            .viewers
            .lock()
            .expect("task viewers")
            .iter()
            .map(|(&slot, identity)| (slot, identity.clone()))
            .collect();
        let identities: Vec<_> = viewers
            .iter()
            .map(|(_, (user_id, key_id))| TaskViewer {
                user_id,
                key_id: key_id.as_deref(),
            })
            .collect();
        state.grants = match self
            .store
            .poll_public_task(&self.task_id, &identities, state.version.as_ref())
            .await
        {
            Ok(poll) if poll.access.len() == viewers.len() => {
                if let Some(snapshot) = poll.snapshot {
                    state.version = poll.version;
                    state.snapshot = Some(Arc::new(snapshot.into()));
                } else if !poll.access.contains(&TaskAccess::Allowed) {
                    state.version = None;
                    state.snapshot = None;
                }
                Ok(viewers
                    .iter()
                    .map(|(slot, _)| *slot)
                    .zip(poll.access)
                    .collect())
            }
            Ok(_) => Err(public_storage_failure("poll", "invalid_grant_count")),
            Err(failure) => Err(failure),
        };
        state.generation += 1;
        let interval = if state.grants.is_ok() {
            DURABLE_TASK_POLL_INTERVAL
        } else {
            Duration::from_secs(TASK_STORAGE_RETRY_AFTER_SECONDS)
        };
        state.next_poll = tokio::time::Instant::now() + interval;
    }
}

/// Followers drive a single read per task per interval. Each result carries
/// grants for the followers registered when that read began.
struct PgTaskFollow {
    core: Arc<Core>,
    poller: Arc<TaskPoller>,
    slot: u64,
    generation: u64,
}

impl PgTaskFollow {
    fn subscribe(
        core: &Arc<Core>,
        store: Arc<PgStore>,
        task_id: String,
        viewer: (String, Option<String>),
    ) -> Self {
        let mut tasks = core.task_pollers.lock().expect("task pollers");
        let poller = Arc::clone(
            tasks
                .entry(task_id.clone())
                .or_insert_with(|| Arc::new(TaskPoller::new(store, task_id))),
        );
        let slot = poller.next_slot.fetch_add(1, Ordering::Relaxed);
        poller
            .viewers
            .lock()
            .expect("task viewers")
            .insert(slot, viewer);
        Self {
            core: Arc::clone(core),
            poller,
            slot,
            generation: 0,
        }
    }

    async fn next(&mut self) -> Result<Arc<PublicTask>, PublicFailure> {
        loop {
            let mut state = self.poller.state.lock().await;
            if state.next_poll <= tokio::time::Instant::now() {
                self.poller.refresh(&mut state).await;
            }
            if self.generation < state.generation {
                self.generation = state.generation;
                match state.grants.as_ref().map_err(Clone::clone)?.get(&self.slot) {
                    Some(TaskAccess::Allowed) => {
                        return state
                            .snapshot
                            .clone()
                            .ok_or_else(|| public_storage_failure("poll", "missing_snapshot"));
                    }
                    Some(TaskAccess::Missing) => return Err(PublicFailure::task_not_found()),
                    Some(TaskAccess::Paused) => return Err(PublicFailure::space_paused()),
                    Some(TaskAccess::Revoked) => {
                        return Err(PublicFailure::unauthorized("Access has expired"));
                    }
                    None => {}
                }
            }
            let next_poll = state.next_poll;
            drop(state);
            tokio::time::sleep_until(next_poll).await;
        }
    }
}

impl Drop for PgTaskFollow {
    fn drop(&mut self) {
        let mut tasks = self.core.task_pollers.lock().expect("task pollers");
        let mut viewers = self.poller.viewers.lock().expect("task viewers");
        viewers.remove(&self.slot);
        if viewers.is_empty() {
            tasks.remove(&self.poller.task_id);
        }
    }
}

pub(crate) struct StartedTask {
    source: TaskSource,
    pub task: PublicTask,
    pub callback_secret: Option<String>,
}

#[derive(Default)]
struct FollowCounts {
    keys: HashMap<String, usize>,
    users: HashMap<String, usize>,
}

impl FollowCounts {
    fn check(&self, caller: &KeyCaller) -> Result<(), PublicFailure> {
        if self.keys.get(&caller.key_id).copied().unwrap_or(0) >= MAX_OPEN_FOLLOWS_PER_KEY {
            return Err(PublicFailure::too_many_requests(
                "Too many open streams for this API key",
            ));
        }
        if self.users.get(&caller.user_id).copied().unwrap_or(0) >= MAX_OPEN_FOLLOWS_PER_USER {
            return Err(PublicFailure::too_many_requests(
                "Too many open streams for this user",
            ));
        }
        Ok(())
    }
}

/// Releases both quotas even when the response body is dropped before polling.
pub struct FollowGuard {
    core: Arc<Core>,
    key_id: String,
    user_id: String,
}

impl Drop for FollowGuard {
    fn drop(&mut self) {
        fn release(counts: &mut HashMap<String, usize>, id: &str) {
            let count = counts.get_mut(id).expect("registered follow");
            *count -= 1;
            if *count == 0 {
                counts.remove(id);
            }
        }

        let mut follows = self.core.open_follows.lock().expect("follow counts");
        release(&mut follows.keys, &self.key_id);
        release(&mut follows.users, &self.user_id);
    }
}

fn task_changed(previous: &PublicTask, next: &PublicTask) -> bool {
    previous.output != next.output
        || previous.status != next.status
        || previous.question != next.question
}

fn sse_response<S>(stream: S, task_id: Option<&str>) -> Response
where
    S: Stream<Item = Result<Event, Infallible>> + Send + 'static,
{
    let mut response = Sse::new(stream).into_response();
    for (name, value) in SSE_HEADERS {
        if let Ok(header_value) = axum::http::HeaderValue::from_str(value) {
            response
                .headers_mut()
                .insert(axum::http::HeaderName::from_static(name), header_value);
        }
    }
    if let Some(task_id) = task_id {
        return with_task_id(response, task_id);
    }
    response
}

fn with_task_id(mut response: Response, task_id: &str) -> Response {
    if let Ok(value) = header::HeaderValue::from_str(task_id) {
        response.headers_mut().insert("x-rakazo-task-id", value);
    }
    response
}

fn ping_event() -> Event {
    Event::default().comment("keep-alive")
}

// ---------------------------------------------------------------------------
// Request validation (zod schemas in contracts / openai-compat).

fn utf16_len(text: &str) -> usize {
    rakazo_contracts::threads::utf16_len(text)
}

fn validate_task_text(field: &str, raw: &str) -> Result<String, PublicFailure> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(PublicFailure::bad_request(format!(
            "{field}: String must contain at least 1 character(s)"
        )));
    }
    if utf16_len(text) > THREAD_MESSAGE_TEXT_MAX_LENGTH {
        return Err(PublicFailure::bad_request(format!(
            "{field}: String must contain at most {THREAD_MESSAGE_TEXT_MAX_LENGTH} character(s)"
        )));
    }
    Ok(text.to_owned())
}

fn validate_create_task(
    input: &CreateTaskInput,
) -> Result<(String, String, Option<String>), PublicFailure> {
    let bot = input.bot.trim();
    if bot.is_empty() {
        return Err(PublicFailure::bad_request(
            "bot: String must contain at least 1 character(s)",
        ));
    }
    if bot.chars().count() > 200 {
        return Err(PublicFailure::bad_request(
            "bot: String must contain at most 200 character(s)",
        ));
    }
    let text = validate_task_text("input", &input.input)?;
    let callback_url = match &input.callback_url {
        Some(url) => {
            validate_callback_url(url)?;
            Some(url.clone())
        }
        None => None,
    };
    Ok((bot.to_owned(), text, callback_url))
}

fn validate_callback_url(url: &str) -> Result<(), PublicFailure> {
    let bad = || PublicFailure::bad_request("callback_url: Invalid url");
    if url.chars().count() > 2048 {
        return Err(PublicFailure::bad_request(
            "callback_url: String must contain at most 2048 character(s)",
        ));
    }
    // TS: `z.url({ protocol: /^https$/ })` plus SSRF checks in
    // `assertCallbackUrl`; the in-memory twin keeps the https rule.
    let Some(rest) = url.strip_prefix("https://") else {
        return Err(bad());
    };
    if rest.is_empty() || rest.split('/').next().is_none_or(str::is_empty) {
        return Err(bad());
    }
    Ok(())
}

fn validate_chat_request(request: &ChatCompletionRequest) -> Result<(), PublicFailure> {
    let model = request.model.trim();
    if model.is_empty() {
        return Err(PublicFailure::bad_request(
            "model: String must contain at least 1 character(s)",
        ));
    }
    if model.chars().count() > 200 {
        return Err(PublicFailure::bad_request(
            "model: String must contain at most 200 character(s)",
        ));
    }
    if request.messages.is_empty() {
        return Err(PublicFailure::bad_request(
            "messages: Array must contain at least 1 element(s)",
        ));
    }
    if request.messages.len() > 1000 {
        return Err(PublicFailure::bad_request(
            "messages: Array must contain at most 1000 element(s)",
        ));
    }
    Ok(())
}

/// Parse JSON without reflecting submitted values in validation errors.
fn parse_json<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, PublicFailure> {
    serde_json::from_slice::<T>(body).map_err(|error| {
        if error.is_data() {
            PublicFailure::bad_request("Invalid request body")
        } else {
            PublicFailure::bad_request("Send a JSON body")
        }
    })
}

// ---------------------------------------------------------------------------
// Handlers.

async fn openapi_handler(State(state): State<PublicApiState>) -> Response {
    let mut response = Json(public_api_openapi(state.requests_per_minute())).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("public, max-age=300"),
    );
    response
}

async fn models_handler(State(state): State<PublicApiState>, headers: HeaderMap) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.open_ai_response(),
    };
    let bots = match state.list_bots(&caller).await {
        Ok(bots) => bots,
        Err(failure) => return failure.open_ai_response(),
    };
    let bots: Vec<_> = bots
        .iter()
        .filter(|bot| !bot.space_paused)
        .map(SeedBot::public_bot)
        .collect();
    Json(model_list(&bots)).into_response()
}

async fn create_task_handler(
    State(state): State<PublicApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.task_response(),
    };
    let input: CreateTaskInput = match parse_json(&body) {
        Ok(input) => input,
        Err(failure) => return failure.task_response(),
    };
    let (bot, text, callback_url) = match validate_create_task(&input) {
        Ok(validated) => validated,
        Err(failure) => return failure.task_response(),
    };
    match state.create_task(&caller, &bot, text, callback_url).await {
        Ok(started) => (
            StatusCode::CREATED,
            Json(CreatedTask {
                task: started.task,
                callback_secret: started.callback_secret,
            }),
        )
            .into_response(),
        Err(failure) => failure.task_response(),
    }
}

async fn get_task_handler(
    State(state): State<PublicApiState>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.task_response(),
    };
    let source = match state.task_source(&caller, task_id).await {
        Ok(source) => source,
        Err(failure) => return failure.task_response(),
    };
    match source.read().await {
        Ok(task) => Json(task).into_response(),
        Err(failure) => failure.task_response(),
    }
}

async fn send_message_handler(
    State(state): State<PublicApiState>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
    body: Bytes,
) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.task_response(),
    };
    let input: TaskMessageInput = match parse_json(&body) {
        Ok(input) => input,
        Err(failure) => return failure.task_response(),
    };
    let text = match validate_task_text("input", &input.input) {
        Ok(text) => text,
        Err(failure) => return failure.task_response(),
    };
    match state.send_to_task(&caller, &task_id, text).await {
        Ok(started) => (StatusCode::CREATED, Json(started.task)).into_response(),
        Err(failure) => failure.task_response(),
    }
}

struct TaskFollowState {
    updates: TaskUpdates,
    last: Arc<PublicTask>,
    ping_interval: Duration,
    ping_due: tokio::time::Instant,
    _guard: FollowGuard,
    started: bool,
    ended: bool,
}

fn task_event(task: &PublicTask) -> Event {
    Event::default()
        .event("task")
        .data(serde_json::to_string(task).expect("PublicTask serializes"))
}

async fn get_task_events_handler(
    State(state): State<PublicApiState>,
    headers: HeaderMap,
    Path(task_id): Path<String>,
) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.task_response(),
    };
    let source = match state.task_source(&caller, task_id).await {
        Ok(source) => source,
        Err(failure) => return failure.task_response(),
    };
    let guard = match state.acquire_follow(&caller) {
        Ok(guard) => guard,
        Err(failure) => return failure.task_response(),
    };
    let mut updates = TaskUpdates::new(&state.core, source);
    let initial = match &updates {
        TaskUpdates::Memory { cell, .. } => Ok(Arc::new(cell.snapshot().await)),
        TaskUpdates::Postgres(_) => updates.next().await,
    };
    let last = match initial {
        Ok(task) => task,
        Err(failure) => return failure.task_response(),
    };
    let ping_interval = state.core.ping_interval;
    let task_id = last.id.clone();
    let follow = TaskFollowState {
        updates,
        last,
        ping_interval,
        ping_due: tokio::time::Instant::now() + ping_interval,
        _guard: guard,
        started: false,
        ended: false,
    };
    let events = stream::unfold(follow, |mut follow| async move {
        if !follow.started {
            follow.started = true;
            return Some((Ok(task_event(&follow.last)), follow));
        }
        if follow.ended || task_settled(follow.last.status) {
            return None;
        }
        loop {
            tokio::select! {
                next = follow.updates.next() => match next {
                    Ok(task) if task_changed(&follow.last, &task) => {
                        follow.last = task;
                        follow.ping_due = tokio::time::Instant::now() + follow.ping_interval;
                        return Some((Ok(task_event(&follow.last)), follow));
                    }
                    Ok(_) => {}
                    Err(failure) if failure.status == StatusCode::SERVICE_UNAVAILABLE.as_u16() && !follow.updates.pool_closed() => {}
                    Err(failure) => {
                        follow.ended = true;
                        let event = Event::default().event("error")
                            .data(serde_json::to_string(&failure.task_body()).expect("task error serializes"));
                        return Some((Ok(event), follow));
                    }
                },
                _ = tokio::time::sleep_until(follow.ping_due) => {
                    follow.ping_due = tokio::time::Instant::now() + follow.ping_interval;
                    return Some((Ok(ping_event()), follow));
                }
            }
        }
    });
    sse_response(events, Some(&task_id))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ChatPhase {
    Role,
    Streaming,
    /// Terminal chunk sent; the next step emits `[DONE]`.
    Done,
    /// `[DONE]` sent; the stream ends.
    Ended,
}

struct ChatFollowState {
    updates: TaskUpdates,
    model: String,
    created: i64,
    earlier_output: String,
    last: Arc<PublicTask>,
    sent_answer: String,
    phase: ChatPhase,
    outage_deadline: Option<tokio::time::Instant>,
    outage_timeout: Duration,
    ping_interval: Duration,
    ping_due: tokio::time::Instant,
    _guard: FollowGuard,
}

impl ChatFollowState {
    fn chunk(&self, delta: ChatDelta, finish: Option<&'static str>) -> Event {
        let body = chat_completion_chunk(&self.last, &self.model, self.created, delta, finish);
        Event::default().data(serde_json::to_string(&body).expect("chunk serializes"))
    }

    fn next_content(&mut self) -> Option<Event> {
        if task_settled(self.last.status) {
            return Some(self.terminal_event());
        }
        let answer = task_answer(&self.last, &self.earlier_output);
        let delta = chat_content_delta(&mut self.sent_answer, answer);
        delta.content.is_some().then(|| self.chunk(delta, None))
    }

    fn terminal_event(&mut self) -> Event {
        if matches!(self.last.status, TaskStatus::Failed | TaskStatus::Cancelled) {
            let message = self
                .last
                .error
                .clone()
                .unwrap_or_else(|| "The bot stopped".to_owned());
            self.phase = ChatPhase::Done;
            Event::default().data(
                serde_json::to_string(&open_ai_error(502, &message)).expect("error serializes"),
            )
        } else {
            self.phase = ChatPhase::Done;
            let answer = task_answer(&self.last, &self.earlier_output);
            let delta = chat_content_delta(&mut self.sent_answer, answer);
            self.chunk(delta, Some(finish_reason(&self.last)))
        }
    }
}

async fn chat_completions_handler(
    State(state): State<PublicApiState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let caller = match state.authenticate(&headers).await {
        Ok(caller) => caller,
        Err(failure) => return failure.open_ai_response(),
    };
    let request: ChatCompletionRequest = match parse_json(&body) {
        Ok(request) => request,
        Err(failure) => return failure.open_ai_response(),
    };
    if let Err(failure) = validate_chat_request(&request) {
        return failure.open_ai_response();
    }
    let text = match latest_user_text(&request.messages) {
        Ok(text) => text,
        Err(failure) => return failure.open_ai_response(),
    };
    let guard = match state.acquire_follow(&caller) {
        Ok(guard) => guard,
        Err(failure) => return failure.open_ai_response(),
    };
    let started = match state.create_task(&caller, &request.model, text, None).await {
        Ok(started) => started,
        Err(failure) => return failure.open_ai_response(),
    };
    let created = now_secs();
    let task_id = started.task.id.clone();

    let earlier_output = started.source.earlier_output().await;
    if request.stream != Some(true) {
        let task = match state.wait_for_task(started).await {
            Ok(task) => task,
            Err(failure) => return with_task_id(failure.open_ai_response(), &task_id),
        };
        let response = if matches!(task.status, TaskStatus::Failed | TaskStatus::Cancelled) {
            let message = task
                .error
                .clone()
                .unwrap_or_else(|| "The bot stopped".to_owned());
            (StatusCode::BAD_GATEWAY, Json(open_ai_error(502, &message))).into_response()
        } else {
            Json(chat_completion(
                &task,
                &request.model,
                created,
                &earlier_output,
            ))
            .into_response()
        };
        return with_task_id(response, &task_id);
    }

    let updates = TaskUpdates::new(&state.core, started.source);
    let last = updates.starting_snapshot(&Arc::new(started.task)).await;
    let follow = ChatFollowState {
        updates,
        model: request.model.clone(),
        created,
        earlier_output,
        last,
        sent_answer: String::new(),
        phase: ChatPhase::Role,
        outage_deadline: None,
        outage_timeout: state.wait_timeout(),
        ping_interval: state.core.ping_interval,
        ping_due: tokio::time::Instant::now() + state.core.ping_interval,
        _guard: guard,
    };
    let events = stream::unfold(follow, |mut follow| async move {
        match follow.phase {
            ChatPhase::Role => {
                follow.phase = ChatPhase::Streaming;
                let event = follow.chunk(
                    ChatDelta {
                        role: Some("assistant"),
                        content: None,
                    },
                    None,
                );
                Some((Ok(event), follow))
            }
            ChatPhase::Streaming => {
                if let Some(event) = follow.next_content() {
                    return Some((Ok(event), follow));
                }
                loop {
                    tokio::select! {
                        next = follow.updates.next() => match next {
                            Ok(task) => {
                                follow.outage_deadline = None;
                                if task_changed(&follow.last, &task) {
                                    follow.last = task;
                                    follow.ping_due = tokio::time::Instant::now() + follow.ping_interval;
                                    if let Some(event) = follow.next_content() {
                                        return Some((Ok(event), follow));
                                    }
                                }
                            }
                            Err(failure) if failure.status == StatusCode::SERVICE_UNAVAILABLE.as_u16() => {
                                follow.outage_deadline.get_or_insert_with(|| tokio::time::Instant::now() + follow.outage_timeout);
                            }
                            Err(failure) => {
                                follow.phase = ChatPhase::Done;
                                let body = open_ai_error(failure.status, &failure.message);
                                let event = Event::default().data(serde_json::to_string(&body).expect("error serializes"));
                                return Some((Ok(event), follow));
                            }
                        },
                        _ = async {
                            match follow.outage_deadline {
                                Some(deadline) => tokio::time::sleep_until(deadline).await,
                                None => std::future::pending().await,
                            }
                        } => {
                            follow.phase = ChatPhase::Done;
                            let event = follow.chunk(ChatDelta::default(), Some(finish_reason(&follow.last)));
                            return Some((Ok(event), follow));
                        }
                        _ = tokio::time::sleep_until(follow.ping_due) => {
                            follow.ping_due = tokio::time::Instant::now() + follow.ping_interval;
                            return Some((Ok(ping_event()), follow));
                        }
                    }
                }
            }
            ChatPhase::Done => {
                follow.phase = ChatPhase::Ended;
                Some((Ok(Event::default().data("[DONE]")), follow))
            }
            ChatPhase::Ended => None,
        }
    });
    sse_response(events, Some(&task_id))
}

// ---------------------------------------------------------------------------
// OpenAPI document (openapi.ts, minimal generation from the surface above).

/// The OpenAPI description of `/api/v1` for `requests_per_minute` allowed
/// per key. Relative server, so it resolves wherever it is served.
pub fn public_api_openapi(requests_per_minute: u32) -> serde_json::Value {
    let task_error = json!({
        "type": "object",
        "properties": {"error": {"type": "object", "properties": {
            "message": {"type": "string"}, "status": {"type": "integer"}
        }, "required": ["message", "status"]}},
        "required": ["error"]
    });
    let openai_error = json!({
        "type": "object",
        "properties": {"error": {"type": "object", "properties": {
            "message": {"type": "string"}, "type": {"type": "string"},
            "param": {"type": "null"}, "code": {"type": "null"}
        }, "required": ["message", "type"]}},
        "required": ["error"]
    });
    let errors = |schema: &str| {
        json!({
            "400": {"description": "Invalid request", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}}},
            "401": {"description": "Missing or invalid API key", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}}},
            "403": {"description": "The bot's Space is paused", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}}},
            "404": {"description": "No such bot or task for this key", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}}},
            "409": {"description": "The bot is busy with someone else's request; the message is already in its chat", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}}},
            "429": {"description": "Too many requests for this key", "content": {"application/json": {"schema": {"$ref": format!("#/components/schemas/{schema}")}}},
                    "headers": {"Retry-After": {"description": "Seconds to wait before retrying", "schema": {"type": "integer"}}}}
        })
    };
    let ref_schema = |name: &str| json!({"$ref": format!("#/components/schemas/{name}")});
    let json_schema = |name: &str| json!({"application/json": {"schema": ref_schema(name)}});
    let task_id_param =
        json!([{"name": "id", "in": "path", "required": true, "schema": {"type": "string"}}]);
    let description = format!(
        "Hand work to your bots from scripts and other agents. An API key acts as you: it can use the bots you can use. Each key may make {requests_per_minute} requests a minute."
    );
    let mut paths = serde_json::Map::new();
    let mut insert = |path: &str, method: &str, operation: serde_json::Value| {
        let entry = paths.entry(path.to_owned()).or_insert_with(|| json!({}));
        entry
            .as_object_mut()
            .expect("path entry is an object")
            .insert(method.to_owned(), operation);
    };
    insert(
        "/models",
        "get",
        json!({
            "summary": "List the bots this key can use, as OpenAI models",
            "responses": {"200": {"description": "The bots", "content": json_schema("ModelList")}}
        }),
    );
    insert(
        "/chat/completions",
        "post",
        json!({
            "summary": "Send the last user message to a bot and return its reply",
            "description": "`model` is a bot's id or exact name. Streams server-sent chunks when `stream` is true. The `x-rakazo-task-id` header names the task the turn runs as.",
            "requestBody": {"required": true, "content": json_schema("ChatCompletionRequest")},
            "responses": {
                "200": {
                    "description": "The bot's reply",
                    "headers": {"x-rakazo-task-id": {"schema": {"type": "string"}}},
                    "content": {
                        "application/json": {"schema": ref_schema("ChatCompletion")},
                        "text/event-stream": {"schema": {"type": "string"}}
                    }
                },
                "502": {"description": "The turn failed", "content": json_schema("OpenAiError")}
            }
        }),
    );
    insert(
        "/tasks",
        "post",
        json!({
            "summary": "Start a task",
            "requestBody": {"required": true, "content": json_schema("CreateTaskInput")},
            "responses": {"201": {"description": "The task. `callback_secret` is returned once, when `callback_url` is set.", "content": json_schema("CreatedTask")}}
        }),
    );
    insert(
        "/tasks/{id}",
        "get",
        json!({
            "summary": "Read a task",
            "parameters": task_id_param.clone(),
            "responses": {"200": {"description": "The task", "content": json_schema("Task")}}
        }),
    );
    insert(
        "/tasks/{id}/events",
        "get",
        json!({
            "summary": "Stream a task as server-sent `task` events until it settles",
            "parameters": task_id_param.clone(),
            "responses": {"200": {"description": "Each `task` event's data is the task as JSON", "content": {"text/event-stream": {"schema": {"type": "string"}}}}}
        }),
    );
    insert(
        "/tasks/{id}/messages",
        "post",
        json!({
            "summary": "Send a follow-up, such as an answer to the bot's question",
            "description": "A follow-up to a task that has ended starts a new task, which is returned.",
            "parameters": task_id_param,
            "requestBody": {"required": true, "content": json_schema("TaskMessageInput")},
            "responses": {"201": {"description": "The task the message went to", "content": json_schema("Task")}}
        }),
    );
    let mut paths = json!(paths);
    // Merge the per-surface error responses (TaskError for tasks,
    // OpenAiError for models/chat), as TS `errors(schema)` does.
    for (path, schema) in [
        ("/models", "OpenAiError"),
        ("/chat/completions", "OpenAiError"),
    ] {
        let method = if path == "/models" { "get" } else { "post" };
        let mut extra = errors(schema);
        if let Some(existing) = paths[path][method]["responses"].as_object() {
            for (key, value) in existing {
                extra
                    .as_object_mut()
                    .expect("errors object")
                    .insert(key.clone(), value.clone());
            }
        }
        paths[path][method]["responses"] = extra;
    }
    for path in [
        "/tasks",
        "/tasks/{id}",
        "/tasks/{id}/events",
        "/tasks/{id}/messages",
    ] {
        let method = if path.ends_with("messages") || path == "/tasks" {
            "post"
        } else {
            "get"
        };
        let mut extra = errors("TaskError");
        if let Some(existing) = paths[path][method]["responses"].as_object() {
            for (key, value) in existing {
                extra
                    .as_object_mut()
                    .expect("errors object")
                    .insert(key.clone(), value.clone());
            }
        }
        paths[path][method]["responses"] = extra;
    }
    json!({
        "openapi": "3.1.0",
        "info": {"title": "Rakazo API", "version": "1", "description": description},
        "externalDocs": {"url": "https://rakazo.com/docs/bot-api/"},
        "servers": [{"url": "/api/v1"}],
        "security": [{"bearerAuth": []}],
        "paths": paths,
        "components": {
            "securitySchemes": {"bearerAuth": {"type": "http", "scheme": "bearer",
                "description": "An API key from Settings, under API keys."}},
            "schemas": {
                "Task": {"type": "object", "properties": {
                    "id": {"type": "string"}, "object": {"const": "task"},
                    "bot_id": {"type": "string"},
                    "status": {"enum": ["working", "needs_input", "completed", "failed", "cancelled"]},
                    "output": {"type": "string"},
                    "question": {"type": ["string", "null"]},
                    "error": {"type": ["string", "null"]},
                    "created_at": {"type": "string"}, "updated_at": {"type": "string"}
                }, "required": ["id", "object", "bot_id", "status", "output", "question", "error", "created_at", "updated_at"]},
                "CreatedTask": {"type": "object", "properties": {
                    "callback_secret": {"type": "string"}
                }},
                "CreateTaskInput": {"type": "object", "properties": {
                    "bot": {"type": "string", "minLength": 1, "maxLength": 200},
                    "input": {"type": "string", "minLength": 1},
                    "callback_url": {"type": "string", "format": "uri"}
                }, "required": ["bot", "input"]},
                "TaskMessageInput": {"type": "object", "properties": {
                    "input": {"type": "string", "minLength": 1}
                }, "required": ["input"]},
                "ChatCompletionRequest": {"type": "object", "properties": {
                    "model": {"type": "string", "minLength": 1, "maxLength": 200},
                    "messages": {"type": "array", "minItems": 1, "maxItems": 1000, "items": {"type": "object", "properties": {
                        "role": {"type": "string"},
                        "content": {"anyOf": [{"type": "string"}, {"type": "array"}, {"type": "null"}]}
                    }, "required": ["role"]}},
                    "stream": {"type": "boolean"}
                }, "required": ["model", "messages"]},
                "ModelList": {"type": "object", "properties": {
                    "object": {"const": "list"},
                    "data": {"type": "array", "items": {"type": "object", "properties": {
                        "id": {"type": "string"}, "object": {"const": "model"},
                        "owned_by": {"type": "string"}, "name": {"type": "string"}
                    }, "required": ["id", "object", "name"]}}
                }, "required": ["object", "data"]},
                "ChatCompletion": {"type": "object", "properties": {
                    "id": {"type": "string"}, "object": {"const": "chat.completion"},
                    "created": {"type": "integer"}, "model": {"type": "string"},
                    "choices": {"type": "array", "items": {"type": "object", "properties": {
                        "index": {"type": "integer"},
                        "message": {"type": "object", "properties": {
                            "role": {"const": "assistant"}, "content": {"type": "string"},
                            "refusal": {"type": "null"}
                        }, "required": ["role", "content"]},
                        "finish_reason": {"enum": ["stop", "length"]}
                    }, "required": ["index", "message", "finish_reason"]}}
                }, "required": ["id", "object", "created", "model", "choices"]},
                "TaskError": task_error,
                "OpenAiError": openai_error
            }
        }
    })
}

/// Router for `/api/v1` alone (openapi, models, chat, tasks), ready to
/// merge into the API router. Body writes are capped at 1 MiB.
pub fn public_api_router(state: PublicApiState) -> Router {
    Router::new()
        .route("/api/v1/openapi.json", get(openapi_handler))
        .route("/api/v1/models", get(models_handler))
        .route("/api/v1/chat/completions", post(chat_completions_handler))
        .route("/api/v1/tasks", post(create_task_handler))
        .route("/api/v1/tasks/{id}", get(get_task_handler))
        .route("/api/v1/tasks/{id}/events", get(get_task_events_handler))
        .route("/api/v1/tasks/{id}/messages", post(send_message_handler))
        .layer(axum::extract::DefaultBodyLimit::max(
            MAX_PUBLIC_API_BODY_BYTES,
        ))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::{Request as HttpRequest, StatusCode},
    };
    use serde::Deserialize;
    use tower::ServiceExt;

    /// The CLI client's task shape (bins/cli/src/client.rs `PublicTask`),
    /// redeclared so this suite proves the wire bodies it deserializes.
    #[allow(dead_code)] // field-for-field mirror of the CLI wire shape
    #[derive(Debug, Deserialize)]
    struct CliPublicTask {
        id: String,
        object: String,
        bot_id: String,
        status: String,
        output: String,
        question: Option<String>,
        error: Option<String>,
        created_at: String,
        updated_at: String,
    }

    #[derive(Debug, Deserialize)]
    struct CliCreatedTask {
        #[serde(flatten)]
        task: CliPublicTask,
        #[serde(default)]
        callback_secret: Option<String>,
    }

    #[test]
    fn task_ids_never_collide_across_states() {
        // Review C1 regression: two fresh API states (replicas or a
        // restarted process reusing a PID) sharing Postgres must mint
        // disjoint task/run ids. OS-random ids make collisions
        // practically impossible; this guards against regressing to
        // per-process counters.
        let (a, _) = PublicApiState::seeded_for_tests();
        let (b, _) = PublicApiState::seeded_for_tests();
        let ids_a: std::collections::HashSet<String> = (0..200).map(|_| a.next_task_id()).collect();
        let ids_b: std::collections::HashSet<String> = (0..200).map(|_| b.next_task_id()).collect();
        assert_eq!(ids_a.len(), 200);
        assert_eq!(ids_b.len(), 200);
        assert!(ids_a.is_disjoint(&ids_b));
    }

    fn seeded_router() -> (Router, String) {
        let (state, key) = PublicApiState::seeded_for_tests();
        (public_api_router(state), key)
    }

    fn authed(
        method: &str,
        uri: &str,
        key: &str,
        body: Option<serde_json::Value>,
    ) -> HttpRequest<Body> {
        let mut request = HttpRequest::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {key}"));
        if body.is_some() {
            request = request.header("content-type", "application/json");
        }
        request
            .body(Body::from(
                body.map(|value| value.to_string()).unwrap_or_default(),
            ))
            .expect("request builds")
    }

    async fn body_json(response: axum::response::Response) -> serde_json::Value {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        serde_json::from_slice(&bytes).expect("body is JSON")
    }

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body reads");
        String::from_utf8(bytes.to_vec()).expect("body is UTF-8")
    }

    async fn wait_settled(app: &Router, key: &str, task_id: &str) -> CliPublicTask {
        for _ in 0..100 {
            let response = app
                .clone()
                .oneshot(authed(
                    "GET",
                    &format!("/api/v1/tasks/{task_id}"),
                    key,
                    None,
                ))
                .await
                .expect("task reads");
            assert_eq!(response.status(), StatusCode::OK);
            let task: CliPublicTask = serde_json::from_value(body_json(response).await)
                .expect("CLI task shape deserializes");
            if task.status != "working" {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("task {task_id} never settled");
    }

    #[test]
    fn pure_helpers_match_ts() {
        // openAiError type table.
        assert_eq!(
            open_ai_error(401, "x").error.error_type,
            "authentication_error"
        );
        assert_eq!(open_ai_error(429, "x").error.error_type, "rate_limit_error");
        assert_eq!(
            open_ai_error(409, "x").error.error_type,
            "invalid_request_error"
        );
        assert_eq!(open_ai_error(500, "x").error.error_type, "api_error");
        // taskAnswer strips earlier output and joins the question.
        let mut task = PublicTask {
            id: "t1".into(),
            object: "task".into(),
            bot_id: "b1".into(),
            status: TaskStatus::Completed,
            output: "old\n\nnew".into(),
            question: Some("why?".into()),
            error: None,
            created_at: "now".into(),
            updated_at: "now".into(),
        };
        assert_eq!(task_answer(&task, "old"), "new\n\nwhy?");
        assert_eq!(task_answer(&task, ""), "old\n\nnew\n\nwhy?");
        // unsentText: prefix growth and divergence.
        assert_eq!(unsent_text("ab", "abcd"), "cd");
        assert_eq!(unsent_text("abx", "aby"), "\n\ny");
        assert_eq!(unsent_text("ab", "ab"), "");
        // finishReason / settled.
        assert_eq!(finish_reason(&task), "stop");
        task.status = TaskStatus::Working;
        assert_eq!(finish_reason(&task), "length");
        assert!(!task_settled(TaskStatus::Working));
        assert!(task_settled(TaskStatus::NeedsInput));
        // latestUserText: parts join, non-user tail refuses.
        let messages = vec![
            ChatMessage {
                role: "system".into(),
                content: Some(ChatContent::Text("s".into())),
            },
            ChatMessage {
                role: "user".into(),
                content: Some(ChatContent::Parts(vec![
                    ChatContentPart {
                        part_type: "text".into(),
                        text: Some("one".into()),
                    },
                    ChatContentPart {
                        part_type: "image".into(),
                        text: None,
                    },
                    ChatContentPart {
                        part_type: "text".into(),
                        text: Some("two".into()),
                    },
                ])),
            },
        ];
        assert_eq!(latest_user_text(&messages).unwrap(), "one\ntwo");
        let assistant_tail = vec![ChatMessage {
            role: "assistant".into(),
            content: None,
        }];
        assert_eq!(latest_user_text(&assistant_tail).unwrap_err().status, 400);
    }

    #[test]
    fn pg_run_projection_hides_failure_detail() {
        let now = chrono::Utc::now();
        let task = PublicTask::from(TaskSnapshot {
            id: "task".to_owned(),
            bot_id: "bot".to_owned(),
            space_id: "space".to_owned(),
            thread_id: "thread".to_owned(),
            latest_run_id: "run".to_owned(),
            status: PublicTaskStatus::Failed,
            output: String::new(),
            question: None,
            created_at: now,
            updated_at: now,
        });
        assert_eq!(task.status, TaskStatus::Failed);
        assert_eq!(
            task.error.as_deref(),
            Some("The bot could not finish this task")
        );
    }

    #[tokio::test]
    async fn postgres_outage_has_retry_hint_and_leaves_memory_empty() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy_with(sqlx::postgres::PgConnectOptions::new());
        pool.close().await;
        let (mut state, key) = PublicApiState::seeded_for_tests();
        Arc::get_mut(&mut state.core)
            .expect("isolated state")
            .shared = Some(SharedStores {
            store: Arc::new(crate::store::InMemoryStore::new()),
            auth: None,
            pg_store: Some(Arc::new(PgStore::new(pool.clone()))),
            pg_pool: Some(pool),
        });
        let response = public_api_router(state.clone())
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({"bot":"Chief", "input":"synthetic input"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(response.headers().contains_key(header::RETRY_AFTER));
        assert!(state.core.tasks.lock().await.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires TEST_DATABASE_URL"]
    async fn pg_unreadable_key_uses_the_public_storage_error_path() {
        crate::pg_test_schema::with_schema(async |pool| {
            let (mut state, key) = PublicApiState::seeded_for_tests();
            Arc::get_mut(&mut state.core).expect("isolated state").shared = Some(SharedStores {
                store: Arc::new(crate::store::InMemoryStore::new()),
                auth: None,
                pg_store: Some(Arc::new(PgStore::new(pool.clone()))),
                pg_pool: Some(pool.clone()),
            });
            sqlx::query(r#"ALTER TABLE api_keys ALTER "createdAt" DROP NOT NULL"#)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(r#"INSERT INTO api_keys (id, "referenceId", key, "updatedAt")
                           VALUES ('fixture', 'user_1', $1, now())"#)
                .bind(hash_api_key(&key))
                .execute(&pool)
                .await
                .unwrap();
            let response = public_api_router(state)
                .oneshot(authed("GET", "/api/v1/models", &key, None))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert!(response.headers().contains_key(header::RETRY_AFTER));
        }).await;
    }

    #[test]
    fn presented_key_prefers_bearer_then_x_api_key() {
        let mut headers = HeaderMap::new();
        headers.insert("x-api-key", "rkz_x".parse().unwrap());
        assert_eq!(presented_api_key(&headers).as_deref(), Some("rkz_x"));
        headers.insert("authorization", "Bearer rkz_y".parse().unwrap());
        assert_eq!(presented_api_key(&headers).as_deref(), Some("rkz_y"));
        headers.insert("authorization", "bearer rkz_z".parse().unwrap());
        assert_eq!(presented_api_key(&headers).as_deref(), Some("rkz_z"));
    }

    #[tokio::test]
    async fn openapi_is_public_and_describes_the_surface() {
        let (app, _key) = seeded_router();
        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/openapi.json")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("cache-control").unwrap(),
            "public, max-age=300"
        );
        let doc = body_json(response).await;
        assert_eq!(doc["openapi"], "3.1.0");
        assert_eq!(doc["servers"][0]["url"], "/api/v1");
        for path in [
            "/models",
            "/chat/completions",
            "/tasks",
            "/tasks/{id}",
            "/tasks/{id}/events",
            "/tasks/{id}/messages",
        ] {
            assert!(doc["paths"].get(path).is_some(), "missing path {path}");
        }
        assert_eq!(
            doc["components"]["schemas"]["TaskError"]["properties"]["error"]["properties"]["status"]
                ["type"],
            "integer"
        );
    }

    #[tokio::test]
    async fn missing_and_invalid_keys_are_refused_openai_style() {
        let (app, key) = seeded_router();
        // No key at all.
        let response = app
            .clone()
            .oneshot(
                HttpRequest::builder()
                    .uri("/api/v1/models")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get("www-authenticate").is_some());
        let body = body_json(response).await;
        assert_eq!(body["error"]["message"], "Missing API key");
        assert_eq!(body["error"]["type"], "authentication_error");
        assert_eq!(body["error"]["code"], serde_json::Value::Null);
        // Wrong key.
        let response = app
            .clone()
            .oneshot(authed("GET", "/api/v1/models", "rkz_wrong", None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(response).await["error"]["message"],
            "Invalid API key"
        );
        // Task surface answers in its own shape.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                "rkz_wrong",
                Some(json!({"bot": "Chief", "input": "hi"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = body_json(response).await;
        assert_eq!(body["error"]["status"], 401);
        assert!(body["error"]["message"].as_str().is_some());
        let _ = key;
    }

    #[tokio::test]
    async fn models_list_bots_as_openai_models() {
        let (app, key) = seeded_router();
        let response = app
            .clone()
            .oneshot(authed("GET", "/api/v1/models", &key, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["object"], "list");
        let data = body["data"].as_array().unwrap();
        assert_eq!(data.len(), 2);
        assert_eq!(data[0]["id"], "bot_chief");
        assert_eq!(data[0]["object"], "model");
        assert_eq!(data[0]["owned_by"], "Home");
        assert_eq!(data[0]["name"], "Chief");
    }

    #[tokio::test]
    async fn task_lifecycle_matches_cli_client_shapes() {
        let (app, key) = seeded_router();
        // POST /tasks (CLI body {bot, input}), settled via GET polling.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({"bot": "Chief", "input": "say hello"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: CliCreatedTask = serde_json::from_value(body_json(response).await).unwrap();
        assert_eq!(created.task.object, "task");
        assert_eq!(created.task.bot_id, "bot_chief");
        assert_eq!(created.callback_secret, None);
        let task_id = created.task.id.clone();

        let settled = wait_settled(&app, &key, &task_id).await;
        assert_eq!(settled.status, "completed");
        assert!(!settled.output.is_empty());

        // POST /tasks/:id/messages on a settled task starts a new task.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                &format!("/api/v1/tasks/{task_id}/messages"),
                &key,
                Some(json!({"input": "and again"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let follow_up: CliPublicTask = serde_json::from_value(body_json(response).await).unwrap();
        assert_ne!(follow_up.id, task_id);
        let settled2 = wait_settled(&app, &key, &follow_up.id).await;
        assert_eq!(settled2.status, "completed");

        // Unknown task: task error shape.
        let response = app
            .clone()
            .oneshot(authed("GET", "/api/v1/tasks/task_nope", &key, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_json(response).await;
        assert_eq!(body["error"]["status"], 404);
        assert_eq!(body["error"]["message"], "No task with that id");

        // Unknown bot name.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({"bot": "Nobody", "input": "hi"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(
            body_json(response).await["error"]["message"],
            "No bot with that id or name"
        );
    }

    #[tokio::test]
    async fn task_events_stream_task_sse_frames() {
        let (app, key) = seeded_router();
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({"bot": "bot_helper", "input": "stream me"})),
            ))
            .await
            .unwrap();
        let created: CliCreatedTask = serde_json::from_value(body_json(response).await).unwrap();
        let settled = wait_settled(&app, &key, &created.task.id).await;
        assert_eq!(settled.status, "completed");

        let response = app
            .clone()
            .oneshot(authed(
                "GET",
                &format!("/api/v1/tasks/{}/events", created.task.id),
                &key,
                None,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/event-stream")
        );
        let text = body_text(response).await;
        assert!(text.contains("event: task"), "frames: {text}");
        assert!(text.contains(&created.task.id), "frames: {text}");
        assert!(text.contains("\"completed\""), "frames: {text}");
    }

    #[tokio::test]
    async fn chat_nonstreaming_and_streaming_shapes() {
        let (app, key) = seeded_router();
        // Non-streaming: OpenAI chat.completion + x-rakazo-task-id.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/chat/completions",
                &key,
                Some(json!({
                    "model": "Chief",
                    "messages": [{"role": "user", "content": "hello there"}]
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("x-rakazo-task-id").is_some());
        let body = body_json(response).await;
        assert_eq!(body["object"], "chat.completion");
        assert!(body["id"].as_str().unwrap().starts_with("chatcmpl-"));
        assert_eq!(body["choices"][0]["finish_reason"], "stop");
        assert!(
            !body["choices"][0]["message"]["content"]
                .as_str()
                .unwrap()
                .is_empty()
        );
        assert_eq!(body["usage"]["total_tokens"], 0);

        // Streaming: role chunk, content chunks, [DONE].
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/chat/completions",
                &key,
                Some(json!({
                    "model": "bot_chief",
                    "stream": true,
                    "messages": [{"role": "user", "content": "stream hello"}]
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("content-type")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("text/event-stream")
        );
        let text = body_text(response).await;
        assert!(text.contains("chat.completion.chunk"), "frames: {text}");
        assert!(text.contains("\"role\":\"assistant\""), "frames: {text}");
        assert!(text.contains("data: [DONE]"), "frames: {text}");

        // Request not ending in a user message: 400.
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/chat/completions",
                &key,
                Some(json!({
                    "model": "Chief",
                    "messages": [{"role": "assistant", "content": "hi"}]
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"]["type"],
            "invalid_request_error"
        );
    }

    #[tokio::test]
    async fn failed_turn_is_502_openai_error() {
        let (app, key) = seeded_router();
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/chat/completions",
                &key,
                Some(json!({
                    "model": "Chief",
                    "messages": [{"role": "user", "content": "please fail this run"}]
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let body = body_json(response).await;
        assert_eq!(body["error"]["type"], "api_error");
        assert!(!body["error"]["message"].as_str().unwrap().is_empty());
    }

    #[test]
    fn chat_stream_does_not_repeat_replayed_prefix() {
        let mut sent = String::new();
        let mut delta = |answer: &str| chat_content_delta(&mut sent, answer.to_owned()).content;
        assert_eq!(delta("first"), Some("first".to_owned()));
        assert_eq!(delta(""), None);
        assert_eq!(delta("fir"), None);
        assert_eq!(delta("first"), None);
        assert_eq!(delta("first and second"), Some(" and second".to_owned()));
    }

    #[test]
    fn follow_limit_counts_keys_and_users_and_releases_both() {
        let state = PublicApiState::empty();
        let mut caller = KeyCaller {
            user_id: "member".to_owned(),
            key_id: "primary".to_owned(),
            email: String::new(),
            persisted_key: false,
        };
        let mut guards = (0..MAX_OPEN_FOLLOWS_PER_KEY)
            .map(|_| state.acquire_follow(&caller).unwrap())
            .collect::<Vec<_>>();
        let key_limit = state.acquire_follow(&caller).err().unwrap();
        assert_eq!(key_limit.status, 429);
        assert_eq!(key_limit.message, "Too many open streams for this API key");
        caller.key_id = "secondary".to_owned();
        let user_limit = state.acquire_follow(&caller).err().unwrap();
        assert_eq!(user_limit.status, 429);
        assert_eq!(user_limit.message, "Too many open streams for this user");
        caller.user_id = "other_member".to_owned();
        assert!(state.acquire_follow(&caller).is_ok());
        caller.user_id = "member".to_owned();
        drop(guards.pop());
        assert!(state.acquire_follow(&caller).is_ok());
    }

    #[test]
    fn memory_bot_list_omits_private_bots() {
        let store = Arc::new(crate::store::InMemoryStore::new());
        let caller = KeyCaller {
            user_id: "fixture_member".to_owned(),
            key_id: "fixture_key".to_owned(),
            email: "member@example.test".to_owned(),
            persisted_key: false,
        };
        let space_id = format!("space_{}", caller.user_id);
        store.seed_space(&space_id, "Home", &[caller.user_id.as_str()], true);
        store
            .create_bot(
                &actor_for(&caller, &space_id).unwrap(),
                &rakazo_contracts::bots::CreateBotInput {
                    name: "Private Bot".to_owned(),
                    conversation_mode: Some(ConversationMode::Private),
                    ..Default::default()
                },
            )
            .unwrap();
        let shared = SharedStores {
            store,
            auth: None,
            pg_store: None,
            pg_pool: None,
        };
        assert!(shared_bots(&shared, &caller).is_empty());
    }

    #[tokio::test]
    async fn wait_returns_committed_receipt_when_storage_is_unavailable() {
        let pool = sqlx::PgPool::connect_lazy("postgresql:///unused").unwrap();
        pool.close().await;
        let state = PublicApiState::empty().with_wait_timeout(Duration::from_millis(20));
        let task = PublicTask {
            id: "fixture_task".to_owned(),
            object: "task".to_owned(),
            bot_id: "fixture_bot".to_owned(),
            status: TaskStatus::Working,
            output: String::new(),
            question: None,
            error: None,
            created_at: now_iso(),
            updated_at: now_iso(),
        };
        let result = state
            .wait_for_task(StartedTask {
                source: TaskSource::Postgres {
                    store: Arc::new(PgStore::new(pool)),
                    user_id: "fixture_member".to_owned(),
                    key_id: Some("fixture_key".to_owned()),
                    task_id: task.id.clone(),
                },
                task: task.clone(),
                callback_secret: None,
            })
            .await
            .expect("a committed task remains acknowledged");
        assert_eq!(*result, task);
    }

    #[tokio::test]
    async fn durable_followers_share_one_poller_until_last_drop() {
        let pool = sqlx::PgPool::connect_lazy("postgresql:///unused").unwrap();
        let store = Arc::new(PgStore::new(pool));
        let state = PublicApiState::empty();
        let first = PgTaskFollow::subscribe(
            &state.core,
            Arc::clone(&store),
            "task".to_owned(),
            ("member".to_owned(), Some("first_key".to_owned())),
        );
        let second = PgTaskFollow::subscribe(
            &state.core,
            store,
            "task".to_owned(),
            ("member".to_owned(), Some("second_key".to_owned())),
        );
        assert!(Arc::ptr_eq(&first.poller, &second.poller));
        assert_ne!(first.slot, second.slot);
        drop(first);
        assert!(state.core.task_pollers.lock().unwrap().contains_key("task"));
        drop(second);
        assert!(state.core.task_pollers.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rate_limited_key_gets_429_with_retry_after() {
        let state = PublicApiState::empty();
        let created = create_api_key(
            "key_limited",
            "user_1",
            "limited",
            &[9u8; rakazo_auth::API_KEY_ENTROPY_BYTES],
            now_ms(),
            Some(2),
        )
        .unwrap();
        let plaintext = created.plaintext.clone();
        state
            .add_user(SeedUser {
                user_id: "user_1".into(),
                email: "owner@example.com".into(),
                deactivated: false,
            })
            .await;
        state.add_api_key(created.record).await;
        state
            .add_bot(SeedBot {
                id: "bot_chief".into(),
                name: "Chief".into(),
                space_id: "space_1".into(),
                space_name: "Home".into(),
                space_paused: false,
                owner_user_id: "user_1".into(),
            })
            .await;
        let app = public_api_router(state);
        for _ in 0..2 {
            let response = app
                .clone()
                .oneshot(authed("GET", "/api/v1/models", &plaintext, None))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        let response = app
            .clone()
            .oneshot(authed("GET", "/api/v1/models", &plaintext, None))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(response.headers().get("retry-after").is_some());
        let body = body_json(response).await;
        assert_eq!(body["error"]["type"], "rate_limit_error");
        assert_eq!(
            body["error"]["message"],
            "Too many requests for this API key"
        );
    }

    #[tokio::test]
    async fn callback_secret_returned_once_and_bad_callback_refused() {
        let (app, key) = seeded_router();
        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({
                    "bot": "Chief",
                    "input": "call back",
                    "callback_url": "https://example.test/hook"
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let created: CliCreatedTask = serde_json::from_value(body_json(response).await).unwrap();
        assert!(
            created
                .callback_secret
                .as_ref()
                .is_some_and(|s| !s.is_empty())
        );
        // The secret appears only in this reply, not on later reads.
        let response = app
            .clone()
            .oneshot(authed(
                "GET",
                &format!("/api/v1/tasks/{}", created.task.id),
                &key,
                None,
            ))
            .await
            .unwrap();
        let raw = body_text(response).await;
        assert!(
            !raw.contains("callback_secret"),
            "read leaked secret: {raw}"
        );

        let response = app
            .clone()
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &key,
                Some(json!({
                    "bot": "Chief",
                    "input": "call back",
                    "callback_url": "http://example.test/hook"
                })),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn ambiguous_bot_name_is_400() {
        let state = PublicApiState::empty();
        let created = create_api_key(
            "key_amb",
            "user_1",
            "amb",
            &[3u8; rakazo_auth::API_KEY_ENTROPY_BYTES],
            now_ms(),
            None,
        )
        .unwrap();
        let plaintext = created.plaintext.clone();
        state
            .add_user(SeedUser {
                user_id: "user_1".into(),
                email: "owner@example.com".into(),
                deactivated: false,
            })
            .await;
        state.add_api_key(created.record).await;
        for (id, space) in [("bot_a", "space_a"), ("bot_b", "space_b")] {
            state
                .add_bot(SeedBot {
                    id: id.into(),
                    name: "Twin".into(),
                    space_id: space.into(),
                    space_name: "Home".into(),
                    space_paused: false,
                    owner_user_id: "user_1".into(),
                })
                .await;
        }
        let app = public_api_router(state);
        let response = app
            .oneshot(authed(
                "POST",
                "/api/v1/tasks",
                &plaintext,
                Some(json!({"bot": "twin", "input": "hi"})),
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"]["message"],
            "More than one bot has that name; use its id"
        );
    }
}
