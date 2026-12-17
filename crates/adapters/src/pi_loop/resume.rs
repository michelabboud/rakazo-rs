//! Resume decisions and checkpoint capture building:
//! TS `packages/adapters/src/runtime/pi/pi-runtime-checkpoint.ts`
//! (T10-6..T10-10, T10-13, T10-14) as pure functions over
//! raw pi wire messages. The loop wiring that applies
//! them lives in `pi_runtime.rs`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::checkpoint::{
    TurnCheckpoint, serialize_turn_checkpoint, unresolved_turn_checkpoint_calls,
};

/// The wrapper tool that names its inner tool.
pub const USE_TOOL: &str = "use_tool";

const ANSWERED_ON_RESUME: [&str; 2] = ["ask_user", "request_takeover"];

fn target_name_at_depth(value: &Value, depth: usize) -> Option<String> {
    match value {
        Value::String(text) => {
            if depth >= 2 {
                return None;
            }
            let parsed: Value = serde_json::from_str(text).ok()?;
            target_name_at_depth(&parsed, depth + 1)
        }
        Value::Object(_) => match value.get("name").and_then(Value::as_str) {
            Some(name) if !name.is_empty() => Some(name.to_owned()),
            _ => None,
        },
        _ => None,
    }
}

/// The tool `use_tool` names, from object arguments or
/// from one or two layers of JSON text.
fn use_tool_target_name(value: &Value) -> Option<String> {
    target_name_at_depth(value, 0)
}

fn interaction_name(call_name: &str, arguments: Option<&Value>) -> String {
    if call_name != USE_TOOL {
        return call_name.to_owned();
    }
    arguments
        .and_then(use_tool_target_name)
        .unwrap_or_else(|| call_name.to_owned())
}

/// A question or takeover is already answered when its
/// run resumes; a `use_tool` call counts only when it
/// names that tool (T10-14).
pub fn is_answered_on_resume_call(call_name: &str, arguments: Option<&Value>) -> bool {
    ANSWERED_ON_RESUME.contains(&interaction_name(call_name, arguments).as_str())
}

fn is_tool_call_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("toolCall")
        && part.get("id").is_some_and(Value::is_string)
        && part.get("name").is_some_and(Value::is_string)
}

/// The last tool call with this id in the transcript.
pub fn tool_call_by_id<'a>(messages: &'a [Value], tool_call_id: &str) -> Option<&'a Value> {
    for message in messages.iter().rev() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for part in content.iter().rev() {
            if is_tool_call_part(part)
                && part.get("id").and_then(Value::as_str) == Some(tool_call_id)
            {
                return Some(part);
            }
        }
    }
    None
}

/// Whether this tool result is the answer already given
/// for a question or takeover (T10-14).
pub fn is_answered_on_resume_result(result: &Value, messages: &[Value]) -> bool {
    if result.get("role").and_then(Value::as_str) != Some("toolResult") {
        return false;
    }
    let Some(tool_name) = result.get("toolName").and_then(Value::as_str) else {
        return false;
    };
    if ANSWERED_ON_RESUME.contains(&tool_name) {
        return true;
    }
    if tool_name != USE_TOOL {
        return false;
    }
    let Some(call_id) = result.get("toolCallId").and_then(Value::as_str) else {
        return false;
    };
    match tool_call_by_id(messages, call_id) {
        Some(call) => is_answered_on_resume_call(
            call.get("name").and_then(Value::as_str).unwrap_or(""),
            call.get("arguments"),
        ),
        None => false,
    }
}

/// Whether a pause, terminating reply, or budget stop
/// already ended this turn (T10-16's batch test).
pub fn is_turn_ending_after_tool_batch(
    pause_pending: bool,
    terminated_reply: Option<&str>,
    tool_call_budget_exceeded: bool,
) -> bool {
    pause_pending || terminated_reply.is_some() || tool_call_budget_exceeded
}

