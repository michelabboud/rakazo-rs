//! Outgoing-draft previews for approval cards
//! (TOOL-5 T5-21): a send/post the person can edit in
//! place, shown only when every value is exactly what
//! they would send (never a redacted stand-in). TS:
//! `approvals/approval-ask.ts`
//! (`outgoingDraftForApproval`, `previewOutgoingDraft`,
//! `draftKeys`).

use serde_json::{Map, Value};

use rakazo_contracts::integrations::{OutgoingDraft, OutgoingDraftBatch, OutgoingDraftValues};
use rakazo_core::secret_values::redact_secrets;

/// The batch path a draft entry was found at.
pub struct DraftPath {
    pub items: String,
    pub action: String,
    pub arguments: String,
    pub operation: String,
}

/// TS `draftBatchEntry`: the entry whose action matches
/// the operation, with its arguments as an object.
fn draft_batch_entry(args: &Value, path: &DraftPath) -> Option<Map<String, Value>> {
    let items = args.get(&path.items)?.as_array()?;
    for item in items {
        let entry = item.as_object()?;
        if entry.get(&path.action).and_then(Value::as_str) != Some(&path.operation) {
            continue;
        }
        let raw = entry.get(&path.arguments);
        let parsed: Value = match raw {
            Some(Value::String(text)) => serde_json::from_str(text).ok()?,
            Some(other) => other.clone(),
            None => return None,
        };
        return parsed.as_object().cloned();
    }
    None
}

fn str_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// The descriptor's editable keys (TS `draftKeys`).
struct DraftKeys {
    to: Option<String>,
    body: String,
    subject: Option<String>,
    reply_to: Option<String>,
}

/// The descriptor's keys after the editable-alias and
/// post-reply rules.
fn draft_keys(descriptor: &Map<String, Value>, args: &Map<String, Value>) -> Option<DraftKeys> {
    let keys = descriptor.get("keys")?.as_object()?;
    let body = str_field(keys, "body")?.to_owned();
    let to = str_field(keys, "to").map(str::to_owned);
    let subject = str_field(keys, "subject").map(str::to_owned);
    let reply_to = str_field(keys, "replyTo").map(str::to_owned);
    let kind = str_field(descriptor, "kind").unwrap_or_default();
    if kind == "post" {
        // A new post has no reply key at all, so editing
        // it can never add one.
        let reply_to = match (&reply_to, reply_to.as_ref()) {
            (Some(key), _) if args.contains_key(key) => reply_to.clone(),
            _ => None,
        };
        return Some(DraftKeys { to, body, subject, reply_to });
    }
    let alias = str_field(descriptor, "recipientAlias").map(str::to_owned);
    let to = match (&to, &alias) {
        (Some(key), Some(alias)) if !args.contains_key(key) => Some(alias.clone()),
        (to, _) => to.clone(),
    };
    Some(DraftKeys { to, body, subject, reply_to })
}

