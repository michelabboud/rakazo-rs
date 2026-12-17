//! The saved turn format and its pure transforms:
//! TS `packages/adapters/src/runs/turn/turn-checkpoint.ts`
//! (T10-1, T10-3, T10-5, T10-11, T10-12). Messages ride as
//! raw JSON values in pi wire shape; unknown checkpoint
//! fields are kept verbatim on rewrite.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `read_meeting_transcript` results are never saved.
pub const READ_MEETING_TRANSCRIPT: &str = "read_meeting_transcript";
/// Note saved in place of a meeting transcript result.
pub const TRANSCRIPT_RESULT_OMITTED: &str =
    "This meeting tool result was omitted from the saved turn. Read it again if needed.";
/// `read_tool_result` results are never saved.
pub const READ_TOOL_RESULT: &str = "read_tool_result";
/// Note saved in place of a kept tool result.
pub const TOOL_RESULT_UNAVAILABLE: &str = "That tool result is unavailable in this attempt.";

const RECOVERY_NOTICE_LEAD: &str =
    "[Rakazo shortened this result. Read it with read_tool_result, id \"";
const RECOVERY_NOTICE_END: &str = "\".]";
const RECOVERY_EXPIRED: &str = "[Rakazo shortened this result. The omitted text was kept for the earlier attempt and is now unavailable.]";

/// Internal, versioned transcript (TS `TurnCheckpoint`).
/// Never a client event payload.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCheckpoint {
    pub version: u32,
    /// Credential-free role state (TOOL-18 fills it; the
    /// field is carried unchanged here).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "computerMode"
    )]
    pub computer_mode: Option<Value>,
    /// Active backup account for a turn saved outside
    /// computer mode.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "backupModel"
    )]
    pub backup_model: Option<Value>,
    pub provider: String,
    pub model: String,
    #[serde(rename = "systemPrompt")]
    pub system_prompt: String,
    #[serde(rename = "pendingToolCallId")]
    pub pending_tool_call_id: String,
    pub messages: Vec<Value>,
    /// History messages this turn already stands for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "historyMessageIds"
    )]
    pub history_message_ids: Option<Vec<String>>,
    /// Connector tool ids shown by find_tool with the
    /// connector that owns each.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "foundConnectorTools"
    )]
    pub found_connector_tools: Option<Vec<[String; 2]>>,
    /// The instructions the saved system prompt was built
    /// from.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "ownInstructionsBaseline"
    )]
    pub own_instructions_baseline: Option<String>,
    /// Executor-assigned occurrences, including the paused
    /// call (TOOL-1 counters).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "effectOccurrences"
    )]
    pub effect_occurrences: Option<Vec<Value>>,
    /// Tool calls made before the save; the resumed turn
    /// counts on from here.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "toolCallCount"
    )]
    pub tool_call_count: Option<u64>,
    /// The reply so far, saved only on a between-steps
    /// hand-over (TOOL-9 snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<Value>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "routineItemsEnabled"
    )]
    pub routine_items_enabled: Option<Value>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "routineItemNotes"
    )]
    pub routine_item_notes: Option<Value>,
    /// Only explicit sequential checkpoints guarantee an
    /// unstarted tail.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        rename = "executionMode"
    )]
    pub execution_mode: Option<String>,
    /// Fields this version does not know, kept on rewrite.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CheckpointError {
    /// The blob is not a version-1 checkpoint (`"Unsupported
    /// turn checkpoint"`).
    Unsupported,
    /// The blob is not JSON at all.
    Parse(String),
}

impl std::fmt::Display for CheckpointError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CheckpointError::Unsupported => write!(formatter, "Unsupported turn checkpoint"),
            CheckpointError::Parse(message) => write!(formatter, "{message}"),
        }
    }
}

impl std::error::Error for CheckpointError {}

/// TS `expireToolResultNotice`: a shortened-result pointer
/// becomes the expired notice once the kept text is gone.
pub fn expire_tool_result_notice(text: &str) -> String {
    let Some(rest) = text.strip_prefix(RECOVERY_NOTICE_LEAD) else {
        return text.to_owned();
    };
    match rest.find(RECOVERY_NOTICE_END) {
        Some(end) => format!(
            "{RECOVERY_EXPIRED}{}",
            &rest[end + RECOVERY_NOTICE_END.len()..]
        ),
        None => text.to_owned(),
    }
}

