//! TS source (spec, wins on conflict): ~/projects/rakazo/packages/adapters/src/runs/turn/tool-loop.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/turn/tool-result-error.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runs/turn/run-turn-tools.ts
//! TS source: ~/projects/rakazo/packages/core/src/messages/events.ts (`trackToolCallStreak`)
//! TS source: ~/projects/rakazo/packages/core/src/node/approval-effect-key.ts (`stableJsonValue`)
//! Template (adapted, not pasted): ~/projects/hermes-agent-rs/crates/hermes-tools/src/executor.rs
//! and `registry.rs` — registration-time `parallel_safe` segments, results in call
//! order, unknown-tool error results instead of panics.
//!
//! The loop guard is a 1:1 port: six identical failing calls, 25 similar /
//! same-result calls, and over-limit `computer_act`/`browser_act` batches
//! (24 actions per call, double clicks expanded, stopped on the 4th).
//! [`ToolsExecutor`] runs the guard and the rakazo-core approval gate
//! (`tool_requires_approval`) before any handler, mirroring `onToolCalled`:
//! a stuck or over-limit call is refused unrun and ends the batch.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::types::BoxFuture;

/// TS `MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS`: same tool, same arguments,
/// failing this many times in a row means the agent is stuck.
pub const MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS: u64 = 6;
/// TS `MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS`: arguments differing only by
/// digits, a succeeding repeat with the same answer, or one tool that keeps
/// getting the same answer whatever its input.
pub const MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS: u64 = 25;
/// TS `MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS`: over-limit batches in a
/// row before the run stops (it is told on the repeat, stopped on this one).
pub const MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS: u64 = 4;
/// TS `MAX_ACTIONS_PER_CALL`: the most actions one `computer_act` or
/// `browser_act` call may carry.
pub const MAX_ACTIONS_PER_CALL: u64 = 24;

const FAILED_RESULT: &str = "failed:";
const LOOP_GUARD_STOP_PREFIX: &str = "I got stuck calling ";
const LOOP_GUARD_STOP_SUFFIX: &str = " times in a row without making progress, so I stopped early. Try rephrasing this, or ask me to try a different approach.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoopGuardStopKind {
    Identical,
    Similar,
    SameResult,
}

impl LoopGuardStopKind {
    fn repeat_phrase(self) -> &'static str {
        match self {
            Self::Identical => "the same input",
            Self::Similar => "nearly the same input",
            Self::SameResult => "the same result",
        }
    }
}

/// TS `LoopGuardStreak`: the core streak (`key`/`count`/`shape`/`shapeCount`)
/// plus the loop guard's last-call, result, failure, and same-result runs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoopGuardStreak {
    pub key: Option<String>,
    pub count: u64,
    pub shape: Option<String>,
    pub shape_count: Option<u64>,
    pub execution_id: Option<String>,
    pub name: Option<String>,
    pub response: Option<u64>,
    pub results: Option<Vec<String>>,
    pub failures: Option<u64>,
    pub same_result: Option<String>,
    pub same_result_count: Option<u64>,
}

/// Deterministic JSON with object keys sorted at every depth.
/// TS `stableJsonValue` (approval-effect-key.ts); serde_json values are
/// already only JSON values, so the TS rejection cases cannot arise.
pub fn stable_json_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_json_value).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k.as_str()).unwrap_or_default(),
                        stable_json_value(&map[*k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// `stable_json_value` with digit runs in string values blanked to `#`.
/// Object keys stay literal, matching the TS stringify replacer.
fn shape_json_value(value: &Value) -> String {
    match value {
        Value::String(s) => {
            serde_json::to_string(&blank_digit_runs(s)).unwrap_or_else(|_| "\"\"".to_string())
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(shape_json_value).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k.as_str()).unwrap_or_default(),
                        shape_json_value(&map[*k])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => stable_json_value(other),
    }
}

fn blank_digit_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_digits = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
                in_digits = true;
            }
        } else {
            in_digits = false;
            out.push(ch);
        }
    }
    out
}

/// TS `trackToolCallStreak` (core events.ts): the identical key and the
/// digit-blanked shape, each counted consecutively.
pub fn track_tool_call_streak(
    streak: &LoopGuardStreak,
    name: &str,
    canonical_args: &Value,
) -> (String, u64, String, u64) {
    let key = format!("{name}:{}", stable_json_value(canonical_args));
    let shape = format!("{name}:{}", shape_json_value(canonical_args));
    let count = if streak.key.as_deref() == Some(key.as_str()) {
        streak.count + 1
    } else {
        1
    };
    let shape_count = if streak.shape.as_deref() == Some(shape.as_str()) {
        streak.shape_count.unwrap_or(0) + 1
    } else {
        1
    };
    (key, count, shape, shape_count)
}

/// The longer of the identical and similar runs, for the stop message.
/// TS `toolCallStreakLength`.
pub fn tool_call_streak_length(streak: &LoopGuardStreak) -> u64 {
    streak.count.max(streak.shape_count.unwrap_or(0))
}

/// Which run stopped it and the count its stop message gives.
/// TS `loopGuardStop`.
pub fn loop_guard_stop(streak: &LoopGuardStreak) -> (LoopGuardStopKind, u64) {
    let shape_count = streak.shape_count.unwrap_or(0);
    let failed = streak.failures.unwrap_or(0) >= MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS - 1;
    if !failed && shape_count < MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS {
        return (
            LoopGuardStopKind::SameResult,
            streak.same_result_count.unwrap_or(0),
        );
    }
    // Short of the similar limit, only a repeated failure stops a run, and
    // that is an identical one.
    if streak.count >= MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS
        || shape_count < MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS
    {
        (LoopGuardStopKind::Identical, streak.count)
    } else {
        (LoopGuardStopKind::Similar, tool_call_streak_length(streak))
    }
}

