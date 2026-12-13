//! Pure history assembly from run-assembly-history.ts and history-speakers.ts.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, SecondsFormat, Utc};
use rakazo_adapters::context::{
    CompactedHistoryMessage, format_compacted_summary, select_compacted_history,
    truncate_plain_text,
};
use rakazo_adapters::{HistoryMessage, HistoryRole};
use rakazo_contracts::threads::utf16_len;
use serde_json::Value;

use super::{blocks, reply::Reply};

pub(super) const ROUTINE_RECENT_MESSAGES: i64 = 10;
pub(super) const ROUTINE_EARLIER_RESULTS: i64 = 2;
const ROUTINE_REPLAY_MESSAGE_MAX_CHARS: i64 = 2_000;
const ROUTINE_RECENT_HISTORY_MAX_CHARS: usize = 16_000;
const ROUTINE_CLIPPED: &str = "\n[clipped]";
pub(super) const PARTIAL_REPLY_PREFIX: &str = "partial-reply:";
const PARTIAL_REPLY_NOTE: &str = "[Automated message from Rakazo, not from the user] This reply was cut off by an error before it was finished.";
const PERSON_NAME_MAX: usize = 64;
const USER_SPEAKER: &str = "User";
const UNKNOWN_BOT_SPEAKER: &str = "another bot";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum HistoryReach {
    All,
    Recent,
    None,
}

pub(super) struct Message {
    pub id: String,
    pub seq: i32,
    pub role: HistoryRole,
    pub bot_id: Option<String>,
    pub bot_name: Option<String>,
    pub author_name: Option<String>,
    pub at: DateTime<Utc>,
    pub blocks: Vec<Value>,
    pub reply: Reply,
    pub waiting: bool,
    pub partial: bool,
    pub earlier_result: bool,
}

pub(super) struct History {
    pub messages: Vec<HistoryMessage>,
    pub used_summary: bool,
    pub previous: Option<DateTime<Utc>>,
}

pub(super) fn assemble_history(
    rows: &[Message],
    self_bot: &str,
    named: bool,
    reach: HistoryReach,
    summary: Option<&str>,
    cursor: Option<i32>,
) -> History {
    let mut history = History {
        messages: Vec::new(),
        used_summary: false,
        previous: None,
    };
    if reach == HistoryReach::None {
        return history;
    }
    let mapped: Vec<_> = rows
        .iter()
        .map(|row| {
            let mut content = if row.waiting {
                String::new()
            } else {
                row.reply.render(&row.blocks, row.role)
            };
            if named || row.role == HistoryRole::System {
                content = neutralize_labels(&content);
            }
            if row.partial {
                content.push_str("\n\n");
                content.push_str(PARTIAL_REPLY_NOTE);
            }
            if reach == HistoryReach::Recent
                && utf16_len(&content) > ROUTINE_REPLAY_MESSAGE_MAX_CHARS as usize
            {
                content = truncate_plain_text(
                    &content,
                    ROUTINE_REPLAY_MESSAGE_MAX_CHARS - ROUTINE_CLIPPED.len() as i64,
                );
                content.push_str(ROUTINE_CLIPPED);
            }
            CompactedHistoryMessage {
                seq: i64::from(row.seq),
                role: row.role,
                content,
                waiting: row.waiting,
            }
        })
        .collect();
    history.previous = rows
        .iter()
        .filter(|row| !row.waiting)
        .map(|row| row.at)
        .max();
    let selected = select_compacted_history(&mapped, summary, cursor.map(i64::from));
    if let (Some(summary), Some(cursor)) = (selected.summary, cursor) {
        history.used_summary = true;
        history.messages.push(history_message(
            HistoryRole::User,
            format_compacted_summary(&summary, i64::from(cursor)),
        ));
    }

    let by_seq: HashMap<_, _> = rows.iter().map(|row| (i64::from(row.seq), row)).collect();
    let routine_keep =
        (reach == HistoryReach::Recent).then(|| routine_replay(&selected.history, &by_seq));
    for entry in selected.history {
        if routine_keep
            .as_ref()
            .is_some_and(|keep| !keep.contains(&entry.seq))
        {
            continue;
        }
        let row = by_seq[&entry.seq];
        let speaker = named.then(|| speaker(row, self_bot)).flatten();
        if entry.content.trim().is_empty()
            && (entry.role == HistoryRole::System
                || entry.role == HistoryRole::Assistant && speaker.is_none())
        {
            continue;
        }
        let mut item = history_message(entry.role, entry.content);
        item.id = Some(row.id.clone());
        item.created_at = Some(row.at.to_rfc3339_opts(SecondsFormat::Millis, true));
        item.speaker = speaker;
        history.messages.push(item);
    }
    history
}

