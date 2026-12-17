//! The chat export as Markdown (ORG-31 step 4): TS
//! `apps/api/src/threads/chat-export.ts` — each block
//! kind's lines as the chat shows them, over the same
//! `history_message_text` the model history uses.

use rakazo_contracts::threads::ThreadMessage;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use unicode_normalization::UnicodeNormalization as _;
use unicode_properties::{UnicodeGeneralCategory as _, general_category::GeneralCategoryGroup};

use crate::content_rows::history_message_text;

/// Bounds the history one export holds (X2).
pub const EXPORT_MAX_MESSAGES: usize = 20_000;

/// A dismissed onboarding choice answer (X ask/choice rows).
pub const FOCUS_DISMISSED_ANSWER_ID: &str = "_dismissed";

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `ada-chat.md`: the chat's name in any script, `chat.md`
/// when it has no letters or digits (X1).
pub fn chat_export_file_name(name: &str) -> String {
    let lowered: String = name.nfkc().collect::<String>().to_lowercase();
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in lowered.chars() {
        let kept = matches!(
            ch.general_category_group(),
            GeneralCategoryGroup::Letter
                | GeneralCategoryGroup::Mark
                | GeneralCategoryGroup::Number
        );
        if kept {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    // JS `slice(0, 80)` counts UTF-16 units; clamp at a char boundary.
    let mut units = 0usize;
    let mut cut = slug.len();
    for (index, ch) in slug.char_indices() {
        let width = ch.len_utf16();
        if units + width > 80 {
            cut = index;
            break;
        }
        units += width;
    }
    slug.truncate(cut);
    if slug.is_empty() {
        "chat.md".to_owned()
    } else {
        format!("{slug}-chat.md")
    }
}

fn status_mark(status: &str) -> Option<&'static str> {
    Some(match status {
        "connected" | "saved" | "finished" | "accepted" => "✓",
        "declined"
        | "dismissed"
        | "missed"
        | "failed"
        | "cancelled"
        | "expired"
        | "archived"
        | "deleted" => "✕",
        _ => return None,
    })
}

fn status_text<T: serde::Serialize>(status: &T) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn titled(glyph: &str, title: &str, status: Option<&str>) -> String {
    let head = format!("{glyph} **{}**", one_line(title));
    match status.and_then(status_mark) {
        Some(mark) => format!("{head} {mark}"),
        None => head,
    }
}

fn option_line(letter: &str, label: &str, chosen: bool) -> String {
    format!("- [{}] {letter}. {}", if chosen { "x" } else { " " }, one_line(label))
}

fn ask_option_letter(index: usize) -> String {
    char::from_u32(65 + index as u32)
        .map(|c| c.to_string())
        .unwrap_or_default()
}

fn format_compact_duration(duration_ms: i64) -> Option<String> {
    if duration_ms < 0 {
        return None;
    }
    if duration_ms < 1_000 {
        return Some(format!("{duration_ms}ms"));
    }
    if duration_ms < 10_000 {
        let seconds = ((duration_ms as f64) / 100.0).round() / 10.0;
        return Some(if seconds.fract() == 0.0 {
            format!("{}s", seconds as i64)
        } else {
            format!("{seconds:.1}s")
        });
    }
    if duration_ms < 60_000 {
        return Some(format!("{}s", (duration_ms as f64 / 1000.0).round() as i64));
    }
    let total_seconds = (duration_ms as f64 / 1000.0).round() as i64;
    Some(format!("{}m {:02}s", total_seconds / 60, total_seconds % 60))
}

fn resolve_ask_choice<'a>(
    answer: &str,
    actions: &[&'a rakazo_contracts::threads_message_blocks::AskAction],
) -> Option<&'a rakazo_contracts::threads_message_blocks::AskAction> {
    if actions.is_empty() {
        return None;
    }
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(by_id) = actions.iter().find(|a| a.id == trimmed) {
        return Some(*by_id);
    }
    let lower = trimmed.to_lowercase();
    actions
        .iter()
        .find(|a| a.label.trim().to_lowercase() == lower)
        .copied()
}

fn conversation(block: &MessageBlock) -> Vec<String> {
    let one = serde_json::to_value(block).unwrap_or(serde_json::Value::Null);
    vec![history_message_text(&serde_json::Value::Array(vec![one]))]
}

struct AskView<'a> {
    text: &'a str,
    status: Option<&'a rakazo_contracts::threads_message_blocks::AskStatus>,
    answer: Option<&'a str>,
    answer_message_id: Option<&'a str>,
    approval_effect_id: Option<&'a str>,
    instruction_update: bool,
    is_secret: bool,
    dismissed: bool,
    expired: bool,
    actions: Option<&'a [rakazo_contracts::threads_message_blocks::AskAction]>,
}