/// TS `loopGuardStopText`.
pub fn loop_guard_stop_text(tool_name: &str, streak: &LoopGuardStreak) -> String {
    let (kind, count) = loop_guard_stop(streak);
    format!(
        "{LOOP_GUARD_STOP_PREFIX}{tool_name} with {} {count}{LOOP_GUARD_STOP_SUFFIX}",
        kind.repeat_phrase()
    )
}

/// TS `overLimitStopText`.
pub fn over_limit_stop_text(tool_name: &str, count: u64) -> String {
    format!(
        "{LOOP_GUARD_STOP_PREFIX}{tool_name} with too many actions {count}{LOOP_GUARD_STOP_SUFFIX}"
    )
}

/// TS `isLoopGuardStopText`: the anchored stop pattern, checked by hand
/// (prefix, one of the repeat phrases, digits, suffix) — no regex needed.
pub fn is_loop_guard_stop_text(text: &str) -> bool {
    let Some(rest) = text.strip_prefix(LOOP_GUARD_STOP_PREFIX) else {
        return false;
    };
    let Some(middle) = rest.strip_suffix(LOOP_GUARD_STOP_SUFFIX) else {
        return false;
    };
    // `.+` before the final " with <phrase> <digits>".
    let Some(at) = middle.rfind(" with ") else {
        return false;
    };
    if at == 0 {
        return false;
    }
    let tail = &middle[at + " with ".len()..];
    for phrase in [
        "nearly the same input ",
        "the same input ",
        "the same result ",
        "too many actions ",
    ] {
        if let Some(digits) = tail.strip_prefix(phrase) {
            return !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        }
    }
    false
}

/// TS `humanizeToolName` (core events.ts): `message_user` -> `Message user`.
pub fn humanize_tool_name(name: &str) -> String {
    let spaced = name.replace('_', " ").trim().to_string();
    if spaced.is_empty() {
        return name.to_string();
    }
    let lower = spaced.to_lowercase();
    let mut chars = lower.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => lower,
    }
}

/// TS `computerActionCount`: a double click expands to two actions.
pub fn computer_action_count(action: &Value) -> u64 {
    let double = action
        .get("double")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_click = action.get("kind").and_then(Value::as_str) == Some("click");
    if is_click && double { 2 } else { 1 }
}

/// TS `advanceOverLimitActionCalls`: counts consecutive over-limit
/// `computer_act`/`browser_act` batches; other calls leave it alone and a
/// batch within the limit (or without an actions array) resets it.
pub fn advance_over_limit_action_calls(count: u64, name: &str, args: &Value) -> u64 {
    if name != "computer_act" && name != "browser_act" {
        return count;
    }
    let Some(actions) = args.get("actions").and_then(Value::as_array) else {
        return 0;
    };
    let action_count: u64 = if name == "computer_act" {
        actions.iter().map(computer_action_count).sum()
    } else {
        actions.len() as u64
    };
    if action_count > MAX_ACTIONS_PER_CALL {
        count + 1
    } else {
        0
    }
}

/// TS `isFailedToolResult` (tool-result-error.ts).
pub fn is_failed_tool_result(value: &Value) -> bool {
    value.get("error").map(|e| !e.is_null()).unwrap_or(false)
}

/// TS `toolResultError`: tools can return an `error` or MCP `isError: true`
/// instead of throwing. Reads `details` first, mirroring Pi keeping the
/// result there. Returns the model's-visible failure text.
pub fn tool_result_error(result: Option<&Value>) -> Option<Value> {
    let result = result?;
    let payload = result
        .get("details")
        .filter(|d| !d.is_null())
        .unwrap_or(result);
    if is_failed_tool_result(payload) {
        let error = payload.get("error").cloned()?;
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            return Some(Value::String(message.to_string()));
        }
        return Some(error);
    }
    if payload.get("isError").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let text = payload
        .get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        Some(Value::String("tool reported an error result".to_string()))
    } else {
        Some(Value::String(trimmed.to_string()))
    }
}

