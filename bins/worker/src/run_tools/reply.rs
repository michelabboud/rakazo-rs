//! What a tool call answers with (TOOL-1): the reply value
//! and its finish, the error kinds the executor maps, and
//! the prepared-call facts `prepare` may set before the gate
//! decides (TS `run-tool-request.ts`).

use std::sync::Arc;

use serde_json::Value;

use rakazo_adapters::agent_runtime::AgentToolExecutionObserver;

use super::context::RunToolContext;

/// One image a tool result carries to the model.
#[derive(Clone, Debug)]
pub struct ToolImage {
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// A finished call. `value` is what the model reads;
/// `stored` is what lands in `external_effects.result` when
/// it must differ (no images, no secrets). `store_effect`
/// false means the handler already released its claim back
/// (partial broadcast), so the executor must not mark the
/// row completed.
#[derive(Clone, Debug)]
pub struct ToolReply {
    pub value: Value,
    pub images: Vec<ToolImage>,
    pub stored: Option<Value>,
    pub store_effect: bool,
    pub finish: Finish,
}

impl ToolReply {
    pub fn new(value: Value) -> Self {
        Self {
            value,
            images: Vec::new(),
            stored: None,
            store_effect: true,
            finish: Finish::Continue,
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self::new(Value::String(text.into()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Finish {
    Continue,
    EndTurn,
    /// The run already waits (a card is up); the turn stops.
    Pause,
}

/// How a call failed. `Refused` never ran (the code is
/// logged, the text is what the model reads); `Failed` ran
/// and failed; `Unknown` may have happened and settles as
/// uncertain; `RunLost` stops the turn writing nothing;
/// `Storage` is database trouble, logged by class only.
#[derive(Clone, Debug)]
pub enum ToolError {
    Refused { code: &'static str, message: String },
    Failed(String),
    Unknown,
    RunLost,
    Storage,
}

impl ToolError {
    pub fn refused(code: &'static str, message: impl Into<String>) -> Self {
        ToolError::Refused {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::Refused { code, message } => write!(formatter, "{code}: {message}"),
            ToolError::Failed(message) => write!(formatter, "{message}"),
            ToolError::Unknown => write!(formatter, "outcome unknown"),
            ToolError::RunLost => write!(formatter, "run lost"),
            ToolError::Storage => write!(formatter, "storage failed"),
        }
    }
}

impl std::error::Error for ToolError {}

/// One model tool call as the executor receives it.
#[derive(Clone)]
pub struct ToolCall {
    pub name: String,
    pub args: Value,
    pub execution_id: String,
    pub effect_id: Option<String>,
    pub effect_key: String,
    pub observer: Option<Arc<dyn AgentToolExecutionObserver>>,
    pub previously_started: bool,
}

/// An approval card a prepared call carries (title and
/// lines, already escaped by the area that built them).
#[derive(Clone, Debug)]
pub struct ApprovalCard {
    pub title: String,
    pub lines: Vec<String>,
}

/// What `prepare` settled before the gate: the (possibly
/// rewritten) arguments, what the approval covers and is
/// stored (`effect_request`), and the gate facts.
#[derive(Clone, Debug)]
pub struct PreparedCall {
    pub name: String,
    pub args: Value,
    pub effect_request: Value,
    pub card: Option<ApprovalCard>,
    pub held_for_approval: bool,
    /// A person must answer every time (payments, saved cards).
    pub mandatory: bool,
    /// Read outside text this run: review looks at the call.
    pub settings_change: bool,
    /// Saved allow rules never cover this call.
    pub ignores_allow_rules: bool,
    /// Set by the executor from the spec (the gate reads
    /// these instead of the spec): the call goes through a
    /// connector route, and its declared read-only flag.
    pub via_connector: bool,
    pub declared_read_only: Option<bool>,
    /// The approved row's idempotency key when this
    /// call replays an approved effect (TOOL-5 step
    /// 6): the execution claims that row instead of
    /// deriving a key from the live arguments.
    pub approved_key: Option<String>,
}

impl PreparedCall {
    pub fn from_call(call: &ToolCall) -> Self {
        Self {
            name: call.name.clone(),
            args: call.args.clone(),
            effect_request: call.args.clone(),
            card: None,
            held_for_approval: false,
            mandatory: false,
            settings_change: false,
            ignores_allow_rules: false,
            via_connector: false,
            declared_read_only: None,
            approved_key: None,
        }
    }
}

pub type ToolHandler = Arc<
    dyn Fn(Arc<RunToolContext>, ToolCall) -> rakazo_adapters::types::BoxFuture<'static, Result<ToolReply, ToolError>>
        + Send
        + Sync,
>;

pub type PrepareFn = Arc<
    dyn Fn(Arc<RunToolContext>, PreparedCall) -> rakazo_adapters::types::BoxFuture<'static, Result<PreparedCall, ToolError>>
        + Send
        + Sync,
>;

pub type RecoverFn = Arc<
    dyn Fn(Arc<RunToolContext>, ToolCall) -> rakazo_adapters::types::BoxFuture<'static, Result<Option<ToolReply>, ToolError>>
        + Send
        + Sync,
>;
