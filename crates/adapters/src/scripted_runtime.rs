//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/scripted-runtime.ts
//!
//! Rust twin of `ScriptedAgentRuntime` + `inferScript`: replays script turns
//! over the same `AgentRuntimeEvent` union (progress+text, tool calls with
//! per-run sequence execution ids, ask/takeover early returns, complete ->
//! usage+done). Prompt-keyword branches mirror the TS order; TS regexes are
//! hand-parsed (no regex dependency) — capture semantics follow the patterns.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_channel::mpsc;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::agent_runtime::{
    AgentRunRequest, AgentRuntime, AgentRuntimeCapabilities, AgentRuntimeError, AgentRuntimeEvent,
    AgentSteeringMessage, AgentUsage, ScriptedAsk, ScriptedAskAction, ScriptedFile, ScriptedMemory,
    ScriptedMemoryScope, ScriptedTakeover, ScriptedToolCall, ScriptedTurn,
};
use crate::types::{AbortSignal, AdapterDescriptor, BoxFuture, PartialAdapterContext};

/// TS `BACKGROUND_HELPER_TASK_CUE` (adapters tasks/background-helpers.prompt.ts).
pub const BACKGROUND_HELPER_TASK_CUE: &str = "You are a background helper";
/// TS `BOT_MESSAGE_WAKE_CUE` (core bots/bot-messages.prompt.ts).
pub const BOT_MESSAGE_WAKE_CUE: &str = "[bot]";
/// TS `STEERING_CONTINUATION_PROMPT` (core runs/run-state.ts).
pub const STEERING_CONTINUATION_PROMPT: &str = "Respond to the user's steering context.";

/// Deterministic fake model for tests (`AGENT_RUNTIME=scripted`).
#[derive(Clone, Default)]
pub struct ScriptedAgentRuntime {
    running: Arc<Mutex<HashMap<String, AbortSignal>>>,
}

impl ScriptedAgentRuntime {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of runs currently registered (test visibility into the TS map).
    pub fn running_count(&self) -> usize {
        self.running.lock().expect("running lock poisoned").len()
    }
}

impl AgentRuntime for ScriptedAgentRuntime {
    fn describe(&self) -> AdapterDescriptor<AgentRuntimeCapabilities> {
        AdapterDescriptor {
            id: "scripted".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: AgentRuntimeCapabilities {
                streaming: true,
                compaction: false,
                tools: true,
                scripted: true,
            },
        }
    }

    fn abort<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let signal = self
                .running
                .lock()
                .expect("running lock poisoned")
                .get(run_id)
                .cloned();
            if let Some(signal) = signal {
                signal.abort();
            }
        })
    }

    fn run<'a>(
        &'a self,
        request: AgentRunRequest,
        context: Option<PartialAdapterContext>,
    ) -> crate::agent_runtime::AgentEventStream<'a> {
        let (sender, receiver) = mpsc::unbounded::<Result<AgentRuntimeEvent, AgentRuntimeError>>();
        let running = Arc::clone(&self.running);
        tokio::spawn(async move {
            run_scripted(request, context, running, sender).await;
        });
        Box::pin(receiver.map(|item| item))
    }
}

