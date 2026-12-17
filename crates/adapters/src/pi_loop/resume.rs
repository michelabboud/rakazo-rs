//! Resume decisions and checkpoint capture building:
//! TS `packages/adapters/src/runtime/pi/pi-runtime-checkpoint.ts`
//! (T10-6..T10-10, T10-13, T10-14) as pure functions over
//! raw pi wire messages. The loop wiring that applies
//! them lives in `pi_runtime.rs`.

use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::pi_loop::convert::pi_to_wire_messages;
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


/// What resume replay hands back to the loop: the wire
/// transcript to continue from, or an approval pause the
/// loop must emit and stop on.
pub struct ResumeOutcome {
    pub messages: Vec<Value>,
    pub tool_call_count: u64,
    pub represented_history_ids: Vec<String>,
    pub pause: Option<(String, String, String, Value)>,
}

/// Convert one loaded history row to a wire message, the
/// way `pi_history` initial assembly does (no budget
/// selection: intervening rows during a pause are few).
fn history_row_to_wire(row: &crate::agent_runtime::HistoryMessage) -> Value {
    use crate::agent_runtime::HistoryRole;
    match (&row.role, row.speaker.as_deref()) {
        (HistoryRole::System, _) if !row.content.trim().is_empty() => {
            json!({"role": "user", "content": format!("System note: {}", row.content)})
        }
        (_, Some(speaker)) => {
            json!({"role": "user", "content": format!("[{speaker}]: {}", row.content)})
        }
        (HistoryRole::Assistant, None) => {
            json!({"role": "assistant", "content": row.content, "tool_calls": []})
        }
        _ => json!({"role": "user", "content": row.content}),
    }
}

fn resume_result_text(content_parts: &[Value]) -> String {
    content_parts
        .iter()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("")
}

