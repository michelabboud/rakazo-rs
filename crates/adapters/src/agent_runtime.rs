//! TS source: ~/projects/rakazo/packages/adapter-kit/src/agent-runtime.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/interfaces.ts (AgentRuntime)
//!
//! Rust twin of the agent-runtime contract: `AgentRuntimeEvent` union,
//! `AgentRunRequest`, usage accounting types, and the `AgentRuntime` trait
//! (`run` -> event stream, `abort`). Callback fields that are TS closures are
//! `Arc<dyn Fn(...) -> BoxFuture>`; `AbortSignal` fields are [`crate::types::AbortSignal`].

use std::fmt;
use std::pin::Pin;
use std::sync::Arc;

use futures_util::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{AbortSignal, AdapterDescriptor, BoxFuture};

/// Stream of runtime events; items are `Ok(event)` or one terminal `Err`.
pub type AgentEventStream<'a> =
    Pin<Box<dyn Stream<Item = Result<AgentRuntimeEvent, AgentRuntimeError>> + Send + 'a>>;

/// Error item on an [`AgentEventStream`] (TS: the async generator throws).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum AgentRuntimeError {
    /// A scripted run whose prompt asked to fail (`fail this run`).
    #[error("{0}")]
    Failed(String),
}

/// Provider-neutral per-call measurements. Null means unavailable, never
/// free/zero. Input excludes cache buckets. Reasoning is included in output.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_request_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<UsageOperationKind>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_snapshot: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_source: Option<String>,
    /// Our own count for a call that reached the provider but ended without a
    /// reported cost, deliberately low. `if_stopped` is a full count for an
    /// aborted call, priced at full rates when the user stopped its run, so
    /// stopping a call is never a discount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_tokens: Option<CountedTokens>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CountedTokens {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub if_stopped: Option<StoppedCount>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoppedCount {
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Exclusive workflow cost bucket; retrieval tool turns are detected for answer calls.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageOperationKind {
    #[default]
    Answer,
    Setup,
    Retrieval,
    Subagent,
    Compaction,
}

/// Who pays for a model call: the user's subscription or key, the deployment, or its credits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelBilling {
    Subscription,
    ApiKey,
    CustomEndpoint,
    Organization,
    Credits,
    Deployment,
}

/// Preferred thinking effort for reasoning models; clamped to the model's supported set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThinkingLevel {
    Off,
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

/// Adapter-supplied cache policy metadata; absent fields mean unknown.
/// TS aliases the contracts `CacheCapabilities`; fields arrive with Wave 2.
pub type CacheCapabilities = Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AgentContextStrategy {
    Current,
    #[default]
    Retrieval,
    Snapshots,
    CacheAware,
}

/// TS `DEFAULT_CONTEXT_STRATEGY`.
pub const DEFAULT_CONTEXT_STRATEGY: AgentContextStrategy = AgentContextStrategy::Retrieval;

/// TS `AgentRuntimeCapabilities` (interfaces.ts via agent-runtime.ts).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentRuntimeCapabilities {
    pub streaming: bool,
    pub compaction: bool,
    pub tools: bool,
    pub scripted: bool,
}

/// In-process OAuth material for a single agent run. Not part of any RPC or
/// persisted contract. TS `AgentModelOAuthCredential`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentModelOAuthCredential {
    #[serde(rename = "type")]
    pub credential_type: String,
    pub access: String,
    pub refresh: String,
    pub expires: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// Why a stored OAuth credential is being dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelCredentialRetireReason {
    TerminalRefreshFailure,
    AccountChanged,
}

/// Identity of the stored credential material whose refresh attempt triggered retirement.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelCredentialFailedState {
    pub access: String,
    pub refresh: String,
    pub expires: i64,
}

/// Persist a refreshed credential back to the encrypted store.
pub type PersistCredential =
    Arc<dyn Fn(AgentModelOAuthCredential) -> BoxFuture<'static, ()> + Send + Sync>;
