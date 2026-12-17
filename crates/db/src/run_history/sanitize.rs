//! Stored-text repair (TOOL-2 T2-6): TS
//! `sanitizeUtf16ForJson`/`sanitizeJsonValue` in
//! `packages/core/src/messages/events.ts`. PostgreSQL
//! rejects NUL in text and json. Rust strings cannot hold
//! unpaired UTF-16 halves, so only NUL needs replacing —
//! with U+FFFD, exactly as TS does.

use std::collections::HashMap;

use serde_json::{Map, Value};

/// Replace each NUL with U+FFFD.
pub fn sanitize_utf16_for_json(value: &str) -> String {
    if value.contains('\0') {
        value.replace('\0', "\u{fffd}")
    } else {
        value.to_owned()
    }
}

/// Deep-sanitize string leaves and keys. When sanitizing
/// collapses distinct keys, later ones take a `#2`, `#3`, …
/// suffix deterministically.
pub fn sanitize_json_value(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(sanitize_utf16_for_json(text)),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_json_value).collect()),
        Value::Object(object) => {
            let mut out = Map::new();
            let mut used: HashMap<String, usize> = HashMap::new();
            for (key, nested) in object {
                let mut safe_key = sanitize_utf16_for_json(key);
                let seen = used.entry(safe_key.clone()).or_insert(0);
                if *seen > 0 {
                    safe_key = format!("{safe_key}#{}", *seen + 1);
                }
                *seen += 1;
                out.insert(safe_key, sanitize_json_value(nested));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nul_becomes_replacement_char() {
        assert_eq!(sanitize_utf16_for_json("a\0b\0"), "a\u{fffd}b\u{fffd}");
        assert_eq!(sanitize_utf16_for_json("clean"), "clean");
    }

    #[test]
    fn deep_sanitize_and_key_collisions() {
        let value = json!({"a\0b": 1, "a\u{fffd}b": 2, "nested": [{"x\0": "v\0"}]});
        let sanitized = sanitize_json_value(&value);
        assert_eq!(
            sanitized,
            json!({"a\u{fffd}b": 1, "a\u{fffd}b#2": 2, "nested": [{"x\u{fffd}": "v\u{fffd}"}]})
        );
        // Insertion order of first-seen key wins the plain name.
        assert_eq!(sanitized["a\u{fffd}b"], 1);
    }

    #[test]
    fn non_strings_pass_through() {
        assert_eq!(sanitize_json_value(&json!(42)), 42);
        assert_eq!(sanitize_json_value(&Value::Null), Value::Null);
        assert_eq!(sanitize_json_value(&json!(true)), true);
    }
}
