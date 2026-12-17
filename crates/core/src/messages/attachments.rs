//! Agent-history text for stored message blocks: TS
//! `blockHistoryText` / `blocksToAgentHistoryText` /
//! `toolStepsHistoryText` / `toolStepOutcomeText` in
//! `packages/core/src/messages/attachments.ts`, over raw
//! block values. Missing or mistyped fields render empty
//! rather than failing, as TS skips malformed entries.

use serde_json::{Map, Value};

use crate::messages::product_text::product_text_lines;
use crate::search_text::slice_well_formed;

const TOOL_STEP_NOTE_MAX_CHARS: usize = 300;
const TOOL_STEP_MAX_LINES: usize = 40;
const TOOL_STEP_LABEL_MAX_CHARS: usize = 80;
const AGENT_IMPORT_ASK_ACTION_ID: &str = "agent-import";
const TOOL_STEP_OUTCOMES: [&str; 3] = ["succeeded", "failed", "stopped"];

fn field_text<'a>(block: &'a Value, key: &str) -> &'a str {
    block.get(key).and_then(Value::as_str).unwrap_or("")
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
    }
}

/// JS `Number` formatting for the numeric fields history
/// text interpolates (page version, file size, step count).
fn js_number_text(value: Option<&Value>) -> String {
    match value.and_then(Value::as_f64) {
        Some(number) if number.is_finite() && number.fract() == 0.0 && number.abs() < 1e21 => {
            format!("{}", number as i64)
        }
        Some(number) => serde_json::to_string(&serde_json::json!(number))
            .unwrap_or_else(|_| number.to_string()),
        None => String::new(),
    }
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// TS `toolStepOutcomeText`.
pub fn tool_step_outcome_text(step: &Value) -> String {
    let outcomes = match step.get("outcomes") {
        None | Some(Value::Null) => Value::Object(Map::new()),
        Some(other) => other.clone(),
    };
    if !outcomes.is_object() {
        return String::new();
    }
    let counts: Vec<(&str, f64)> = TOOL_STEP_OUTCOMES
        .iter()
        .filter_map(|outcome| {
            let count = outcomes
                .get(*outcome)
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            (count.fract() == 0.0 && count > 0.0).then_some((*outcome, count))
        })
        .collect();
    if counts.len() == 1 {
        let step_count = step.get("count").and_then(Value::as_f64).unwrap_or(0.0);
        if counts[0].1 == step_count {
            return counts[0].0.to_owned();
        }
    }
    counts
        .iter()
        .map(|(outcome, count)| format!("{} {}", js_number_text(Some(&Value::from(*count))), outcome))
        .collect::<Vec<_>>()
        .join(", ")
}

/// TS `toolStepsHistoryText` (summary form unless `full`).
pub fn tool_steps_history_text(steps: &Value, full: bool) -> String {
    let Some(all) = steps.as_array() else {
        return String::new();
    };
    let valid: Vec<&Value> = all
        .iter()
        .filter(|step| step.get("label").is_some_and(Value::is_string))
        .collect();
    if valid.is_empty() {
        return String::new();
    }
    let shown: &[&Value] = if full { &valid } else { &valid[..valid.len().min(TOOL_STEP_MAX_LINES)] };
    let mut lines: Vec<String> = Vec::with_capacity(shown.len() + 1);
    for step in shown {
        let label = field_text(step, "label");
        let name = if !full && label.chars().count() > TOOL_STEP_LABEL_MAX_CHARS {
            format!("{}…", slice_well_formed(label, TOOL_STEP_LABEL_MAX_CHARS))
        } else {
            label.to_owned()
        };
        let counted = match step.get("count").and_then(Value::as_f64) {
            Some(count) if count > 1.0 => {
                format!("{name} ×{}", js_number_text(step.get("count")))
            }
            _ => name,
        };
        let outcome = tool_step_outcome_text(step);
        let label_line = if outcome.is_empty() {
            counted
        } else {
            format!("{counted} ({outcome})")
        };
        let whole = collapse_whitespace(field_text(step, "note"));
        let note = if !full && whole.chars().count() > TOOL_STEP_NOTE_MAX_CHARS {
            format!("{}…", slice_well_formed(&whole, TOOL_STEP_NOTE_MAX_CHARS))
        } else {
            whole
        };
        if note.is_empty() {
            lines.push(format!("- {label_line}"));
        } else {
            lines.push(format!("- {label_line}: {note}"));
        }
    }
    let hidden = valid.len() - shown.len();
    if hidden > 0 {
        lines.push(format!("- …and {hidden} more"));
    }
    format!("[tool calls this reply made]\n{}", lines.join("\n"))
}

fn is_secret_ask_block(block: &Value) -> bool {
    field_text(block, "kind") == "ask"
        && field_text(block, "input") == "secret"
        && !truthy(block.get("approvalEffectId"))
}

fn is_question_ask_block(block: &Value) -> bool {
    field_text(block, "kind") == "ask"
        && !is_secret_ask_block(block)
        && !truthy(block.get("approvalEffectId"))
        && !truthy(block.get("instructionUpdate"))
}

/// TS `isApprovalAskBlock` (`action-approval.ts`).
fn is_approval_ask_block(block: &Value) -> bool {
    if field_text(block, "kind") != "ask"
        || !truthy(block.get("approvalEffectId"))
    {
        return false;
    }
    let Some(actions) = block.get("actions").and_then(Value::as_array) else {
        return false;
    };
    if actions.is_empty() {
        return false;
    }
    let ids: Vec<&str> = actions
        .iter()
        .map(|action| field_text(action, "id"))
        .collect();
    ids.contains(&"allow")
        && ids.contains(&"deny")
        && ids
            .iter()
            .all(|id| matches!(*id, "allow" | "always" | "deny"))
}

/// Escape a closing draft tag inside a question draft, as
/// TS's `/<\s*\/\s*draft\s*>/gi` replace does.
fn escape_draft_close(detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(detail.len());
    let mut index = 0;
    let mut copied = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let mut cursor = index + 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            if cursor < bytes.len() && bytes[cursor] == b'/' {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                if lower[cursor..].starts_with("draft") {
                    let mut end = cursor + 5;
                    while end < bytes.len() && bytes[end].is_ascii_whitespace() {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == b'>' {
                        out.push_str(&detail[copied..index]);
                        out.push_str("&lt;/draft&gt;");
                        index = end + 1;
                        copied = index;
                        continue;
                    }
                }
            }
        }
        index += detail[index..].chars().next().map(char::len_utf8).unwrap_or(1);
    }
    out.push_str(&detail[copied..]);
    out
}