/// Refresh under the shared lock: call `refresh` on the stored copy only if no
/// other refresh already rotated it.
pub type RefreshCredential = Arc<
    dyn Fn(
            AgentModelOAuthCredential,
            Arc<
                dyn Fn(
                        AgentModelOAuthCredential,
                        AbortSignal,
                    ) -> BoxFuture<'static, Option<AgentModelOAuthCredential>>
                    + Send
                    + Sync,
            >,
        ) -> BoxFuture<'static, AgentModelOAuthCredential>
        + Send
        + Sync,
>;
/// Drop the stored credential after a terminal provider rejection.
pub type RetireCredential = Arc<
    dyn Fn(
            ModelCredentialRetireReason,
            Option<String>,
            Option<ModelCredentialFailedState>,
        ) -> BoxFuture<'static, Option<bool>>
        + Send
        + Sync,
>;

/// In-process OAuth wiring carried with a resolved model (TS `AgentRunModel.oauth`).
#[derive(Clone, Default)]
pub struct ModelOAuth {
    pub credential: Option<AgentModelOAuthCredential>,
    pub persist: Option<PersistCredential>,
    pub refresh: Option<RefreshCredential>,
    pub retire: Option<RetireCredential>,
}

/// Server-side spending authorization called around each model request.
pub trait ModelCallObserver: Send + Sync {
    fn before_call<'a>(&'a self, call: ModelCallInfo) -> BoxFuture<'a, String>;
    fn after_call<'a>(
        &'a self,
        reservation_id: String,
        usage: Option<AgentUsage>,
    ) -> BoxFuture<'a, Option<AgentUsage>>;
    fn on_request_id<'a>(
        &'a self,
        reservation_id: String,
        provider_request_id: String,
    ) -> BoxFuture<'a, ()>;
}

/// One model request as reported to a [`ModelCallObserver`] (TS `beforeCall` arg).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCallInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<UsageOperationKind>,
    pub provider: String,
    pub model_id: String,
    pub input_tokens_estimate: u64,
    /// Null when the protocol cannot enforce an output bound.
    pub max_output_tokens: Option<u64>,
    /// Conservative dollar bound from resolved pricing; absent means unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Explicit adapter-known write bucket required by this request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_retention: Option<String>,
}

/// A resolved model connection for one run (TS `AgentRunModel`, data fields).
/// The TS `callObserver` is [`AgentRunModel::call_observer`]; `oauth.persist` /
/// `refresh` / `retire` live on [`ModelOAuth`].
#[derive(Clone, Default)]
pub struct AgentRunModel {
    pub call_observer: Option<Arc<dyn ModelCallObserver>>,
    pub billing: Option<ModelBilling>,
    pub cache_capabilities: Option<CacheCapabilities>,
    pub provider: String,
    pub id: String,
    /// Opaque id of the stored connection serving it, so a model can fall back to another account.
    pub connection_id: Option<String>,
    /// The bot explicitly chose this personal connection, disabling account backups.
    pub fixed_personal_connection: bool,
    pub api_key: Option<String>,
    /// Cloudflare account id stored with a gateway BYOK credential.
    pub account_id: Option<String>,
    /// Cloudflare AI Gateway id stored with a gateway BYOK credential.
    pub gateway_id: Option<String>,
    pub project_id: Option<String>,
    pub region: Option<String>,
    /// Route only to endpoints that keep no prompts or replies, where offered.
    pub zero_data_retention: bool,
    pub base_url: Option<String>,
    /// TS `ModelApiProtocol` from contracts (Wave 2); kept as the wire string.
    pub api_protocol: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
    /// The connection owner may reach a private or loopback `baseUrl`; absent means deny.
    pub allow_private_endpoint: Option<bool>,
    /// Whether this custom connection accepts standard reasoning_effort.
    pub reasoning: Option<bool>,
    /// Whether this custom connection accepts image input.
    pub accepts_images: Option<bool>,
    /// Maximum number of image inputs the model connection accepts in one request.
    pub max_images_per_prompt: Option<u32>,
    /// Maximum completion tokens sent to the model endpoint.
    pub max_tokens: Option<u32>,
    /// Generic connection context window, overriding catalog limits when configured.
    pub context_window: Option<u64>,
    /// Live provider token pricing (USD per 1M tokens) for compatible endpoints.
    pub cost: Option<ModelCost>,
    /// Preferred thinking effort; clamped to the model's supported set.
    pub thinking_level: Option<Option<ThinkingLevel>>,
    /// In-process OAuth credential from the encrypted store for this run.
    pub oauth: Option<ModelOAuth>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// An ordered backup model reference (TS `fallbackModels` pick).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackModelRef {
    pub provider: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

/// An image handed to the model with a prompt or history turn (TS `AgentInputImage`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInputImage {
    pub name: String,
    /// `image/jpeg` | `image/png` | `image/webp` | `image/gif`
    pub mime_type: String,
    #[serde(with = "byte_array")]
    pub data: Vec<u8>,
}

