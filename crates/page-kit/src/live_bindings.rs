//! Live bindings from the page-sources comment (PAG-5 L1–L5),
//! a pure port of TS `pageLiveBindings` (`compile.ts`): the
//! declaration is JSON in a leading block comment, so no
//! JavaScript parser is needed. Error texts are TS's.

use rakazo_contracts::artifacts::{
    PAGE_LIVE_ARGS_MAX_BYTES, PAGE_LIVE_SOURCES_MAX, PAGE_SOURCE_ID_MAX_LENGTH, PageLiveBinding,
};
use rakazo_contracts::threads_attachments::slice_well_formed;
use serde_json::{Map, Value};

#[derive(Debug, thiserror::Error)]
pub enum LiveBindingsError {
    #[error("{0}")]
    Message(String),
}

fn message(text: impl Into<String>) -> LiveBindingsError {
    LiveBindingsError::Message(text.into())
}

/// The declared sources object, when the pragma comment is
/// present and holds a non-array JSON object (TS
/// `declaredObject`). A present-but-invalid comment is an error.
fn declared_object(source: &str) -> Result<Option<Map<String, Value>>, LiveBindingsError> {
    let Some(json_text) = pragma_json(source) else {
        return Ok(None);
    };
    let parsed: Value = serde_json::from_str(json_text).map_err(|_| {
        message("The page-sources comment at the top of the page is not valid JSON.")
    })?;
    Ok(match parsed {
        Value::Object(map) => Some(map),
        _ => None,
    })
}

/// TS `SOURCES_PRAGMA`: optional BOM, leading whitespace, a
/// `/*` not followed by `*`, blanks, `page-sources`, blanks,
/// an optional CR, a newline, then minimal JSON up to `*/`.
fn pragma_json(source: &str) -> Option<&str> {
    let mut rest = source.strip_prefix('\u{feff}').unwrap_or(source);
    rest = rest.trim_start_matches(|c: char| c.is_whitespace());
    let rest = rest.strip_prefix("/*")?;
    if rest.starts_with('*') {
        return None;
    }
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix("page-sources")?;
    let rest = rest.trim_start_matches([' ', '\t']);
    let rest = rest.strip_prefix('\r').unwrap_or(rest);
    let rest = rest.strip_prefix('\n')?;
    let end = rest.find("*/")?;
    Some(&rest[..end])
}

/// JS object key order: canonical array-index keys ascending
/// first, then the rest in insertion order.
fn js_key_order<'a>(keys: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut indexed: Vec<(u32, String)> = Vec::new();
    let mut rest: Vec<String> = Vec::new();
    for key in keys {
        match array_index(key) {
            Some(index) => indexed.push((index, key.clone())),
            None => rest.push(key.clone()),
        }
    }
    indexed.sort_by_key(|(index, _)| *index);
    indexed.into_iter().map(|(_, key)| key).chain(rest).collect()
}

fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || key.len() > 10 || !key.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if key.len() > 1 && key.starts_with('0') {
        return None;
    }
    let value: u64 = key.parse().ok()?;
    if value > 4_294_967_294 {
        return None;
    }
    Some(value as u32)
}

fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// Validate one `live` value against TS `PageLiveBindingSchema`
/// (strict object; tool trimmed 1–200 UTF-16 units; args a JSON
/// record; refreshSeconds a positive integer).
fn parse_binding(value: &Value) -> Option<PageLiveBinding> {
    let object = value.as_object()?;
    if object.keys().any(|key| !matches!(key.as_str(), "tool" | "args" | "refreshSeconds")) {
        return None;
    }
    let tool_raw = object.get("tool")?.as_str()?;
    let tool = tool_raw.trim();
    let tool_units = utf16_len(tool);
    if tool_units == 0 || tool_units > 200 {
        return None;
    }
    let args = match object.get("args") {
        None => None,
        Some(Value::Object(record)) => Some(record.clone()),
        Some(_) => return None,
    };
    let refresh_seconds = match object.get("refreshSeconds") {
        None => None,
        Some(Value::Number(number)) => {
            let seconds = number.as_i64()?;
            if seconds <= 0 {
                return None;
            }
            // A JSON spellings like 15.0 also parses as i64 here;
            // 15.5 fails as_i64 and is refused, as TS requires.
            Some(seconds)
        }
        Some(_) => return None,
    };
    Some(PageLiveBinding {
        tool: tool.to_owned(),
        args,
        refresh_seconds,
    })
}

