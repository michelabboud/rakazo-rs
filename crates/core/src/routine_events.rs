//! Inbound routine conditions (MSG-12 W2/W3/W5, MEM-21):
//! TS `packages/core/src/routines/inbound-routine.ts` — whether
//! an event passes one trigger's condition, and how the routines
//! it starts are quoted in the turn prompt. Pure values only;
//! stored-condition parsing and its unreadable-row rule live
//! with the callers.

use std::collections::HashMap;

use serde_json::Value;

use rakazo_contracts::routines::RoutineEventFilter;

/// How many routines one inbound delivery starts, newest first
/// (TS `INBOUND_ROUTINE_MAX`).
pub const INBOUND_ROUTINE_MAX: usize = 5;

/// The tag fencing an inbound delivery's untrusted payload
/// (TS `INBOUND_PAYLOAD_TAG`).
pub const INBOUND_PAYLOAD_TAG: &str = "untrusted_delivery_payload";

/// How an inbound delivery quotes a routine it runs
/// (TS `inboundRoutineBlock`).
pub fn inbound_routine_block(name: &str, prompt: &str) -> String {
    format!("Run routine \"{name}\":\n{}", prompt.trim())
}

/// The fields a trigger reads as whole values (TS
/// `ROUTINE_EVENT_WHOLE_FIELDS`); every other text field matches
/// by containment.
pub fn whole_fields(trigger: &str) -> &'static [&'static str] {
    match trigger {
        "email" => &["from"],
        "chat" => &["from", "channel"],
        "git" => &[
            "action",
            "repository",
            "pull_request",
            "from",
            "branch",
            "result",
        ],
        _ => &[],
    }
}

/// Parts of a path a JSON event is followed through before the
/// field counts as missing (TS `EVENT_PATH_MAX_DEPTH`).
const EVENT_PATH_MAX_DEPTH: usize = 32;

/// A field of a JSON event by dotted path (`data.object.status`,
/// `labels.0.name`). A key that itself holds a dot is taken whole
/// first. Text, numbers, yes/no and lists of them keep their
/// kind; an object, or a list holding one, reads as its JSON.
/// Null and a missing key are no field at all
/// (TS `jsonEventField`).
pub fn json_event_field(event: &Value, path: &str) -> Option<Value> {
    let mut value = event;
    let mut rest = path;
    for _ in 0..EVENT_PATH_MAX_DEPTH {
        let object = match value {
            Value::Object(object) => Some(object),
            Value::Array(_) => None,
            _ => return None,
        };
        // Arrays answer numeric keys (`labels.0.name`).
        let (key, consumed): (String, usize) = if let Some(object) = object {
            let mut key = rest;
            loop {
                if object.contains_key(key) {
                    break (key.to_owned(), key.len());
                }
                match key.rfind('.') {
                    Some(dot) if dot > 0 => key = &key[..dot],
                    _ => return None,
                }
            }
        } else if let Value::Array(items) = value {
            let mut key = rest;
            loop {
                if key.parse::<usize>().is_ok_and(|index| index < items.len()) {
                    break (key.to_owned(), key.len());
                }
                match key.rfind('.') {
                    Some(dot) if dot > 0 => key = &key[..dot],
                    _ => return None,
                }
            }
        } else {
            return None;
        };
        value = match value {
            Value::Object(object) => object.get(&key)?,
            Value::Array(items) => &items[key.parse::<usize>().ok()?],
            _ => return None,
        };
        if consumed < rest.len() {
            rest = &rest[consumed + 1..];
            continue;
        }
        if value.is_null() {
            return None;
        }
        let plain = |item: &Value| {
            matches!(item, Value::String(_) | Value::Number(_) | Value::Bool(_))
        };
        if plain(value) {
            return Some(value.clone());
        }
        if let Value::Array(items) = value
            && items.iter().all(plain)
        {
            return Some(value.clone());
        }
        return Some(Value::String(
            serde_json::to_string(value).unwrap_or_default(),
        ));
    }
    None
}

const YES_WORDS: [&str; 2] = ["true", "yes"];
const NO_WORDS: [&str; 2] = ["false", "no"];

/// Text contains one of the values, or is one when `whole`; a
/// number or yes/no equals one (TS `fieldMatches`).
fn field_matches(value: Option<&Value>, accepted: &[String], whole: bool) -> bool {
    let Some(value) = value else {
        return false;
    };
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    items.iter().any(|item| {
        accepted.iter().any(|wanted| {
            let word = wanted.to_lowercase();
            match item {
                Value::String(text) => {
                    let lower = text.to_lowercase();
                    if whole {
                        lower == word
                    } else {
                        lower.contains(&word)
                    }
                }
                Value::Bool(flag) => {
                    if *flag {
                        YES_WORDS.contains(&word.as_str())
                    } else {
                        NO_WORDS.contains(&word.as_str())
                    }
                }
                Value::Number(number) => number.to_string() == word,
                _ => false,
            }
        })
    })
}

/// Reads one event for any number of conditions, lowering its
/// text and fields only once (TS `eventReader`).
pub struct EventReader<'a> {
    text: &'a str,
    lowered: Option<String>,
    fields: HashMap<String, Option<Value>>,
    field: &'a dyn Fn(&str) -> Option<Value>,
}

impl<'a> EventReader<'a> {
    pub fn new(text: &'a str, field: &'a dyn Fn(&str) -> Option<Value>) -> Self {
        Self {
            text,
            lowered: None,
            fields: HashMap::new(),
            field,
        }
    }

