//! Block splitting, redaction and response detection
//! (TOOL-2 T2-7/T2-9/T2-12): TS `splitToolHistory` in
//! `packages/core/src/messages/events.ts`, `redactBlocks`
//! in `run-messages.ts`, and `isRunResponse` in
//! `packages/db/src/runs/run-timing.ts`.

use serde_json::{Map, Value};

use rakazo_core::secret_values::redact_secrets;

use super::sanitize::sanitize_json_value;

/// Block kinds that count as real reply output (TS
/// `RESPONSE_BLOCK_KINDS`).
const RESPONSE_BLOCK_KINDS: [&str; 22] = [
    "card",
    "chart",
    "products",
    "app",
    "ask",
    "choice",
    "app_connect",
    "feedback_receipt",
    "tool_question",
    "connect",
    "computer",
    "voice_call",
    "call_request",
    "phone_call",
    "image",
    "file",
    "page",
    "handoff",
    "skill_draft",
    "mcp_approval",
    "child_bot",
    "cloud_agent",
];

fn redact_string(value: &Value, secrets: &[String]) -> Value {
    match value {
        Value::String(text) => Value::String(redact_secrets(text, secrets)),
        other => other.clone(),
    }
}

/// Stored call arguments with the run's secrets redacted
/// inside their values, still valid JSON; unreadable
/// arguments become `{}`.
fn redacted_arguments(json_text: &str, secrets: &[String]) -> String {
    match serde_json::from_str::<Value>(json_text) {
        Ok(parsed) => redact_connector_payload(&parsed, secrets).to_string(),
        Err(_) => "{}".to_owned(),
    }
}

/// TS `redactConnectorPayload`: every string leaf and key
/// redacted; a number/bool/null whose printed form carries
/// a secret becomes the marker string.
pub fn redact_connector_payload(value: &Value, secrets: &[String]) -> Value {
    if secrets.is_empty() {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(redact_secrets(text, secrets)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| redact_connector_payload(item, secrets)).collect())
        }
        Value::Object(object) => {
            let mut out = Map::new();
            for (key, nested) in object {
                out.insert(
                    redact_secrets(key, secrets),
                    redact_connector_payload(nested, secrets),
                );
            }
            Value::Object(out)
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {
            let serialized = value.to_string();
            if redact_secrets(&serialized, secrets) == serialized {
                value.clone()
            } else {
                Value::String("[redacted]".to_owned())
            }
        }
    }
}

/// Redact known secret values from the block texts a tool
/// writes (T2-12). Any other block is written as the tool
/// gave it: the tool redacts its own free text.
pub fn redact_blocks(blocks: &[Value], secrets: &[String]) -> Vec<Value> {
    if secrets.is_empty() {
        return blocks.to_vec();
    }
    blocks
        .iter()
        .map(|block| redact_block(block, secrets))
        .collect()
}

fn redact_block(block: &Value, secrets: &[String]) -> Value {
    let Some(object) = block.as_object() else {
        return block.clone();
    };
    match object.get("kind").and_then(Value::as_str) {
        Some("text") => match object.get("text") {
            Some(Value::String(text)) => {
                let mut out = Map::new();
                out.insert("kind".to_owned(), Value::String("text".to_owned()));
                out.insert(
                    "text".to_owned(),
                    Value::String(redact_secrets(text, secrets)),
                );
                Value::Object(out)
            }
            _ => block.clone(),
        },
        Some("bot_message_sent") | Some("bot_message_received") => {
            let mut out = object.clone();
            if let Some(text) = out.get("text").cloned() {
                let redacted = redact_string(&text, secrets);
                out.insert("text".to_owned(), redacted);
            }
            Value::Object(out)
        }
        Some("page") => {
            let mut out = object.clone();
            if let Some(title) = out.get("title").cloned() {
                let redacted = redact_string(&title, secrets);
                out.insert("title".to_owned(), redacted);
            }
            Value::Object(out)
        }
        Some("steps") => {
            let mut out = object.clone();
            if let Some(Value::Array(steps)) = out.get("steps").cloned() {
                let redacted_steps: Vec<Value> = steps
                    .iter()
                    .map(|step| redact_step(step, secrets))
                    .collect();
                out.insert("steps".to_owned(), Value::Array(redacted_steps));
            }
            Value::Object(out)
        }
        _ => block.clone(),
    }
}

