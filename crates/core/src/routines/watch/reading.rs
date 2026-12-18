//! TS source: `packages/adapters/src/routines/routine-watch-reading.ts`
//! (the pure comparison of two watch readings). Fingerprints must
//! equal the values TS stored: both servers read the same rows,
//! so the JSON stringification here is JavaScript's — keys sorted
//! by UTF-16 code units, numbers printed as JS prints them.

use std::collections::BTreeMap;

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use rakazo_contracts::routines::{
    RoutineEventFilter, RoutineWatchOutcome, RoutineWatchState,
};

use crate::routine_events::{event_passes_filter, json_event_field};
use crate::secret_values::redact_secrets;

/// Above this, a watch keeps only the fingerprint and reports a count.
pub const MAX_TRACKED_ENTRIES: usize = 2_000;
const MAX_LISTED: usize = 20;

/// What a check records when something changed but nothing the condition asks for.
pub const NO_MATCHING_ITEM: &str = "No new or updated item matched the condition.";

/// One tracked item as read: its tracked-fields signature and the
/// record itself (for a condition; never stored).
#[derive(Clone, Debug)]
pub struct TrackedRecord {
    pub fields: String,
    pub record: Value,
}

/// What one check of a watch saw.
#[derive(Clone, Debug)]
pub struct Reading {
    pub fingerprint: String,
    pub entries: Option<BTreeMap<String, String>>,
    /// Shown when the reading differs from the last one.
    pub detail: Option<String>,
    /// Hidden from a change description, which can name items from the last reading.
    pub secrets: Vec<String>,
    /// Each tracked item as read, with its tracked fields, for a condition; never stored.
    pub items: Option<BTreeMap<String, Vec<TrackedRecord>>>,
}

/// Pure: decides baseline / unchanged / changed and describes the
/// change. With a condition, a change counts only when a new or
/// updated item passes it; removed items never do. One that none
/// passes is recorded as unchanged with what was seen, so the same
/// change is not judged again.
pub fn compare_reading(
    previous: Option<&RoutineWatchState>,
    reading: Reading,
    now_iso: &str,
    filter: Option<&RoutineEventFilter>,
) -> Result<(bool, RoutineWatchState), String> {
    let has_entries = reading.entries.is_some();
    let base_entries = reading.entries.clone();
    let base = BaseState {
        checked_at: now_iso.to_owned(),
        fingerprint: reading.fingerprint.clone(),
        entries: base_entries,
    };
    if filter.is_some() && (!has_entries || reading.items.is_none()) {
        return Ok((
            false,
            base.state(
                RoutineWatchOutcome::Unchanged,
                Some("Too many watched items to check the condition.".to_owned()),
            ),
        ));
    }
    // A first check, or the first good one after a failure, only records where things stand.
    if previous.is_none_or(|state| state.fingerprint.is_none())
        || (filter.is_some() && previous.is_some_and(|state| state.entries.is_none()))
    {
        return Ok((
            false,
            base.state(RoutineWatchOutcome::Baseline, None),
        ));
    }
    let previous = previous.expect("checked above");
    if previous.fingerprint.as_deref() == Some(reading.fingerprint.as_str()) {
        return Ok((
            false,
            base.state(RoutineWatchOutcome::Unchanged, None),
        ));
    }
    let mut before = previous.entries.clone();
    let mut after = reading.entries.clone();
    if let (Some(filter), Some(before_map), Some(after_map), Some(items)) =
        (filter, &before, &after, &reading.items)
    {
        let mut changed: Vec<String> = Vec::new();
        for (id, signature) in after_map {
            match before_map.get(id) {
                None => changed.push(id.clone()),
                Some(previous_signature) => {
                    if item_fields(Some(previous_signature.as_str()))?
                        != item_fields(Some(signature.as_str()))?
                    {
                        changed.push(id.clone());
                    }
                }
            }
        }
        let mut matched: Vec<String> = Vec::new();
        for id in &changed {
            let records = new_records(before_map.get(id).map(String::as_str), &items[id])?;
            if records
                .iter()
                .any(|record| json_record_passes(filter, record))
            {
                matched.push(id.clone());
            }
        }
        if matched.is_empty() {
            return Ok((
                false,
                base.state(
                    RoutineWatchOutcome::Unchanged,
                    Some(NO_MATCHING_ITEM.to_owned()),
                ),
            ));
        }
        let only = |entries: &BTreeMap<String, String>| -> BTreeMap<String, String> {
            entries
                .iter()
                .filter(|(id, _)| matched.contains(id))
                .map(|(id, signature)| (id.clone(), signature.clone()))
                .collect()
        };
        before = Some(only(before_map));
        after = Some(only(after_map));
    }
    let detail = match (&after, &before) {
        (Some(after_map), Some(before_map)) => Some(redact_secrets(
            &describe_entry_changes(before_map, after_map)?,
            &reading.secrets,
        )),
        _ => reading.detail.clone(),
    };
    Ok((
        true,
        base.state(RoutineWatchOutcome::Changed, detail),
    ))
}