fn ask_history_text(block: &Value) -> String {
    let detail = if truthy(block.get("detail"))
        && !is_approval_ask_block(block)
        && !is_secret_ask_block(block)
    {
        format!("\n<draft>\n{}\n</draft>", escape_draft_close(field_text(block, "detail")))
    } else {
        String::new()
    };
    let mut options = String::new();
    if is_question_ask_block(block) {
        let actions: Vec<&Value> = block
            .get("actions")
            .and_then(Value::as_array)
            .map(|actions| {
                actions
                    .iter()
                    .filter(|action| field_text(action, "id") != AGENT_IMPORT_ASK_ACTION_ID)
                    .collect()
            })
            .unwrap_or_default();
        for (index, action) in actions.iter().enumerate() {
            let letter = char::from_u32(65 + index as u32).unwrap_or('?');
            options.push_str(&format!(
                "\n{letter}. {}",
                collapse_whitespace(field_text(action, "label"))
            ));
        }
    }
    let text = field_text(block, "text");
    let question = format!("{text}{options}{detail}");
    let answered = field_text(block, "status") == "answered"
        && block.get("answer").is_some_and(Value::is_string)
        && !field_text(block, "answer").is_empty();
    if !answered {
        return question;
    }
    let answer = field_text(block, "answer");
    let choice = block
        .get("actions")
        .and_then(Value::as_array)
        .and_then(|actions| {
            actions
                .iter()
                .find(|action| field_text(action, "id") == answer)
        })
        .map(|action| field_text(action, "label"))
        .unwrap_or(answer);
    format!("{question}\nAnswer: {choice}")
}

/// TS `blockHistoryText`: one block as the model reads it
/// again in history; empty when the block says nothing.
pub fn block_history_text(block: &Value) -> String {
    match field_text(block, "kind") {
        "text" => field_text(block, "text").to_owned(),
        "feedback_receipt" => {
            let mut copy = block.as_object().cloned().unwrap_or_default();
            copy.insert(
                "status".to_owned(),
                Value::String("submitted".to_owned()),
            );
            serde_json::to_string(&Value::Object(copy)).unwrap_or_default()
        }
        "steps" => tool_steps_history_text(
            block.get("steps").unwrap_or(&Value::Null),
            false,
        ),
        "chart" => format!("[chart: {}]", field_text(block, "name")),
        "products" => format!(
            "[products: {}]",
            product_text_lines(block).join("; ")
        ),
        "app" => format!(
            "[app: {} showed {}]",
            field_text(block, "server"),
            field_text(block, "tool")
        ),
        "image" => {
            if truthy(block.get("skipModel")) {
                format!(
                    "[image: {} (skipped by the sender)]",
                    field_text(block, "name")
                )
            } else {
                format!("[image: {}]", field_text(block, "name"))
            }
        }
        "page" => format!(
            "[page: {} (pageId {}, version {})]",
            field_text(block, "title"),
            field_text(block, "pageId"),
            js_number_text(block.get("version"))
        ),
        "file" => format!(
            "[file: {} ({}, {} bytes)]",
            field_text(block, "name"),
            field_text(block, "mimeType"),
            js_number_text(block.get("size"))
        ),
        "bot_message_received" => format!(
            "[from {}] {}",
            field_text(block, "fromBotName"),
            field_text(block, "text")
        ),
        "bot_message_sent" => format!(
            "[to {}] {}",
            field_text(block, "toBotName"),
            field_text(block, "text")
        ),
        "channel_message" => format!(
            "[from {}] {}",
            field_text(block, "fromLabel"),
            field_text(block, "text")
        ),
        "handoff" => format!(
            "[handoff {} -> {}] {}",
            field_text(block, "fromBotId"),
            field_text(block, "toBotId"),
            field_text(block, "text")
        ),
        "ask" => ask_history_text(block),
        "call_request" => {
            let outcome = match field_text(block, "status") {
                "ringing" => "still ringing",
                "answered" => "the user answered",
                "declined" => "the user declined it",
                "missed" => "the user did not answer",
                _ => "",
            };
            let mut rendered = format!(
                "[you called the user about: {}; {}]",
                field_text(block, "reason"),
                outcome
            );
            if field_text(block, "status") == "answered" {
                rendered.push_str(&format!("\n{}", field_text(block, "opening")));
            }
            rendered
        }
        "phone_call" => {
            let state = if field_text(block, "status") == "ended" {
                let reason = block
                    .get("endReason")
                    .and_then(Value::as_str)
                    .filter(|reason| !reason.is_empty())
                    .unwrap_or("completed");
                format!("ended ({reason})")
            } else {
                field_text(block, "status").to_owned()
            };
            format!(
                "[you phoned {} about: {}; call {} {}]",
                field_text(block, "toLabel"),
                field_text(block, "goal"),
                field_text(block, "callId"),
                state
            )
        }
        "tool_question" => {
            let outcome = match field_text(block, "status") {
                "pending" => "waiting for the user",
                "accepted" => "the user answered",
                "declined" => "the user declined",
                "expired" => "the user did not answer",
                _ => "",
            };
            format!(
                "[{} asked the user a question during a tool call; {}]",
                block.get("question")
                    .and_then(|question| question.get("source"))
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                outcome
            )
        }
        _ => match block.get("text") {
            Some(Value::String(text)) => text.clone(),
            _ => String::new(),
        },
    }
}

