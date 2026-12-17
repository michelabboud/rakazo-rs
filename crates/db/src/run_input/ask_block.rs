//! Stored ask-card helpers (TOOL-11 step 1): TS
//! `pendingAskIn`, `isTextAnswerableAsk`, `resolveAskChoice`
//! and the choice checkpoint in `thread-ask.ts`, plus the
//! answer edits of T11-13. Entries are the stored (sealed
//! at rest, opened here) block values; unknown sibling
//! fields stay exactly as stored.

use serde_json::{Map, Value};

/// The first unanswered, schema-valid ask block in a
/// stored message, with its entry index for write-back.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingAsk {
    pub entry_index: usize,
    pub ask: Value,
}

fn text_field<'a>(block: &'a Value, key: &str) -> Option<&'a str> {
    block.get(key).and_then(Value::as_str)
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
    }
}

/// TS `isSecretAskBlock`.
pub fn is_secret_ask(ask: &Value) -> bool {
    text_field(ask, "kind") == Some("ask")
        && text_field(ask, "input") == Some("secret")
        && !truthy(ask.get("approvalEffectId"))
}

/// TS `isApprovalAskBlock` over the stored value.
pub fn is_approval_ask(ask: &Value) -> bool {
    if text_field(ask, "kind") != Some("ask") || !truthy(ask.get("approvalEffectId")) {
        return false;
    }
    let Some(actions) = ask.get("actions").and_then(Value::as_array) else {
        return false;
    };
    if actions.is_empty() {
        return false;
    }
    let ids: Vec<&str> = actions
        .iter()
        .map(|action| text_field(action, "id").unwrap_or(""))
        .collect();
    ids.contains(&"allow")
        && ids.contains(&"deny")
        && ids
            .iter()
            .all(|id| matches!(*id, "allow" | "always" | "deny"))
}

/// Typed text can answer a question, never an approval or
/// a secret request (T11-15).
pub fn is_text_answerable_ask(ask: &Value) -> bool {
    !is_approval_ask(ask) && !is_secret_ask(ask)
}

/// The first unanswered ask entry that the block schema
/// accepts, in stored order (T11-6 scan).
pub fn find_pending_ask(entries: &[Value]) -> Option<PendingAsk> {
    for (entry_index, entry) in entries.iter().enumerate() {
        if text_field(entry, "kind") != Some("ask") {
            continue;
        }
        if text_field(entry, "status") == Some("answered") {
            continue;
        }
        if !crate::chat_blocks::is_stored_block(entry) {
            continue;
        }
        return Some(PendingAsk {
            entry_index,
            ask: entry.clone(),
        });
    }
    None
}

/// TS `resolveAskChoice`: by id first, then by label
/// (trimmed, case-insensitive). Returns (id, label).
pub fn resolve_ask_choice(answer: &str, actions: &[Value]) -> Option<(String, String)> {
    let trimmed = answer.trim();
    if trimmed.is_empty() || actions.is_empty() {
        return None;
    }
    let pair = |action: &Value| {
        (
            text_field(action, "id").unwrap_or("").to_owned(),
            text_field(action, "label").unwrap_or("").to_owned(),
        )
    };
    if let Some(action) = actions
        .iter()
        .find(|action| text_field(action, "id") == Some(trimmed))
    {
        return Some(pair(action));
    }
    let lower = trimmed.to_lowercase();
    actions
        .iter()
        .find(|action| {
            text_field(action, "label")
                .unwrap_or("")
                .trim()
                .to_lowercase()
                == lower
        })
        .map(pair)
}

/// The `checkpoint` text for offered choice actions
/// (compact JSON, kind first).
pub fn choice_checkpoint(actions: &[(String, String)]) -> String {
    let list: Vec<Value> = actions
        .iter()
        .map(|(id, label)| serde_json::json!({"id": id, "label": label}))
        .collect();
    serde_json::json!({"kind": "choice_ask_v1", "actions": list}).to_string()
}

/// The label the resumed turn reads for a selected
/// choice: the checkpoint's unredacted label when it
/// names the id, else the card's label.
pub fn resume_choice_label(
    checkpoint: Option<&str>,
    selected_id: &str,
    fallback_label: &str,
) -> String {
    let Some(checkpoint) = checkpoint else {
        return fallback_label.to_owned();
    };
    let Ok(parsed) = serde_json::from_str::<Value>(checkpoint) else {
        return fallback_label.to_owned();
    };
    if parsed.get("kind").and_then(Value::as_str) != Some("choice_ask_v1") {
        return fallback_label.to_owned();
    }
    let Some(actions) = parsed.get("actions").and_then(Value::as_array) else {
        return fallback_label.to_owned();
    };
    match actions
        .iter()
        .find(|action| text_field(action, "id") == Some(selected_id))
        .and_then(|action| text_field(action, "label"))
    {
        Some(label) if !label.is_empty() => label.to_owned(),
        _ => fallback_label.to_owned(),
    }
}

