//! Wire-format (OpenAI-shaped loop) to pi wire-shape
//! message conversion for checkpoint capture and resume
//! (TOOL-10 steps 4a/4b).

use serde_json::{Value, json};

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