/// serde helper: raw bytes as a JSON array of numbers, like a TS `Uint8Array` dump.
mod byte_array {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serde_json::Value::Array(bytes.iter().map(|b| serde_json::Value::from(*b)).collect())
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let values = Vec::<u8>::deserialize(deserializer)?;
        Ok(values)
    }
}

/// Who sent a steering message. Only the run's own person (`user`) is framed as
/// a message to answer; anything else is passed on as a neutral note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SteeringOrigin {
    User,
    Member,
    Messaging,
    Webhook,
    Routine,
}

/// A user message sent while the bot worked, claimed at the next turn boundary.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentSteeringMessage {
    pub id: String,
    pub message_id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<SteeringOrigin>,
    /// Persisted history text before attachment paths are appended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<AgentInputImage>>,
    /// Server verified legacy attachment bytes remain available to file tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_file_fallback: Option<bool>,
}

impl AgentSteeringMessage {
    /// Text the scripted runtime steers with: history text when present.
    pub fn display_text(&self) -> &str {
        self.history_text.as_deref().unwrap_or(&self.text)
    }
}

/// Minimal connector tool offered to a run. Full shape (approval/route/batch
/// metadata) lands with the connectors port; these are the fields the runtime
/// contract itself reads. TS `ConnectorTool` (connectors.ts).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectorTool {
    pub name: String,
    /// Former name retained for matching saved approval rules.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_name: Option<String>,
    pub description: String,
    pub input_schema: Value,
    /// Declared effect. `false` forces approval; `true` never relaxes the name-based gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// What the person sees for a call, when the name would read badly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryRole {
    User,
    Assistant,
    System,
}

/// One tool step inside a history reply's segments. TS `HistoryToolStep`
/// (contracts); extra wire fields ride along flattened.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryToolStep {
    pub name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

/// A history reply segment: its text, or its tool steps apart from its text.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HistorySegment {
    Text { text: String },
    Steps { steps: Vec<HistoryToolStep> },
}

/// One history row handed to the model (TS `AgentRunRequest.history` element).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    pub role: HistoryRole,
    pub content: String,
    /// Who wrote this message when it is neither this bot nor the human of a
    /// personal direct chat; shown to the model as `"[speaker]: "`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
    /// This bot's own reply in order, tool steps apart from text, when it used tools.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub segments: Option<Vec<HistorySegment>>,
    /// Images attached to this message, hydrated only for recent user turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<AgentInputImage>>,
    /// The `transcript` its turn's `done` event carried; replayed instead of content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<String>,
}

/// A text or image tool-result content item (TS `AgentToolResultContent`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum AgentToolResultContent {
    Text {
        text: String,
    },
    Image {
        data: String,
        /// `image/png` | `image/jpeg`
        mime_type: String,
    },
}

/// A provider-neutral tool result forwarded without flattening images.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentToolExecutionResult {
    pub kind: String,
    pub content: Vec<AgentToolResultContent>,
    pub details: Value,
}