/// Whether a completed tool event is an executed result
/// worth retaining for a parallel checkpoint (T10-8):
/// terminating results and synthetic aborted errors from
/// calls that never ran are not.
pub fn should_record_finished_tool_call(
    result_terminates: bool,
    is_error: bool,
    duration_ms: Option<f64>,
    turn_aborted: bool,
) -> bool {
    !result_terminates && !(is_error && duration_ms.is_none() && turn_aborted)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Parallel resume (T10-13): every unresolved call but
/// the pending one gets the uncertain result as an error
/// tool result, in transcript order, and does not run.
pub fn parallel_uncertain_results(messages: &[Value], pending_tool_call_id: &str) -> Vec<Value> {
    let mut unresolved = unresolved_turn_checkpoint_calls(messages);
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for call in content {
            if call.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let Some(position) = unresolved.iter().position(|open| open == call) else {
                continue;
            };
            unresolved.remove(position);
            let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
            if call_id == pending_tool_call_id {
                continue;
            }
            let name = call.get("name").and_then(Value::as_str).unwrap_or("");
            let uncertain =
                rakazo_core::effect_uncertain::uncertain_effect_result(name, call.get("arguments"));
            out.push(json!({
                "role": "toolResult",
                "toolCallId": call_id,
                "toolName": name,
                "content": [{"type": "text", "text": serde_json::to_string(&uncertain).unwrap_or_default()}],
                "isError": true,
                "timestamp": now_millis(),
            }));
        }
    }
    out
}

/// Inputs for [`build_turn_checkpoint`] (TS
/// `buildTurnCheckpoint`).
pub struct BuildCheckpoint<'a> {
    /// The context sent to the model this attempt and how
    /// many of the state messages it already covers.
    pub sent_context: Option<(Vec<Value>, usize)>,
    pub state_messages: &'a [Value],
    pub restoring_calls: bool,
    /// Tool name to execution mode (`"sequential"` desks
    /// sequential detection).
    pub tool_execution_modes: &'a HashMap<String, String>,
    pub pending_tool_call_id: &'a str,
    pub tool_call_count: u64,
    pub computer_mode: Option<Value>,
    pub backup_model: Option<Value>,
    pub provider: &'a str,
    pub model_id: &'a str,
    pub system_prompt: &'a str,
    pub represented_history_ids: &'a [String],
    pub found_connector_tools: Option<Vec<[String; 2]>>,
}

/// Assemble the checkpoint to save (T10-6, T10-7): sent
/// messages plus what the turn added since, sequential
/// when restoring or when the last response called a
/// sequential tool, and the pending question counted.
pub fn build_turn_checkpoint(input: &BuildCheckpoint<'_>) -> TurnCheckpoint {
    let messages: Vec<Value> = match &input.sent_context {
        Some((context, source_length)) => {
            let mut messages = context.clone();
            let skip = (*source_length).min(input.state_messages.len());
            messages.extend(input.state_messages[skip..].iter().cloned());
            messages
        }
        None => input.state_messages.to_vec(),
    };
    let last_assistant = messages
        .iter()
        .rev()
        .find(|message| message.get("role").and_then(Value::as_str) == Some("assistant"));
    let sequential = input.restoring_calls
        || last_assistant.is_some_and(|assistant| {
            assistant
                .get("content")
                .and_then(Value::as_array)
                .is_some_and(|content| {
                    content.iter().any(|part| {
                        part.get("type").and_then(Value::as_str) == Some("toolCall")
                            && input
                                .tool_execution_modes
                                .get(
                                    part.get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or(""),
                                )
                                .is_some_and(|mode| mode == "sequential")
                    })
                })
        });
    // A turn paused on a question or takeover gets its
    // answer on resume without running the call again, so
    // the count it resumes with already includes that call.
    let answered_on_resume = last_assistant.is_some_and(|assistant| {
        assistant
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|content| {
                content.iter().any(|part| {
                    part.get("type").and_then(Value::as_str) == Some("toolCall")
                        && part.get("id").and_then(Value::as_str)
                            == Some(input.pending_tool_call_id)
                        && is_answered_on_resume_call(
                            part.get("name").and_then(Value::as_str).unwrap_or(""),
                            part.get("arguments"),
                        )
                })
            })
    });
    let tool_call_count = input.tool_call_count + if answered_on_resume { 1 } else { 0 };
    TurnCheckpoint {
        version: 1,
        computer_mode: input.computer_mode.clone(),
        backup_model: input.backup_model.clone(),
        provider: input.provider.to_owned(),
        model: input.model_id.to_owned(),
        system_prompt: input.system_prompt.to_owned(),
        pending_tool_call_id: input.pending_tool_call_id.to_owned(),
        messages,
        history_message_ids: Some(input.represented_history_ids.to_vec()),
        found_connector_tools: input
            .found_connector_tools
            .clone()
            .filter(|tools| !tools.is_empty()),
        own_instructions_baseline: None,
        effect_occurrences: None,
        tool_call_count: (tool_call_count > 0).then_some(tool_call_count),
        reply: None,
        routine_items_enabled: None,
        routine_item_notes: None,
        execution_mode: Some(
            if sequential { "sequential" } else { "parallel" }.to_owned(),
        ),
        extra: serde_json::Map::new(),
    }
}