fn redact_step(step: &Value, secrets: &[String]) -> Value {
    let Some(object) = step.as_object() else {
        return step.clone();
    };
    let mut out = object.clone();
    if let Some(label) = out.get("label").cloned() {
        let redacted = redact_string(&label, secrets);
        out.insert("label".to_owned(), redacted);
    }
    if let Some(note) = out.get("note").cloned() {
        let redacted = redact_string(&note, secrets);
        out.insert("note".to_owned(), redacted);
    }
    if let Some(Value::Array(calls)) = out.get("calls").cloned() {
        let redacted_calls: Vec<Value> = calls
            .iter()
            .map(|call| {
                let Some(call_object) = call.as_object() else {
                    return call.clone();
                };
                let mut call_out = call_object.clone();
                if let Some(Value::String(arguments)) = call_out.get("arguments") {
                    let redacted = redacted_arguments(arguments, secrets);
                    call_out.insert("arguments".to_owned(), Value::String(redacted));
                }
                if let Some(result) = call_out.get("result").cloned() {
                    let redacted = redact_string(&result, secrets);
                    call_out.insert("result".to_owned(), redacted);
                }
                Value::Object(call_out)
            })
            .collect();
        out.insert("calls".to_owned(), Value::Array(redacted_calls));
    }
    Value::Object(out)
}

/// Split a reply's kept tool calls off its blocks (T2-9):
/// the shown blocks keep only what the UI shows; the kept
/// `{tool, calls}` per step (null where a step kept nothing)
/// becomes the tool history. `None` history means no step
/// kept anything.
pub fn split_tool_history(blocks: &[Value]) -> (Vec<Value>, Option<Value>) {
    let mut steps: Vec<Value> = Vec::new();
    let shown: Vec<Value> = blocks
        .iter()
        .map(|block| {
            let Some(object) = block.as_object() else {
                return block.clone();
            };
            if object.get("kind").and_then(Value::as_str) != Some("steps") {
                return block.clone();
            }
            let Some(Value::Array(step_items)) = object.get("steps") else {
                return block.clone();
            };
            let mut shown_steps: Vec<Value> = Vec::with_capacity(step_items.len());
            for step in step_items {
                let Some(step_object) = step.as_object() else {
                    steps.push(Value::Null);
                    shown_steps.push(step.clone());
                    continue;
                };
                let tool = step_object.get("tool");
                let calls = step_object.get("calls");
                let kept = match (tool, calls) {
                    (Some(tool), Some(Value::Array(calls))) if !calls.is_empty() && tool_truthy(tool) => {
                        let mut entry = Map::new();
                        entry.insert("tool".to_owned(), tool.clone());
                        entry.insert("calls".to_owned(), Value::Array(calls.clone()));
                        Some(Value::Object(entry))
                    }
                    _ => None,
                };
                steps.push(kept.unwrap_or(Value::Null));
                let mut shown_step = step_object.clone();
                shown_step.remove("tool");
                shown_step.remove("calls");
                shown_steps.push(Value::Object(shown_step));
            }
            let mut out = object.clone();
            out.insert("steps".to_owned(), Value::Array(shown_steps));
            Value::Object(out)
        })
        .collect();
    let history = steps.iter().any(|step| !step.is_null())
        .then(|| {
            let mut object = Map::new();
            object.insert("steps".to_owned(), Value::Array(steps));
            Value::Object(object)
        });
    (shown, history)
}

fn tool_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(text) => !text.is_empty(),
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        _ => true,
    }
}

/// Only actual reply output counts as a run's first response;
/// working/activity placeholders do not (T2-7).
pub fn is_run_response(event_type: &str, payload: &Value) -> bool {
    if event_type == "thread.progress" {
        return payload.get("streaming") == Some(&Value::Bool(true))
            && payload.get("activity") != Some(&Value::Bool(true))
            && ["text", "delta"].iter().any(|key| {
                payload
                    .get(*key)
                    .and_then(Value::as_str)
                    .is_some_and(|text| !text.trim().is_empty())
            });
    }
    if event_type != "thread.message.created" || payload.get("role") != Some(&Value::String("bot".to_owned())) {
        return false;
    }
    let Some(Value::Array(blocks)) = payload.get("blocks") else {
        return false;
    };
    blocks.iter().any(|block| {
        let Some(kind) = block.get("kind").and_then(Value::as_str) else {
            return false;
        };
        if kind == "text" {
            return block
                .get("text")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty());
        }
        RESPONSE_BLOCK_KINDS.contains(&kind)
    })
}