/// Hooks for a tool call that can report output before it returns.
pub trait AgentToolExecutionObserver: Send + Sync {
    /// A shell command has already produced output and is still running.
    fn on_shell_still_running(&self, completion: BoxFuture<'_, ShellCompletion>);
}

/// Final redacted result of a still-running shell command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShellCompletion {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// Ephemeral completion data for audit hooks; results must be redacted before persistence.
#[derive(Clone, Debug)]
pub struct AgentToolCompletion {
    pub name: String,
    pub execution_id: String,
    pub duration_ms: u64,
    pub result: Option<Value>,
    pub error: Option<Value>,
    pub paused: bool,
}

/// One scripted tool call (TS `ScriptedTurn.toolCalls` element).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptedToolCall {
    pub name: String,
    pub args: Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedAskAction {
    pub id: String,
    pub label: String,
}

/// TS `ScriptedTurn.ask`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptedAsk {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<ScriptedAskAction>>,
}

/// TS `ScriptedTurn.takeover`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedTakeover {
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptedFile {
    pub path: String,
    pub content: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptedMemoryScope {
    Bot,
    User,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ScriptedMemory {
    pub scope: ScriptedMemoryScope,
    pub path: String,
    pub content: String,
}

/// One scripted model turn (TS `ScriptedTurn`). `files`/`memory` are data for
/// the consumer; the scripted runtime itself only replays the event fields.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ScriptedTurn {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ScriptedToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ask: Option<ScriptedAsk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub takeover: Option<ScriptedTakeover>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<ScriptedFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub memory: Vec<ScriptedMemory>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub complete: bool,
}

/// What `find_tool` searches by: words (ranked alongside caller hits) or exact ids.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolSearchRequest {
    Query {
        query: String,
        limit: usize,
        alongside: Vec<ToolSearchHit>,
    },
    Ids {
        ids: Vec<String>,
    },
}

/// One thing `find_tool` found; `next` is the tool the model calls for it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSearchHit {
    pub id: String,
    pub name: String,
    pub description: String,
    pub next: ToolSearchNext,
    /// The requested name, when a catalog resolved it to a different canonical ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_name: Option<String>,
    /// Its arguments, for a hit `use_tool` runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    /// Whatever else the next step needs, such as a paid service's price and params.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
    /// The connector that runs it, for a hit `use_tool` runs. Never shown to the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connector_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolSearchNext {
    UseTool,
    ConnectApp,
    ServiceCall,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolSearchResult {
    pub hits: Vec<ToolSearchHit>,
    pub unavailable_sources: Vec<String>,
}

/// The `usage` event payload handed to `AgentRunRequest.on_usage`
/// (TS `Extract<AgentRuntimeEvent, { type: "usage" }>`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// Producer-side onUsage completed; consumers must not account it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounted: Option<bool>,
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_kind: Option<UsageOperationKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing: Option<ModelBilling>,
    #[serde(flatten)]
    pub usage: AgentUsage,
}

/// Answer callback for a `yielded` event: `true` once the consumer saved the
/// turn and handed the run back.
#[derive(Clone)]
pub struct YieldedAnswer(pub Arc<dyn Fn(bool) + Send + Sync>);

impl fmt::Debug for YieldedAnswer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("YieldedAnswer").field(&"<fn>").finish()
    }
}