/// Keep the wire result paired with its call without
/// saving the evidence the tool read (T10-5).
pub fn without_saved_tool_evidence(message: &Value) -> Value {
    if message.get("role").and_then(Value::as_str) != Some("toolResult") {
        return message.clone();
    }
    let note = match message.get("toolName").and_then(Value::as_str) {
        Some(READ_MEETING_TRANSCRIPT) => Some(TRANSCRIPT_RESULT_OMITTED),
        Some(READ_TOOL_RESULT) => Some(TOOL_RESULT_UNAVAILABLE),
        _ => None,
    };
    let Some(note) = note else {
        let Some(content) = message.get("content").and_then(Value::as_array) else {
            return message.clone();
        };
        let mut changed = false;
        let new_content: Vec<Value> = content
            .iter()
            .map(|part| {
                if part.get("type").and_then(Value::as_str) != Some("text") {
                    return part.clone();
                }
                let Some(text) = part.get("text").and_then(Value::as_str) else {
                    return part.clone();
                };
                let expired = expire_tool_result_notice(text);
                if expired == text {
                    part.clone()
                } else {
                    changed = true;
                    let mut part = part.clone();
                    part["text"] = Value::String(expired);
                    part
                }
            })
            .collect();
        if !changed {
            return message.clone();
        }
        let mut message = message.clone();
        message["content"] = Value::Array(new_content);
        return message;
    };
    let mut message = message.clone();
    if let Some(object) = message.as_object_mut() {
        object.insert(
            "content".to_owned(),
            Value::Array(vec![serde_json::json!({"type": "text", "text": note})]),
        );
        object.remove("details");
    }
    message
}

/// Serialize with evidence-free tool results (T10-5).
pub fn serialize_turn_checkpoint(checkpoint: &TurnCheckpoint) -> String {
    let mut copy = checkpoint.clone();
    copy.messages = copy.messages.iter().map(without_saved_tool_evidence).collect();
    serde_json::to_string(&copy).unwrap_or_default()
}

fn is_signed_thinking(part: &Value) -> bool {
    if part.get("redacted").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    match part.get("thinkingSignature").and_then(Value::as_str) {
        Some(signature) if !signature.is_empty() => {
            !matches!(
                signature,
                "reasoning" | "reasoning_content" | "reasoning_text"
            )
        }
        _ => false,
    }
}

/// TS `withoutThinkingFrom(messages, from)`: drop signed
/// thinking parts from assistant messages at `from` on.
pub fn without_thinking_from(messages: &[Value], from: usize) -> Vec<Value> {
    messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            if index < from
                || message.get("role").and_then(Value::as_str) != Some("assistant")
            {
                return message.clone();
            }
            let Some(content) = message.get("content").and_then(Value::as_array) else {
                return message.clone();
            };
            let kept: Vec<Value> = content
                .iter()
                .filter(|part| {
                    part.get("type").and_then(Value::as_str) != Some("thinking")
                        || !is_signed_thinking(part)
                })
                .cloned()
                .collect();
            if kept.len() == content.len() {
                return message.clone();
            }
            let mut message = message.clone();
            message["content"] = Value::Array(kept);
            message
        })
        .collect()
}

/// Parse and validate a saved turn for resuming on
/// `provider`/`model` (T10-11): version and field checks,
/// evidence expiry, trailing aborted/error assistants
/// dropped, signed thinking stripped when the model
/// changed.
pub fn restore_turn_checkpoint(
    blob: &str,
    provider: &str,
    model: &str,
) -> Result<TurnCheckpoint, CheckpointError> {
    let value: Value =
        serde_json::from_str(blob).map_err(|e| CheckpointError::Parse(e.to_string()))?;
    let unsupported = || CheckpointError::Unsupported;
    let object = value.as_object().ok_or_else(unsupported)?;
    let version_ok = object.get("version").and_then(Value::as_u64) == Some(1);
    let text_field = |key: &str| object.get(key).and_then(Value::as_str).is_some();
    let found_ok = match object.get("foundConnectorTools") {
        None => true,
        Some(Value::Array(entries)) => entries.iter().all(|entry| {
            matches!(entry.as_array(), Some(pair) if pair.len() == 2
                && pair[0].is_string() && pair[1].is_string())
        }),
        Some(_) => false,
    };
    if !version_ok
        || !text_field("systemPrompt")
        || !text_field("provider")
        || !text_field("model")
        || !text_field("pendingToolCallId")
        || !object.get("messages").is_some_and(Value::is_array)
        || !found_ok
    {
        return Err(CheckpointError::Unsupported);
    }
    let mut checkpoint: TurnCheckpoint =
        serde_json::from_value(value).map_err(|_| CheckpointError::Unsupported)?;
    let mut messages: Vec<Value> = checkpoint
        .messages
        .iter()
        .map(without_saved_tool_evidence)
        .collect();
    while let Some(tail) = messages.last() {
        let droppable = tail.get("role").and_then(Value::as_str) == Some("assistant")
            && matches!(
                tail.get("stopReason").and_then(Value::as_str),
                Some("aborted" | "error")
            );
        if !droppable {
            break;
        }
        messages.pop();
    }
    if checkpoint.provider != provider || checkpoint.model != model {
        messages = without_thinking_from(&messages, 0);
    }
    checkpoint.messages = messages;
    Ok(checkpoint)
}

