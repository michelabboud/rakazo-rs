//! Link rendering for inbound text (W12): a link whose
//! label is not its address becomes `label (address)`; an
//! unlabelled one is just its address; a link labelled
//! with its own address stays bare. Slack mentions become
//! `@name` where the workspace lookup knows the name.

use std::collections::BTreeMap;

use serde_json::Value;

use super::DecodeBudget;
use crate::messaging_rest::{as_record, string_field};

fn render_link(url: &str, label: Option<&str>) -> String {
    let label = label.map(str::trim).unwrap_or_default();
    if label.is_empty() {
        return url.to_owned();
    }
    let bare = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("mailto:"))
        .unwrap_or(url);
    if label == url || label == bare || bare.strip_suffix('/').is_some_and(|b| label == b) {
        return label.to_owned();
    }
    format!("{label} ({url})")
}

/// The user ids `<@…>` mentions in Slack text name.
pub fn slack_mention_ids(text: &str) -> Vec<String> {
    let mut ids = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<@") {
        let after = &rest[start + 2..];
        let Some(end) = after.find('>') else { break };
        let inner = &after[..end];
        let id = inner.split('|').next().unwrap_or_default();
        if !id.is_empty() && !ids.iter().any(|seen: &String| seen == id) {
            ids.push(id.to_owned());
        }
        rest = &after[end + 1..];
    }
    ids
}

/// Renders one Slack message text (W12, W19).
pub fn render_slack_text(
    text: &str,
    user_names: &BTreeMap<String, String>,
    budget: &mut DecodeBudget,
) -> String {
    if !budget.charge(text) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(start) = rest.find('<') else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..start]);
        let Some(end_offset) = rest[start + 1..].find('>') else {
            out.push_str(&rest[start..]);
            break;
        };
        let end = start + 1 + end_offset;
        let inner = &rest[start + 1..end];
        let token = &rest[start..=end];
        if let Some(mention) = inner.strip_prefix('@') {
            let (id, label) = split_label(mention);
            if let Some(name) = user_names.get(id) {
                out.push('@');
                out.push_str(name);
            } else if let Some(label) = label {
                out.push('@');
                out.push_str(label);
            } else {
                out.push_str(token);
            }
        } else if let Some(channel) = inner.strip_prefix('#') {
            let (_, label) = split_label(channel);
            match label {
                Some(label) => {
                    out.push('#');
                    out.push_str(label);
                }
                None => out.push_str(token),
            }
        } else if inner.contains("://") || inner.starts_with("mailto:") {
            let (url, label) = split_label(inner);
            out.push_str(&render_link(url, label));
        } else {
            out.push_str(token);
        }
        rest = &rest[end + 1..];
    }
    out
}

fn split_label(inner: &str) -> (&str, Option<&str>) {
    match inner.split_once('|') {
        Some((head, label)) => (head, Some(label)),
        None => (inner, None),
    }
}

/// The span at a UTF-16 offset and length, when both
/// fall on char boundaries.
pub(crate) fn utf16_slice(text: &str, offset: usize, length: usize) -> Option<&str> {
    let start = utf16_to_byte(text, offset)?;
    let end = utf16_to_byte(text, offset + length)?;
    text.get(start..end)
}

/// Byte index of a UTF-16 offset in `text`, when it falls
/// on a char boundary.
pub(crate) fn utf16_to_byte(text: &str, target: usize) -> Option<usize> {
    let mut units = 0usize;
    for (index, ch) in text.char_indices() {
        if units == target {
            return Some(index);
        }
        units += ch.len_utf16();
        if units > target {
            return None;
        }
    }
    (units == target).then_some(text.len())
}

/// Renders one Telegram message text: each `text_link`
/// entity's span becomes the W12 form; everything else
/// (mentions, bare urls) is already its plain text.
pub fn render_telegram_text(text: &str, entities: &[Value], budget: &mut DecodeBudget) -> String {
    if !budget.charge(text) {
        return text.to_owned();
    }
    #[allow(clippy::type_complexity)]
    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    for entity in entities {
        let Some(record) = as_record(entity) else {
            continue;
        };
        if string_field(record, "type") != Some("text_link") {
            continue;
        }
        let Some(url) = string_field(record, "url") else {
            continue;
        };
        let (Some(offset), Some(length)) = (
            record.get("offset").and_then(Value::as_u64),
            record.get("length").and_then(Value::as_u64),
        ) else {
            continue;
        };
        let (offset, length) = (offset as usize, length as usize);
        let (Some(start), Some(end)) = (
            utf16_to_byte(text, offset),
            utf16_to_byte(text, offset + length),
        ) else {
            continue;
        };
        spans.push((start, end, render_link(url, Some(&text[start..end]))));
    }
    spans.sort_by_key(|(start, _, _)| std::cmp::Reverse(*start));
    let mut rendered = text.to_owned();
    for (start, end, replacement) in spans {
        rendered.replace_range(start..end, &replacement);
    }
    rendered
}
