//! Row shaping for the bot mailbox (MSG-18): lenient
//! attachment reads, the contract message and thread
//! summaries. Split from `bot_mail` at the line cap.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use rakazo_contracts::artifacts::{MailFolder, MailMessage, MailThreadSummary};
use serde_json::Value;

use crate::bot_mail::MessageRow;

/// Snippet length of a thread summary (TS `SNIPPET_CHARS`).
const SNIPPET_CHARS: usize = 160;

fn iso(at: &NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Lenient attachment reads (TS `storedEmailAttachments`):
/// one bad shape and none are shown.
pub fn stored_email_attachments(value: &Value) -> Vec<rakazo_contracts::artifacts::MailAttachment> {
    use rakazo_contracts::artifacts::MailAttachment;
    let Some(items) = value.as_array() else {
        if !value.is_null() {
            tracing::warn!(class = "mail", "stored bot email attachments unreadable");
        }
        return Vec::new();
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(record) = item.as_object() else {
            tracing::warn!(class = "mail", "stored bot email attachments unreadable");
            return Vec::new();
        };
        let Some(name) = record.get("name").and_then(Value::as_str) else {
            tracing::warn!(class = "mail", "stored bot email attachments unreadable");
            return Vec::new();
        };
        let full = record
            .get("artifactId")
            .and_then(Value::as_str)
            .and_then(|artifact| {
                Some((
                    artifact.to_owned(),
                    record.get("mimeType").and_then(Value::as_str)?.to_owned(),
                    record.get("size").and_then(Value::as_f64)? as i64,
                ))
            });
        if record.contains_key("artifactId")
            && record.get("artifactId").is_some_and(|v| !v.is_null())
            && full.is_none()
        {
            tracing::warn!(class = "mail", "stored bot email attachments unreadable");
            return Vec::new();
        }
        let (artifact_id, mime_type, size) = match full {
            Some((artifact, mime, size)) => (Some(artifact), Some(mime), Some(size)),
            None => (None, None, None),
        };
        out.push(MailAttachment {
            name: name.to_owned(),
            artifact_id: artifact_id.map(|id| {
                rakazo_contracts::ids::Id::new(id)
                    .unwrap_or_else(|_| rakazo_contracts::ids::Id::new("x").unwrap())
            }),
            mime_type,
            size,
        });
    }
    out
}

/// The contract message for an opened row (TS
/// `toMailMessage`).
pub fn to_mail_message(row: &MessageRow) -> MailMessage {
    use rakazo_contracts::ids::Id;
    let id = |value: &str| Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("x").unwrap());
    MailMessage {
        id: id(&row.id),
        thread_id: id(row.effective_thread_id()),
        mailbox_id: id(&row.bot_id),
        message_id: row.message_id.clone(),
        references: row.references.clone().unwrap_or_default(),
        from_address: row.from_address.clone(),
        from_name: row.from_name.clone(),
        to: row.to.clone().unwrap_or_default(),
        cc: row.cc.clone().unwrap_or_default(),
        subject: row.subject.clone(),
        text: row.text.clone(),
        sent: row.sent,
        verified: row.verified,
        read_at: row.read_at.as_ref().map(iso),
        archived_at: row.archived_at.as_ref().map(iso),
        received_at: iso(&row.received_at),
        attachments: stored_email_attachments(&row.attachments),
        label_ids: row.label_ids.iter().map(|label| id(label)).collect(),
    }
}

fn snippet_of(text: &str) -> String {
    let head: String = text.chars().take(SNIPPET_CHARS).collect();
    head.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Groups loaded rows into thread summaries (TS
/// `groupRowsIntoThreadSummaries`).
pub fn group_rows_into_summaries(
    rows: &[MessageRow],
    folder: MailFolder,
    label_id: Option<&str>,
    limit: i64,
) -> Vec<MailThreadSummary> {
    use rakazo_contracts::ids::Id;
    let id = |value: &str| Id::new(value.to_owned()).unwrap_or_else(|_| Id::new("x").unwrap());
    let mut by_thread: HashMap<String, Vec<MessageRow>> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for row in rows {
        let key = format!("{}:{}", row.bot_id, row.effective_thread_id());
        if !by_thread.contains_key(&key) {
            order.push(key.clone());
        }
        by_thread.entry(key).or_default().push(row.clone());
    }
    let mut summaries = Vec::new();
    for key in order {
        let mut group = by_thread.remove(&key).expect("group");
        group.sort_by(|a, b| {
            a.received_at
                .cmp(&b.received_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        let first = &group[0];
        let latest = group.last().expect("latest");
        let label_ids: Vec<String> = {
            let mut seen: Vec<String> = Vec::new();
            for message in &group {
                for label in &message.label_ids {
                    if !seen.contains(label) {
                        seen.push(label.clone());
                    }
                }
            }
            seen
        };
        if let Some(wanted) = label_id
            && !label_ids.iter().any(|label| label == wanted)
        {
            continue;
        }
        let has_active_inbound = group.iter().any(|m| !m.sent && m.archived_at.is_none());
        let has_unread = group
            .iter()
            .any(|m| !m.sent && m.read_at.is_none() && m.archived_at.is_none());
        let has_sent = group.iter().any(|m| m.sent);
        let is_archived = group.iter().all(|m| m.archived_at.is_some());
        if label_id.is_none() {
            match folder {
                MailFolder::Inbox if !has_active_inbound => continue,
                MailFolder::Sent if !has_sent => continue,
                MailFolder::Archived if !is_archived => continue,
                MailFolder::Unread if !has_unread => continue,
                _ => {}
            }
        }
        let participants: Vec<String> = {
            let mut seen: HashSet<String> = HashSet::new();
            let mut names = Vec::new();
            for message in &group {
                let name = if !message.from_name.is_empty() {
                    &message.from_name
                } else {
                    &message.from_address
                };
                if !name.is_empty() && seen.insert(name.clone()) {
                    names.push(name.clone());
                }
            }
            names
        };
        summaries.push(MailThreadSummary {
            id: id(first.effective_thread_id()),
            mailbox_id: id(&first.bot_id),
            subject: if !first.subject.is_empty() {
                first.subject.clone()
            } else {
                latest.subject.clone()
            },
            snippet: snippet_of(&latest.text),
            from_address: latest.from_address.clone(),
            from_name: latest.from_name.clone(),
            participants,
            last_message_id: id(&latest.id),
            last_message_at: iso(&latest.received_at),
            message_count: group.len() as i64,
            unread: has_unread,
            archived: is_archived,
            has_sent,
            has_attachments: group
                .iter()
                .any(|m| !stored_email_attachments(&m.attachments).is_empty()),
            label_ids: label_ids.iter().map(|label| id(label)).collect(),
        });
    }
    summaries.sort_by(|a, b| b.last_message_at.cmp(&a.last_message_at));
    summaries.truncate(limit.max(0) as usize);
    summaries
}