/// TS `toolResultFingerprint`: what the model saw (content, not timing
/// details), screen results by frame id, failures marked so a repeat of
/// one stops sooner. `error` is a thrown handler error's message.
pub fn tool_result_fingerprint(result: Option<&Value>, error: Option<&str>) -> String {
    let seen: Value = if let Some(message) = error {
        Value::String(message.to_string())
    } else if let Some(frame_id) = result
        .and_then(|r| r.get("details"))
        .and_then(|d| d.get("frameId"))
        .and_then(Value::as_str)
    {
        Value::String(frame_id.to_string())
    } else if let Some(content) = result.and_then(|r| r.get("content")) {
        content.clone()
    } else {
        result.cloned().unwrap_or(Value::Null)
    };
    let failed = error.is_some() || tool_result_error(result).is_some();
    let digest = Sha256::digest(serde_json::to_string(&seen).unwrap_or_default().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    if failed {
        format!("{FAILED_RESULT}{hex}")
    } else {
        hex
    }
}

/// Outcome of TS `advanceToolCallLoopGuard`. `unchanged` is the TS
/// same-object return: matching calls from one model response are one
/// step, so the caller keeps its streak (and execution id) untouched.
#[derive(Clone, Debug, PartialEq)]
pub struct AdvanceOutcome {
    pub streak: LoopGuardStreak,
    pub stuck: bool,
    pub unchanged: bool,
}

/// The same-result run after a new step (TS `sameResultRun`): another tool
/// or an unknown answer starts it over; a tool that follows another in one
/// response starts at zero.
fn same_result_run(
    streak: &LoopGuardStreak,
    name: &str,
    previous_result: Option<&str>,
    response: Option<u64>,
) -> (Option<String>, Option<u64>) {
    if streak.name.as_deref() != Some(name) {
        let count = if response.is_some() && response == streak.response {
            0
        } else {
            1
        };
        return (None, Some(count));
    }
    let Some(previous) = previous_result else {
        return (streak.same_result.clone(), Some(1));
    };
    if let Some(held) = &streak.same_result
        && held != previous
    {
        return (Some(previous.to_string()), Some(2));
    }
    (
        Some(previous.to_string()),
        Some(streak.same_result_count.unwrap_or(0) + 1),
    )
}

/// TS `advanceToolCallLoopGuard`. `previous_result` is the fingerprint of
/// the streak's last call, once it has finished. A repeat whose last
/// answer is new to the run restarts the identical run from that call.
pub fn advance_tool_call_loop_guard(
    streak: &LoopGuardStreak,
    name: &str,
    args: &Value,
    previous_result: Option<&str>,
    response: Option<u64>,
) -> AdvanceOutcome {
    let (key, count, shape, shape_count) = track_tool_call_streak(streak, name, args);
    // Matching calls from one model response are one step.
    if response.is_some()
        && response == streak.response
        && streak.shape.as_deref() == Some(shape.as_str())
    {
        return AdvanceOutcome {
            streak: streak.clone(),
            stuck: false,
            unchanged: true,
        };
    }
    let same = streak.key.as_deref() == Some(key.as_str());
    let seen: Vec<String> = if same {
        streak.results.clone().unwrap_or_default()
    } else {
        Vec::new()
    };
    let fresh = previous_result.is_some_and(|p| !seen.iter().any(|s| s == p));
    let restart = same && fresh && !seen.is_empty();
    let (mut key, mut count, mut shape, mut shape_count) = (key, count, shape, shape_count);
    if restart {
        let seed = LoopGuardStreak {
            count: 1,
            shape_count: Some(1),
            ..streak.clone()
        };
        let tracked = track_tool_call_streak(&seed, name, args);
        key = tracked.0;
        count = tracked.1;
        shape = tracked.2;
        shape_count = tracked.3;
    }
    let mut results = seen.clone();
    if fresh {
        if let Some(previous) = previous_result {
            results.push(previous.to_string());
        }
        let keep = MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS as usize;
        if results.len() > keep {
            results.drain(0..results.len() - keep);
        }
    }
    let failures = if same && previous_result.is_some_and(|p| p.starts_with(FAILED_RESULT)) {
        if restart {
            1
        } else {
            streak.failures.unwrap_or(0) + 1
        }
    } else {
        0
    };
    let same_step =
        response.is_some() && response == streak.response && streak.name.as_deref() == Some(name);
    let (same_result, same_result_count) = if same_step {
        (streak.same_result.clone(), streak.same_result_count)
    } else {
        same_result_run(streak, name, previous_result, response)
    };
    let stuck = failures >= MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS - 1
        || shape_count >= MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS
        || same_result_count.unwrap_or(0) >= MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS;
    let mut next = LoopGuardStreak {
        key: Some(key),
        count,
        shape: Some(shape),
        shape_count: Some(shape_count),
        execution_id: streak.execution_id.clone(),
        name: Some(name.to_string()),
        response,
        results: None,
        failures: None,
        same_result,
        same_result_count,
    };
    if same {
        next.results = Some(results);
        next.failures = Some(failures);
    }
    AdvanceOutcome {
        streak: next,
        stuck,
        unchanged: false,
    }
}

/// A tool handler: arguments in, result payload out. `Err(message)` is a
/// handler-reported failure the executor envelopes, never propagates
/// (hermes-tools registry pattern).
pub type ToolHandler =
    Arc<dyn Fn(Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

/// Wrap a plain async closure as a [`ToolHandler`].
pub fn handler_fn<F, Fut>(f: F) -> ToolHandler
where
    F: Fn(Value) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<Value, String>> + Send + 'static,
{
    Arc::new(move |args: Value| Box::pin(f(args)))
}

/// Registered tool metadata. `via_connector`/`read_only` are the inputs the
/// rakazo-core approval gate reads; `parallel_safe` admits the tool to
/// parallel segments (registration-time flag, hermes-tools pattern).
#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub via_connector: bool,
    pub read_only: Option<bool>,
    pub parallel_safe: bool,
}

impl ToolDefinition {
    pub fn builtin(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            input_schema: Value::Object(Map::new()),
            via_connector: false,
            read_only: None,
            parallel_safe: false,
        }
    }

    pub fn connector(name: impl Into<String>, read_only: Option<bool>) -> Self {
        Self {
            via_connector: true,
            read_only,
            ..Self::builtin(name)
        }
    }
}

/// In-memory tool registry with handlers bound at registration.
/// Re-registering a name replaces it, mirroring TS/hermes semantics.
#[derive(Default)]
pub struct ToolRegistry {
    tools: RwLock<HashMap<String, (ToolDefinition, Option<ToolHandler>)>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&self, definition: ToolDefinition, handler: ToolHandler) {
        self.tools
            .write()
            .expect("registry lock poisoned")
            .insert(definition.name.clone(), (definition, Some(handler)));
    }

    /// Registers metadata without a handler (discovery-only entry); calls
    /// to it answer as unknown tools at dispatch.
    pub fn register_definition(&self, definition: ToolDefinition) {
        self.tools
            .write()
            .expect("registry lock poisoned")
            .insert(definition.name.clone(), (definition, None));
    }

    pub fn lookup(&self, name: &str) -> Option<ToolDefinition> {
        self.tools
            .read()
            .expect("registry lock poisoned")
            .get(name)
            .map(|(def, _)| def.clone())
    }

    pub fn handler(&self, name: &str) -> Option<ToolHandler> {
        self.tools
            .read()
            .expect("registry lock poisoned")
            .get(name)
            .and_then(|(_, h)| h.clone())
    }

    pub fn is_parallel_safe(&self, name: &str) -> bool {
        self.lookup(name).map(|d| d.parallel_safe).unwrap_or(false)
    }

    /// Registered names, sorted for deterministic listings.
    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tools
            .read()
            .expect("registry lock poisoned")
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }

    pub fn len(&self) -> usize {
        self.tools.read().expect("registry lock poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// One model tool call handed to the executor.
#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub execution_id: String,
    pub name: String,
    pub args: Value,
    /// Model response that made the call; calls from one response share it.
    pub response: Option<u64>,
    pub via_connector: bool,
    pub read_only: Option<bool>,
}

impl ToolCall {
    pub fn builtin(execution_id: impl Into<String>, name: impl Into<String>, args: Value) -> Self {
        Self {
            execution_id: execution_id.into(),
            name: name.into(),
            args,
            response: None,
            via_connector: false,
            read_only: None,
        }
    }

    pub fn with_response(mut self, response: u64) -> Self {
        self.response = Some(response);
        self
    }
}

/// Whether the approval gate lets a call run. A block carries the reason
/// shown to the model; the handler never runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    Block(String),
}