/// The TS async-generator body: claim steering, hang, then replay the script.
async fn run_scripted(
    request: AgentRunRequest,
    context: Option<PartialAdapterContext>,
    running: Arc<Mutex<HashMap<String, AbortSignal>>>,
    sender: mpsc::UnboundedSender<Result<AgentRuntimeEvent, AgentRuntimeError>>,
) {
    let controller = AbortSignal::new();
    running
        .lock()
        .expect("running lock poisoned")
        .insert(request.run_id.clone(), controller.clone());
    let signal = context
        .and_then(|partial| partial.signal)
        .unwrap_or_else(|| controller.clone());

    let send = |event: AgentRuntimeEvent| {
        let _ = sender.unbounded_send(Ok(event));
    };

    let relays_outcome = helper_outcome(&request.prompt).is_some();
    if !relays_outcome && should_fail(&request.prompt) {
        let _ = sender.unbounded_send(Err(AgentRuntimeError::Failed(scripted_failure(
            &request.prompt,
        ))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }

    // Like Pi, a run first takes the messages waiting for it. A continuation
    // exists only to answer them, so their text is its prompt.
    let steering: Vec<AgentSteeringMessage> = match &request.claim_steering {
        Some(claim) => claim(Vec::new()).await,
        None => Vec::new(),
    };
    let steered_prompt =
        if request.prompt.contains(STEERING_CONTINUATION_PROMPT) && !steering.is_empty() {
            Some(
                steering
                    .iter()
                    .map(|item| item.display_text())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        } else {
            None
        };
    let prompt = steered_prompt
        .clone()
        .unwrap_or_else(|| request.prompt.clone());

    // A run hangs on its own words: a peer's wake on the peer's text, a reply
    // without the message it quotes.
    let hang_ms = if relays_outcome {
        None
    } else {
        hang_duration(&peer_words(&prompt))
    };
    if let Some(hang_ms) = hang_ms {
        // Long-running work happens on the computer; a background helper has none.
        if !prompt.starts_with(BACKGROUND_HELPER_TASK_CUE) {
            send(AgentRuntimeEvent::Tool {
                name: "list_files".to_string(),
                args: json!({ "path": "" }),
                execution_id: format!("{}:list_files:hang", request.run_id),
                via_use_tool: None,
                response: None,
            });
        }
        send(progress("still working…"));
        let deadline = if hang_ms.is_finite() {
            Some(tokio::time::Instant::now() + Duration::from_millis(hang_ms as u64))
        } else {
            None
        };
        loop {
            if controller.is_aborted() || signal.is_aborted() {
                break;
            }
            if let Some(deadline) = deadline
                && tokio::time::Instant::now() >= deadline
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            if controller.is_aborted() || signal.is_aborted() {
                break;
            }
            send(progress("still working…"));
        }
        send(AgentRuntimeEvent::done(Some(if hang_ms.is_finite() {
            "done.".to_string()
        } else {
            "stopped".to_string()
        })));
        cleanup(&running, &request.run_id, &controller);
        return;
    }

    let script = match &steered_prompt {
        Some(steered) => infer_script(steered, request.resume_from_checkpoint.as_deref()),
        None => request
            .script
            .clone()
            .unwrap_or_else(|| infer_script(&prompt, request.resume_from_checkpoint.as_deref())),
    };

    // Per-run call index so repeated tools get distinct executionIds.
    let mut tool_call_seq: u64 = 0;
    for turn in &script {
        if signal.is_aborted() || controller.is_aborted() {
            send(AgentRuntimeEvent::done(Some("stopped".to_string())));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        if let Some(assistant) = &turn.assistant {
            send(progress("working…"));
            send(AgentRuntimeEvent::text(assistant.clone()));
        }
        for call in &turn.tool_calls {
            let execution_id = format!("{}:{}:{}", request.run_id, call.name, tool_call_seq);
            tool_call_seq += 1;
            send(AgentRuntimeEvent::Tool {
                name: call.name.clone(),
                args: call.args.clone(),
                execution_id,
                via_use_tool: None,
                response: None,
            });
        }
        if let Some(ask) = &turn.ask {
            send(AgentRuntimeEvent::Ask {
                execution_id: None,
                text: ask.text.clone(),
                detail: ask.detail.clone(),
                actions: ask.actions.clone(),
            });
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        if let Some(takeover) = &turn.takeover {
            send(AgentRuntimeEvent::Takeover {
                reason: takeover.reason.clone(),
                execution_id: None,
            });
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        if turn.complete {
            send(scripted_usage());
            send(AgentRuntimeEvent::done(turn.assistant.clone()));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
    }
    send(AgentRuntimeEvent::text("done."));
    send(AgentRuntimeEvent::done(Some("done.".to_string())));
    cleanup(&running, &request.run_id, &controller);
}

fn cleanup(
    running: &Arc<Mutex<HashMap<String, AbortSignal>>>,
    run_id: &str,
    controller: &AbortSignal,
) {
    controller.abort();
    running
        .lock()
        .expect("running lock poisoned")
        .remove(run_id);
}

fn progress(text: &str) -> AgentRuntimeEvent {
    AgentRuntimeEvent::Progress {
        text: text.to_string(),
        activity: true,
    }
}

fn scripted_usage() -> AgentRuntimeEvent {
    AgentRuntimeEvent::Usage {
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
    }
}

// ---------------------------------------------------------------------------
// Prompt helpers (TS module-level functions in scripted-runtime.ts)
// ---------------------------------------------------------------------------

/// Case-insensitive substring search returning a byte index into `haystack`.
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let needle_lower: Vec<char> = needle.chars().flat_map(|c| c.to_lowercase()).collect();
    let hay_chars: Vec<(usize, char)> = haystack.char_indices().collect();
    if hay_chars.len() < needle_lower.len() {
        return None;
    }
    'outer: for start in 0..=(hay_chars.len() - needle_lower.len()) {
        for (offset, expected) in needle_lower.iter().enumerate() {
            let actual = hay_chars[start + offset].1;
            if !actual.to_lowercase().eq(std::iter::once(*expected)) {
                continue 'outer;
            }
        }
        return Some(hay_chars[start].0);
    }
    None
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    find_ci(haystack, needle).is_some()
}

fn lower_contains(lower: &str, needle: &str) -> bool {
    lower.contains(needle)
}

/// The words a prompt is judged on: a peer wake's body, else the prompt with
/// any quoted reply/reaction context stripped.
fn peer_words(prompt: &str) -> String {
    match peer_message(prompt) {
        Some(peer) => peer.text,
        None => strip_reply_context(prompt).to_string(),
    }
}

struct PeerMessage {
    from: String,
    text: String,
}

/// Strips a leading `Replying to (...)` / `User reacted with ... to (...)`
/// quoted block (TS `REPLY_CONTEXT`).
fn strip_reply_context(prompt: &str) -> &str {
    for open in ["<reply_target>", "<reaction_target>"] {
        let Some(open_at) = prompt.find(open) else {
            continue;
        };
        let close = format!("\n</{}>\n\n", open.trim_matches(|c| c == '<' || c == '>'));
        if let Some(close_at) = prompt[open_at..].find(&close) {
            let after_open = prompt[open_at..].find(">\n").map(|i| open_at + i + 2);
            if let Some(start) = after_open
                && start <= open_at + close_at
            {
                return &prompt[start + close_at + close.len()..];
            }
        }
    }
    prompt
}

/// The sender and body of a bot-message wake prompt (TS `peerMessage`).
fn peer_message(prompt: &str) -> Option<PeerMessage> {
    let stripped = strip_reply_context(prompt);
    if !stripped.starts_with(BOT_MESSAGE_WAKE_CUE) {
        return None;
    }
    let from_start = stripped.find("<bot_message from=\"")? + "<bot_message from=\"".len();
    let from_end = stripped[from_start..].find("\">\n")? + from_start;
    let from = &stripped[from_start..from_end];
    let body_start = from_end + "\">\n".len();
    let body_end = stripped[body_start..].find("\n</bot_message>")? + body_start;
    let text = stripped[body_start..body_end]
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
        .trim()
        .to_string();
    Some(PeerMessage {
        from: if from.is_empty() {
            "Peer".to_string()
        } else {
            from.to_string()
        },
        text,
    })
}

/// A delegated result or status to relay: who sent it and its last paragraph.
fn delegated_report(prompt: &str) -> Option<(String, String)> {
    let headed = prompt.lines().any(|line| {
        line.starts_with("This is a result for work you delegated.")
            || line.starts_with("This is a status for work you delegated.")
    });
    if !headed {
        return None;
    }
    let message = peer_message(prompt)?;
    if message.text.is_empty() {
        return None;
    }
    let gist = message
        .text
        .split("\n\n")
        .filter(|part| !part.trim().is_empty())
        .last()
        .map(str::trim)
        .filter(|gist| !gist.is_empty())
        .unwrap_or(message.text.as_str())
        .to_string();
    Some((message.from, gist))
}

/// The outcome a helper-result turn relays, from the block its prompt wraps it in.
fn helper_outcome(prompt: &str) -> Option<(bool, String)> {
    if prompt.starts_with(BACKGROUND_HELPER_TASK_CUE) {
        return None;
    }
    let marker = "<helper_result from=\"";
    let from_start = prompt.find(marker)? + marker.len();
    let status_at = prompt[from_start..].find("\" status=\"")? + from_start;
    let status_start = status_at + "\" status=\"".len();
    let status_end = prompt[status_start..].find("\">\n")? + status_start;
    let status = &prompt[status_start..status_end];
    let body_start = status_end + "\">\n".len();
    let body_end = prompt[body_start..].find("\n</helper_result>")? + body_start;
    match status {
        "completed" => Some((false, prompt[body_start..body_end].to_string())),
        "failed" => Some((true, prompt[body_start..body_end].to_string())),
        _ => None,
    }
}

fn should_fail(prompt: &str) -> bool {
    prompt.to_lowercase().contains("fail this run")
}

/// The error a failing run throws (TS `scriptedFailure` + core run-error texts).
fn scripted_failure(prompt: &str) -> String {
    let lower = prompt.to_lowercase();
    if word_in(&lower, "fixed context") {
        return "This model's context window is too small. Choose another model.".to_string();
    }
    if word_in(&lower, "connection request limit") {
        return "This connection's request limit is too small. Choose another model.".to_string();
    }
    if word_in(&lower, "unrun approval") {
        return "The model did not run the approved action. Try again.".to_string();
    }
    if word_in(&lower, "cut reply") {
        return "The model hit its output limit before finishing its reply.".to_string();
    }
    if word_in(&lower, "unreachable") {
        return "Connection error.".to_string();
    }
    if word_in(&lower, "out of credits") {
        return "402: {\"message\":\"You have no credits remaining. Add credits to continue.\"}"
            .to_string();
    }
    if word_in(&lower, "rejected key") {
        return "401: {\"message\":\"Invalid API key\"}".to_string();
    }
    if word_in(&lower, "exhausted backups") {
        return model_fallback_failure("429: {\"message\":\"Too many requests\"}");
    }
    if word_in(&lower, "overloaded") {
        return "529: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"
            .to_string();
    }
    "Scripted run failure".to_string()
}

/// TS `\b<phrase>\b` against lowercased text (phrase is lowercase ASCII).
fn word_in(lower: &str, phrase: &str) -> bool {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut from = 0;
    while let Some(at) = lower[from..].find(phrase) {
        let start = from + at;
        let end = start + phrase.len();
        let before_ok = lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word(c));
        let after_ok = lower[end..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        from = start + 1;
    }
    false
}

/// TS `modelFallbackFailure` with the scripted single backup.
fn model_fallback_failure(primary_error: &str) -> String {
    format!(
        "{{\"modelFallbackVersion\":1,\"primaryError\":{},\"backups\":[{{\"provider\":\"fake-provider\",\"modelId\":\"fake-backup\",\"status\":\"failed\",\"reason\":\"429 quota exhausted\"}}]}}",
        serde_json::to_string(primary_error).unwrap_or_else(|_| "\"\"".to_string())
    )
}

/// How long a scripted run keeps working before it finishes (ms; f64::INFINITY
/// hangs until stopped). Undefined runs its script.
fn hang_duration(prompt: &str) -> Option<f64> {
    let lower = prompt.to_lowercase();
    // Asking another bot or a background helper to keep working makes that run
    // hang, not this one.
    if lower.contains("message the bot named")
        || lower.contains("message bot named")
        || lower.contains("in the background")
    {
        return None;
    }
    if let Some(seconds) = capture_work_seconds(&lower) {
        return Some(seconds * 1000.0);
    }
    if lower.contains("keep working")
        || lower.contains("work until i stop")
        || lower.contains("until i stop you")
        || lower.contains("hang until stopped")
    {
        return Some(f64::INFINITY);
    }
    None
}

fn capture_work_seconds(lower: &str) -> Option<f64> {
    let marker = "work for ";
    let at = lower.find(marker)? + marker.len();
    let digits: String = lower[at..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    let rest = &lower[at + digits.len()..];
    if digits.is_empty() || !(rest.starts_with(" second") || rest.starts_with(" seconds")) {
        return None;
    }
    // TS regex `\bwork for (\d+) seconds?\b`: a word char must not precede.
    let before = lower[..at - marker.len()].chars().next_back();
    if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
        return None;
    }
    digits.parse::<f64>().ok()
}

fn summarize(prompt: &str) -> String {
    let head: String = prompt.chars().take(180).collect();
    format!("done. i handled: {head}")
}

/// A phrase from a journey prompt without surrounding space/closing punctuation.
fn clean(value: &str) -> String {
    value.trim().trim_end_matches(['.', '!', '?']).to_string()
}

fn named_bot(prompt: &str) -> Option<String> {
    let at = find_ci(prompt, "named ")? + "named ".len();
    let token: String = prompt[at..]
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    let valid: String = token.chars().take(40).collect();
    // TS: [A-Za-z0-9][A-Za-z0-9_-]{0,39}
    let first_ok = valid
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric());
    if first_ok && !valid.is_empty() {
        Some(valid)
    } else {
        None
    }
}

fn named_space(prompt: &str) -> Option<String> {
    for marker in ["space named", "space called"] {
        if let Some(at) = find_ci(prompt, marker) {
            let rest = prompt[at + marker.len()..].trim_start();
            let rest = rest.trim_start_matches(['"', '“']);
            let line = rest.lines().next().unwrap_or("");
            let name = line
                .trim_end_matches(['.', '!', '?'])
                .trim()
                .trim_end_matches(['"', '”'])
                .trim();
            if !name.is_empty() && name.chars().count() <= 60 {
                return Some(name.to_string());
            }
            return None;
        }
    }
    None
}

/// A JSON object written in a message, or None for anything else (TS `jsonObject`).
fn json_object(text: &str) -> Option<Value> {
    match serde_json::from_str::<Value>(text) {
        Ok(value @ Value::Object(_)) => Some(value),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// inferScript (TS `inferScript`): prompt keywords -> script turns, TS order.
// ---------------------------------------------------------------------------

fn assistant_turn(text: impl Into<String>, complete: bool) -> ScriptedTurn {
    ScriptedTurn {
        assistant: Some(text.into()),
        complete,
        ..ScriptedTurn::default()
    }
}

fn tool_call(name: &str, args: Value) -> ScriptedToolCall {
    ScriptedToolCall {
        name: name.to_string(),
        args,
    }
}

fn tool_turn(
    assistant: impl Into<String>,
    calls: Vec<ScriptedToolCall>,
    complete: bool,
) -> ScriptedTurn {
    ScriptedTurn {
        assistant: Some(assistant.into()),
        tool_calls: calls,
        complete,
        ..ScriptedTurn::default()
    }
}

fn complete_tool_turn(assistant: impl Into<String>, call: ScriptedToolCall) -> Vec<ScriptedTurn> {
    vec![tool_turn(assistant.into(), vec![call], true)]
}

/// TS `inferScript(prompt, resumeFromCheckpoint)`.
pub fn infer_script(prompt: &str, resume_from_checkpoint: Option<&str>) -> Vec<ScriptedTurn> {
    // A helper's brief and the result it sends back are generated prompts that
    // quote other words, so they are recognized before any phrase inside them
    // can pick another action.
    if prompt
        .to_lowercase()
        .starts_with(&BACKGROUND_HELPER_TASK_CUE.to_lowercase())
    {
        let task = prompt
            .split("Task from the bot (not from the user):\n")
            .last()
            .unwrap_or(prompt);
        let url = fetch_url(task);
        let write = contains_ci(task, "crm");
        let mut turns = Vec::new();
        if let Some(url) = url {
            turns.push(ScriptedTurn {
                tool_calls: vec![tool_call("web_fetch", json!({ "url": url }))],
                ..ScriptedTurn::default()
            });
        }
        if write {
            turns.push(ScriptedTurn {
                tool_calls: vec![tool_call(
                    "destination.write",
                    json!({
                        "collection": "notes",
                        "title": "Helper note",
                        "body": task,
                    }),
                )],
                ..ScriptedTurn::default()
            });
        }
        turns.push(assistant_turn(
            format!("helper result: {}", summarize(task)),
            true,
        ));
        return turns;
    }
    if let Some((failed, text)) = helper_outcome(prompt) {
        return vec![assistant_turn(
            if failed {
                format!("your helper could not finish: {text}")
            } else {
                format!("your helper finished: {text}")
            },
            true,
        )];
    }

    // A bot-message wake embeds the sender around the peer's words, and a reply
    // opens with the quoted target; branches key on the words alone.
    let words = peer_words(prompt);
    let lower = words.to_lowercase();

    if let Some(script) = save_page_script(&words) {
        return script;
    }
    if lower_contains(&lower, "can you check my gmail inbox?") {
        return complete_tool_turn(
            "Connect Gmail and I’ll check your inbox.",
            tool_call("connect_app", json!({ "app": "gmail" })),
        );
    }
    if lower_contains(&lower, "silent routine fixture") {
        return vec![
            tool_turn(
                "Checking for changes.",
                vec![tool_call("list_files", json!({ "path": "" }))],
                false,
            ),
            assistant_turn("NO_RESPONSE", true),
        ];
    }
    if resume_from_checkpoint == Some("takeover-skipped") {
        return vec![assistant_turn(
            "login was skipped. continuing without treating sign-in as done.",
            true,
        )];
    }
    if resume_from_checkpoint == Some("takeover") {
        return vec![assistant_turn(
            "signed in. the session stays in this computer — protected input never hit the thread.",
            true,
        )];
    }
    // A delegated result wakes the bot to relay it to the user.
    if let Some((from, gist)) = delegated_report(prompt) {
        return vec![assistant_turn(
            format!("Here's what {from} found: {gist}"),
            true,
        )];
    }
    // Before every content-based intent so payload text cannot steal the branch.
    if let Some(command) = after_ci(prompt, "run the shell command") {
        let command = command.trim().to_string();
        return complete_tool_turn(
            "running it on my computer.",
            tool_call("shell", json!({ "command": command })),
        );
    }
    if lower_contains(&lower, "run hostname on my computer") {
        return complete_tool_turn(
            "checking your computer's name.",
            tool_call("user_computer_shell", json!({ "command": "hostname" })),
        );
    }
    if let Some(look_at) = look_at_target(prompt) {
        return complete_tool_turn(
            format!("looking at {look_at}."),
            tool_call("user_computer_observe", json!({ "app": look_at })),
        );
    }
    if let Some((typed, app)) = type_in_document(prompt) {
        return complete_tool_turn(
            format!("typing in {app}."),
            tool_call(
                "user_computer_act",
                json!({
                    "app": app,
                    "actions": [
                        { "kind": "menu", "path": ["File", "New"] },
                        { "kind": "type", "text": typed },
                    ],
                }),
            ),
        );
    }
    if lower_contains(&lower, "message the bot named")
        || lower_contains(&lower, "message bot named")
    {
        let name = named_bot(prompt).unwrap_or_else(|| "Peer".to_string());
        let message =
            message_bot_text(prompt).unwrap_or_else(|| format!("Please help with: {prompt}"));
        return complete_tool_turn(
            "messaging that bot now.",
            tool_call(
                "message_bot",
                json!({
                    "confirm_name": name,
                    "message": message,
                    "intent": "request",
                }),
            ),
        );
    }
    if let Some(calls) = child_edit_calls(prompt) {
        return vec![tool_turn("updating your bots.", calls, true)];
    }
    if let Some(call) = fleet_call(prompt) {
        return vec![tool_turn("updating your bots.", vec![call], true)];
    }
    infer_script_rest(prompt, &words, &lower)
}

/// Text after a case-insensitive marker (marker excluded, nothing trimmed).
fn after_ci<'a>(prompt: &'a str, marker: &str) -> Option<&'a str> {
    let at = find_ci(prompt, marker)?;
    Some(prompt[at + marker.len()..].trim_start())
}

/// `fetch <url>` inside a helper task (TS `/\bfetch (https?:\/\/\S+)/i`).
fn fetch_url(task: &str) -> Option<String> {
    let at = find_ci(task, "fetch ")? + "fetch ".len();
    let rest = &task[at..];
    let url: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
    if url.starts_with("http://") || url.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}

/// `call save_page with <json>[then say <text>]`, with an optional @mention.
fn save_page_script(words: &str) -> Option<Vec<ScriptedTurn>> {
    let trimmed = words.trim();
    let body = if let Some(stripped) = trimmed.strip_prefix('@') {
        let mention_end = stripped.find(char::is_whitespace)?;
        stripped[mention_end..].trim_start()
    } else {
        trimmed
    };
    let rest = body.strip_prefix("call save_page with ")?;
    let (args_text, say) = match rest.find("\nthen say ") {
        Some(at) => (
            &rest[..at],
            Some(rest[at + "\nthen say ".len()..].to_string()),
        ),
        None => (rest, None),
    };
    let args = json_object(args_text.trim())?;
    Some(vec![ScriptedTurn {
        assistant: say,
        tool_calls: vec![tool_call("save_page", args)],
        complete: true,
        ..ScriptedTurn::default()
    }])
}

fn look_at_target(prompt: &str) -> Option<String> {
    let at = find_ci(prompt, "look at ")? + "look at ".len();
    let rest = &prompt[at..];
    let end = find_ci(rest, " on my computer")?;
    Some(rest[..end].trim().to_string())
}

fn type_in_document(prompt: &str) -> Option<(String, String)> {
    // `type "<text>" in a new <app> document on my computer`
    let at = find_ci(prompt, "type \"")? + "type \"".len();
    let rest = &prompt[at..];
    let quote_end = rest.find('"')?;
    let typed = rest[..quote_end].to_string();
    let after = &rest[quote_end + 1..];
    let marker = "in a new ";
    let app_at = find_ci(after, marker)? + marker.len();
    let app_rest = &after[app_at..];
    let app_end = find_ci(app_rest, " document on my computer")?;
    Some((typed, app_rest[..app_end].trim().to_string()))
}

fn message_bot_text(prompt: &str) -> Option<String> {
    // `named <Name> (saying|with|:) <message>` (TS message_bot branch).
    let named_at = find_ci(prompt, "named ")? + "named ".len();
    let rest = &prompt[named_at..];
    let token_len = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .map(char::len_utf8)
        .sum::<usize>();
    let after_name = rest[token_len..].trim_start();
    for marker in ["saying", "with", ":"] {
        if let Some(stripped) = after_name
            .to_lowercase()
            .strip_prefix(marker)
            .map(|_| &after_name[marker.len()..])
        {
            return Some(stripped.trim().to_string());
        }
    }
    None
}

/// Child edits a journey can chain in one run (TS `childEditCalls`).
fn child_edit_calls(prompt: &str) -> Option<Vec<ScriptedToolCall>> {
    if let Some(at) = find_ci(prompt, "rewrite the instructions of bot ") {
        let rest = &prompt[at + "rewrite the instructions of bot ".len()..];
        let bot_id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let after_bot = &rest[bot_id.len()..];
        let (version, instructions_at) = match find_ci(after_bot, " at version ") {
            Some(version_at) => {
                let version_rest = &after_bot[version_at + " at version ".len()..];
                let version: String = version_rest
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                    .collect();
                let to_at = find_ci(version_rest, " to ")?;
                (
                    Some(version),
                    version_rest[to_at + " to ".len()..].to_string(),
                )
            }
            None => {
                let to_at = find_ci(after_bot, " to ")?;
                (None, after_bot[to_at + " to ".len()..].to_string())
            }
        };
        let instructions_text = instructions_at
            .lines()
            .next()
            .unwrap_or("")
            .split('<')
            .next()
            .unwrap_or("")
            .trim_end_matches('&');
        let mut calls = Vec::new();
        for part in split_ci(instructions_text, " and then to ") {
            let mut args = serde_json::Map::new();
            args.insert("bot_id".to_string(), json!(bot_id));
            if let Some(version) = &version {
                args.insert("expected_version".to_string(), json!(version));
            }
            args.insert("instructions".to_string(), json!(clean(part)));
            calls.push(tool_call("set_child_instructions", Value::Object(args)));
        }
        return Some(calls);
    }
    if let Some(at) = find_ci(prompt, "rename bot ") {
        let rest = &prompt[at + "rename bot ".len()..];
        let bot_id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if let Some(to_at) = find_ci(rest, " to ") {
            let name = clean(&rest[to_at + " to ".len()..]);
            return Some(vec![tool_call(
                "update_bot",
                json!({ "bot_id": bot_id, "name": name }),
            )]);
        }
    }
    // Some providers send every omitted optional field as an empty string.
    if let Some(at) = find_ci(prompt, "rename yourself to ") {
        let rest = &prompt[at + "rename yourself to ".len()..];
        if let Some(end) = find_ci(rest, " with blank bot management fields") {
            let name = clean(&rest[..end]);
            return Some(vec![tool_call(
                "update_bot",
                json!({ "name": name, "bot_id": "" }),
            )]);
        }
    }
    None
}

fn split_ci<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    let mut parts = Vec::new();
    let mut rest = text;
    while let Some(at) = find_ci(rest, marker) {
        parts.push(&rest[..at]);
        rest = &rest[at + marker.len()..];
    }
    parts.push(rest);
    parts
}

/// One fleet tool call per prompt (TS `fleetCall`).
fn fleet_call(prompt: &str) -> Option<ScriptedToolCall> {
    let target_key = |kind: &str| {
        if kind.eq_ignore_ascii_case("group") {
            "group_name"
        } else {
            "bot_name"
        }
    };
    let till_line = |text: &str| -> String {
        text.lines()
            .next()
            .unwrap_or(text)
            .split('<')
            .next()
            .unwrap_or("")
            .trim_end_matches('&')
            .to_string()
    };

    if let Some(at) = find_ci(prompt, "list the bots you manage") {
        let rest = &prompt[at + "list the bots you manage".len()..];
        if let Some(bot_at) = find_ci(rest, " with bot ") {
            let id_rest = &rest[bot_at + " with bot ".len()..];
            let bot_id: String = id_rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            if !bot_id.is_empty() {
                return Some(tool_call("list_fleet", json!({ "bot_id": bot_id })));
            }
        }
        return Some(tool_call("list_fleet", json!({})));
    }
    if let Some(at) = find_ci(prompt, "create a group named ") {
        let rest = &prompt[at + "create a group named ".len()..];
        let with_at = find_ci(rest, " with ")?;
        let group = clean(&rest[..with_at]);
        let names_text = clean(&till_line(&rest[with_at + " with ".len()..]));
        // TS splits on commas or " and ", keeping whole phrases as names.
        let names: Vec<String> = names_text
            .split(',')
            .flat_map(|part| part.split(" and ").map(|piece| piece.trim().to_string()))
            .filter(|part| !part.is_empty())
            .collect();
        return Some(tool_call(
            "create_group",
            json!({ "name": group, "bot_names": names }),
        ));
    }
    for (verb, key) in [("add", "add_bot_ids"), ("remove", "remove_bot_ids")] {
        let marker = format!("{verb} bot");
        if let Some(at) = find_ci(prompt, &marker) {
            let rest = &prompt[at + marker.len()..];
            let ids_text: String = rest
                .chars()
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '_' || *c == '-' || *c == ',' || c.is_whitespace()
                })
                .collect();
            let ids: Vec<&str> = ids_text
                .split(|c: char| c == ',' || c.is_whitespace())
                .filter(|part| !part.is_empty())
                .collect();
            for named in [" to the group named ", " from the group named "] {
                if let Some(named_at) = find_ci(rest, named) {
                    let group = clean(&till_line(&rest[named_at + named.len()..]));
                    let mut args = serde_json::Map::new();
                    args.insert("group_name".to_string(), json!(group));
                    args.insert(key.to_string(), json!(ids));
                    return Some(tool_call("update_group", Value::Object(args)));
                }
            }
        }
    }
    if let Some(at) = find_ci(prompt, "rename the group named ") {
        let rest = &prompt[at + "rename the group named ".len()..];
        let to_at = find_ci(rest, " to ")?;
        let group = clean(&rest[..to_at]);
        let name = clean(&till_line(&rest[to_at + " to ".len()..]));
        return Some(tool_call(
            "update_group",
            json!({ "group_name": group, "name": name }),
        ));
    }
    if let Some(at) = find_ci(prompt, "move the ") {
        let rest = &prompt[at + "move the ".len()..];
        for kind in ["bot", "group"] {
            let marker = format!("{kind} named ");
            if let Some(kind_at) = find_ci(rest, &marker) {
                let after = &rest[kind_at + marker.len()..];
                let section_at = find_ci(after, " to section ")?;
                let name = clean(&after[..section_at]);
                let section = clean(&till_line(&after[section_at + " to section ".len()..]));
                let mut args = serde_json::Map::new();
                args.insert(target_key(kind).to_string(), json!(name));
                args.insert("section".to_string(), json!(section));
                return Some(tool_call("organize_bot", Value::Object(args)));
            }
        }
    }
    if let Some(at) = find_ci(prompt, "clear the section of the ") {
        let rest = &prompt[at + "clear the section of the ".len()..];
        for kind in ["bot", "group"] {
            let marker = format!("{kind} named ");
            if let Some(kind_at) = find_ci(rest, &marker) {
                let name = clean(&till_line(&rest[kind_at + marker.len()..]));
                let mut args = serde_json::Map::new();
                args.insert(target_key(kind).to_string(), json!(name));
                args.insert("clear_section".to_string(), json!(true));
                return Some(tool_call("organize_bot", Value::Object(args)));
            }
        }
    }
    if let Some(at) = find_ci(prompt, "set the model of bot ") {
        let rest = &prompt[at + "set the model of bot ".len()..];
        let bot_id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let after = &rest[bot_id.len()..];
        let to_at = find_ci(after, " to ")?;
        let target = after[to_at + " to ".len()..].trim();
        let slash = target.find('/')?;
        let provider = target[..slash].trim().to_string();
        let model = clean(&target[slash + 1..]);
        return Some(tool_call(
            "set_child_bot_model",
            json!({ "bot_id": bot_id, "provider": provider, "model": model }),
        ));
    }
    if let Some(at) = find_ci(prompt, "reset the model of bot ") {
        let rest = &prompt[at + "reset the model of bot ".len()..];
        let bot_id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        return Some(tool_call(
            "set_child_bot_model",
            json!({ "bot_id": bot_id, "clear": true }),
        ));
    }
    if let Some(at) = find_ci(prompt, "schedule bot ") {
        let rest = &prompt[at + "schedule bot ".len()..];
        let bot_id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        let after = &rest[bot_id.len()..];
        if let Some(routine_at) = find_ci(after, " routine ") {
            let after_routine = &after[routine_at + " routine ".len()..];
            if let Some(every_at) = find_ci(after_routine, " every ") {
                let name = clean(&after_routine[..every_at]);
                let tail = &after_routine[every_at + " every ".len()..];
                let count: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                let unit_at = find_ci(tail, " saying ");
                if let Some(unit_at) = unit_at {
                    let unit = tail[count.len()..unit_at]
                        .trim()
                        .trim_end_matches(['.', '!', '?'])
                        .to_lowercase();
                    let saying = clean(&tail[unit_at + " saying ".len()..]);
                    return Some(tool_call(
                        "create_child_routine",
                        json!({
                            "bot_id": bot_id,
                            "name": name,
                            "every": count.parse::<u64>().unwrap_or(0),
                            "unit": unit,
                            "prompt": saying,
                            "inChat": false,
                        }),
                    ));
                }
            }
        }
    }
    if let Some(at) = find_ci(prompt, "pin the ") {
        return fleet_pin(prompt, at, false, target_key);
    }
    if let Some(at) = find_ci(prompt, "unpin the ") {
        return fleet_pin(prompt, at, true, target_key);
    }
    None
}

fn fleet_pin(
    prompt: &str,
    at: usize,
    pinned_off: bool,
    target_key: impl Fn(&str) -> &'static str,
) -> Option<ScriptedToolCall> {
    let marker = if pinned_off { "unpin the " } else { "pin the " };
    let rest = &prompt[at + marker.len()..];
    for kind in ["bot", "group"] {
        let named = format!("{kind} named ");
        if let Some(kind_at) = find_ci(rest, &named) {
            let name = clean(
                rest[kind_at + named.len()..]
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split('<')
                    .next()
                    .unwrap_or(""),
            );
            let mut args = serde_json::Map::new();
            args.insert(target_key(kind).to_string(), json!(name));
            args.insert("pinned".to_string(), json!(!pinned_off));
            return Some(tool_call("organize_bot", Value::Object(args)));
        }
    }
    None
}

/// Remaining `inferScript` branches after the pearl/message/fleet set, in TS order.
fn infer_script_rest(prompt: &str, words: &str, lower: &str) -> Vec<ScriptedTurn> {
    if lower_contains(lower, "launch a cloud agent")
        || lower_contains(lower, "start a cloud agent")
        || lower_contains(lower, "cloud coding agent")
    {
        return complete_tool_turn(
            "launching a cloud agent for that.",
            tool_call(
                "cloud_agent_launch",
                json!({
                    "prompt": "Add a README with setup instructions",
                    "repository": "https://github.com/example/demo",
                    "openPr": true,
                }),
            ),
        );
    }
    if lower_contains(lower, "show a login card") {
        return vec![tool_turn(
            "i need that sign-in in a protected card.",
            vec![tool_call(
                "request_secret",
                json!({
                    "label": "Example sign-in",
                    "purpose": "password",
                    "credential": {
                        "name": "example_login",
                        "origin": "https://login.example.test",
                        "auth": { "type": "login" },
                    },
                }),
            )],
            false,
        )];
    }
    if lower_contains(lower, "command variable secret card") {
        return vec![tool_turn(
            "i need that key in a protected field.",
            vec![tool_call(
                "request_secret",
                json!({
                    "label": "Deploy key",
                    "purpose": "api_key",
                    "credential": { "name": "deploy-key", "auth": { "type": "command" } },
                }),
            )],
            false,
        )];
    }
    if lower_contains(lower, "masked secret card")
        || lower_contains(lower, "show a secret card")
        || lower_contains(lower, "request a masked api key")
    {
        return vec![tool_turn(
            "i need that value in a protected field.",
            vec![tool_call(
                "request_secret",
                json!({
                    "label": "API key",
                    "purpose": "api_key",
                    "credential": {
                        "name": "example_api",
                        "origin": "https://api.example.test",
                        "auth": { "type": "bearer" },
                    },
                }),
            )],
            false,
        )];
    }
    if lower_contains(lower, "fetch approval card") {
        return vec![tool_turn(
            "i will read that page.",
            vec![tool_call(
                "web_fetch",
                json!({ "url": "https://docs.example.test/page?q=fixture" }),
            )],
            false,
        )];
    }
    // A wallet purchase: the wallet owner approves it in the wallet, so no card asks here.
    if lower_contains(lower, "buy from the fixture shop") {
        return vec![tool_turn(
            "i will ask your wallet for that purchase.",
            vec![tool_call(
                "request_purchase",
                json!({
                    "merchantName": "Fixture Shop",
                    "merchantUrl": "https://shop.example.test/checkout",
                    "amount": 2340,
                    "currency": "usd",
                    "reason": "The owner asked to buy the groceries already in the cart at this shop, and the checkout page shows this total.",
                }),
            )],
            false,
        )];
    }
    // The site is not in the message, so the owner did not name it and the call asks.
    if let Some(at) = lower.find("paid request card") {
        let after = &lower[at + "paid request card".len()..];
        let host = after
            .strip_prefix(" on ")
            .map(|rest| {
                rest.chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect::<String>()
            })
            .filter(|host| !host.is_empty())
            .unwrap_or_else(|| "example".to_string());
        let url = format!("https://api.{host}.test/quote");
        return vec![tool_turn(
            "i will call that paid api.",
            vec![tool_call(
                "paid_request",
                json!({
                    "url": url,
                    "method": "GET",
                    "reason": "The owner asked for a live price quote from this paid API, which answers only after a small per-request payment.",
                }),
            )],
            false,
        )];
    }
    if lower_contains(lower, "mcp approval card") {
        return vec![tool_turn(
            "i will register that server for your approval.",
            vec![tool_call(
                "add_mcp_server",
                json!({
                    "name": "Fixture MCP",
                    "transport": "stdio",
                    "command": "echo",
                    "assignToSelf": true,
                }),
            )],
            false,
        )];
    }
    if lower_contains(lower, "quote markdown fixture") {
        let marker = prompt
            .split_whitespace()
            .zip(prompt.split_whitespace().skip(1))
            .find(|(a, _)| a.eq_ignore_ascii_case("fixture"))
            .map(|(_, marker)| marker.to_string())
            .unwrap_or_else(|| "md-fixture".to_string());
        let body = format!(
            "{marker}\n1. list-a\n2. list-b\n\n| k | v |\n| --- | --- |\n| cell-a | cell-b |\n| cell-c | cell-d |\n\n```\ncode-a\n---\ncode-b\n```"
        );
        return vec![assistant_turn(body, true)];
    }
    if lower_contains(lower, "send the draft on the card") {
        // Background resumes retain the task and append the answered question.
        if prompt.contains("\nAnswer:") {
            return vec![assistant_turn("thanks. sent.", true)];
        }
        return vec![ScriptedTurn {
            assistant: Some("the draft is on the card. pick one to continue.".to_string()),
            ask: Some(ScriptedAsk {
                text: "Send this email to Ana?".to_string(),
                detail: Some("To: ana@example.test\nSubject: Demo\n\nThe draft body.".to_string()),
                actions: Some(vec![
                    ScriptedAskAction {
                        id: "choice-1".to_string(),
                        label: "Send it".to_string(),
                    },
                    ScriptedAskAction {
                        id: "choice-2".to_string(),
                        label: "Show me first".to_string(),
                    },
                ]),
            }),
            ..ScriptedTurn::default()
        }];
    }
    let has_choices = lower_contains(lower, "tappable choices")
        || lower_contains(lower, "choice buttons")
        || lower_contains(lower, "pick from these cities");
    if has_choices
        || lower_contains(lower, "ask me")
        || lower_contains(lower, "which city")
        || lower_contains(lower, "need a decision")
    {
        // Background resumes retain the task and append the answered question.
        if prompt.contains("\nAnswer:") {
            return vec![assistant_turn("thanks. done.", true)];
        }
        let ask = if has_choices {
            ScriptedAsk {
                text: "Which city should I use?".to_string(),
                detail: None,
                actions: Some(
                    ["Berlin", "Seoul", "Toronto", "Lisbon"]
                        .iter()
                        .enumerate()
                        .map(|(index, city)| ScriptedAskAction {
                            id: format!("choice-{}", index + 1),
                            label: (*city).to_string(),
                        })
                        .collect(),
                ),
            }
        } else {
            ScriptedAsk {
                text: "Which city should I use?".to_string(),
                detail: Some("Reply with one city name.".to_string()),
                actions: None,
            }
        };
        return vec![ScriptedTurn {
            assistant: Some(if has_choices {
                "pick one to continue.".to_string()
            } else {
                "i need a decision before i continue.".to_string()
            }),
            ask: Some(ask),
            ..ScriptedTurn::default()
        }];
    }
    infer_script_tail(prompt, words, lower)
}

/// Final `inferScript` branches, in TS order, ending at the default script.
fn infer_script_tail(prompt: &str, _words: &str, lower: &str) -> Vec<ScriptedTurn> {
    if lower_contains(lower, "take over")
        || lower_contains(lower, "sign in")
        || lower_contains(lower, "login")
    {
        return vec![
            assistant_turn(
                "i need you on the screen for a one-time sign-in. handing you the computer.",
                false,
            ),
            ScriptedTurn {
                takeover: Some(ScriptedTakeover {
                    reason: "Sign in to continue. Protected input stays off the thread."
                        .to_string(),
                }),
                ..ScriptedTurn::default()
            },
        ];
    }
    if lower_contains(lower, "observe your screen")
        || lower_contains(lower, "look at your screen")
        || lower_contains(lower, "use your screen")
    {
        let typed = typed_token(prompt).unwrap_or_else(|| "ready".to_string());
        return complete_tool_turn(
            "using my screen now.",
            // TS emits both calls in one turn; complete_tool_turn takes one,
            // so build the two-call turn directly.
            tool_call("computer_observe", json!({})),
        )
        .into_iter()
        .map(|mut turn| {
            turn.tool_calls.push(tool_call(
                "computer_act",
                json!({
                    "actions": [{ "kind": "type", "text": typed }],
                    "observe": true,
                }),
            ));
            turn
        })
        .collect();
    }
    if lower_contains(lower, "delete the bot named")
        || lower_contains(lower, "delete the child bot")
        || lower_contains(lower, "delete child")
    {
        let name = named_bot(prompt).unwrap_or_else(|| "Scout".to_string());
        return complete_tool_turn(
            "archiving that bot.",
            tool_call("archive_bot", json!({ "confirm_name": name })),
        );
    }
    if let Some(instructions) = own_instructions(prompt) {
        return complete_tool_turn(
            "updating my instructions.",
            tool_call("update_bot", json!({ "instructions": instructions })),
        );
    }
    if lower_contains(lower, "create a space")
        || lower_contains(lower, "create space")
        || lower_contains(lower, "new space named")
        || lower_contains(lower, "new private space")
    {
        let name = named_space(prompt).unwrap_or_else(|| "New space".to_string());
        return complete_tool_turn(
            "i can create that separate space after you confirm the boundary.",
            tool_call("create_space", json!({ "name": name })),
        );
    }
    if lower_contains(lower, "spawn a bot")
        || lower_contains(lower, "spawn a child")
        || lower_contains(lower, "create a bot named")
        || lower_contains(lower, "create a child bot")
    {
        let name = named_bot(prompt).unwrap_or_else(|| "Helper".to_string());
        return complete_tool_turn(
            "creating a bot for that.",
            tool_call(
                "spawn_bot",
                json!({
                    "name": name,
                    "title": format!("{name} specialist"),
                    "instructions": format!("You are {name}."),
                    "prompt": "Start on the assigned work.",
                }),
            ),
        );
    }
    if lower_contains(lower, "silence finish notifications")
        || lower_contains(lower, "turn off finish notifications")
    {
        return complete_tool_turn(
            "silencing finish notifications.",
            tool_call("update_bot", json!({ "notifyOnFinish": false })),
        );
    }
    if lower_contains(lower, "resume finish notifications")
        || lower_contains(lower, "turn on finish notifications")
    {
        return complete_tool_turn(
            "enabling finish notifications.",
            tool_call("update_bot", json!({ "notifyOnFinish": true })),
        );
    }
    // A peer's own reply can say it works in the background, and a question
    // only asks about it; only a person's request starts one.
    if lower_contains(lower, "in the background")
        && !lower.trim_end().ends_with('?')
        && peer_message(prompt).is_none()
    {
        let task = clean_background_task(prompt);
        return complete_tool_turn(
            "a background helper is on it; ask me anything meanwhile.",
            tool_call("run_subagent", json!({ "name": "helper", "task": task })),
        );
    }
    if lower_contains(lower, "subagent") || lower_contains(lower, "delegate to a helper") {
        return complete_tool_turn(
            "spinning up a helper for that.",
            tool_call("run_subagent", json!({ "name": "helper", "task": prompt })),
        );
    }
    if lower_contains(lower, "hand this to")
        || lower_contains(lower, "hand off to")
        || lower_contains(lower, "handoff to")
        || (lower_contains(lower, "@writer") && lower_contains(lower, "draft"))
    {
        let target = handoff_target(prompt).unwrap_or_else(|| "Writer".to_string());
        return complete_tool_turn(
            "handing this off in the group thread.",
            tool_call(
                "handoff_to_bot",
                json!({ "confirm_name": target, "message": prompt }),
            ),
        );
    }
    if lower.starts_with("run taught skill:") || lower_contains(lower, "this is a safe test") {
        return vec![assistant_turn(
            "Running the taught skill using its saved playbook. I will follow the demonstrated steps and report the result.",
            true,
        )];
    }
    // An inbound routine run opens with "Run routine"; its payload picks the branch.
    let trimmed_lower = lower.trim_start();
    if trimmed_lower.starts_with("run ") && !trimmed_lower.starts_with("run routine \"") {
        return vec![assistant_turn(
            "Using the saved taught skill playbook for that request and following its steps.",
            true,
        )];
    }
    if lower_contains(lower, "connector")
        || lower_contains(lower, "crm")
        || lower_contains(lower, "destination")
    {
        return complete_tool_turn(
            "writing the record through the connected destination.",
            tool_call(
                "destination.write",
                json!({
                    "collection": "notes",
                    "title": "Rakazo result",
                    "body": prompt,
                }),
            ),
        );
    }
    if lower_contains(lower, "attach")
        && (lower_contains(lower, "thread") || lower_contains(lower, "into the thread"))
    {
        let said = said_text(prompt).unwrap_or_else(|| prompt.to_string());
        let content = format!("{}\n", said.trim_end_matches('.'));
        let file_path = path_after(prompt).unwrap_or_else(|| "notes/result.txt".to_string());
        return vec![
            assistant_turn(
                "writing that into my home and attaching it to the thread.",
                false,
            ),
            ScriptedTurn {
                tool_calls: vec![tool_call(
                    "write_file",
                    json!({ "path": file_path, "content": content }),
                )],
                ..ScriptedTurn::default()
            },
            ScriptedTurn {
                tool_calls: vec![tool_call("attach_file", json!({ "path": file_path }))],
                complete: true,
                ..ScriptedTurn::default()
            },
        ];
    }
    if lower_contains(lower, "save shared memory")
        || lower_contains(lower, "update shared memory")
        || lower_contains(lower, "write shared memory")
    {
        return shared_memory_script(prompt);
    }
    if lower_contains(lower, "write")
        && (lower_contains(lower, "file")
            || lower_contains(lower, "home")
            || lower_contains(lower, "note"))
    {
        let said = said_text(prompt).unwrap_or_else(|| prompt.to_string());
        let content = format!("{}\n", said.trim_end_matches('.'));
        let file_path = named_path(prompt).unwrap_or_else(|| "notes/result.txt".to_string());
        return vec![
            ScriptedTurn {
                tool_calls: vec![tool_call(
                    "write_file",
                    json!({ "path": file_path, "content": content }),
                )],
                ..ScriptedTurn::default()
            },
            assistant_turn("writing that into my home now.", true),
        ];
    }
    if lower_contains(lower, "remember") {
        return vec![ScriptedTurn {
            assistant: Some("noted — i will keep that in memory.".to_string()),
            memory: vec![ScriptedMemory {
                scope: ScriptedMemoryScope::Bot,
                path: "MEMORY.md".to_string(),
                content: format!("# Memory\n\n- {prompt}\n"),
            }],
            complete: true,
            ..ScriptedTurn::default()
        }];
    }
    vec![
        assistant_turn(
            format!(
                "on it. i will work this in the background and come back with a result.\n\n{}",
                summarize(&peer_words(prompt))
            ),
            false,
        ),
        ScriptedTurn {
            files: vec![ScriptedFile {
                path: "notes/last-task.md".to_string(),
                content: format!("# Task\n\n{prompt}\n"),
            }],
            complete: true,
            ..ScriptedTurn::default()
        },
    ]
}

/// `type <token>` after the word "type" (TS `/type\s+([A-Za-z0-9._-]+)/i`).
fn typed_token(prompt: &str) -> Option<String> {
    let at = find_ci(prompt, "type")?;
    let rest = prompt[at + "type".len()..].trim_start();
    let token: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '-')
        .collect();
    if token.is_empty() { None } else { Some(token) }
}