/// Sanitize a value about to be stored (T2-6 shorter path
/// for callers that already hold a `Value`).
pub fn stored_value(value: &Value) -> Value {
    sanitize_json_value(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn split_keeps_calls_out_of_shown_blocks() {
        let kept = json!({"tool": "shell", "calls": [{"arguments": "{}", "result": "ok"}]});
        let blocks = vec![
            json!({"kind": "steps", "steps": [
                {"label": "Shell", "count": 1, "tool": "shell", "calls": [{"arguments": "{}", "result": "ok"}]},
                {"label": "Web fetch", "count": 2},
            ]}),
            json!({"kind": "text", "text": "Done."}),
            json!({"kind": "steps", "steps": [
                {"label": "Shell", "count": 1, "tool": "shell", "calls": [{"arguments": "{}", "result": "ok"}]},
            ]}),
        ];
        let (shown, history) = split_tool_history(&blocks);
        let shown_text = serde_json::to_string(&shown).unwrap();
        assert!(!shown_text.contains("\"tool\""), "{shown_text}");
        assert!(!shown_text.contains("\"calls\""), "{shown_text}");
        assert_eq!(history, Some(json!({"steps": [kept, null, kept]})));
        // Splitting already-shown blocks keeps nothing.
        let (_again, again_history) = split_tool_history(&shown);
        assert_eq!(again_history, None);
    }

    #[test]
    fn redact_blocks_covers_text_page_and_steps() {
        let secrets = vec!["hunter2".to_owned()];
        let blocks = vec![
            json!({"kind": "text", "text": "pw hunter2", "extra": 1}),
            json!({"kind": "page", "title": "hunter2 docs", "url": "https://x.test"}),
            json!({"kind": "bot_message_sent", "text": "sent hunter2"}),
            json!({"kind": "steps", "steps": [{"label": "ran hunter2", "note": "n hunter2", "calls": [
                {"arguments": "{\"pw\": \"hunter2\", \"n\": 42}", "result": "got hunter2"},
                {"arguments": "not json"},
            ]}]}),
            json!({"kind": "card", "text": "hunter2 stays (tool redacts itself)"}),
        ];
        let out = redact_blocks(&blocks, &secrets);
        assert_eq!(out[0], json!({"kind": "text", "text": "pw [redacted]"}), "text block rebuilt");
        assert_eq!(out[1]["title"], "hunter2 docs".replace("hunter2", "[redacted]"));
        assert_eq!(out[1]["url"], "https://x.test");
        assert_eq!(out[2]["text"], "sent [redacted]");
        let step = &out[3]["steps"][0];
        assert_eq!(step["label"], "ran [redacted]");
        assert_eq!(step["note"], "n [redacted]");
        let args: Value = serde_json::from_str(step["calls"][0]["arguments"].as_str().unwrap()).unwrap();
        assert_eq!(args, json!({"pw": "[redacted]", "n": 42}), "arguments stay valid JSON");
        assert_eq!(step["calls"][0]["result"], "got [redacted]");
        assert_eq!(step["calls"][1]["arguments"], "{}", "unreadable arguments become {{}}");
        assert_eq!(out[4], blocks[4], "other blocks untouched");
    }

    #[test]
    fn redacted_connector_payload_numbers() {
        let secrets = vec!["42".to_owned()];
        assert_eq!(redact_connector_payload(&json!(42), &secrets), json!("[redacted]"));
        assert_eq!(redact_connector_payload(&json!(43), &secrets), 43);
        assert_eq!(redact_connector_payload(&json!({"k42": "v"}), &secrets), json!({"k[redacted]": "v"}));
    }

    #[test]
    fn response_detection() {
        assert!(is_run_response("thread.progress", &json!({"streaming": true, "text": "hi"})));
        assert!(is_run_response("thread.progress", &json!({"streaming": true, "delta": "x"})));
        assert!(!is_run_response("thread.progress", &json!({"streaming": true, "activity": true, "text": "hi"})));
        assert!(!is_run_response("thread.progress", &json!({"streaming": true, "text": "  "})));
        assert!(!is_run_response("thread.progress", &json!({"text": "hi"})));
        assert!(is_run_response("thread.message.created", &json!({"role": "bot", "blocks": [{"kind": "text", "text": "hi"}]})));
        assert!(is_run_response("thread.message.created", &json!({"role": "bot", "blocks": [{"kind": "card"}]})));
        assert!(!is_run_response("thread.message.created", &json!({"role": "bot", "blocks": [{"kind": "text", "text": " "}]})));
        assert!(!is_run_response("thread.message.created", &json!({"role": "user", "blocks": [{"kind": "card"}]})));
        assert!(!is_run_response("thread.message.created", &json!({"role": "bot", "blocks": [{"kind": "steps"}]})));
    }
}