/// The live bindings a page declares, in JS key order.
pub fn page_live_bindings(
    source: &str,
) -> Result<Vec<(String, PageLiveBinding)>, LiveBindingsError> {
    let Some(declared) = declared_object(source)? else {
        return Ok(Vec::new());
    };
    let mut bindings: Vec<(String, PageLiveBinding)> = Vec::new();
    for id in js_key_order(declared.keys()) {
        let entry = declared.get(&id).expect("key from map");
        let Some(entry_object) = entry.as_object() else {
            continue;
        };
        let Some(live_value) = entry_object.get("live") else {
            continue;
        };
        if utf16_len(&id) > PAGE_SOURCE_ID_MAX_LENGTH {
            return Err(message(format!(
                "Source id \"{}…\" is longer than {}.",
                slice_well_formed(&id, 20),
                PAGE_SOURCE_ID_MAX_LENGTH
            )));
        }
        let Some(binding) = parse_binding(live_value) else {
            return Err(message(format!(
                "Source \"{id}\": live must be {{\"tool\": string, \"args\"?: object, \"refreshSeconds\"?: whole number of seconds}}."
            )));
        };
        if let Some(args) = &binding.args {
            let encoded = serde_json::to_string(&Value::Object(args.clone()))
                .map_err(|err| message(err.to_string()))?;
            if encoded.len() > PAGE_LIVE_ARGS_MAX_BYTES {
                return Err(message(format!(
                    "Source \"{id}\": live args are over {PAGE_LIVE_ARGS_MAX_BYTES} bytes."
                )));
            }
        }
        bindings.push((id, binding));
    }
    if bindings.len() > PAGE_LIVE_SOURCES_MAX {
        return Err(message(format!(
            "A page declares at most {PAGE_LIVE_SOURCES_MAX} live sources."
        )));
    }
    Ok(bindings)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(json_text: &str) -> String {
        format!("/* page-sources\n{json_text}\n*/\nconst App = () => null;\n")
    }

    #[test]
    fn reads_bindings_and_skips_snapshots() {
        let source = page(
            r#"{"a":{"snapshot":1},"b":{"live":{"tool":" search ", "args":{"q":"x"}, "refreshSeconds": 60}}}"#,
        );
        let bindings = page_live_bindings(&source).unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].0, "b");
        assert_eq!(bindings[0].1.tool, "search");
        assert_eq!(bindings[0].1.refresh_seconds, Some(60));
    }

    #[test]
    fn no_pragma_no_bindings() {
        assert!(page_live_bindings("const App = () => null;").unwrap().is_empty());
    }

    #[test]
    fn invalid_json_comment_is_the_ts_error() {
        let err = page_live_bindings(&page("{nope")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "The page-sources comment at the top of the page is not valid JSON."
        );
    }

    #[test]
    fn bad_binding_shape_is_the_ts_error() {
        let source = page(r#"{"a":{"live":{"tool":""}}}"#);
        let err = page_live_bindings(&source).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Source \"a\": live must be {\"tool\": string, \"args\"?: object, \"refreshSeconds\"?: whole number of seconds}."
        );
        let source = page(r#"{"a":{"live":{"tool":"t","bogus":1}}}"#);
        assert!(page_live_bindings(&source).is_err());
        let source = page(r#"{"a":{"live":{"tool":"t","refreshSeconds":1.5}}}"#);
        assert!(page_live_bindings(&source).is_err());
    }

    #[test]
    fn numeric_keys_come_first_in_js_order() {
        let source = page(
            r#"{"b":{"live":{"tool":"t"}},"2":{"live":{"tool":"t"}},"10":{"live":{"tool":"t"}},"a":{"live":{"tool":"t"}}}"#,
        );
        let ids: Vec<String> = page_live_bindings(&source)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(ids, vec!["2", "10", "b", "a"]);
    }

    #[test]
    fn too_many_sources_and_long_id() {
        let many: String = (0..9)
            .map(|i| format!("\"s{i}\":{{\"live\":{{\"tool\":\"t\"}}}}"))
            .collect::<Vec<_>>()
            .join(",");
        let err = page_live_bindings(&page(&format!("{{{many}}}"))).unwrap_err();
        assert_eq!(err.to_string(), "A page declares at most 8 live sources.");
        let long_id = "x".repeat(65);
        let err = page_live_bindings(&page(&format!(
            "{{\"{long_id}\":{{\"live\":{{\"tool\":\"t\"}}}}}}"
        )))
        .unwrap_err();
        assert!(err.to_string().starts_with("Source id \"xxxx"), "{err}");
    }
}