/// TS `AgentRuntimeEvent` union, serialized with the same `type` tag and
/// field names. The `yielded` answer callback is not serialized.
#[allow(clippy::large_enum_variant)] // TS union is flat; usage payload stays inline.
#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum AgentRuntimeEvent {
    Text {
        text: String,
    },
    /// Explicit provider reasoning lifecycle only; never contains reasoning text.
    Thinking {
        active: bool,
    },
    /// A new assistant message starts; its text does not continue the previous text.
    Turn,
    /// Messages sent while the bot worked were handed to the model before this turn.
    Steered {
        /// At least one came from the run's own person, in the app or a connected chat.
        from_run_user: bool,
    },
    Progress {
        text: String,
        /// Provider-generated tool status rather than assistant-authored narration.
        #[serde(default, skip_serializing_if = "is_false")]
        activity: bool,
    },
    Tool {
        name: String,
        args: Value,
        execution_id: String,
        /// The model reached this deferred built-in through use_tool.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via_use_tool: Option<bool>,
        /// Which model response made the call; calls from one response share it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        response: Option<u64>,
    },
    Ask {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        actions: Option<Vec<ScriptedAskAction>>,
    },
    Takeover {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
    },
    Usage {
        /// Producer-side onUsage completed; consumers must not account it again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        accounted: Option<bool>,
        provider: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        call_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        operation_kind: Option<UsageOperationKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        billing: Option<ModelBilling>,
        #[serde(flatten)]
        usage: AgentUsage,
    },
    Checkpoint {
        blob: String,
    },
    /// A tool call returned the terminating approval-pause result: the
    /// turn ends here (no `Done`), and dispatch suspends the run
    /// (`waiting_input`) with a checkpoint naming the pending call.
    /// `args` rides along for the checkpoint; the effect key scopes the
    /// eventual approved replay to this one effect.
    ApprovalPause {
        execution_id: String,
        tool: String,
        args: serde_json::Value,
        effect_key: String,
    },
    /// The turn reached a step boundary after `yieldSignal` aborted. Every step
    /// so far is in `checkpoint`; a run resumed with it as `turnCheckpoint`
    /// continues with the next model call. The consumer calls `answer(true)`
    /// once it saved the turn and handed the run back, and the turn ends;
    /// `answer(false)` keeps the turn going here.
    Yielded {
        checkpoint: String,
        #[serde(skip)]
        answer: YieldedAnswer,
    },
    Subagent {
        agent_id: String,
        name: String,
        task: String,
        status: SubagentStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<String>,
    },
    Done {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Manual equality: the `yielded` answer callback never participates.
impl PartialEq for AgentRuntimeEvent {
    fn eq(&self, other: &Self) -> bool {
        use AgentRuntimeEvent::*;
        match (self, other) {
            (Text { text: a }, Text { text: b }) => a == b,
            (Thinking { active: a }, Thinking { active: b }) => a == b,
            (Turn, Turn) => true,
            (Steered { from_run_user: a }, Steered { from_run_user: b }) => a == b,
            (
                Progress {
                    text: a,
                    activity: x,
                },
                Progress {
                    text: b,
                    activity: y,
                },
            ) => a == b && x == y,
            (
                Tool {
                    name: a,
                    args: x,
                    execution_id: e,
                    via_use_tool: v,
                    response: r,
                },
                Tool {
                    name: b,
                    args: y,
                    execution_id: f,
                    via_use_tool: w,
                    response: s,
                },
            ) => a == b && x == y && e == f && v == w && r == s,
            (
                Ask {
                    execution_id: a,
                    text: x,
                    detail: d,
                    actions: c,
                },
                Ask {
                    execution_id: b,
                    text: y,
                    detail: e,
                    actions: f,
                },
            ) => a == b && x == y && d == e && c == f,
            (
                Takeover {
                    reason: a,
                    execution_id: x,
                },
                Takeover {
                    reason: b,
                    execution_id: y,
                },
            ) => a == b && x == y,
            (
                Usage {
                    accounted: a,
                    provider: p,
                    model: m,
                    call_id: c,
                    operation_kind: o,
                    agent_id: g,
                    billing: b,
                    usage: u,
                },
                Usage {
                    accounted: a2,
                    provider: p2,
                    model: m2,
                    call_id: c2,
                    operation_kind: o2,
                    agent_id: g2,
                    billing: b2,
                    usage: u2,
                },
            ) => {
                a == a2 && p == p2 && m == m2 && c == c2 && o == o2 && g == g2 && b == b2 && u == u2
            }
            (Checkpoint { blob: a }, Checkpoint { blob: b }) => a == b,
            (
                Yielded {
                    checkpoint: a,
                    answer: _,
                },
                Yielded {
                    checkpoint: b,
                    answer: _,
                },
            ) => a == b,
            (
                Subagent {
                    agent_id: a,
                    name: n,
                    task: t,
                    status: s,
                    progress: p,
                    result: r,
                },
                Subagent {
                    agent_id: a2,
                    name: n2,
                    task: t2,
                    status: s2,
                    progress: p2,
                    result: r2,
                },
            ) => a == a2 && n == n2 && t == t2 && s == s2 && p == p2 && r == r2,
            (Done { text: a }, Done { text: b }) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
}

impl AgentRuntimeEvent {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn done(text: Option<String>) -> Self {
        Self::Done { text }
    }

    /// The usage record of a `Usage` event, for `on_usage` accounting.
    pub fn usage_record(&self) -> Option<UsageRecord> {
        match self {
            AgentRuntimeEvent::Usage {
                accounted,
                provider,
                model,
                call_id,
                operation_kind,
                agent_id,
                billing,
                usage,
            } => Some(UsageRecord {
                accounted: *accounted,
                provider: provider.clone(),
                model: model.clone(),
                call_id: call_id.clone(),
                operation_kind: *operation_kind,
                agent_id: agent_id.clone(),
                billing: *billing,
                usage: usage.clone(),
            }),
            _ => None,
        }
    }
}

/// Awaited producer-side accounting, independent of event-consumer cancellation.
pub type UsageCallback = Arc<dyn Fn(UsageRecord) -> BoxFuture<'static, ()> + Send + Sync>;
/// Atomically claim durable user steering at the runtime's next safe turn boundary.
pub type SteeringClaim =
    Arc<dyn Fn(Vec<String>) -> BoxFuture<'static, Vec<AgentSteeringMessage>> + Send + Sync>;
/// Cheap per-call capture; serialize only when persisting that call's human pause.
pub type CheckpointCallback = Arc<
    dyn Fn(Arc<dyn Fn() -> String + Send + Sync>, String) -> BoxFuture<'static, ()> + Send + Sync,
>;
/// Called before `done` with an opaque record of the turn (TS `onTranscript`).
pub type TranscriptCallback = Arc<dyn Fn(String) + Send + Sync>;
/// Called after a tool returns; implementations must not persist raw results.
pub type ToolCompletedCallback =
    Arc<dyn Fn(AgentToolCompletion) -> BoxFuture<'static, ()> + Send + Sync>;
/// Persist the selected backup against the active run lease before requesting it.
/// `computer_mode` is set when the switch enters computer mode.
pub type ModelChangeCallback =
    Arc<dyn Fn(String, String, bool) -> BoxFuture<'static, ()> + Send + Sync>;
/// Resolve one configured backup lazily so healthy primary turns do no extra auth work.
pub type ResolveFallbackModel = Arc<
    dyn Fn(String, String, Option<String>) -> BoxFuture<'static, Result<AgentRunModel, String>>
        + Send
        + Sync,
>;
/// Resolve an explicitly requested helper model within the active user/space scope.
pub type ResolveModel =
    Arc<dyn Fn(String, String) -> BoxFuture<'static, Result<AgentRunModel, String>> + Send + Sync>;
/// Run one built-in tool; the observer reports output before it returns.
pub type ExecuteToolCallback = Arc<
    dyn Fn(
            String,
            Value,
            String,
            Option<Value>,
            Option<Arc<dyn AgentToolExecutionObserver>>,
        ) -> BoxFuture<'static, Result<Value, String>>
        + Send
        + Sync,
>;
/// Find tools this run does not list, for `find_tool`.
pub type SearchToolsCallback =
    Arc<dyn Fn(ToolSearchRequest) -> BoxFuture<'static, ToolSearchResult> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerbatimMcpServers {
    pub ids: Vec<String>,
    pub slugs: Vec<String>,
}

/// Human answer or takeover outcome for the pending interaction. Never secret input.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResumeToolResult {
    pub content: Vec<ResumeTextContent>,
    /// History rows fully represented by the restored turn and its human answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_message_ids: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeTextContent {
    #[serde(rename = "type")]
    pub content_type: String,
    pub text: String,
}

/// One run's inputs (TS `AgentRunRequest`). Callbacks keep their TS kinds:
/// `on_usage` (usage accounting), `claim_steering` (steering), `on_checkpoint`,
/// `on_transcript`, `on_tool_completed`, `on_model_change`, plus the lazy
/// model resolvers and tool hooks the Pi runtime drives.
#[derive(Default)]
pub struct AgentRunRequest {
    /// Awaited producer-side accounting, independent of event-consumer cancellation.
    pub on_usage: Option<UsageCallback>,
    pub context_strategy: Option<AgentContextStrategy>,
    /// Assembly already selected recent owner turns and routine results for this history.
    pub recent_routine_history: bool,
    /// Input tokens each model call stays under when less than the model's window.
    pub context_budget_tokens: Option<u64>,
    /// Tool calls after which the run is told to finish with what it has.
    pub wrap_up_after_tool_calls: Option<u64>,
    /// MCP servers that must return tool results whole.
    pub verbatim_mcp_servers: Option<VerbatimMcpServers>,
    /// Exclusive workflow cost bucket; retrieval tool turns are detected for answer calls.
    pub usage_operation_kind: Option<UsageOperationKind>,
    pub bot_id: String,
    pub thread_id: String,
    pub run_id: String,
    pub routine_id: Option<String>,
    pub source_message_id: Option<String>,
    pub prompt: String,
    /// Label the model sees on the prompt ("User", or the person's name).
    pub prompt_speaker: Option<String>,
    pub instructions: String,
    pub history: Vec<HistoryMessage>,
    pub current_turn_images: Vec<AgentInputImage>,
    /// A confirmed image belongs to this run, including a resumed waiting-input reply.
    pub current_run_requires_image_input: bool,
    /// Server verified legacy attachment bytes remain available to file tools.
    pub current_turn_image_file_fallback: bool,
    pub tools: Vec<ConnectorTool>,
    /// Why each built-in tool this run was not offered is unavailable, by tool name.
    pub unavailable_tool_reasons: std::collections::HashMap<String, String>,
    pub model: AgentRunModel,
    /// Optional explicitly authenticated vision target for same-run computer mode.
    pub computer_model: Option<AgentRunModel>,
    /// Ordered backups. Thinking effort here is an explicit choice.
    pub fallback_models: Vec<FallbackModelRef>,
    /// Resolve one configured backup lazily so healthy primary turns do no extra auth work.
    pub resolve_fallback_model: Option<ResolveFallbackModel>,
    /// Persist the selected backup against the active run lease before requesting it.
    pub on_model_change: Option<ModelChangeCallback>,
    /// Resolve an explicitly requested helper model within the active user/space scope.
    pub resolve_model: Option<ResolveModel>,
    pub resume_from_checkpoint: Option<String>,
    /// Opaque runtime transcript, persisted only on the server.
    pub turn_checkpoint: Option<String>,
    /// Cheap per-call capture; serialize only when persisting that call's human pause.
    pub on_checkpoint: Option<CheckpointCallback>,
    /// Aborts when the process running the turn begins to stop; a supporting
    /// runtime ends the turn at its next step boundary with a `yielded` event.
    pub yield_signal: Option<AbortSignal>,
    /// Human answer or takeover outcome for the pending interaction.
    pub resume_tool_result: Option<ResumeToolResult>,
    /// Scripted turns (scripted runtime only).
    pub script: Option<Vec<ScriptedTurn>>,
    /// FYI bot-message wakes and scheduled routines may finish with no text.
    pub allow_silent_empty: bool,
    /// Contextual fallback when a non-silent run produces no written response.
    pub empty_response_text: Option<String>,
    pub execute_tool: Option<ExecuteToolCallback>,
    /// Finds tools this run does not list, for `find_tool`.
    pub search_tools: Option<SearchToolsCallback>,
    /// Called after a tool returns; implementations must not persist raw results.
    pub on_tool_completed: Option<ToolCompletedCallback>,
    /// Called before `done` with an opaque record of the turn as sent and answered.
    pub on_transcript: Option<TranscriptCallback>,
    /// Atomically claim durable user steering at the runtime's next safe turn boundary.
    pub claim_steering: Option<SteeringClaim>,
    /// Known run secret values, live for the run; the runtime redacts them from
    /// any tool argument kept outside the tool call itself.
    pub secrets: Vec<String>,
}

/// TS `AgentRuntime` (interfaces.ts): `run` streams events, `abort` cancels one run.
pub trait AgentRuntime: Send + Sync {
    fn describe(&self) -> AdapterDescriptor<AgentRuntimeCapabilities>;

    /// Runs one turn (TS returns an async iterable of `AgentRuntimeEvent`).
    /// A failed run yields one terminal `Err` item, mirroring the TS throw.
    fn run<'a>(
        &'a self,
        request: AgentRunRequest,
        context: Option<crate::types::PartialAdapterContext>,
    ) -> AgentEventStream<'a>;

    /// Cancels the run's in-flight work; unknown run ids are a no-op.
    fn abort<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, ()>;
}