/// TS `blocksToAgentHistoryText`.
pub fn blocks_to_agent_history_text(blocks: &[Value]) -> String {
    blocks
        .iter()
        .map(block_history_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_and_channel_blocks() {
        assert_eq!(block_history_text(&json!({"kind": "text", "text": "hello"})), "hello");
        assert_eq!(
            block_history_text(&json!({"kind": "channel_message", "fromLabel": "Ana", "text": "hi"})),
            "[from Ana] hi"
        );
        assert_eq!(block_history_text(&json!({"kind": "card", "lines": []})), "");
        assert_eq!(
            blocks_to_agent_history_text(&[
                json!({"kind": "text", "text": "a"}),
                json!({"kind": "card", "lines": []}),
                json!({"kind": "text", "text": "b"}),
            ]),
            "a\nb"
        );
    }

    #[test]
    fn steps_outcomes_and_caps() {
        let block = json!({"kind": "steps", "steps": [
            {"label": "Shell", "count": 2, "outcomes": {"succeeded": 2}, "note": "ran  things\n now"},
            {"label": "Fetch", "count": 3, "outcomes": {"succeeded": 1, "failed": 2}},
            {"note": "no label"},
        ]});
        assert_eq!(
            block_history_text(&block),
            "[tool calls this reply made]\n- Shell ×2 (succeeded): ran things now\n- Fetch ×3 (1 succeeded, 2 failed)"
        );
        let many = json!({"kind": "steps", "steps": (0..41).map(|_| json!({"label": "S", "count": 1})).collect::<Vec<_>>()});
        let text = block_history_text(&many);
        assert!(text.ends_with("- …and 1 more"), "{text}");
        assert_eq!(text.lines().count(), 42);
    }

    #[test]
    fn ask_options_answer_and_secret_detail() {
        let block = json!({"kind": "ask", "text": "Pick?", "status": "answered", "answer": "b",
            "detail": "draft </DRAFT > here",
            "actions": [
                {"id": "agent-import", "label": "Import"},
                {"id": "a", "label": "One  option"},
                {"id": "b", "label": "Two"},
            ]});
        assert_eq!(
            block_history_text(&block),
            "Pick?\nA. One option\nB. Two\n<draft>\ndraft &lt;/draft&gt; here\n</draft>\nAnswer: Two"
        );
        let secret = json!({"kind": "ask", "text": "Password?", "input": "secret", "detail": "never shown"});
        assert_eq!(block_history_text(&secret), "Password?");
    }

    #[test]
    fn receipt_and_misc_kinds() {
        let receipt = block_history_text(&json!({"kind": "feedback_receipt", "status": "pending", "x": 1}));
        let parsed: Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(parsed["status"], json!("submitted"));
        assert_eq!(
            block_history_text(&json!({"kind": "page", "title": "T", "pageId": "p1", "version": 3})),
            "[page: T (pageId p1, version 3)]"
        );
        assert_eq!(
            block_history_text(&json!({"kind": "image", "name": "cat.png", "skipModel": true})),
            "[image: cat.png (skipped by the sender)]"
        );
        assert_eq!(
            block_history_text(&json!({"kind": "tool_question", "status": "pending", "question": {"source": "crm"}})),
            "[crm asked the user a question during a tool call; waiting for the user]"
        );
    }
}