fn own_instructions(prompt: &str) -> Option<String> {
    // `update your instructions to: <text>` up to newline, `<`, or `&`.
    let at =
        find_ci(prompt, "update your instructions to:")? + "update your instructions to:".len();
    let rest = &prompt[at..];
    let line = rest.lines().next().unwrap_or("");
    let cut = line
        .find(['<', '&'])
        .map(|end| &line[..end])
        .unwrap_or(line);
    Some(cut.trim().to_string())
}

fn clean_background_task(prompt: &str) -> String {
    // TS: prompt.replace(/\s*in the background/i, "") — first occurrence only.
    match find_ci(prompt, "in the background") {
        Some(at) => {
            let mut task = prompt[..at].to_string();
            task.push_str(&prompt[at + "in the background".len()..]);
            task.trim().to_string()
        }
        None => prompt.trim().to_string(),
    }
}

/// TS `inferHandoffTargetName`: the first `@Name` mention, else none.
fn handoff_target(prompt: &str) -> Option<String> {
    let at = prompt.find('@')?;
    let rest = &prompt[at + 1..];
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if name.is_empty() { None } else { Some(name) }
}

/// Text after `say`/`says`, trailing dots stripped (TS attach/write branches).
fn said_text(prompt: &str) -> Option<String> {
    for marker in ["says ", "say "] {
        if let Some(at) = find_ci(prompt, marker) {
            let rest = &prompt[at + marker.len()..];
            return Some(rest.trim_end_matches('.').to_string());
        }
    }
    None
}

