//! Text-only message replay from attachments.ts. Stored cards need no tool or
//! artifact lookup to render.

use std::fmt::Write;

use rakazo_adapters::context::truncate_plain_text;
use serde_json::Value;

const TOOL_STEP_NOTE_MAX_CHARS: i64 = 300;
const TOOL_STEP_LABEL_MAX_CHARS: i64 = 80;
const TOOL_STEP_MAX_LINES: usize = 40;
const IMPORT_ACTION_ID: &str = "agent-import";

pub(super) fn field<'a>(block: &'a Value, key: &str) -> &'a str {
    block[key].as_str().unwrap_or_default()
}

pub(super) fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}

pub(super) fn render(blocks: &[Value]) -> String {
    blocks
        .iter()
        .filter_map(block_text)
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn block_text(block: &Value) -> Option<String> {
    let get = |key| field(block, key);
    let name = get("name");
    let result = match get("kind") {
        "" => return None,
        "file" => format!(
            "[file: {name} ({}, {} bytes)]",
            get("mimeType"),
            block["size"].as_u64()?
        ),
        "image" if block["skipModel"].as_bool() == Some(true) => {
            format!("[image: {name} (skipped by the sender)]")
        }
        "image" => format!("[image: {name}]"),
        "page" => format!(
            "[page: {} (pageId {}, version {})]",
            get("title"),
            get("pageId"),
            block["version"].as_u64()?
        ),
        "chart" => format!("[chart: {name}]"),
        "app" => format!("[app: {} showed {}]", get("server"), get("tool")),
        "products" => format!("[products: {}]", products_text(&block["items"])),
        "bot_message_received" => format!("[from {}] {}", get("fromBotName"), get("text")),
        "bot_message_sent" => format!("[to {}] {}", get("toBotName"), get("text")),
        "channel_message" => format!("[from {}] {}", get("fromLabel"), get("text")),
        "handoff" => format!(
            "[handoff {} -> {}] {}",
            get("fromBotId"),
            get("toBotId"),
            get("text")
        ),
        "ask" => ask_text(block),
        "steps" => steps_text(&block["steps"]),
        "call_request" => {
            let (outcome, opening) = match get("status") {
                "ringing" => ("still ringing", None),
                "answered" => ("the user answered", Some(get("opening"))),
                "declined" => ("the user declined it", None),
                "missed" => ("the user did not answer", None),
                _ => return None,
            };
            let mut text = format!("[you called the user about: {}; {outcome}]", get("reason"));
            if let Some(opening) = opening {
                let _ = write!(text, "\n{opening}");
            }
            text
        }
        "phone_call" => {
            let state = match get("status") {
                "ended" => format!(
                    "ended ({})",
                    block["endReason"].as_str().unwrap_or("completed")
                ),
                status => status.to_owned(),
            };
            format!(
                "[you phoned {} about: {}; call {} {state}]",
                get("toLabel"),
                get("goal"),
                get("callId")
            )
        }
        "tool_question" => {
            let outcome = match get("status") {
                "pending" => "waiting for the user",
                "accepted" => "the user answered",
                "declined" => "the user declined it",
                "expired" => "the user did not answer",
                _ => return None,
            };
            format!(
                "[{} asked the user a question during a tool call; {outcome}]",
                field(&block["question"], "source")
            )
        }
        "feedback_receipt" => {
            let mut shown = block.clone();
            shown["status"] = Value::String("submitted".into());
            shown.to_string()
        }
        _ => block["text"].as_str()?.to_owned(),
    };
    Some(result)
}

fn clip(text: &str, limit: i64) -> String {
    let clipped = truncate_plain_text(text, limit);
    if clipped.len() < text.len() {
        format!("{clipped}…")
    } else {
        clipped
    }
}

fn steps_text(value: &Value) -> String {
    let valid = items(value).iter().filter(|step| step["label"].is_string());
    let mut lines = valid
        .clone()
        .take(TOOL_STEP_MAX_LINES)
        .map(|step| {
            let label = clip(field(step, "label"), TOOL_STEP_LABEL_MAX_CHARS);
            let count = step["count"].as_u64().unwrap_or_default();
            let counted = if count > 1 {
                format!("{label} ×{count}")
            } else {
                label
            };
            let outcomes = ["succeeded", "failed", "stopped"]
                .into_iter()
                .filter_map(|name| {
                    let total = step["outcomes"][name].as_u64()?;
                    (total > 0).then_some((name, total))
                })
                .collect::<Vec<_>>();
            let outcome = match outcomes.as_slice() {
                [(name, total)] if *total == count => (*name).to_owned(),
                _ => outcomes
                    .iter()
                    .map(|(name, total)| format!("{total} {name}"))
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            let mut line = format!("- {counted}");
            if !outcome.is_empty() {
                let _ = write!(line, " ({outcome})");
            }
            let note = field(step, "note")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            if !note.is_empty() {
                let _ = write!(line, ": {}", clip(&note, TOOL_STEP_NOTE_MAX_CHARS));
            }
            line
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return String::new();
    }
    let hidden = valid.count().saturating_sub(TOOL_STEP_MAX_LINES);
    if hidden > 0 {
        lines.push(format!("- …and {hidden} more"));
    }
    format!("[tool calls this reply made]\n{}", lines.join("\n"))
}

fn products_text(value: &Value) -> String {
    items(value)
        .iter()
        .filter_map(|item| {
            let flat = |key| {
                field(item, key)
                    .split(|c: char| c.is_whitespace() || c.is_control())
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
                    .replace(
                        [
                            '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202b}', '\u{202c}',
                            '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}', '\u{2069}',
                        ],
                        "",
                    )
            };
            let mut title = flat("title");
            if title.is_empty() {
                return None;
            }
            let variant = flat("variant");
            if !variant.is_empty() {
                let _ = write!(title, " ({variant})");
            }
            let price = flat("price");
            let stock = if item["inStock"].as_bool() == Some(false) {
                "out of stock"
            } else {
                ""
            };
            let details = [price.as_str(), stock]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            if !details.is_empty() {
                let _ = write!(title, ": {details}");
            }
            for detail in [flat("store"), flat("href")] {
                if !detail.is_empty() {
                    let _ = write!(title, " ({detail})");
                }
            }
            Some(title)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

fn ask_text(block: &Value) -> String {
    let mut text = field(block, "text").to_owned();
    let secret = field(block, "input") == "secret";
    let question = !secret
        && field(block, "approvalEffectId").is_empty()
        && block["instructionUpdate"].is_null();
    let options = items(&block["actions"]);
    if question {
        for (index, option) in options
            .iter()
            .filter(|option| field(option, "id") != IMPORT_ACTION_ID)
            .enumerate()
        {
            let letter = char::from_u32(u32::from('A') + index as u32).unwrap_or('?');
            let label = field(option, "label")
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let _ = write!(text, "\n{letter}. {label}");
        }
        let detail = field(block, "detail");
        if !detail.is_empty() {
            let _ = write!(text, "\n<draft>\n{}\n</draft>", escape_draft_end(detail));
        }
    }
    let answer = field(block, "answer");
    if !secret && field(block, "status") == "answered" && !answer.is_empty() {
        let shown = options
            .iter()
            .find(|option| field(option, "id") == answer)
            .map_or(answer, |option| field(option, "label"));
        let _ = write!(text, "\nAnswer: {shown}");
    }
    text
}

fn escape_draft_end(text: &str) -> String {
    let mut rest = text;
    let mut escaped = String::new();
    while let Some(start) = rest.find('<') {
        escaped.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let close = after
            .trim_start()
            .strip_prefix('/')
            .map(str::trim_start)
            .and_then(|tag| {
                let name = tag.get(..5)?;
                name.eq_ignore_ascii_case("draft").then_some(())?;
                let tail = tag[5..].trim_start().strip_prefix('>')?;
                Some(tail)
            });
        if let Some(tail) = close {
            escaped.push_str("&lt;/draft&gt;");
            rest = tail;
        } else {
            escaped.push('<');
            rest = after;
        }
    }
    escaped.push_str(rest);
    escaped
}