/// Open calls matched in transcript order (T10-12): ids
/// may repeat in later responses, so results consume the
/// earliest still-open call with their id.
pub fn unresolved_turn_checkpoint_calls(messages: &[Value]) -> Vec<Value> {
    let mut open: Vec<Value> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for message in messages {
        match message.get("role").and_then(Value::as_str) {
            Some("assistant") => {
                if let Some(content) = message.get("content").and_then(Value::as_array) {
                    for part in content {
                        let is_call =
                            part.get("type").and_then(Value::as_str) == Some("toolCall");
                        if is_call && let Some(id) = part.get("id").and_then(Value::as_str) {
                            // JS Map.set: a repeated id replaces
                            // the value at its first position.
                            match positions.get(id) {
                                Some(&position) => open[position] = part.clone(),
                                None => {
                                    positions.insert(id.to_owned(), open.len());
                                    open.push(part.clone());
                                }
                            }
                        }
                    }
                }
            }
            Some("toolResult") => {
                if let Some(id) = message.get("toolCallId").and_then(Value::as_str)
                    && let Some(position) = positions.remove(id)
                {
                    open.remove(position);
                    for slot in positions.values_mut() {
                        if *slot > position {
                            *slot -= 1;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    open
}

/// The calls a saved turn runs when it resumes: every
/// unresolved call in sequential mode, else only the
/// pending one.
pub fn resuming_turn_checkpoint_calls(checkpoint: &TurnCheckpoint) -> Vec<Value> {
    let unresolved = unresolved_turn_checkpoint_calls(&checkpoint.messages);
    if checkpoint.execution_mode.as_deref() == Some("sequential") {
        return unresolved;
    }
    unresolved
        .into_iter()
        .filter(|call| call.get("id").and_then(Value::as_str) == Some(&checkpoint.pending_tool_call_id))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_checkpoint(messages: Vec<Value>) -> TurnCheckpoint {
        TurnCheckpoint {
            version: 1,
            computer_mode: None,
            backup_model: None,
            provider: "anthropic".to_owned(),
            model: "m1".to_owned(),
            system_prompt: "sys".to_owned(),
            pending_tool_call_id: "call2".to_owned(),
            messages,
            history_message_ids: None,
            found_connector_tools: None,
            own_instructions_baseline: None,
            effect_occurrences: None,
            tool_call_count: None,
            reply: None,
            routine_items_enabled: None,
            routine_item_notes: None,
            execution_mode: None,
            extra: Map::new(),
        }
    }

    fn call(id: &str, name: &str) -> Value {
        json!({"type": "toolCall", "id": id, "name": name, "arguments": {}})
    }

    fn assistant(parts: Vec<Value>) -> Value {
        json!({"role": "assistant", "content": parts, "stopReason": "toolUse"})
    }

    fn tool_result(call_id: &str, tool_name: &str, text: &str) -> Value {
        json!({"role": "toolResult", "toolCallId": call_id, "toolName": tool_name,
               "content": [{"type": "text", "text": text}], "details": {"big": true}})
    }

    #[test]
    fn saved_evidence_notes_and_expiry() {
        let meeting = without_saved_tool_evidence(&tool_result("c1", "read_meeting_transcript", "huge"));
        assert_eq!(meeting["content"], json!([{"type": "text", "text": TRANSCRIPT_RESULT_OMITTED}]));
        assert!(meeting.get("details").is_none(), "details dropped with the note");

        let kept = without_saved_tool_evidence(&tool_result("c2", "read_tool_result", "huge"));
        assert_eq!(kept["content"][0]["text"], json!(TOOL_RESULT_UNAVAILABLE));

        let notice = "[Rakazo shortened this result. Read it with read_tool_result, id \"r7\".]tail";
        let expired = without_saved_tool_evidence(&tool_result("c3", "shell", notice));
        assert_eq!(
            expired["content"][0]["text"],
            json!("[Rakazo shortened this result. The omitted text was kept for the earlier attempt and is now unavailable.]tail")
        );
        let plain = without_saved_tool_evidence(&tool_result("c4", "shell", "ordinary"));
        assert_eq!(plain["content"][0]["text"], json!("ordinary"));
    }

    #[test]
    fn restore_validation_and_tail_rules() {
        let mut ok = sample_checkpoint(vec![assistant(vec![call("call2", "ask_user")])]);
        ok.extra.insert("futureField".to_owned(), json!("kept"));
        let blob = serialize_turn_checkpoint(&ok);
        let restored = restore_turn_checkpoint(&blob, "anthropic", "m1").unwrap();
        assert_eq!(restored.extra["futureField"], json!("kept"), "unknown fields survive");

        for bad in [
            blob.replacen("\"version\":1", "\"version\":2", 1),
            blob.replacen("\"systemPrompt\":\"sys\"", "\"systemPrompt\":3", 1),
            blob.replacen("\"pendingToolCallId\":\"call2\"", "\"pendingToolCallId\":null", 1),
        ] {
            assert_eq!(
                restore_turn_checkpoint(&bad, "anthropic", "m1"),
                Err(CheckpointError::Unsupported)
            );
        }
        let bad_triple = blob.replacen(
            "\"messages\"",
            "\"foundConnectorTools\":[[\"only\"]],\"messages\"",
            1,
        );
        assert_eq!(
            restore_turn_checkpoint(&bad_triple, "anthropic", "m1"),
            Err(CheckpointError::Unsupported)
        );

        // Trailing aborted/error assistants drop; a toolUse tail stays.
        let aborted = json!({"role": "assistant", "content": [], "stopReason": "aborted"});
        let errored = json!({"role": "assistant", "content": [], "stopReason": "error"});
        let mut with_tail = sample_checkpoint(vec![assistant(vec![]), aborted, errored]);
        with_tail.messages[0]["stopReason"] = json!("stop");
        let restored = restore_turn_checkpoint(&serialize_turn_checkpoint(&with_tail), "anthropic", "m1").unwrap();
        assert_eq!(restored.messages.len(), 1);
    }

    #[test]
    fn model_switch_strips_only_signed_thinking() {
        let signed = json!({"type": "thinking", "thinking": "t", "thinkingSignature": "sig-abc"});
        let unsigned = json!({"type": "thinking", "thinking": "t"});
        let reasoning = json!({"type": "thinking", "thinking": "t", "thinkingSignature": "reasoning_content"});
        let text = json!({"type": "text", "text": "hi"});
        let checkpoint = sample_checkpoint(vec![assistant(vec![signed, unsigned, reasoning, text])]);
        let blob = serialize_turn_checkpoint(&checkpoint);
        let same = restore_turn_checkpoint(&blob, "anthropic", "m1").unwrap();
        assert_eq!(same.messages[0]["content"].as_array().unwrap().len(), 4);
        let switched = restore_turn_checkpoint(&blob, "openai", "m2").unwrap();
        let content = switched.messages[0]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3, "signed thinking dropped, unsigned + reasoning kept: {content:?}");
    }

    #[test]
    fn unresolved_match_in_transcript_order_with_duplicate_ids() {
        // Call 2 of 3 pauses, 1 finished, 3 never started:
        // two results are saved beside the open calls.
        let messages = vec![
            assistant(vec![call("call1", "a"), call("call2", "ask_user"), call("call3", "b")]),
            tool_result("call1", "a", "done"),
        ];
        let unresolved = unresolved_turn_checkpoint_calls(&messages);
        assert_eq!(unresolved.len(), 2);
        assert_eq!(unresolved[0]["id"], json!("call2"));

        // Duplicate wire ids: a later call reuses the id
        // after a result, and only the newest stays open.
        let reused = vec![
            assistant(vec![call("x", "a")]),
            tool_result("x", "a", "done"),
            assistant(vec![call("x", "b")]),
        ];
        let unresolved = unresolved_turn_checkpoint_calls(&reused);
        assert_eq!(unresolved.len(), 1);
        assert_eq!(unresolved[0]["name"], json!("b"));

        // Duplicate id with no result between: JS Map
        // semantics keep the later call at the first slot.
        let doubled = vec![assistant(vec![call("x", "a"), call("x", "b"), call("y", "c")])];
        let unresolved = unresolved_turn_checkpoint_calls(&doubled);
        assert_eq!(unresolved.len(), 2);
        assert_eq!(unresolved[0]["name"], json!("b"));
        assert_eq!(unresolved[1]["id"], json!("y"));
    }

    #[test]
    fn resuming_calls_parallel_vs_sequential() {
        let messages = vec![assistant(vec![call("call1", "a"), call("call2", "ask_user"), call("call3", "b")])];
        let mut checkpoint = sample_checkpoint(messages.clone());
        let parallel = resuming_turn_checkpoint_calls(&checkpoint);
        assert_eq!(parallel.len(), 1);
        assert_eq!(parallel[0]["id"], json!("call2"));
        checkpoint.execution_mode = Some("sequential".to_owned());
        let sequential = resuming_turn_checkpoint_calls(&checkpoint);
        assert_eq!(sequential.len(), 3);
        let _ = messages;
    }
}