    /// Whether the event passes one condition (TS
    /// `eventReader`'s returned function).
    pub fn passes(&mut self, filter: Option<&RoutineEventFilter>, whole: &[&str]) -> bool {
        if let Some(filter) = filter
            && let Some(contains) = &filter.contains
        {
            let haystack = self
                .lowered
                .get_or_insert_with(|| self.text.to_lowercase());
            if !contains
                .iter()
                .any(|phrase| haystack.contains(&phrase.to_lowercase()))
            {
                return false;
            }
        }
        let Some(filter) = filter else {
            return true;
        };
        let Some(where_fields) = &filter.r#where else {
            return true;
        };
        where_fields.iter().all(|(name, accepted)| {
            let value = self
                .fields
                .entry(name.clone())
                .or_insert_with(|| (self.field)(name));
            field_matches(value.as_ref(), accepted, whole.contains(&name.as_str()))
        })
    }
}

/// Whether an event passes one trigger's condition: its text
/// contains one of the words, and every named field matches one
/// of its values. No condition passes every event
/// (TS `eventPassesFilter`).
pub fn event_passes_filter(
    filter: Option<&RoutineEventFilter>,
    event_text: &str,
    field: &dyn Fn(&str) -> Option<Value>,
) -> bool {
    EventReader::new(event_text, field).passes(filter, &[])
}

/// The routines an event starts: those whose condition it
/// passes, narrowed before `max` is applied (TS
/// `routinesStartedBy`). `items` pairs each routine with its
/// already-parsed condition for the trigger; the caller drops
/// routines whose stored condition cannot be read.
pub fn routines_started_by<'a, T>(
    items: &'a [(T, Option<RoutineEventFilter>)],
    whole: &[&str],
    event_text: &str,
    field: &dyn Fn(&str) -> Option<Value>,
    max: usize,
) -> Vec<&'a T> {
    let mut reader = EventReader::new(event_text, field);
    let mut started = Vec::new();
    if max == 0 {
        return started;
    }
    for (routine, filter) in items {
        if reader.passes(filter.as_ref(), whole) {
            started.push(routine);
        }
        if started.len() >= max {
            break;
        }
    }
    started
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn field_of(event: &Value) -> impl Fn(&str) -> Option<Value> + '_ {
        move |name| json_event_field(event, name)
    }

    #[test]
    fn dotted_paths_and_longest_key_first() {
        let event = json!({
            "data": {"object": {"status": "PAID"}},
            "a.b": 7,
            "labels": [{"name": "bug"}],
        });
        assert_eq!(
            json_event_field(&event, "data.object.status"),
            Some(json!("PAID"))
        );
        assert_eq!(json_event_field(&event, "a.b"), Some(json!(7)));
        assert_eq!(
            json_event_field(&event, "labels.0.name"),
            Some(json!("bug"))
        );
        assert_eq!(json_event_field(&event, "missing"), None);
        assert_eq!(json_event_field(&event, "data.object"), none_or_json(&event["data"]["object"]));
    }

    fn none_or_json(value: &Value) -> Option<Value> {
        // Objects read as their JSON text.
        Some(Value::String(serde_json::to_string(value).unwrap()))
    }

    #[test]
    fn contains_is_case_insensitive_and_whole_fields_match_wholly() {
        let event = json!({"status": "now-paid", "sender": "Ann@Example.test"});
        let filter = RoutineEventFilter {
            contains: Some(vec!["PAID".to_owned()]),
            r#where: None,
        };
        assert!(event_passes_filter(Some(&filter), "now-PAID", &field_of(&event)));
        let whole = RoutineEventFilter {
            contains: None,
            r#where: Some(
                [("sender".to_owned(), vec!["ann@example.tes".to_owned()])]
                    .into_iter()
                    .collect(),
            ),
        };
        let field = field_of(&event);
        let mut reader = EventReader::new("x", &field);
        assert!(!reader.passes(Some(&whole), &["sender"]));
        assert!(reader.passes(Some(&whole), &[]));
    }

    #[test]
    fn numbers_and_booleans_match_by_value() {
        let event = json!({"count": 42, "draft": true});
        let filter = RoutineEventFilter {
            contains: None,
            r#where: Some(
                [
                    ("count".to_owned(), vec!["42".to_owned()]),
                    ("draft".to_owned(), vec!["yes".to_owned()]),
                ]
                .into_iter()
                .collect(),
            ),
        };
        assert!(event_passes_filter(Some(&filter), "x", &field_of(&event)));
    }

    #[test]
    fn routines_started_by_caps_after_narrowing() {
        let event = json!({"n": 1});
        let mk = |name: &str, keep: bool| {
            (
                name.to_owned(),
                if keep {
                    Some(RoutineEventFilter {
                        contains: Some(vec!["go".to_owned()]),
                        r#where: None,
                    })
                } else {
                    none_or_filter()
                },
            )
        };
        let items = vec![
            mk("a", false),
            mk("b", true),
            mk("c", true),
            mk("d", true),
        ];
        fn none_or_filter() -> Option<RoutineEventFilter> {
            Some(RoutineEventFilter {
                contains: Some(vec!["stop".to_owned()]),
                r#where: None,
            })
        }
        let field = field_of(&event);
        let started = routines_started_by(&items, &[], "go go", &field, 2);
        let names: Vec<&str> = started.iter().map(|name| name.as_str()).collect();
        assert_eq!(names, vec!["b", "c"]);
    }
}