/// The pre-execution approval gate (run-turn-tools `onToolCalled` runs the
/// loop guard first, the approval pipeline gates execution next).
pub trait ApprovalGate: Send + Sync {
    fn decide(&self, call: &ToolCall) -> ApprovalDecision;
}

/// Gate backed by rakazo-core `tool_requires_approval`: exempt built-ins
/// never ask, explicit/required built-ins always do, connector tools
/// follow the mutating-name rules. Call/registration metadata wins over
/// the call's own flags when present.
pub struct CoreApprovalGate;

impl ApprovalGate for CoreApprovalGate {
    fn decide(&self, call: &ToolCall) -> ApprovalDecision {
        if rakazo_core::approvals::tool_requires_approval(
            &call.name,
            call.via_connector,
            call.read_only,
        ) {
            ApprovalDecision::Block(format!(
                "{} requires approval before it can run",
                humanize_tool_name(&call.name)
            ))
        } else {
            ApprovalDecision::Allow
        }
    }
}

/// Gate that allows everything (scripted/emulator runs supply their own
/// saved-rule resolution above this default).
#[derive(Default)]
pub struct AllowAllGate;

impl ApprovalGate for AllowAllGate {
    fn decide(&self, _call: &ToolCall) -> ApprovalDecision {
        ApprovalDecision::Allow
    }
}

/// Per-call outcome. `LoopStuck`/`OverLimit` calls were refused unrun;
/// `SkippedAfterStop` fills the rest of a batch after a stop.
#[derive(Clone, Debug, PartialEq)]
pub enum ToolOutcome {
    Executed(Value),
    HandlerError(String),
    ApprovalBlocked(String),
    UnknownTool(String),
    LoopStuck(String),
    OverLimit(String),
    SkippedAfterStop,
}

impl ToolOutcome {
    pub fn is_stop(&self) -> bool {
        matches!(self, Self::LoopStuck(_) | Self::OverLimit(_))
    }
}

/// Loop-guard state carried across calls of one run (TS `ctx.state`):
/// the streak, the over-limit counter, and each finished call's result
/// fingerprint by execution id.
#[derive(Clone, Debug, Default)]
pub struct ToolLoopState {
    pub streak: LoopGuardStreak,
    pub over_limit_action_calls: u64,
    pub results: HashMap<String, String>,
}

/// Dispatch loop: loop guard, then approval gate, then the registry
/// handler — in that order, before every execution.
pub struct ToolsExecutor {
    pub registry: ToolRegistry,
}

impl Default for ToolsExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolsExecutor {
    pub fn new() -> Self {
        Self {
            registry: ToolRegistry::new(),
        }
    }

    pub fn with_registry(registry: ToolRegistry) -> Self {
        Self { registry }
    }

    /// Tool catalog for one run (TS `run.tools`): registered definitions
    /// as provider tool specs, sorted by name for a stable request shape.
    pub fn catalog(&self) -> Vec<crate::agent_runtime::ConnectorTool> {
        let mut tools: Vec<crate::agent_runtime::ConnectorTool> = self
            .registry
            .tools
            .read()
            .expect("registry lock poisoned")
            .values()
            .map(|(definition, _)| crate::agent_runtime::ConnectorTool {
                name: definition.name.clone(),
                previous_name: None,
                description: definition.description.clone(),
                input_schema: definition.input_schema.clone(),
                read_only: definition.read_only,
                label: None,
            })
            .collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }

    /// The `AgentRunRequest.execute_tool` hook for one run: each model
    /// call runs through this executor (loop guard, then approval gate,
    /// then handler) with run-scoped loop state. Approval-blocked and
    /// refused calls return their TS stop/error text as a recoverable
    /// tool error; the human-approval suspension flow is a later slice.
    pub fn callback(
        self: &std::sync::Arc<Self>,
        gate: std::sync::Arc<dyn ApprovalGate>,
    ) -> crate::agent_runtime::ExecuteToolCallback {
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(ToolLoopState::default()));
        let executor = std::sync::Arc::clone(self);
        std::sync::Arc::new(move |name, args, execution_id, _meta, _observer| {
            let executor = std::sync::Arc::clone(&executor);
            let gate = std::sync::Arc::clone(&gate);
            let state = std::sync::Arc::clone(&state);
            Box::pin(async move {
                let definition = executor.registry.lookup(&name);
                let call = ToolCall {
                    execution_id,
                    name: name.clone(),
                    args,
                    response: None,
                    via_connector: definition
                        .as_ref()
                        .map(|d| d.via_connector)
                        .unwrap_or(false),
                    read_only: definition.and_then(|d| d.read_only),
                };
                let mut guard = state.lock().await;
                match executor.execute_one(&mut guard, &call, gate.as_ref()).await {
                    ToolOutcome::Executed(value) => Ok(value),
                    ToolOutcome::HandlerError(message)
                    | ToolOutcome::ApprovalBlocked(message)
                    | ToolOutcome::LoopStuck(message)
                    | ToolOutcome::OverLimit(message) => Err(message),
                    ToolOutcome::UnknownTool(tool) => {
                        Err(format!("unknown tool: {tool}"))
                    }
                    ToolOutcome::SkippedAfterStop => {
                        Err("skipped after a stop in this batch".to_string())
                    }
                }
            })
        })
    }

    /// Runs one call. Records its result fingerprint for the next call's
    /// guard step, exactly as `onToolCalled` reads `toolResults`.
    pub async fn execute_one(
        &self,
        state: &mut ToolLoopState,
        call: &ToolCall,
        gate: &dyn ApprovalGate,
    ) -> ToolOutcome {
        let previous_result = state
            .streak
            .execution_id
            .as_ref()
            .and_then(|id| state.results.get(id))
            .cloned();
        let guard = advance_tool_call_loop_guard(
            &state.streak,
            &call.name,
            &call.args,
            previous_result.as_deref(),
            call.response,
        );
        if !guard.unchanged {
            if let Some(old_id) = state.streak.execution_id.clone() {
                state.results.remove(&old_id);
            }
            let mut streak = guard.streak;
            streak.execution_id = Some(call.execution_id.clone());
            state.streak = streak;
        }
        state.over_limit_action_calls =
            advance_over_limit_action_calls(state.over_limit_action_calls, &call.name, &call.args);
        let human_name = humanize_tool_name(&call.name);
        if state.over_limit_action_calls >= MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS {
            return ToolOutcome::OverLimit(over_limit_stop_text(
                &human_name,
                state.over_limit_action_calls,
            ));
        }
        if guard.stuck {
            return ToolOutcome::LoopStuck(loop_guard_stop_text(&human_name, &state.streak));
        }
        // Approval gate: metadata from the registry wins over call flags.
        let mut gated = call.clone();
        if let Some(def) = self.registry.lookup(&call.name) {
            gated.via_connector = def.via_connector;
            gated.read_only = def.read_only.or(call.read_only);
        }
        if let ApprovalDecision::Block(reason) = gate.decide(&gated) {
            let envelope = serde_json::json!({ "error": reason });
            let fingerprint = tool_result_fingerprint(Some(&envelope), None);
            state.results.insert(call.execution_id.clone(), fingerprint);
            return ToolOutcome::ApprovalBlocked(reason);
        }
        let Some(handler) = self.registry.handler(&call.name) else {
            let envelope = serde_json::json!({ "error": format!("unknown tool {}", call.name) });
            let fingerprint = tool_result_fingerprint(Some(&envelope), None);
            state.results.insert(call.execution_id.clone(), fingerprint);
            return ToolOutcome::UnknownTool(call.name.clone());
        };
        match handler(call.args.clone()).await {
            Ok(result) => {
                let fingerprint = tool_result_fingerprint(Some(&result), None);
                state.results.insert(call.execution_id.clone(), fingerprint);
                ToolOutcome::Executed(result)
            }
            Err(message) => {
                let fingerprint = tool_result_fingerprint(None, Some(&message));
                state.results.insert(call.execution_id.clone(), fingerprint);
                ToolOutcome::HandlerError(message)
            }
        }
    }

    /// Runs a batch in call order. A loop-guard stop ends the batch: the
    /// stopping call is refused unrun and the rest are skipped.
    pub async fn execute_batch(
        &self,
        calls: Vec<ToolCall>,
        gate: &dyn ApprovalGate,
    ) -> Vec<ToolOutcome> {
        let mut state = ToolLoopState::default();
        self.execute_batch_with_state(calls, &mut state, gate).await
    }

    pub async fn execute_batch_with_state(
        &self,
        calls: Vec<ToolCall>,
        state: &mut ToolLoopState,
        gate: &dyn ApprovalGate,
    ) -> Vec<ToolOutcome> {
        let mut outcomes = Vec::with_capacity(calls.len());
        let mut stopped = false;
        for call in &calls {
            if stopped {
                outcomes.push(ToolOutcome::SkippedAfterStop);
                continue;
            }
            let outcome = self.execute_one(state, call, gate).await;
            stopped = outcome.is_stop();
            outcomes.push(outcome);
        }
        outcomes
    }
}

/// One planned run of calls (hermes-tools executor segment planner,
/// adapted): parallel-safe calls that may overlap, or sequential calls
/// that must run one at a time in order. Call order is preserved exactly.
#[derive(Clone, Debug, PartialEq)]
pub enum Segment {
    Parallel(Vec<ToolCall>),
    Sequential(Vec<ToolCall>),
}

impl Segment {
    pub fn calls(&self) -> &[ToolCall] {
        match self {
            Segment::Parallel(calls) | Segment::Sequential(calls) => calls,
        }
    }

    pub fn is_parallel(&self) -> bool {
        matches!(self, Segment::Parallel(_))
    }
}

/// Partitions `calls` into ordered segments by the parallel-safe
/// predicate: unsafe calls are barriers, adjacent sequential calls merge,
/// and a parallel run shorter than two demotes to sequential.
pub fn plan_segments<I>(calls: Vec<ToolCall>, is_parallel_safe: I) -> Vec<Segment>
where
    I: Fn(&str) -> bool,
{
    fn push_sequential(segments: &mut Vec<Segment>, calls: Vec<ToolCall>) {
        if calls.is_empty() {
            return;
        }
        match segments.last_mut() {
            Some(Segment::Sequential(existing)) => existing.extend(calls),
            _ => segments.push(Segment::Sequential(calls)),
        }
    }
    fn close_parallel(segments: &mut Vec<Segment>, current: &mut Vec<ToolCall>) {
        if current.len() >= 2 {
            segments.push(Segment::Parallel(std::mem::take(current)));
        } else {
            push_sequential(segments, std::mem::take(current));
        }
    }
    let mut segments: Vec<Segment> = Vec::new();
    let mut current: Vec<ToolCall> = Vec::new();
    for call in calls {
        if is_parallel_safe(&call.name) {
            current.push(call);
        } else {
            close_parallel(&mut segments, &mut current);
            push_sequential(&mut segments, vec![call]);
        }
    }
    close_parallel(&mut segments, &mut current);
    segments
}