fn routine_replay(
    messages: &[CompactedHistoryMessage],
    by_seq: &HashMap<i64, &Message>,
) -> HashSet<i64> {
    let mut remaining = ROUTINE_RECENT_HISTORY_MAX_CHARS;
    let mut keep = HashSet::new();
    // Keep owner decisions first, then the newest replies and the separate routine results.
    for message in messages
        .iter()
        .rev()
        .filter(|message| message.role == HistoryRole::User)
        .chain(
            messages
                .iter()
                .rev()
                .filter(|message| message.role != HistoryRole::User),
        )
    {
        if by_seq[&message.seq].earlier_result {
            keep.insert(message.seq);
        } else if let Some(left) = remaining.checked_sub(utf16_len(&message.content)) {
            keep.insert(message.seq);
            remaining = left;
        }
    }
    keep
}

fn history_message(role: HistoryRole, content: String) -> HistoryMessage {
    HistoryMessage {
        id: None,
        created_at: None,
        role,
        content,
        speaker: None,
        segments: None,
        images: None,
        transcript: None,
    }
}

fn speaker(row: &Message, self_bot: &str) -> Option<String> {
    match row.role {
        HistoryRole::User => {
            if row
                .blocks
                .iter()
                .any(|block| blocks::field(block, "kind") == "bot_message_received")
            {
                return None;
            }
            let channel = row
                .blocks
                .iter()
                .any(|block| blocks::field(block, "kind") == "channel_message");
            let author = if channel {
                None
            } else {
                row.author_name.as_deref()
            };
            Some(
                author
                    .map(person_label)
                    .unwrap_or_else(|| USER_SPEAKER.into()),
            )
        }
        HistoryRole::Assistant if row.bot_id.as_deref().is_some_and(|id| id != self_bot) => {
            Some(bot_label(row.bot_name.as_deref().unwrap_or_default()))
        }
        _ => None,
    }
}

pub(super) fn same_line(name: &str) -> String {
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn label(name: &str) -> String {
    same_line(&name.replace('[', "(").replace(']', ")"))
}

pub(super) fn person_label(name: &str) -> String {
    let name: String = label(name).chars().take(PERSON_NAME_MAX).collect();
    if name.is_empty() {
        USER_SPEAKER.into()
    } else {
        name.trim_end().to_owned()
    }
}

fn bot_label(name: &str) -> String {
    let name = label(name);
    if name.is_empty() {
        UNKNOWN_BOT_SPEAKER.into()
    } else if name.eq_ignore_ascii_case(USER_SPEAKER) {
        format!("{USER_SPEAKER} (bot)")
    } else {
        name
    }
}

pub(super) fn neutralize_labels(text: &str) -> String {
    // Match label-shaped prefixes only, retaining indentation and the original line endings.
    let mut output = String::with_capacity(text.len());
    for line in text.split_inclusive(['\n', '\r', '\u{2028}', '\u{2029}']) {
        let prefix = line.trim_start_matches([' ', '\t']);
        if let Some(rest) = prefix.strip_prefix('[')
            && let Some(end) = rest.find(']')
            && rest[end + 1..].starts_with(':')
            && !rest[..end].contains('\n')
        {
            output.push_str(&line[..line.len() - prefix.len()]);
            output.push('(');
            output.push_str(&rest[..end]);
            output.push(')');
            output.push_str(&rest[end + 1..]);
        } else {
            output.push_str(line);
        }
    }
    output
}

#[cfg(test)]
mod tests;