/// Fields an answer writes onto the answered block
/// (T11-13). Dismissed/expired/remembered are written
/// only when they apply.
#[derive(Clone, Copy, Debug, Default)]
pub struct AnswerEdit<'a> {
    pub answer: &'a str,
    pub answer_message_id: Option<&'a str>,
    pub dismissed: bool,
    pub expired: bool,
    pub remembered_false: bool,
}

/// Apply the answer edit to one stored entry in place,
/// preserving every other stored field.
pub fn apply_answer_edit(entry: &mut Value, edit: &AnswerEdit<'_>) {
    let Some(object) = entry.as_object_mut() else {
        return;
    };
    let set = |object: &mut Map<String, Value>, key: &str, value: Value| {
        object.insert(key.to_owned(), value);
    };
    set(object, "status", Value::String("answered".to_owned()));
    set(object, "answer", Value::String(edit.answer.to_owned()));
    if let Some(message_id) = edit.answer_message_id {
        set(
            object,
            "answerMessageId",
            Value::String(message_id.to_owned()),
        );
    }
    if edit.dismissed {
        set(object, "dismissed", Value::Bool(true));
    }
    if edit.expired {
        set(object, "expired", Value::Bool(true));
    }
    if edit.remembered_false {
        set(object, "remembered", Value::Bool(false));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn find_pending_skips_answered_and_unknown() {
        let entries = vec![
            json!({"kind": "text", "text": "hi"}),
            json!({"kind": "ask", "text": "done?", "status": "answered", "answer": "x"}),
            json!({"kind": "future_thing", "data": 1}),
            json!({"kind": "ask", "text": "Pick?", "actions": [{"id": "a", "label": "One"}]}),
            json!({"kind": "ask", "text": "second"}),
        ];
        let found = find_pending_ask(&entries).unwrap();
        assert_eq!(found.entry_index, 3);
        assert_eq!(found.ask["text"], json!("Pick?"));
    }

    #[test]
    fn classification_rules() {
        let question = json!({"kind": "ask", "text": "?"});
        assert!(is_text_answerable_ask(&question));
        let approval = json!({"kind": "ask", "text": "?", "approvalEffectId": "e1",
            "actions": [{"id": "allow", "label": "Allow"}, {"id": "deny", "label": "Deny"}]});
        assert!(is_approval_ask(&approval));
        assert!(!is_text_answerable_ask(&approval));
        let secret = json!({"kind": "ask", "text": "pw?", "input": "secret"});
        assert!(is_secret_ask(&secret));
        assert!(!is_text_answerable_ask(&secret));
        // An approvalEffectId without allow+deny is not an approval card.
        let odd = json!({"kind": "ask", "text": "?", "approvalEffectId": "e1",
            "actions": [{"id": "yes", "label": "Yes"}]});
        assert!(!is_approval_ask(&odd));
    }

    #[test]
    fn choice_resolution_and_labels() {
        let actions = vec![
            json!({"id": "seoul", "label": "Seoul"}),
            json!({"id": "paris", "label": "Paris"}),
        ];
        assert_eq!(
            resolve_ask_choice("paris", &actions),
            Some(("paris".to_owned(), "Paris".to_owned()))
        );
        assert_eq!(
            resolve_ask_choice("  SEOUL ", &actions),
            Some(("seoul".to_owned(), "Seoul".to_owned()))
        );
        assert_eq!(resolve_ask_choice("London", &actions), None);
        assert_eq!(resolve_ask_choice("  ", &actions), None);

        let checkpoint = choice_checkpoint(&[("seoul".to_owned(), "Seoul (full)".to_owned())]);
        assert_eq!(
            checkpoint,
            "{\"kind\":\"choice_ask_v1\",\"actions\":[{\"id\":\"seoul\",\"label\":\"Seoul (full)\"}]}"
        );
        assert_eq!(resume_choice_label(Some(&checkpoint), "seoul", "Seoul"), "Seoul (full)");
        assert_eq!(resume_choice_label(Some("garbage"), "seoul", "Seoul"), "Seoul");
        assert_eq!(resume_choice_label(None, "seoul", "Seoul"), "Seoul");
    }

    #[test]
    fn answer_edit_preserves_unknown_fields() {
        let mut entry = json!({"kind": "ask", "text": "?", "futureField": {"x": 1}});
        apply_answer_edit(
            &mut entry,
            &AnswerEdit {
                answer: "yes",
                answer_message_id: Some("m1"),
                dismissed: false,
                expired: false,
                remembered_false: false,
            },
        );
        assert_eq!(entry["status"], json!("answered"));
        assert_eq!(entry["answer"], json!("yes"));
        assert_eq!(entry["answerMessageId"], json!("m1"));
        assert_eq!(entry["futureField"], json!({"x": 1}));
        assert_eq!(entry.get("dismissed"), None);
    }
}