/// Preview one outgoing draft (TS `previewOutgoingDraft`).
/// `None` when anything beyond the editable values is
/// set, or a value would be redacted.
pub fn preview_outgoing_draft(
    descriptor: &Value,
    args: &Value,
    secrets: &[String],
) -> Option<OutgoingDraft> {
    let descriptor = descriptor.as_object()?;
    let kind = str_field(descriptor, "kind")?.to_owned();
    let source = str_field(descriptor, "source")?.to_owned();
    let args = args.as_object().cloned().unwrap_or_default();
    let defaults = descriptor
        .get("defaults")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let keys = draft_keys(descriptor, &args)?;
    let (to_key, body_key, subject_key, reply_to_key) =
        (keys.to, keys.body, keys.subject, keys.reply_to);
    let mut editable: Vec<&str> = vec![body_key.as_str()];
    if let Some(key) = &to_key {
        editable.push(key);
    }
    if let Some(key) = &subject_key {
        editable.push(key);
    }
    if let Some(key) = &reply_to_key {
        editable.push(key);
    }
    // Attachments, extra recipients, formatting and
    // other options stay on the full approval card.
    for (key, value) in &args {
        if editable.contains(&key.as_str()) {
            continue;
        }
        match defaults.get(key) {
            Some(default) if default == value => {}
            _ => return None,
        }
    }
    let get = |key: &Option<String>| -> Option<Value> {
        key.as_ref().and_then(|key| args.get(key).cloned())
    };
    let body_value = args.get(&body_key).cloned();
    let body_value = if kind == "email" && !args.contains_key(&body_key) {
        Some(Value::String(String::new()))
    } else {
        body_value
    };
    let values = match kind.as_str() {
        "email" => OutgoingDraftValues::Email {
            to: string_value(get(&to_key))?,
            subject: string_value(get(&subject_key))?,
            body: string_value(body_value)?,
        },
        "post" => OutgoingDraftValues::Post {
            reply_to: get(&reply_to_key).and_then(|value| value.as_str().map(str::to_owned)),
            body: string_value(body_value)?,
        },
        _ => OutgoingDraftValues::Message {
            to: string_value(get(&to_key))?,
            body: string_value(body_value)?,
        },
    };
    // A redacted preview must never stand in for the
    // exact message the person reviews.
    let shown: Vec<String> = match &values {
        OutgoingDraftValues::Email { to, subject, body } => {
            vec![to.clone(), subject.clone(), body.clone()]
        }
        OutgoingDraftValues::Message { to, body } => vec![to.clone(), body.clone()],
        OutgoingDraftValues::Post { reply_to, body } => {
            let mut all = vec![body.clone()];
            if let Some(reply_to) = reply_to {
                all.push(reply_to.clone());
            }
            all
        }
    };
    if shown
        .iter()
        .any(|value| value != &redact_secrets(value, secrets))
    {
        return None;
    }
    let reply_link = if kind == "post" {
        descriptor_post_link(descriptor, &values)
    } else {
        None
    };
    Some(OutgoingDraft {
        source,
        values,
        keys: rakazo_contracts::integrations::OutgoingDraftKeys {
            to: to_key,
            body: body_key,
            subject: subject_key,
            reply_to: reply_to_key,
        },
        reply_link,
        batch: None,
    })
}

fn string_value(value: Option<Value>) -> Option<String> {
    value.and_then(|value| match value {
        Value::String(text) => Some(text),
        _ => None,
    })
}

fn descriptor_post_link(descriptor: &Map<String, Value>, values: &OutgoingDraftValues) -> Option<String> {
    let link = str_field(descriptor, "postLink")?;
    let reply_to = match values {
        OutgoingDraftValues::Post { reply_to, .. } => reply_to.as_deref()?,
        _ => return None,
    };
    Some(format!("{link}{}", uri_component(reply_to)))
}

/// `encodeURIComponent` (unreserved marks pass through).
fn uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'!' | b'\''
            | b'(' | b')' | b'*' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The draft an approval card shows, from the tool's
/// own descriptor or a batch entry's (TS
/// `outgoingDraftForApproval`).
pub fn outgoing_draft_for_approval(
    route: Option<&Value>,
    args: &Value,
    secrets: &[String],
) -> Option<OutgoingDraft> {
    let descriptor = route.and_then(|route| route.get("outgoingDraft"));
    if let Some(descriptor) = descriptor {
        return preview_outgoing_draft(descriptor, args, secrets);
    }
    let batch = route.and_then(|route| route.get("batch"))?;
    let drafts = batch.get("outgoingDrafts")?.as_object()?;
    let items = batch.get("items").and_then(Value::as_str)?;
    let action = batch.get("action").and_then(Value::as_str)?;
    let arguments = batch.get("arguments").and_then(Value::as_str)?;
    for (operation, descriptor) in drafts {
        let path = DraftPath {
            items: items.to_owned(),
            action: action.to_owned(),
            arguments: arguments.to_owned(),
            operation: operation.clone(),
        };
        let Some(entry_args) = draft_batch_entry(args, &path) else {
            continue;
        };
        if let Some(draft) = preview_outgoing_draft(descriptor, &Value::Object(entry_args), secrets) {
            let mut draft = draft;
            draft.batch = Some(OutgoingDraftBatch {
                items: path.items,
                action: path.action,
                arguments: path.arguments,
                operation: path.operation,
            });
            return Some(draft);
        }
    }
    None
}