struct BaseState {
    checked_at: String,
    fingerprint: String,
    entries: Option<BTreeMap<String, String>>,
}

impl BaseState {
    fn state(
        self,
        outcome: RoutineWatchOutcome,
        detail: Option<String>,
    ) -> RoutineWatchState {
        RoutineWatchState {
            checked_at: self.checked_at,
            outcome,
            retrying: None,
            fingerprint: Some(self.fingerprint),
            entries: self.entries,
            detail,
            restock: None,
        }
    }
}

/// Whether one tracked record (its JSON as text, its fields by
/// dotted path) passes a condition.
fn json_record_passes(filter: &RoutineEventFilter, record: &Value) -> bool {
    let text = serde_json::to_string(record).unwrap_or_default();
    event_passes_filter(Some(filter), &text, &|name| json_event_field(record, name))
}

/// The records sharing an id whose tracked fields the last reading
/// did not have, so an unchanged duplicate of a changed item is
/// never what passes a condition.
fn new_records(
    previous: Option<&str>,
    records: &[TrackedRecord],
) -> Result<Vec<Value>, String> {
    let mut left: Vec<String> = match previous {
        Some(signature) if signature.starts_with(ITEM_SIGNATURE) => {
            tracked_fields(signature)?
        }
        _ => Vec::new(),
    };
    let mut fresh = Vec::new();
    for record in records {
        match left.iter().position(|fields| fields == &record.fields) {
            Some(at) => {
                left.remove(at);
            }
            None => fresh.push(record.record.clone()),
        }
    }
    Ok(fresh)
}