/// Echo handler: the emulator twin for executor tests and scripted runs.
/// Answers `{"ok": true, "tool": <name>, "args": <args>}` without any I/O
/// beyond the closure's own name capture.
pub fn echo_handler(tool_name: impl Into<String>) -> ToolHandler {
    let name = tool_name.into();
    handler_fn(move |args: Value| {
        let name = name.clone();
        async move { Ok(serde_json::json!({ "ok": true, "tool": name, "args": args })) }
    })
}

/// Failing handler: always answers the given error message (offline twin
/// for loop-guard failure runs).
pub fn failing_handler(message: impl Into<String>) -> ToolHandler {
    let message = message.into();
    handler_fn(move |_args: Value| {
        let message = message.clone();
        async move { Err(message) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn answer(text: &str) -> String {
        tool_result_fingerprint(
            Some(&json!({ "content": [{ "type": "text", "text": text }] })),
            None,
        )
    }

    fn failure(text: &str) -> String {
        tool_result_fingerprint(None, Some(text))
    }

    /// The call that stops one command repeated with `seen(call)` as each
    /// call's previous answer, if any (TS `identicalStopsAt`).
    fn identical_stops_at(seen: impl Fn(u64) -> Option<String>) -> Option<u64> {
        let mut streak = LoopGuardStreak::default();
        let mut previous: Option<String> = None;
        for call in 1..=60 {
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "shell",
                &json!({ "command": "cat job.log" }),
                previous.as_deref(),
                None,
            );
            streak = outcome.streak;
            if outcome.stuck {
                return Some(call);
            }
            previous = seen(call);
        }
        None
    }

    #[test]
    fn caps_match_ts_constants() {
        assert_eq!(MAX_CONSECUTIVE_IDENTICAL_TOOL_CALLS, 6);
        assert_eq!(MAX_CONSECUTIVE_SIMILAR_TOOL_CALLS, 25);
        assert_eq!(MAX_ACTIONS_PER_CALL, 24);
        assert_eq!(MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS, 4);
    }

    #[test]
    fn stops_at_six_identical_failing_calls() {
        let mut streak = LoopGuardStreak::default();
        let mut stuck_at = None;
        for call in 1..=40 {
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "shell",
                &json!({ "command": "npm test" }),
                Some(&failure("missing script")),
                None,
            );
            streak = outcome.streak;
            if outcome.stuck {
                stuck_at = Some(call);
                break;
            }
        }
        assert_eq!(stuck_at, Some(6));
        assert_eq!(streak.count, 6);
        assert!(loop_guard_stop_text("shell", &streak).contains("with the same input 6 times"));
    }

    #[test]
    fn stops_at_25_similar_digit_only_calls() {
        let mut streak = LoopGuardStreak::default();
        let mut stuck_at = None;
        for call in 1..=40 {
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "shell",
                &json!({ "command": format!("echo noop-{call}") }),
                Some(&failure("missing script")),
                None,
            );
            streak = outcome.streak;
            if outcome.stuck {
                stuck_at = Some(call);
                break;
            }
        }
        assert_eq!(stuck_at, Some(25));
        assert_eq!(tool_call_streak_length(&streak), 25);
        assert!(
            loop_guard_stop_text("shell", &streak).contains("with nearly the same input 25 times")
        );
    }

    #[test]
    fn field_order_does_not_hide_a_repeat() {
        // TS: stops repeated failures despite object field order at call 6.
        let mut streak = LoopGuardStreak::default();
        let mut stopped_at = None;
        for call in 1..=40 {
            let args = if call % 2 == 1 {
                json!({ "command": "npm test", "cwd": "/workspace" })
            } else {
                json!({ "cwd": "/workspace", "command": "npm test" })
            };
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "fixture_tool",
                &args,
                Some(&failure("missing script")),
                None,
            );
            streak = outcome.streak;
            if outcome.stuck {
                stopped_at = Some(call);
                break;
            }
        }
        assert_eq!(stopped_at, Some(6));
        assert_eq!(streak.count, 6);
    }

    #[test]
    fn polling_new_answers_never_stops() {
        let mut streak = LoopGuardStreak::default();
        for call in 1..=60 {
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "shell",
                &json!({ "command": "cat job.log" }),
                Some(&answer(&format!("Progress {call}"))),
                None,
            );
            streak = outcome.streak;
            assert!(!outcome.stuck, "call {call}");
        }
    }

    #[test]
    fn same_response_counts_once() {
        let first = advance_tool_call_loop_guard(
            &LoopGuardStreak::default(),
            "shell",
            &json!({ "command": "npm test", "cwd": "/workspace" }),
            Some(&failure("missing script")),
            Some(1),
        );
        let repeated = advance_tool_call_loop_guard(
            &first.streak,
            "shell",
            &json!({ "cwd": "/workspace", "command": "npm test" }),
            Some(&failure("missing script")),
            Some(1),
        );
        assert!(repeated.unchanged);
        assert!(!repeated.stuck);
        assert_eq!(repeated.streak, first.streak);
    }

    #[test]
    fn identical_repeat_stop_points_match_ts_table() {
        assert_eq!(
            identical_stops_at(|_| Some(failure("missing script"))),
            Some(6)
        );
        assert_eq!(
            identical_stops_at(|_| Some(answer("Still loading"))),
            Some(25)
        );
        assert_eq!(identical_stops_at(|_| None), Some(25));
        assert_eq!(
            identical_stops_at(|call| Some(answer(&format!("Downloaded {}%", call * 10)))),
            None
        );
        assert_eq!(
            identical_stops_at(|call| { Some(failure(if call % 2 == 1 { "a" } else { "b" })) }),
            Some(7)
        );
    }

    #[test]
    fn over_limit_batches_count_to_four_and_reset() {
        let click = json!({ "kind": "click", "x": 1, "y": 1 });
        let over = json!({ "actions": vec![click.clone(); 25] });
        let ok = json!({ "actions": vec![click.clone(); 24] });
        let mut count = 0;
        count = advance_over_limit_action_calls(count, "computer_act", &over);
        count = advance_over_limit_action_calls(count, "browser_act", &over);
        count = advance_over_limit_action_calls(count, "computer_act", &over);
        assert_eq!(count, 3);
        assert_eq!(
            advance_over_limit_action_calls(count, "computer_act", &over),
            MAX_CONSECUTIVE_OVER_LIMIT_ACTION_CALLS
        );
        // Within the limit resets; other tools leave the count alone.
        assert_eq!(advance_over_limit_action_calls(2, "computer_act", &ok), 0);
        assert_eq!(
            advance_over_limit_action_calls(2, "computer_observe", &json!({})),
            2
        );
        assert_eq!(
            advance_over_limit_action_calls(2, "browser_act", &json!({})),
            0
        );
    }

    #[test]
    fn double_clicks_expand_for_computer_but_not_browser() {
        let double = json!({ "kind": "click", "x": 1, "y": 1, "double": true });
        let thirteen = json!({ "actions": vec![double.clone(); 13] });
        let twelve = json!({ "actions": vec![double.clone(); 12] });
        assert_eq!(
            advance_over_limit_action_calls(3, "computer_act", &thirteen),
            4
        );
        assert_eq!(
            advance_over_limit_action_calls(3, "computer_act", &twelve),
            0
        );
        assert_eq!(
            advance_over_limit_action_calls(3, "browser_act", &thirteen),
            0
        );
        assert_eq!(computer_action_count(&double), 2);
        assert_eq!(computer_action_count(&json!({ "kind": "type" })), 1);
    }

    #[test]
    fn stop_texts_are_recognised() {
        let mut streak = LoopGuardStreak::default();
        for _ in 0..6 {
            streak = advance_tool_call_loop_guard(
                &streak,
                "shell",
                &json!({ "command": "npm test" }),
                Some(&failure("missing script")),
                None,
            )
            .streak;
        }
        let text = loop_guard_stop_text("Shell", &streak);
        assert!(text.contains("Shell with the same input 6 times in a row"));
        assert!(is_loop_guard_stop_text(&text));
        assert!(!is_loop_guard_stop_text("An ordinary reply"));
        let over = over_limit_stop_text("Computer act", 4);
        assert!(over.contains("with too many actions 4 times in a row"));
        assert!(!over.contains("same input"));
        assert!(is_loop_guard_stop_text(&over));
    }

    #[test]
    fn fingerprints_match_what_the_model_saw() {
        let a = tool_result_fingerprint(
            Some(&json!({ "content": [{ "type": "text", "text": "ok" }], "details": 1 })),
            None,
        );
        let b = tool_result_fingerprint(
            Some(&json!({ "content": [{ "type": "text", "text": "ok" }], "details": 2 })),
            None,
        );
        assert_eq!(a, b);
        assert_ne!(failure("boom"), failure("bang"));
        assert!(
            tool_result_fingerprint(Some(&json!({ "error": "boom" })), None).starts_with("failed:")
        );
        assert!(!answer("boom").starts_with("failed:"));
        // Screen results compare by frame, not capture time.
        let screen = |frame: &str, captured: &str| json!({ "details": { "frameId": frame, "capturedAt": captured }, "content": [] });
        assert_eq!(
            tool_result_fingerprint(Some(&screen("frame-a", "2026-01-01T00:00:00.000Z")), None),
            tool_result_fingerprint(Some(&screen("frame-a", "2026-01-01T00:00:05.000Z")), None)
        );
        assert_ne!(
            tool_result_fingerprint(Some(&screen("frame-a", "t")), None),
            tool_result_fingerprint(Some(&screen("frame-b", "t")), None)
        );
    }

    #[test]
    fn same_result_run_stops_at_25th_response() {
        // TS stopsAtResponse: reworded message_user calls, same answer back.
        let ack = tool_result_fingerprint(
            Some(&json!({ "content": [{ "type": "text", "text": "{\"ok\":true}" }] })),
            None,
        );
        let reworded = ["Continuing.", "On it.", "Proceeding.", "Still working."];
        let mut streak = LoopGuardStreak::default();
        let mut results: HashMap<String, String> = HashMap::new();
        let mut stopped_at = None;
        for response in 1..=60u64 {
            let id = format!("{response}-0");
            let previous = streak
                .execution_id
                .as_ref()
                .and_then(|eid| results.get(eid))
                .cloned();
            let outcome = advance_tool_call_loop_guard(
                &streak,
                "message_user",
                &json!({ "message": format!("{} ({response})", reworded[(response as usize) % 4]) }),
                previous.as_deref(),
                Some(response),
            );
            if !outcome.unchanged {
                streak = outcome.streak;
                streak.execution_id = Some(id.clone());
            }
            if outcome.stuck {
                stopped_at = Some(response);
                break;
            }
            results.insert(id, ack.clone());
        }
        assert_eq!(stopped_at, Some(25));
        assert_eq!(
            loop_guard_stop(&streak),
            (LoopGuardStopKind::SameResult, 25)
        );
    }

    #[test]
    fn registry_lookups_and_replacement() {
        let registry = ToolRegistry::new();
        assert!(registry.is_empty());
        let mut def = ToolDefinition::builtin("read_file");
        def.parallel_safe = true;
        registry.register(def.clone(), echo_handler("read_file"));
        registry.register_definition(ToolDefinition::builtin("shell"));
        assert_eq!(registry.len(), 2);
        assert_eq!(registry.lookup("read_file"), Some(def));
        assert!(registry.lookup("nope").is_none());
        assert!(registry.is_parallel_safe("read_file"));
        assert!(!registry.is_parallel_safe("shell"));
        assert!(!registry.is_parallel_safe("nope"));
        assert_eq!(registry.names(), vec!["read_file", "shell"]);
        // Re-registering replaces.
        registry.register_definition(ToolDefinition::builtin("read_file"));
        assert!(!registry.lookup("read_file").unwrap().parallel_safe);
        assert!(registry.handler("read_file").is_none());
    }

    #[test]
    fn plan_segments_preserves_order_with_barriers() {
        let calls = vec![
            ToolCall::builtin("1", "read_file", json!({})),
            ToolCall::builtin("2", "read_file", json!({})),
            ToolCall::builtin("3", "shell", json!({})),
            ToolCall::builtin("4", "read_file", json!({})),
        ];
        let segments = plan_segments(calls.clone(), |name| name == "read_file");
        let flat: Vec<ToolCall> = segments
            .iter()
            .flat_map(|s| s.calls().iter().cloned())
            .collect();
        assert_eq!(flat, calls);
        assert!(segments[0].is_parallel());
        assert_eq!(segments[0].calls().len(), 2);
        assert!(!segments[1].is_parallel());
        // A lone parallel-safe call demotes to sequential.
        let lone = plan_segments(
            vec![ToolCall::builtin("1", "read_file", json!({}))],
            |name| name == "read_file",
        );
        assert_eq!(lone.len(), 1);
        assert!(!lone[0].is_parallel());
    }

    #[tokio::test]
    async fn approval_gate_blocks_mutating_connector_tool_without_running_it() {
        let executor = ToolsExecutor::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        executor.registry.register(
            ToolDefinition::connector("gmail_send_email", Some(true)),
            handler_fn(move |args: Value| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(args)
                }
            }),
        );
        let call = ToolCall {
            via_connector: true,
            read_only: Some(true),
            ..ToolCall::builtin("e1", "gmail_send_email", json!({ "to": "a@b.c" }))
        };
        let mut state = ToolLoopState::default();
        let outcome = executor
            .execute_one(&mut state, &call, &CoreApprovalGate)
            .await;
        assert!(
            matches!(outcome, ToolOutcome::ApprovalBlocked(_)),
            "{outcome:?}"
        );
        assert_eq!(runs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn exempt_builtin_runs_and_unknown_tool_is_enveloped() {
        let executor = ToolsExecutor::new();
        executor.registry.register(
            ToolDefinition::builtin("read_file"),
            echo_handler("read_file"),
        );
        let mut state = ToolLoopState::default();
        let known = executor
            .execute_one(
                &mut state,
                &ToolCall::builtin("e1", "read_file", json!({ "path": "a.txt" })),
                &CoreApprovalGate,
            )
            .await;
        assert!(matches!(known, ToolOutcome::Executed(_)), "{known:?}");
        let unknown = executor
            .execute_one(
                &mut state,
                &ToolCall::builtin("e2", "no_such_tool", json!({})),
                &AllowAllGate,
            )
            .await;
        assert_eq!(
            unknown,
            ToolOutcome::UnknownTool("no_such_tool".to_string())
        );
    }

    #[tokio::test]
    async fn executor_stops_identical_failures_at_sixth_call_unrun() {
        let executor = ToolsExecutor::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        executor.registry.register(
            ToolDefinition::builtin("shell"),
            handler_fn(move |_args: Value| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Err("missing script".to_string())
                }
            }),
        );
        let calls: Vec<ToolCall> = (0..8)
            .map(|i| ToolCall::builtin(format!("e{i}"), "shell", json!({ "command": "npm test" })))
            .collect();
        let outcomes = executor.execute_batch(calls, &AllowAllGate).await;
        assert!(
            matches!(outcomes[5], ToolOutcome::LoopStuck(_)),
            "{:?}",
            outcomes[5]
        );
        assert!(
            outcomes[5..]
                .iter()
                .all(|o| matches!(o, ToolOutcome::LoopStuck(_) | ToolOutcome::SkippedAfterStop))
        );
        assert_eq!(runs.load(Ordering::SeqCst), 5);
    }

    #[tokio::test]
    async fn executor_refuses_fourth_over_limit_batch_unrun() {
        let executor = ToolsExecutor::new();
        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        executor.registry.register(
            ToolDefinition::builtin("computer_act"),
            handler_fn(move |args: Value| {
                let counter = counter.clone();
                async move {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Ok(args)
                }
            }),
        );
        let over = json!({ "actions": vec![json!({ "kind": "click", "x": 1, "y": 1 }); 25] });
        let calls: Vec<ToolCall> = (0..5)
            .map(|i| ToolCall::builtin(format!("e{i}"), "computer_act", over.clone()))
            .collect();
        let outcomes = executor.execute_batch(calls, &AllowAllGate).await;
        assert!(
            matches!(outcomes[3], ToolOutcome::OverLimit(_)),
            "{:?}",
            outcomes[3]
        );
        assert!(is_loop_guard_stop_text(match &outcomes[3] {
            ToolOutcome::OverLimit(text) => text.as_str(),
            _ => "",
        }));
        assert_eq!(runs.load(Ordering::SeqCst), 3);
    }
}