/// Resume a restored turn into wire messages (T10-13,
/// T10-14, T10-17): parallel siblings get uncertain
/// results, the pending call is answered or re-executed
/// through the normal hook, intervening history joins on
/// the side the checkpoint shape dictates, held steering
/// appends, trailing historical replies pop, and an
/// answered interaction whose tail moved gets its choice
/// text re-carried as the final user message.
#[allow(clippy::too_many_arguments)]
pub async fn resume_turn(
    restored: &TurnCheckpoint,
    provider: &str,
    model_id: &str,
    prompt: &str,
    prompt_speaker: Option<&str>,
    resume_tool_result: Option<&crate::agent_runtime::ResumeToolResult>,
    history: &[crate::agent_runtime::HistoryMessage],
    held_steering: &[crate::agent_runtime::AgentSteeringMessage],
    tool_names: &std::collections::HashSet<String>,
    execute_tool: Option<&crate::agent_runtime::ExecuteToolCallback>,
    on_checkpoint: Option<&crate::agent_runtime::CheckpointCallback>,
    can_message_user: bool,
) -> Result<ResumeOutcome, String> {
    let mut represented: Vec<String> = restored
        .history_message_ids
        .clone()
        .unwrap_or_default();
    let mut wire: Vec<Value> = vec![json!({
        "role": "system",
        "content": restored.system_prompt,
    })];
    wire.extend(pi_to_wire_messages(&restored.messages));

    let mut unresolved = unresolved_turn_checkpoint_calls(&restored.messages);
    if restored.execution_mode.as_deref() != Some("sequential") {
        for extra in parallel_uncertain_results(&restored.messages, &restored.pending_tool_call_id)
        {
            wire.extend(pi_to_wire_messages(std::slice::from_ref(&extra)));
        }
        // The uncertain results consumed their calls.
        unresolved.retain(|call| {
            call.get("id").and_then(Value::as_str) == Some(&restored.pending_tool_call_id)
        });
    }

    let mut tool_call_count = restored.tool_call_count.unwrap_or(0);
    let mut resumed_answered = false;
    let mut pause: Option<(String, String, String, Value)> = None;
    'replay: for message in &restored.messages {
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
            let call_id = call.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let call_name = call.get("name").and_then(Value::as_str).unwrap_or("").to_owned();
            if !tool_names.contains(&call_name) {
                return Err("Pending checkpoint tool is no longer available".to_owned());
            }
            let interaction = call_id == restored.pending_tool_call_id
                && is_answered_on_resume_call(&call_name, call.get("arguments"));
            let result_text: String;
            if interaction {
                resumed_answered = true;
                result_text = match resume_tool_result {
                    Some(result) => {
                        let parts: Vec<Value> = result
                            .content
                            .iter()
                            .map(|part| {
                                json!({"type": part.content_type, "text": part.text})
                            })
                            .collect();
                        resume_result_text(&parts)
                    }
                    None => {
                        let texts: Vec<String> =
                            held_steering.iter().map(|item| item.text.clone()).collect();
                        crate::pi_loop::steer::prompt_with_steering(prompt, &texts)
                    }
                };
            } else {
                let Some(execute) = execute_tool else {
                    return Err("Pending checkpoint tool is no longer available".to_owned());
                };
                if let Some(on_checkpoint) = on_checkpoint {
                    let snapshot = wire.clone();
                    let pi_messages = crate::pi_loop::convert::wire_to_pi_messages(&snapshot, &std::collections::HashMap::new());
                    let checkpoint = build_turn_checkpoint(&BuildCheckpoint {
                        sent_context: None,
                        state_messages: &pi_messages,
                        restoring_calls: true,
                        tool_execution_modes: &std::collections::HashMap::new(),
                        pending_tool_call_id: &call_id,
                        tool_call_count,
                        computer_mode: restored.computer_mode.clone(),
                        backup_model: restored.backup_model.clone(),
                        provider,
                        model_id,
                        system_prompt: &restored.system_prompt,
                        represented_history_ids: &represented,
                        found_connector_tools: restored.found_connector_tools.clone(),
                    });
                    let serializer: std::sync::Arc<dyn Fn() -> String + Send + Sync> =
                        std::sync::Arc::new(move || serialize_turn_checkpoint(&checkpoint));
                    on_checkpoint(serializer, call_id.clone()).await;
                }
                let args = call.get("arguments").cloned().unwrap_or(Value::Null);
                let pause_args = args.clone();
                match execute(call_name.clone(), args, call_id.clone(), None, None).await {
                    Ok(value) => {
                        if let Some((tool, exec_id, effect_key)) =
                            crate::tools_executor::approval_pause_from_result(&value)
                        {
                            pause = Some((tool, exec_id, effect_key, pause_args));
                            wire.push(json!({
                                "role": "tool",
                                "tool_call_id": call_id,
                                "content": match &value {
                                    Value::String(text) => text.clone(),
                                    Value::Null => String::new(),
                                    other => other.to_string(),
                                },
                            }));
                            tool_call_count += 1;
                            break 'replay;
                        }
                        result_text = match &value {
                            Value::String(text) => text.clone(),
                            Value::Null => String::new(),
                            other => other.to_string(),
                        };
                    }
                    Err(error) => result_text = error,
                }
            }
            wire.push(json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": result_text,
            }));
            tool_call_count += 1;
        }
    }

    if let Some(ids) = resume_tool_result.and_then(|r| r.history_message_ids.as_ref()) {
        for id in ids {
            if !represented.contains(id) {
                represented.push(id.clone());
            }
        }
    }

    if pause.is_none() {
        let steering_message_ids: std::collections::HashSet<&str> = held_steering
            .iter()
            .map(|item| item.message_id.as_str())
            .collect();
        let added: Vec<&crate::agent_runtime::HistoryMessage> = history
            .iter()
            .filter(|row| {
                row.id.as_ref().is_some_and(|id| {
                    !represented.contains(id) && !steering_message_ids.contains(id.as_str())
                })
            })
            .collect();
        let replayed: Vec<Value> = added.iter().map(|row| history_row_to_wire(row)).collect();
        let predates = restored
            .history_message_ids
            .as_ref()
            .is_none_or(|ids| ids.is_empty())
            && !replayed.is_empty();
        if predates {
            let tail = wire.split_off(1);
            wire.extend(replayed.iter().cloned());
            wire.extend(tail);
        } else {
            wire.extend(replayed.iter().cloned());
        }
        for row in &added {
            if let Some(id) = &row.id {
                represented.push(id.clone());
            }
        }
        for item in held_steering {
            if represented.contains(&item.message_id) {
                continue;
            }
            represented.push(item.message_id.clone());
            let text = crate::pi_loop::steer::steering_text(
                &item.text,
                item.origin,
                prompt_speaker,
            );
            let rendered = if item.origin == Some(crate::agent_runtime::SteeringOrigin::User) {
                crate::pi_loop::steer::mid_task_message_prompt(&text, can_message_user)
            } else {
                crate::pi_loop::steer::mid_task_message_from_prompt(&text, item.origin)
            };
            wire.push(json!({"role": "user", "content": rendered}));
        }
        while wire.last().is_some_and(|message| {
            message.get("role").and_then(Value::as_str) == Some("assistant")
                && message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .is_none_or(|calls| calls.is_empty())
        }) {
            wire.pop();
        }
        if resumed_answered && !predates && !replayed.is_empty() {
            let ends_on_answered = wire.last().is_some_and(|tail| {
                tail.get("role").and_then(Value::as_str) == Some("tool")
                    && is_answered_on_resume_result(
                        &json!({
                            "role": "toolResult",
                            "toolCallId": tail.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                            "toolName": "",
                        }),
                        &restored.messages,
                    )
            });
            if !ends_on_answered {
                let choice_text = resume_tool_result
                    .map(|result| {
                        result
                            .content
                            .iter()
                            .map(|part| part.text.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                            .trim()
                            .to_owned()
                    })
                    .unwrap_or_default();
                if !choice_text.is_empty() {
                    wire.push(json!({"role": "user", "content": choice_text}));
                }
            }
        }
    }

    Ok(ResumeOutcome {
        messages: wire,
        tool_call_count,
        represented_history_ids: represented,
        pause,
    })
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

}