/// Path after `called|named|path|file` (attach branch).
fn path_after(prompt: &str) -> Option<String> {
    for marker in ["called ", "named ", "path ", "file "] {
        if let Some(at) = find_ci(prompt, marker) {
            let rest = &prompt[at + marker.len()..];
            let token: String = rest
                .chars()
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '/' || *c == '-'
                })
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

/// Path after `called|named` (write branch).
fn named_path(prompt: &str) -> Option<String> {
    for marker in ["called ", "named "] {
        if let Some(at) = find_ci(prompt, marker) {
            let rest = &prompt[at + marker.len()..];
            let token: String = rest
                .chars()
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '/' || *c == '-'
                })
                .collect();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    None
}

fn shared_memory_script(prompt: &str) -> Vec<ScriptedTurn> {
    let content_marker = find_ci(prompt, "with: ")
        .or_else(|| find_ci(prompt, "content: "))
        .or_else(|| find_ci(prompt, "with "));
    let (content, header) = match content_marker {
        Some(at) => {
            let marker_len = if prompt[at..].to_lowercase().starts_with("with: ") {
                "with: ".len()
            } else if prompt[at..].to_lowercase().starts_with("content: ") {
                "content: ".len()
            } else {
                "with ".len()
            };
            (
                Some(prompt[at + marker_len..].trim().to_string()),
                &prompt[..at],
            )
        }
        None => (None, prompt),
    };
    let named = named_path(header).or_else(|| {
        find_ci(header, "shared memory ").map(|at| {
            let rest = &header[at + "shared memory ".len()..];
            rest.chars()
                .take_while(|c| {
                    c.is_alphanumeric() || *c == '.' || *c == '_' || *c == '/' || *c == '-'
                })
                .collect::<String>()
        })
    });
    let path = named.filter(|name| !name.eq_ignore_ascii_case("with"));
    match content {
        None => vec![assistant_turn(
            "say what to save, for example: save shared memory MEMORY.md with: the new facts.",
            true,
        )],
        Some(content) => {
            let mut args = serde_json::Map::new();
            args.insert("shared".to_string(), json!(true));
            if let Some(path) = path {
                args.insert("path".to_string(), json!(path));
            }
            args.insert(
                "operations".to_string(),
                json!([{ "action": "add", "content": content }]),
            );
            vec![tool_turn(
                "saving that to shared memory.",
                vec![tool_call("remember", Value::Object(args))],
                true,
            )]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;
    use std::sync::Arc;

    fn request(run_id: &str, prompt: &str) -> AgentRunRequest {
        AgentRunRequest {
            run_id: run_id.to_string(),
            prompt: prompt.to_string(),
            bot_id: "bot-1".to_string(),
            thread_id: "thread-1".to_string(),
            ..AgentRunRequest::default()
        }
    }

    async fn collect(
        runtime: &ScriptedAgentRuntime,
        request: AgentRunRequest,
    ) -> Vec<Result<AgentRuntimeEvent, AgentRuntimeError>> {
        runtime.run(request, None).collect().await
    }

    #[tokio::test]
    async fn scripted_run_emits_expected_event_sequence() {
        let runtime = ScriptedAgentRuntime::new();
        let mut req = request("run-1", "anything");
        req.script = Some(vec![ScriptedTurn {
            assistant: Some("working on it".to_string()),
            tool_calls: vec![
                tool_call("shell", json!({ "command": "ls" })),
                tool_call("shell", json!({ "command": "pwd" })),
            ],
            complete: true,
            ..ScriptedTurn::default()
        }]);
        let events = collect(&runtime, req).await;
        assert_eq!(
            events,
            vec![
                Ok(AgentRuntimeEvent::Progress {
                    text: "working…".to_string(),
                    activity: true,
                }),
                Ok(AgentRuntimeEvent::text("working on it")),
                Ok(AgentRuntimeEvent::Tool {
                    name: "shell".to_string(),
                    args: json!({ "command": "ls" }),
                    execution_id: "run-1:shell:0".to_string(),
                    via_use_tool: None,
                    response: None,
                }),
                Ok(AgentRuntimeEvent::Tool {
                    name: "shell".to_string(),
                    args: json!({ "command": "pwd" }),
                    execution_id: "run-1:shell:1".to_string(),
                    via_use_tool: None,
                    response: None,
                }),
                Ok(scripted_usage()),
                Ok(AgentRuntimeEvent::done(Some("working on it".to_string()))),
            ]
        );
        assert_eq!(runtime.running_count(), 0);
    }

    #[tokio::test]
    async fn ask_turn_stops_the_run() {
        let runtime = ScriptedAgentRuntime::new();
        let mut req = request("run-2", "ask me");
        req.script = Some(vec![
            ScriptedTurn {
                assistant: Some("pick one".to_string()),
                ask: Some(ScriptedAsk {
                    text: "Which city?".to_string(),
                    detail: None,
                    actions: None,
                }),
                ..ScriptedTurn::default()
            },
            assistant_turn("never reached", true),
        ]);
        let events = collect(&runtime, req).await;
        assert_eq!(events.len(), 3);
        assert!(matches!(
            events.last(),
            Some(Ok(AgentRuntimeEvent::Ask { .. }))
        ));
    }

    #[tokio::test]
    async fn pre_aborted_signal_yields_stopped_done() {
        let runtime = ScriptedAgentRuntime::new();
        let signal = AbortSignal::new();
        signal.abort();
        let mut req = request("run-3", "hello");
        req.script = Some(vec![assistant_turn("hi", true)]);
        let events = runtime
            .run(req, Some(PartialAdapterContext::from(signal)))
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            events,
            vec![Ok(AgentRuntimeEvent::done(Some("stopped".to_string())))]
        );
    }

    #[tokio::test]
    async fn failing_prompt_yields_one_error_item() {
        let runtime = ScriptedAgentRuntime::new();
        let events = collect(&runtime, request("run-4", "please fail this run")).await;
        assert_eq!(
            events,
            vec![Err(AgentRuntimeError::Failed(
                "Scripted run failure".to_string()
            ))]
        );
    }

    #[tokio::test]
    async fn steering_continuation_uses_claimed_text_as_prompt() {
        let runtime = ScriptedAgentRuntime::new();
        let mut req = request("run-5", STEERING_CONTINUATION_PROMPT);
        req.claim_steering = Some(Arc::new(|_seen| {
            Box::pin(async {
                vec![AgentSteeringMessage {
                    id: "s1".to_string(),
                    message_id: "m1".to_string(),
                    text: "can you check my gmail inbox?".to_string(),
                    origin: Some(crate::agent_runtime::SteeringOrigin::User),
                    history_text: None,
                    images: None,
                    image_file_fallback: None,
                }]
            })
        }));
        let events = collect(&runtime, req).await;
        // Gmail branch: progress, text, connect_app tool, usage, done.
        assert!(matches!(
            events.get(2),
            Some(Ok(AgentRuntimeEvent::Tool { name, .. })) if name == "connect_app"
        ));
    }

    #[test]
    fn infer_gmail_branch() {
        let script = infer_script("can you check my gmail inbox?", None);
        assert_eq!(script.len(), 1);
        assert!(script[0].complete);
        assert_eq!(script[0].tool_calls[0].name, "connect_app");
        assert_eq!(script[0].tool_calls[0].args, json!({ "app": "gmail" }));
    }

    #[test]
    fn infer_save_page_requires_json_object() {
        let script = infer_script("call save_page with {\"help\":true}", None);
        assert_eq!(script[0].tool_calls[0].name, "save_page");
        assert_eq!(script[0].tool_calls[0].args, json!({ "help": true }));
        let plain = infer_script("call save_page with {", None);
        assert!(
            plain[0].tool_calls.is_empty(),
            "malformed JSON must not become a save_page call"
        );
    }

    #[test]
    fn infer_ask_then_resume_completes() {
        let initial = infer_script("show tappable choices", None);
        let ask = initial[0].ask.as_ref().expect("ask turn");
        assert_eq!(ask.text, "Which city should I use?");
        assert_eq!(ask.actions.as_ref().unwrap().len(), 4);
        assert!(!initial.iter().any(|turn| turn.complete));

        let resumed = infer_script("show tappable choices\n\nAnswer: Berlin", None);
        assert_eq!(resumed.len(), 1);
        assert!(resumed[0].complete);
        assert!(resumed[0].ask.is_none());
    }

    #[test]
    fn infer_message_bot_keeps_payload_verbatim() {
        let script = infer_script(
            "message the bot named Researcher saying please sign in",
            None,
        );
        assert_eq!(script[0].tool_calls[0].name, "message_bot");
        assert_eq!(
            script[0].tool_calls[0].args["message"],
            json!("please sign in")
        );
        assert_eq!(
            script[0].tool_calls[0].args["confirm_name"],
            json!("Researcher")
        );
    }

    #[test]
    fn infer_takeover_and_checkpoint_branches() {
        let takeover = infer_script("please sign in to the site", None);
        assert!(takeover[1].takeover.is_some());

        let skipped = infer_script("continue", Some("takeover-skipped"));
        assert!(skipped[0].complete);
        assert!(
            skipped[0]
                .assistant
                .as_deref()
                .unwrap()
                .contains("login was skipped")
        );
    }

    #[test]
    fn infer_helper_outcome_relays_status() {
        let prompt = "<helper_result from=\"venues\" status=\"completed\">\nthe venue asks you to sign in\n</helper_result>";
        let script = infer_script(prompt, None);
        assert_eq!(
            script[0].assistant.as_deref(),
            Some("your helper finished: the venue asks you to sign in")
        );
    }

    #[test]
    fn scripted_failure_texts_match_ts() {
        assert_eq!(
            scripted_failure("fail this run, overloaded"),
            "529: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}"
        );
        assert!(
            scripted_failure("fail this run with a fixed context")
                .contains("context window is too small")
        );
    }

    #[test]
    fn describe_matches_ts() {
        let described = ScriptedAgentRuntime::new().describe();
        assert_eq!(described.id, "scripted");
        assert!(described.capabilities.scripted);
        assert!(described.capabilities.streaming);
        assert!(!described.capabilities.compaction);
    }

    /// B6 (qa-comparison): a person's subagent/background request spawns
    /// a helper (TS scripted-runtime `run_subagent` branches); the task
    /// for a background request drops the cue phrase.
    #[test]
    fn infer_subagent_branches_match_ts() {
        let delegated = infer_script("delegate to a helper to research venues", None);
        assert_eq!(delegated[0].tool_calls[0].name, "run_subagent");
        assert_eq!(
            delegated[0].tool_calls[0].args,
            json!({ "name": "helper", "task": "delegate to a helper to research venues" })
        );
        assert!(delegated[0].complete);

        let background = infer_script("look into venues in the background", None);
        assert_eq!(background[0].tool_calls[0].name, "run_subagent");
        assert_eq!(
            background[0].tool_calls[0].args,
            json!({ "name": "helper", "task": "look into venues" })
        );
    }

    /// B6: a peer saying it works in the background, or a question about
    /// the background, must not spawn a subagent (TS guard in the
    /// `in the background` branch of infer_script_tail).
    #[test]
    fn infer_background_mentions_do_not_spawn_subagent() {
        let question = infer_script("is it running in the background?", None);
        assert!(
            question
                .iter()
                .flat_map(|turn| &turn.tool_calls)
                .all(|call| call.name != "run_subagent"),
            "a question must not spawn: {question:?}"
        );
        let peer =
            "[bot] <bot_message from=\"Writer\">\nI am working in the background\n</bot_message>";
        let peer_script = infer_script(peer, None);
        assert!(
            peer_script
                .iter()
                .flat_map(|turn| &turn.tool_calls)
                .all(|call| call.name != "run_subagent"),
            "a peer's own words must not spawn: {peer_script:?}"
        );
    }

    /// B6: the group handoff branch names the first `@Name` target
    /// (TS `handoff_to_bot` with `confirm_name`).
    #[test]
    fn infer_group_handoff_names_target() {
        let script = infer_script("hand this to @Writer please", None);
        assert_eq!(script[0].tool_calls[0].name, "handoff_to_bot");
        assert_eq!(
            script[0].tool_calls[0].args,
            json!({ "confirm_name": "Writer", "message": "hand this to @Writer please" })
        );
        assert!(script[0].complete);
    }

    /// B6: driving the runtime end to end emits the `run_subagent` tool
    /// event with a per-run execution id (the spawn seam the executor
    /// consumes; launching the subagent run itself is not wired).
    #[tokio::test]
    async fn subagent_request_emits_run_subagent_tool_event() {
        let runtime = ScriptedAgentRuntime::new();
        let events = collect(
            &runtime,
            request("run-sub-1", "delegate to a helper to research venues"),
        )
        .await;
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ok(AgentRuntimeEvent::Tool { name, args, execution_id, .. }) if name == "run_subagent"
                    && args["task"] == "delegate to a helper to research venues"
                    && execution_id == "run-sub-1:run_subagent:0")),
            "{events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(Ok(AgentRuntimeEvent::Done { .. }))
        ));
    }
}