fn ask_lines(view: AskView<'_>) -> Vec<String> {
    let AskView {
        text,
        status,
        answer,
        answer_message_id,
        approval_effect_id,
        instruction_update,
        is_secret,
        dismissed,
        expired,
        actions,
    } = view;
    let closed = dismissed || expired;
    // A secret card shows only what it asks for (X3).
    if is_secret && approval_effect_id.is_none() {
        let mark = if closed {
            " ✕"
        } else if matches!(status, Some(rakazo_contracts::threads_message_blocks::AskStatus::Answered)) {
            " ✓"
        } else {
            ""
        };
        return vec![format!("🔒 {}{mark}", one_line(text))];
    }
    let answer = if matches!(status, Some(rakazo_contracts::threads_message_blocks::AskStatus::Answered)) && !closed {
        answer
    } else {
        None
    };
    let kept: Vec<&rakazo_contracts::threads_message_blocks::AskAction> = actions
        .unwrap_or(&[])
        .iter()
        .filter(|a| a.id != rakazo_contracts::threads_message_blocks::AGENT_IMPORT_ASK_ACTION_ID)
        .collect();
    let chosen = answer.and_then(|a| resolve_ask_choice(a, &kept));
    let shown_text = if closed {
        format!("~~{}~~", one_line(text))
    } else {
        text.to_owned()
    };
    let is_question = approval_effect_id.is_none() && !instruction_update;
    if is_question {
        let typed = match (answer, chosen, answer_message_id) {
            (Some(a), None, None) => format!("> {}", one_line(a)),
            _ => String::new(),
        };
        let options = kept
            .iter()
            .enumerate()
            .map(|(index, action)| {
                option_line(
                    &ask_option_letter(index),
                    &action.label,
                    chosen.is_some_and(|c| c.id == action.id),
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        return vec![shown_text, options, typed];
    }
    match chosen {
        None => vec![shown_text],
        Some(choice) => vec![
            shown_text,
            format!(
                "{} {}",
                if choice.id == "deny" { "✕" } else { "✓" },
                one_line(&choice.label)
            ),
        ],
    }
}

fn routine_change_mark(change: &rakazo_contracts::threads_message_blocks::RoutineEventChange) -> &'static str {
    use rakazo_contracts::threads_message_blocks::RoutineEventChange as C;
    match change {
        C::Created => "+",
        C::Updated => "✎",
        C::Enabled => "▶",
        C::Disabled => "⏸",
        C::Deleted => "✕",
        C::Ended => "■",
    }
}

fn block_lines(block: &MessageBlock) -> Vec<String> {
    use rakazo_contracts::threads_message_blocks::MessageBlock as B;
    match block {
        B::Text { .. }
        | B::ChannelMessage { .. }
        | B::BotMessageSent { .. }
        | B::BotMessageReceived { .. }
        | B::Handoff { .. }
        | B::Subagent { .. } => conversation(block),
        B::Ask {
            text,
            status,
            answer,
            answer_message_id,
            approval_effect_id,
            instruction_update,
            input,
            dismissed,
            expired,
            actions,
            ..
        } => ask_lines(AskView {
            text,
            status: status.as_ref(),
            answer: answer.as_deref(),
            answer_message_id: answer_message_id.as_deref(),
            approval_effect_id: approval_effect_id.as_deref(),
            instruction_update: instruction_update.is_some(),
            is_secret: matches!(
                input,
                Some(rakazo_contracts::threads_message_blocks::AskInputKind::Secret)
            ),
            dismissed: dismissed.is_some(),
            expired: expired.is_some(),
            actions: actions.as_deref(),
        }),
        B::Choice {
            question,
            subtitle,
            options,
            answer_id,
        } => {
            if answer_id.as_deref() == Some(FOCUS_DISMISSED_ANSWER_ID) {
                Vec::new()
            } else {
                vec![
                    question.clone(),
                    subtitle.clone().unwrap_or_default(),
                    options
                        .iter()
                        .map(|choice| {
                            option_line(
                                &choice.letter,
                                &choice.label,
                                answer_id.as_deref() == Some(choice.id.as_str()),
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n"),
                ]
            }
        }
        B::ToolQuestion { question, status, .. } => {
            let source = question.get("source").and_then(serde_json::Value::as_str).unwrap_or_default();
            let message = question.get("message").and_then(serde_json::Value::as_str).unwrap_or_default();
            vec![format!(
                "**{}** {} {}",
                one_line(source),
                one_line(message),
                status_mark(&status_text(status)).unwrap_or_default()
            )]
        }
        B::Card { lines } => vec![lines
            .iter()
            .map(|line| format!("✓ **{}** → {}", one_line(&line.k), one_line(&line.v)))
            .collect::<Vec<_>>()
            .join("\n")],
        B::Products { items } => vec![rakazo_core::messages::product_text::product_text_lines(
            &serde_json::json!({"items": items}),
        )
        .iter()
        .map(|line| format!("- {line}"))
        .collect::<Vec<_>>()
        .join("\n")],
        B::Page { title, .. } => vec![titled("📄", title, None)],
        B::Chart { name, .. } => vec![titled("📊", name, None)],
        B::SkillDraft { name, goal, status, .. } => {
            vec![titled("📋", name, Some(&status_text(status))), goal.clone()]
        }
        B::RoutineEvent { change, name, .. } => {
            vec![format!("{} {}", titled("↻", name, None), routine_change_mark(change))]
        }
        B::CallRequest { reason, opening, status, .. } => vec![
            format!("📞 {} {}", one_line(reason), status_mark(&status_text(status)).unwrap_or_default()),
            if status_text(status) == "answered" {
                opening.clone()
            } else {
                String::new()
            },
        ],
        B::VoiceCall { duration_seconds, .. } => vec![match duration_seconds {
            Some(seconds) => format_compact_duration(seconds * 1000)
                .map(|d| format!("📞 {d}"))
                .unwrap_or_default(),
            None => String::new(),
        }],
        B::PhoneCall { to_label, goal, outcome, .. } => vec![
            format!("📞 {}: {}", one_line(to_label), one_line(goal)),
            outcome.clone().unwrap_or_default(),
        ],
        B::McpApproval { name, status, .. } => vec![titled("🔌", name, Some(&status_text(status)))],
        B::AppConnect { name, status, .. } => vec![titled("🔌", name, Some(&status_text(status)))],
        B::Connect { name, status, .. } => vec![titled("🔌", name, Some(&status_text(status)))],
        B::ChildBot { name, status, .. } => {
            vec![format!("@{} {}", one_line(name), status_mark(&status_text(status)).unwrap_or_default())]
        }
        B::CloudAgent { title, status, pr_url, url, .. } => vec![
            titled("💻", title, Some(&status_text(status))),
            pr_url.clone().unwrap_or_else(|| url.clone()),
        ],
        B::FeedbackReceipt { description, .. } => vec![format!("✓ {description}")],
        B::Meta { text } => vec![format!("_{}_", one_line(text))],
        B::File { .. }
        | B::Image { .. }
        | B::Progress { .. }
        | B::Steps { .. }
        | B::Computer { .. }
        | B::App { .. }
        | B::Delivery
        | B::ImportSetup { .. } => Vec::new(),
    }
}

fn block_markdown(block: &MessageBlock) -> String {
    block_lines(block)
        .iter()
        .map(|part| {
            // TS regex ^(\s*\n)+ then trimEnd: drop leading blank lines,
            // keeping the last line's own indentation.
            let mut rest = part.as_str();
            loop {
                let after_spaces = rest.trim_start_matches([' ', '\t', '\r']);
                match after_spaces.strip_prefix('\n') {
                    Some(after) => rest = after,
                    None => break,
                }
            }
            rest.trim_end().to_owned()
        })
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn is_delivery_message(blocks: &[MessageBlock]) -> bool {
    blocks.iter().any(|b| matches!(b, MessageBlock::Delivery))
}

fn is_peer_receipt_blocks(blocks: &[MessageBlock]) -> bool {
    blocks.iter().any(|b| {
        matches!(
            b,
            MessageBlock::BotMessageSent { .. } | MessageBlock::BotMessageReceived { .. }
        )
    })
}

/// The chat as Markdown, oldest first (X4): skipping
/// delivery and peer-receipt messages, each message's
/// sender, time and block lines, then its files.
pub fn chat_markdown(
    title: &str,
    messages: &[ThreadMessage],
    bot_name: &dyn Fn(Option<&str>) -> Option<String>,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    for message in messages {
        if is_delivery_message(&message.blocks) || is_peer_receipt_blocks(&message.blocks) {
            continue;
        }
        let text = message
            .blocks
            .iter()
            .map(block_markdown)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        let files: Vec<String> = message
            .blocks
            .iter()
            .filter_map(|block| match block {
                MessageBlock::File { name, .. } | MessageBlock::Image { name, .. } => {
                    Some(format!("- {name}"))
                }
                _ => None,
            })
            .collect();
        if text.is_empty() && files.is_empty() {
            continue;
        }
        let sender = match message.role {
            rakazo_contracts::threads_message_blocks::MessageRole::User => message
                .author
                .as_ref()
                .map(|author| author.name.clone()),
            _ => bot_name(message.bot_id.as_deref()),
        }
        .unwrap_or_else(|| "—".to_owned());
        let time = format!("{} UTC", message.created_at.get(..16).unwrap_or(&message.created_at).replace('T', " "));
        sections.push(
            [
                format!("**{}** · {time}", one_line(&sender)),
                text,
                files.join("\n"),
            ]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        );
    }
    let mut parts = vec![format!("# {}", one_line(title))];
    parts.extend(sections);
    format!("{}\n", parts.join("\n\n"))
}