/// Serialize a captured checkpoint (T10-8): sequential
/// batches already published each result; a parallel
/// capture appends finished sibling results after the
/// saved messages, in transcript order.
pub fn serialize_captured_turn_checkpoint(
    checkpoint: &TurnCheckpoint,
    pending_tool_call_id: &str,
    finished_calls: &HashMap<String, Value>,
) -> String {
    if checkpoint.execution_mode.as_deref() == Some("sequential") {
        return serialize_turn_checkpoint(checkpoint);
    }
    let unresolved = unresolved_turn_checkpoint_calls(&checkpoint.messages);
    let mut siblings: Vec<Value> = Vec::new();
    for message in &checkpoint.messages {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            continue;
        };
        for call in content {
            if call.get("type").and_then(Value::as_str) != Some("toolCall") {
                continue;
            }
            let call_id = call.get("id").and_then(Value::as_str).unwrap_or("");
            if call_id == pending_tool_call_id || !unresolved.iter().any(|open| open == call) {
                continue;
            }
            if let Some(result) = finished_calls.get(call_id) {
                siblings.push(result.clone());
            }
        }
    }
    let mut copy = checkpoint.clone();
    copy.messages.extend(siblings);
    serialize_turn_checkpoint(&copy)
}


/// Wire (OpenAI-shaped loop) messages to pi wire shape
/// for checkpoint capture. System messages are dropped
/// (the system prompt rides its own checkpoint field);
/// tool results regain their tool name from the calls
/// and their error flag from `tool_errors` when known.
pub fn wire_to_pi_messages(
    wire: &[Value],
    tool_errors: &std::collections::HashMap<String, bool>,
) -> Vec<Value> {
    let mut tool_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for message in wire {
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                let name = call
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !id.is_empty() {
                    tool_names.insert(id.to_owned(), name.to_owned());
                }
            }
        }
    }
    let mut out: Vec<Value> = Vec::new();
    for message in wire {
        match message.get("role").and_then(Value::as_str) {
            Some("system") => {}
            Some("user") => out.push(json!({
                "role": "user",
                "content": message.get("content").cloned().unwrap_or(Value::Null),
            })),
            Some("assistant") => {
                let mut parts: Vec<Value> = Vec::new();
                match message.get("content") {
                    Some(Value::String(text)) if !text.is_empty() => {
                        parts.push(json!({"type": "text", "text": text}));
                    }
                    Some(Value::Array(items)) => parts.extend(items.iter().cloned()),
                    _ => {}
                }
                let calls = message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                for call in &calls {
                    let function = call.get("function");
                    let raw_args = function
                        .and_then(|f| f.get("arguments"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    let arguments = match &raw_args {
                        Value::String(text) => serde_json::from_str(text)
                            .unwrap_or_else(|_| Value::String(text.clone())),
                        other => other.clone(),
                    };
                    parts.push(json!({
                        "type": "toolCall",
                        "id": call.get("id").and_then(Value::as_str).unwrap_or(""),
                        "name": function
                            .and_then(|f| f.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        "arguments": arguments,
                    }));
                }
                out.push(json!({
                    "role": "assistant",
                    "content": parts,
                    "stopReason": if calls.is_empty() { "stop" } else { "toolUse" },
                }));
            }
            Some("tool") => {
                let call_id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let text = match message.get("content") {
                    Some(Value::String(text)) => text.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                let mut result = json!({
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "toolName": tool_names.get(call_id).cloned().unwrap_or_default(),
                    "content": [{"type": "text", "text": text}],
                });
                if let Some(is_error) = tool_errors.get(call_id) {
                    result["isError"] = json!(is_error);
                }
                out.push(result);
            }
            _ => out.push(message.clone()),
        }
    }
    out
}

/// Pi wire shape to the loop's wire messages for resume:
/// thinking parts drop, assistant text parts join,
/// toolCall parts become `tool_calls`, tool results
/// become correlated tool messages.
pub fn pi_to_wire_messages(pi: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    for message in pi {
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                let content = message
                    .get("content")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut text = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for part in &content {
                    match part.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(part_text) = part.get("text").and_then(Value::as_str) {
                                text.push_str(part_text);
                            }
                        }
                        Some("toolCall") => tool_calls.push(json!({
                            "id": part.get("id").and_then(Value::as_str).unwrap_or(""),
                            "type": "function",
                            "function": {
                                "name": part.get("name").and_then(Value::as_str).unwrap_or(""),
                                "arguments": serde_json::to_string(
                                    part.get("arguments").unwrap_or(&Value::Null)
                                )
                                .unwrap_or_default(),
                            },
                        })),
                        _ => {}
                    }
                }
                out.push(json!({
                    "role": "assistant",
                    "content": if text.is_empty() { Value::Null } else { Value::String(text) },
                    "tool_calls": tool_calls,
                }));
            }
            Some("toolResult") => {
                let text = message
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .filter(|part| {
                                part.get("type").and_then(Value::as_str) == Some("text")
                            })
                            .filter_map(|part| part.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": message.get("toolCallId").and_then(Value::as_str).unwrap_or(""),
                    "content": text,
                }));
            }
            _ => out.push(message.clone()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn call(id: &str, name: &str, arguments: Value) -> Value {
        json!({"type": "toolCall", "id": id, "name": name, "arguments": arguments})
    }

    fn assistant(parts: Vec<Value>) -> Value {
        json!({"role": "assistant", "content": parts, "stopReason": "toolUse"})
    }

    #[test]
    fn answered_on_resume_classification() {
        assert!(is_answered_on_resume_call("ask_user", None));
        assert!(is_answered_on_resume_call("request_takeover", None));
        assert!(!is_answered_on_resume_call("shell", None));
        // use_tool unwrapping: object, one JSON layer, two layers.
        assert!(is_answered_on_resume_call(
            "use_tool",
            Some(&json!({"name": "ask_user", "arguments": {}}))
        ));
        assert!(is_answered_on_resume_call(
            "use_tool",
            Some(&Value::String(r#"{"name":"ask_user","arguments":"{\"q\":1}"}"#.to_owned()))
        ));
        assert!(is_answered_on_resume_call(
            "use_tool",
            Some(&Value::String(
                serde_json::to_string(&r#"{"name":"request_takeover"}"#).unwrap()
            ))
        ));
        // Three layers deep is not unwrapped.
        let triple = serde_json::to_string(&serde_json::to_string(&r#"{"name":"ask_user"}"#).unwrap()).unwrap();
        assert!(!is_answered_on_resume_call("use_tool", Some(&Value::String(triple))));
        assert!(!is_answered_on_resume_call(
            "use_tool",
            Some(&json!({"name": "shell"}))
        ));
        assert!(!is_answered_on_resume_call("use_tool", None));
    }

    #[test]
    fn answered_result_through_use_tool() {
        let messages = vec![assistant(vec![call(
            "c1",
            "use_tool",
            json!({"name": "ask_user", "arguments": {}}),
        )])];
        let wrapped = json!({"role": "toolResult", "toolCallId": "c1", "toolName": "use_tool"});
        assert!(is_answered_on_resume_result(&wrapped, &messages));
        let direct = json!({"role": "toolResult", "toolCallId": "c9", "toolName": "ask_user"});
        assert!(is_answered_on_resume_result(&direct, &messages));
        let other = json!({"role": "toolResult", "toolCallId": "c1", "toolName": "shell"});
        assert!(!is_answered_on_resume_result(&other, &messages));
        let missing = json!({"role": "toolResult", "toolCallId": "nope", "toolName": "use_tool"});
        assert!(!is_answered_on_resume_result(&missing, &messages));
    }

    #[test]
    fn finished_call_recording_rules() {
        assert!(should_record_finished_tool_call(false, false, None, false));
        assert!(!should_record_finished_tool_call(true, false, Some(1.0), false));
        assert!(!should_record_finished_tool_call(false, true, None, true));
        assert!(should_record_finished_tool_call(false, true, Some(3.0), true));
        assert!(should_record_finished_tool_call(false, true, None, false));
        assert!(is_turn_ending_after_tool_batch(true, None, false));
        assert!(is_turn_ending_after_tool_batch(false, Some("done"), false));
        assert!(!is_turn_ending_after_tool_batch(false, None, false));
    }

    #[test]
    fn parallel_uncertain_skips_pending_and_finished() {
        let messages = vec![
            assistant(vec![
                call("c1", "shell", json!({})),
                call("c2", "ask_user", json!({})),
                call("c3", "send_email", json!({"to": "a@b.test"})),
            ]),
            json!({"role": "toolResult", "toolCallId": "c1", "toolName": "shell",
                   "content": [{"type": "text", "text": "ok"}]}),
        ];
        let uncertain = parallel_uncertain_results(&messages, "c2");
        assert_eq!(uncertain.len(), 1, "c3 only: pending and finished excluded");
        assert_eq!(uncertain[0]["toolCallId"], json!("c3"));
        assert_eq!(uncertain[0]["isError"], json!(true));
        let text = uncertain[0]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert_eq!(parsed["uncertain"], json!(true));
        assert!(
            parsed["error"].as_str().unwrap().contains("send_email"),
            "{parsed}"
        );
    }

    fn base<'a>(
        state: &'a [Value],
        modes: &'a HashMap<String, String>,
        history_ids: &'a [String],
    ) -> BuildCheckpoint<'a> {
        BuildCheckpoint {
            sent_context: None,
            state_messages: state,
            restoring_calls: false,
            tool_execution_modes: modes,
            pending_tool_call_id: "c2",
            tool_call_count: 3,
            computer_mode: None,
            backup_model: None,
            provider: "p",
            model_id: "m",
            system_prompt: "sys",
            represented_history_ids: history_ids,
            found_connector_tools: None,
        }
    }

    #[test]
    fn build_checkpoint_counts_and_modes() {
        let state = vec![
            json!({"role": "user", "content": "hi"}),
            assistant(vec![call("c1", "shell", json!({})), call("c2", "ask_user", json!({}))]),
        ];
        let history_ids = vec!["h1".to_owned()];
        let mut modes = HashMap::new();

        // Pending is the answered question: count includes it.
        let built = build_turn_checkpoint(&base(&state, &modes, &history_ids));
        assert_eq!(built.execution_mode.as_deref(), Some("parallel"));
        assert_eq!(built.tool_call_count, Some(4));
        assert_eq!(built.history_message_ids.as_deref(), Some(history_ids.as_slice()));

        // A sequential tool in the last response flips the mode.
        modes.insert("shell".to_owned(), "sequential".to_owned());
        let built = build_turn_checkpoint(&base(&state, &modes, &history_ids));
        assert_eq!(built.execution_mode.as_deref(), Some("sequential"));
        modes.clear();

        // Restoring calls force sequential regardless.
        let mut restoring = base(&state, &modes, &history_ids);
        restoring.restoring_calls = true;
        assert_eq!(
            build_turn_checkpoint(&restoring).execution_mode.as_deref(),
            Some("sequential")
        );

        // Sent context replaces the covered state prefix.
        let sent = vec![json!({"role": "user", "content": "sent"})];
        let input = BuildCheckpoint {
            sent_context: Some((sent, 1)),
            ..base(&state, &modes, &history_ids)
        };
        let built = build_turn_checkpoint(&input);
        assert_eq!(built.messages.len(), 2);
        assert_eq!(built.messages[0]["content"], json!("sent"));
    }

    #[test]
    fn captured_serialization_appends_finished_siblings() {
        let mut checkpoint = build_turn_checkpoint(&BuildCheckpoint {
            sent_context: None,
            state_messages: &[
                assistant(vec![call("c1", "a", json!({})), call("c2", "ask_user", json!({})), call("c3", "b", json!({}))]),
            ],
            restoring_calls: false,
            tool_execution_modes: &HashMap::new(),
            pending_tool_call_id: "c2",
            tool_call_count: 0,
            computer_mode: None,
            backup_model: None,
            provider: "p",
            model_id: "m",
            system_prompt: "sys",
            represented_history_ids: &[],
            found_connector_tools: None,
        });
        let mut finished = HashMap::new();
        finished.insert(
            "c1".to_owned(),
            json!({"role": "toolResult", "toolCallId": "c1", "toolName": "a",
                   "content": [{"type": "text", "text": "done"}]}),
        );
        finished.insert(
            "c2".to_owned(),
            json!({"role": "toolResult", "toolCallId": "c2", "toolName": "ask_user",
                   "content": [{"type": "text", "text": "must not append"}]}),
        );
        let saved: Value = serde_json::from_str(&serialize_captured_turn_checkpoint(
            &checkpoint,
            "c2",
            &finished,
        ))
        .unwrap();
        let messages = saved["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2, "finished sibling appended, pending not: {messages:?}");
        assert_eq!(messages[1]["toolCallId"], json!("c1"));

        // Sequential captures never append siblings.
        checkpoint.execution_mode = Some("sequential".to_owned());
        let saved: Value = serde_json::from_str(&serialize_captured_turn_checkpoint(
            &checkpoint,
            "c2",
            &finished,
        ))
        .unwrap();
        assert_eq!(saved["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn wire_pi_round_trip() {
        let wire = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "checking", "tool_calls": [
                {"id": "c1", "type": "function", "function": {"name": "file_read", "arguments": "{\"path\":\"/x.txt\"}"}},
            ]}),
            json!({"role": "tool", "tool_call_id": "c1", "content": "bytes"}),
        ];
        let mut errors = std::collections::HashMap::new();
        errors.insert("c1".to_owned(), false);
        let pi = wire_to_pi_messages(&wire, &errors);
        assert_eq!(pi.len(), 3, "system dropped: {pi:?}");
        assert_eq!(pi[1]["content"][0], json!({"type": "text", "text": "checking"}));
        assert_eq!(pi[1]["content"][1]["type"], json!("toolCall"));
        assert_eq!(pi[1]["content"][1]["arguments"], json!({"path": "/x.txt"}));
        assert_eq!(pi[1]["stopReason"], json!("toolUse"));
        assert_eq!(pi[2]["role"], json!("toolResult"));
        assert_eq!(pi[2]["toolName"], json!("file_read"));
        assert_eq!(pi[2]["isError"], json!(false));

        let back = pi_to_wire_messages(&pi);
        assert_eq!(back[1]["content"], json!("checking"));
        assert_eq!(back[1]["tool_calls"][0]["function"]["name"], json!("file_read"));
        assert_eq!(
            serde_json::from_str::<Value>(back[1]["tool_calls"][0]["function"]["arguments"].as_str().unwrap()).unwrap(),
            json!({"path": "/x.txt"})
        );
        assert_eq!(back[2], json!({"role": "tool", "tool_call_id": "c1", "content": "bytes"}));
    }

    #[test]
    fn pi_to_wire_drops_thinking_and_joins_text() {
        let pi = vec![
            json!({"role": "assistant", "content": [
                {"type": "thinking", "thinking": "secret", "thinkingSignature": "sig"},
                {"type": "text", "text": "ans"},
            ], "stopReason": "stop"}),
            json!({"role": "toolResult", "toolCallId": "c9", "toolName": "x",
                   "content": [{"type": "text", "text": "o"}, {"type": "image", "data": "zz"}]}),
        ];
        let wire = pi_to_wire_messages(&pi);
        assert_eq!(wire[0]["content"], json!("ans"));
        assert_eq!(wire[0]["tool_calls"], json!([]));
        assert_eq!(wire[1]["content"], json!("o"), "non-text parts do not reach the wire tool message");
    }
}