/// Optional provider adapter for recovering authoritative cost after an interrupted call.
pub trait ModelUsageLookup: Send + Sync {
    fn provider(&self) -> &str;
    fn lookup_usage<'a>(
        &'a self,
        provider_request_id: &'a str,
    ) -> BoxFuture<'a, Option<AgentUsage>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_serializes_with_type_tag() {
        let event = AgentRuntimeEvent::Text {
            text: "hi".to_string(),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "text");
        assert_eq!(json["text"], "hi");

        let usage = AgentRuntimeEvent::Usage {
            accounted: None,
            provider: "scripted".to_string(),
            model: "scripted".to_string(),
            call_id: None,
            operation_kind: None,
            agent_id: None,
            billing: None,
            usage: AgentUsage {
                input_tokens: Some(12),
                output_tokens: Some(40),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                ..AgentUsage::default()
            },
        };
        let json = serde_json::to_value(&usage).unwrap();
        assert_eq!(json["type"], "usage");
        assert_eq!(json["inputTokens"], 12);
        assert_eq!(json["provider"], "scripted");
        assert_eq!(usage.usage_record().unwrap().usage.output_tokens, Some(40));
    }

    /// B6 (qa-comparison): the subagent runtime event the thread card
    /// consumes serializes with the `subagent` type tag and lowercase
    /// status (TS `AgentRuntimeEvent.Subagent`).
    #[test]
    fn subagent_event_serializes_with_status() {
        let event = AgentRuntimeEvent::Subagent {
            agent_id: "agent_1".to_string(),
            name: "helper".to_string(),
            task: "research venues".to_string(),
            status: SubagentStatus::Running,
            progress: Some("reading".to_string()),
            result: None,
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["type"], "subagent");
        assert_eq!(json["agentId"], "agent_1");
        assert_eq!(json["name"], "helper");
        assert_eq!(json["task"], "research venues");
        assert_eq!(json["status"], "running");
        assert_eq!(json["progress"], "reading");
        assert!(json.get("result").is_none(), "{json}");
        for (status, wire) in [
            (SubagentStatus::Completed, "completed"),
            (SubagentStatus::Failed, "failed"),
        ] {
            assert_eq!(
                serde_json::to_value(status).unwrap(),
                serde_json::Value::String(wire.to_string())
            );
        }
    }

    #[test]
    fn default_context_strategy_is_retrieval() {
        assert_eq!(DEFAULT_CONTEXT_STRATEGY, AgentContextStrategy::Retrieval);
        assert_eq!(
            serde_json::to_value(DEFAULT_CONTEXT_STRATEGY).unwrap(),
            serde_json::json!("retrieval")
        );
    }
}