pub fn describe_entry_changes(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> Result<String, String> {
    let items = before
        .values()
        .chain(after.values())
        .any(|signature| signature.starts_with(ITEM_SIGNATURE));
    // Files are named by path; tracked items by the title saved in their signature.
    let name = |key: &str, signature: Option<&str>| -> String {
        if items {
            item_title(signature).unwrap_or_else(|| key.to_owned())
        } else {
            key.to_owned()
        }
    };
    let mut added: Vec<String> = Vec::new();
    let mut edited: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for (key, signature) in after {
        if !before.contains_key(key) {
            added.push(name(key, Some(signature.as_str())));
        } else if item_fields(Some(signature.as_str()))?
            != item_fields(before.get(key).map(String::as_str))?
        {
            edited.push(name(key, Some(signature.as_str())));
        }
    }
    for (key, signature) in before {
        if !after.contains_key(key) {
            removed.push(name(key, Some(signature.as_str())));
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let mut list = |label: &str, names: &mut Vec<String>| {
        if names.is_empty() {
            return;
        }
        names.sort_by(|a, b| utf16_cmp(a, b));
        let more = names.len().saturating_sub(MAX_LISTED);
        let shown: Vec<&str> = names.iter().take(MAX_LISTED).map(String::as_str).collect();
        lines.push(format!(
            "{label}: {}{}",
            shown.join(", "),
            if more > 0 {
                format!(" (and {more} more)")
            } else {
                String::new()
            }
        ));
    };
    list("New", &mut added);
    list(if items { "Updated" } else { "Edited" }, &mut edited);
    list(if items { "Gone" } else { "Removed" }, &mut removed);
    if lines.is_empty() {
        Ok(if items {
            "The watched items changed."
        } else {
            "The watched files changed."
        }
        .to_owned())
    } else {
        Ok(lines.join("\n"))
    }
}

/// Marks an item signature, so a note can name items by title rather than identity.
const ITEM_SIGNATURE: &str = "item:";
const TITLE_FIELDS: [&str; 6] = ["name", "title", "subject", "summary", "filename", "snippet"];

fn item_title(signature: Option<&str>) -> Option<String> {
    let signature = signature?;
    if !signature.starts_with(ITEM_SIGNATURE) {
        return None;
    }
    let parsed: Value = serde_json::from_str(&signature[ITEM_SIGNATURE.len()..]).ok()?;
    match parsed.get("title") {
        Some(Value::String(title)) if !title.is_empty() => Some(title.clone()),
        _ => None,
    }
}

/// Titles are display details, never implicit tracked fields.
fn item_fields(signature: Option<&str>) -> Result<Option<String>, String> {
    let Some(signature) = signature else {
        return Ok(None);
    };
    if !signature.starts_with(ITEM_SIGNATURE) {
        return Ok(Some(signature.to_owned()));
    }
    Ok(Some(stable_stringify(&Value::Array(
        tracked_fields(signature)?
            .into_iter()
            .map(Value::String)
            .collect(),
    ))))
}

fn tracked_fields(signature: &str) -> Result<Vec<String>, String> {
    let error = "The previous watch reading is invalid.";
    let parsed: Value = serde_json::from_str(&signature[ITEM_SIGNATURE.len()..])
        .map_err(|_| error.to_owned())?;
    match parsed.get("fields") {
        Some(Value::Array(fields))
            if fields
                .iter()
                .all(|field| matches!(field, Value::String(_))) =>
        {
            Ok(fields
                .iter()
                .filter_map(|field| field.as_str().map(str::to_owned))
                .collect())
        }
        _ => Err(error.to_owned()),
    }
}

/// The items in a JSON result, compared by the tracked fields only.
/// Every object anywhere in the result that carries the first field
/// is an item; that field is its identity, and the rest decide
/// whether it was updated.
pub fn read_items(
    data: &Value,
    track: &[String],
    secrets: &[String],
) -> Result<Reading, String> {
    Ok(read_json_items(&result_json(data)?, track, secrets))
}

pub fn read_json_items(data: &Value, track: &[String], secrets: &[String]) -> Reading {
    let (identity, fields) = match track.split_first() {
        Some((identity, fields)) => (Some(identity.as_str()), fields),
        None => (None, &[] as &[String]),
    };
    let mut items: BTreeMap<String, ItemAcc> = BTreeMap::new();
    let mut count = 0usize;
    let redacted = redact_json_strings(data, secrets);
    visit(&redacted, identity, fields, &mut items, &mut count);
    let entries: BTreeMap<String, String> = items
        .iter()
        .map(|(id, item)| {
            let mut sorted_fields = item.fields.clone();
            sorted_fields.sort_by(|a, b| utf16_cmp(a, b));
            let mut sorted_titles = item.titles.clone();
            sorted_titles.sort_by(|a, b| utf16_cmp(a, b));
            let title = sorted_titles
                .into_iter()
                .next()
                .map(Value::String)
                .unwrap_or(Value::Null);
            let signature = format!(
                "{ITEM_SIGNATURE}{}",
                stable_stringify(&Value::Object(Map::from_iter([
                    (
                        "fields".to_owned(),
                        Value::Array(sorted_fields.into_iter().map(Value::String).collect()),
                    ),
                    ("title".to_owned(), title),
                ])))
            );
            (id.clone(), signature)
        })
        .collect();
    let fingerprint_map: BTreeMap<String, Value> = entries
        .iter()
        .map(|(id, signature)| {
            (
                id.clone(),
                item_fields(Some(signature.as_str()))
                    .ok()
                    .flatten()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            )
        })
        .collect();
    let fingerprint = sha256(&stable_stringify(&Value::Object(
        fingerprint_map.into_iter().collect(),
    )));
    if count > MAX_TRACKED_ENTRIES {
        Reading {
            fingerprint,
            entries: None,
            detail: Some(format!(
                "{count} watched items; something among them changed."
            )),
            secrets: secrets.to_vec(),
            items: None,
        }
    } else {
        Reading {
            fingerprint,
            entries: Some(entries),
            detail: None,
            secrets: secrets.to_vec(),
            items: Some(
                items
                    .into_iter()
                    .map(|(id, item)| (id, item.records))
                    .collect(),
            ),
        }
    }
}

#[derive(Default)]
struct ItemAcc {
    fields: Vec<String>,
    titles: Vec<String>,
    records: Vec<TrackedRecord>,
}

fn visit(
    value: &Value,
    identity: Option<&str>,
    fields: &[String],
    items: &mut BTreeMap<String, ItemAcc>,
    count: &mut usize,
) {
    match value {
        Value::Array(children) => {
            for child in children {
                visit(child, identity, fields, items, count);
            }
        }
        Value::Object(record) => {
            if let Some(identity) = identity {
                let id = record.get(identity);
                let key = match id {
                    Some(Value::String(text)) => Some(text.clone()),
                    Some(Value::Number(number)) => Some(js_number_string(number)),
                    _ => None,
                };
                if let Some(key) = key {
                    let item = items.entry(key).or_default();
                    let tracked = stable_stringify(&Value::Array(
                        fields
                            .iter()
                            .map(|field| record.get(field).cloned().unwrap_or(Value::Null))
                            .collect(),
                    ));
                    item.fields.push(tracked.clone());
                    item.records.push(TrackedRecord {
                        fields: tracked,
                        record: value.clone(),
                    });
                    if let Some(title_field) = TITLE_FIELDS.iter().find(|field| {
                        matches!(record.get(**field), Some(Value::String(_)))
                    }) && let Some(Value::String(title)) = record.get(*title_field)
                    {
                        item.titles.push(utf16_slice(title, 120));
                    }
                    *count += 1;
                }
            }
            for child in record.values() {
                visit(child, identity, fields, items, count);
            }
        }
        _ => {}
    }
}

fn redact_json_strings(value: &Value, secrets: &[String]) -> Value {
    if secrets.is_empty() {
        return value.clone();
    }
    match value {
        Value::String(text) => Value::String(redact_secrets(text, secrets)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| redact_json_strings(item, secrets))
                .collect(),
        ),
        Value::Object(record) => Value::Object(
            record
                .iter()
                .map(|(key, child)| {
                    (redact_secrets(key, secrets), redact_json_strings(child, secrets))
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A result as JSON: the parsed text of an MCP or text result, or the data itself.
fn result_json(data: &Value) -> Result<Value, String> {
    if is_mcp_envelope(data) {
        if let Some(structured @ Value::Object(_)) = data.get("structuredContent") {
            return Ok(structured.clone());
        }
        let texts = tool_result_text_parts(data);
        if texts.len() > 1 {
            let parsed: Option<Vec<Value>> = texts
                .iter()
                .map(|text| serde_json::from_str(text).ok())
                .collect();
            if let Some(parsed) = parsed {
                return Ok(Value::Array(parsed));
            }
            // Some servers split one JSON document across text blocks instead.
        }
    }
    let text = if matches!(data, Value::String(_)) || is_mcp_envelope(data) {
        Some(tool_result_text(data))
    } else {
        None
    };
    let Some(text) = text else {
        return Ok(data.clone());
    };
    serde_json::from_str(&text).map_err(|_| {
        "The result is not JSON, so its tracked fields cannot be read.".to_owned()
    })
}

pub fn sha256(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// JSON with sorted keys, so the same data always fingerprints the
/// same. Keys sort by UTF-16 code units, numbers print as
/// JavaScript prints them.
pub fn stable_stringify(value: &Value) -> String {
    let mut out = String::new();
    write_stable(value, &mut out);
    out
}

fn write_stable(value: &Value, out: &mut String) {
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_stable(item, out);
            }
            out.push(']');
        }
        Value::Object(record) => {
            let mut keys: Vec<&String> = record.keys().collect();
            keys.sort_by(|a, b| utf16_cmp(a, b));
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_escaped(key, out);
                out.push(':');
                write_stable(&record[*key], out);
            }
            out.push('}');
        }
        Value::String(text) => write_escaped(text, out),
        Value::Number(number) => out.push_str(&js_number_string(number)),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Null => out.push_str("null"),
    }
}

fn write_escaped(text: &str, out: &mut String) {
    out.push('"');
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ch if (ch as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", ch as u32));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
}

/// JavaScript string ordering: by UTF-16 code units.
pub fn utf16_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.encode_utf16().cmp(b.encode_utf16())
}

/// The first `units` UTF-16 code units of `text`, never splitting a
/// character (JS `slice` can split a surrogate pair; the divergence
/// only shows inside a changed astral character at the cut).
pub fn utf16_slice(text: &str, units: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > units {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

/// A JSON number as JavaScript's `JSON.stringify` prints it.
pub fn js_number_string(number: &serde_json::Number) -> String {
    if let Some(int) = number.as_i64() {
        if int.abs() <= 9_007_199_254_740_991 {
            return int.to_string();
        }
        return js_f64_string(int as f64);
    }
    if let Some(uint) = number.as_u64() {
        if uint <= 9_007_199_254_740_991 {
            return uint.to_string();
        }
        return js_f64_string(uint as f64);
    }
    js_f64_string(number.as_f64().unwrap_or(0.0))
}

fn js_f64_string(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    if !value.is_finite() {
        return "null".to_owned();
    }
    // ryu gives the shortest round-trip digits, closest last digit
    // first — the choice JavaScript's Number::toString makes (the
    // std formatter can differ in the final digit). Split its
    // fixed-or-scientific rendering into digits and exponent.
    let mut buffer = ryu::Buffer::new();
    let rendered = buffer.format_finite(value.abs()).to_owned();
    let (digits, exp) = split_shortest(&rendered);
    let digits = digits.trim_end_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    let k = digits.len() as i32;
    let n = exp + 1;
    let mut out = String::new();
    if value < 0.0 {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if 0 < n && n <= 21 {
        let split = n as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let power = n - 1;
        out.push('e');
        if power >= 0 {
            out.push('+');
        }
        out.push_str(&power.to_string());
    }
    out
}

/// Split ryu's shortest rendering (fixed or scientific, unsigned)
/// into significant digits and the decimal exponent of the first
/// digit: value = digits[0].digits[1..] × 10^exp.
fn split_shortest(rendered: &str) -> (String, i32) {
    if let Some((mantissa, exponent)) = rendered.split_once('e') {
        let digits: String = mantissa.chars().filter(|ch| *ch != '.').collect();
        return (digits, exponent.parse().expect("ryu exponent"));
    }
    let (int_part, frac_part) = match rendered.split_once('.') {
        Some((int_part, frac_part)) => (int_part, frac_part),
        None => (rendered, ""),
    };
    let mut digits = format!("{int_part}{frac_part}");
    let mut exp = int_part.len() as i32 - 1;
    while digits.len() > 1 && digits.starts_with('0') {
        digits.remove(0);
        exp -= 1;
    }
    (digits, exp)
}

/**
 * What a tool returned, as text a bot can read: an MCP result's text parts
 * beside its structured copy, rather than its `{content:[{type:"text",text}]}`
 * envelope. A text block that only repeated the structured data is dropped on
 * the way in, so any text left is supplemental — the note needs both to keep
 * the details that triggered the routine. An error result keeps its text on
 * the way in; when the structured copy only repeats that text, the text alone is the
 * message, and any other diagnostic keeps the structured copy.
 */
pub fn tool_result_text(data: &Value) -> String {
    if let Value::String(text) = data {
        return text.clone();
    }
    let texts = tool_result_text_parts(data);
    let structured = data.get("structuredContent");
    let is_error = matches!(data.get("isError"), Some(Value::Bool(true)));
    let text = texts.join("\n");
    if is_error && !text.trim().is_empty() {
        if let Some(structured) = structured {
            if repeats_error_text(structured, &text) {
                return text;
            }
        } else {
            return text;
        }
    }
    if let Some(structured @ Value::Object(_)) = structured {
        let json = stable_stringify(structured);
        return if texts.is_empty() {
            json
        } else {
            format!("{text}\n{json}")
        };
    }
    if !texts.is_empty() {
        return text;
    }
    stable_stringify(data)
}

/// Whether a structured error only repeats the error text: an object whose sole fields are
/// `error` or `message` strings the text already contains. Any other field is a diagnostic the
/// note keeps, with its key.
fn repeats_error_text(data: &Value, text: &str) -> bool {
    match data {
        Value::Null => true,
        Value::Object(record) => record.iter().all(|(key, value)| {
            (key == "error" || key == "message")
                && matches!(value, Value::String(part) if text.contains(part.as_str()))
        }),
        _ => false,
    }
}

fn tool_result_text_parts(data: &Value) -> Vec<String> {
    match data.get("content") {
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::Object(part)
                    if part.get("type") == Some(&Value::String("text".to_owned())) =>
                {
                    part.get("text").and_then(Value::as_str).map(str::to_owned)
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn is_mcp_envelope(data: &Value) -> bool {
    matches!(data.get("content"), Some(Value::Array(_)))
}
