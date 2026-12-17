//! Screen actions and app names for the person's
//! own computer (ACC-24): TS
//! `computers/screens/host-screen.ts` (the action
//! schemas) and `computers/host/user-computer-tools.ts`
//! (`userComputerAppName`). Validation reports the
//! first problem only, as the tool's handler does
//! (Y1): `actions.<path>: <message>` or
//! `actions: <message>`, with zod-shaped messages.

use serde_json::{Map, Value};

/// Actions one `user_computer_act` call may carry.
pub const HOST_SCREEN_MAX_ACTIONS: usize = 24;

/// The own-computer tool names (TS
/// `user-computer-tools.ts`).
pub const USER_COMPUTER_SHELL_TOOL: &str = "user_computer_shell";
pub const USER_COMPUTER_OBSERVE_TOOL: &str = "user_computer_observe";
pub const USER_COMPUTER_ACT_TOOL: &str = "user_computer_act";
pub const USER_COMPUTER_LIST_TOOL: &str = "user_computer_list";

/// Both screen tools look at or drive one app, so one
/// approval covers that app for the chat.
pub const USER_COMPUTER_SCREEN_TOOLS: [&str; 2] =
    [USER_COMPUTER_OBSERVE_TOOL, USER_COMPUTER_ACT_TOOL];

/// Every own-computer tool the gate special-cases.
pub const USER_COMPUTER_TOOLS: [&str; 3] = [
    USER_COMPUTER_SHELL_TOOL,
    USER_COMPUTER_OBSERVE_TOOL,
    USER_COMPUTER_ACT_TOOL,
];

/// The macOS and Windows desktops fetch a screen
/// driver; Linux has none yet.
pub fn has_screen_control(platform: Option<&str>) -> bool {
    matches!(platform, Some("darwin" | "win32"))
}

/// The app name a screen call names, as its approval
/// card shows it and later calls match it (G3):
/// characters outside letters, digits, space, and
/// `.&'+-` removed, white space joined and trimmed,
/// at most 60 UTF-16 units. Non-string values read
/// as JS `String(value)` does.
pub fn app_name(value: &Value) -> String {
    let raw = match value {
        Value::Null => String::new(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .map(app_name)
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    };
    let filtered: String = raw
        .chars()
        .filter(|ch| ch.is_alphanumeric() || matches!(ch, ' ' | '.' | '&' | '\'' | '+' | '-'))
        .collect();
    let joined = filtered.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    let mut units = 0usize;
    for ch in joined.chars() {
        let width = ch.len_utf16();
        if units + width > 60 {
            break;
        }
        units += width;
        out.push(ch);
    }
    out
}

fn received(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn too_big_int(path: &str, max: i64) -> String {
    format!("{path}: Too big: expected number to be <={max}")
}

fn too_small_int(path: &str, min: i64) -> String {
    format!("{path}: Too small: expected number to be >={min}")
}

/// An integer field: `Some(value)` when valid.
fn int_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    required: bool,
    min: i64,
    max: i64,
) -> Result<Option<Value>, String> {
    match object.get(key) {
        None => {
            if required {
                Err(format!("{path}: Invalid input: expected integer, received undefined"))
            } else {
                Ok(None)
            }
        }
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if number.is_i64() || number.is_u64() => {
                if value < min {
                    Err(too_small_int(path, min))
                } else if value > max {
                    Err(too_big_int(path, max))
                } else {
                    Ok(Some(Value::Number(value.into())))
                }
            }
            _ => Err(format!("{path}: Invalid input: expected integer, received number")),
        },
        Some(other) => Err(format!(
            "{path}: Invalid input: expected integer, received {}",
            received(other)
        )),
    }
}

/// A finite number field (coordinates).
fn number_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    required: bool,
    min: f64,
    max: f64,
) -> Result<Option<Value>, String> {
    match object.get(key) {
        None => {
            if required {
                Err(format!("{path}: Invalid input: expected number, received undefined"))
            } else {
                Ok(None)
            }
        }
        Some(Value::Number(number)) => match number.as_f64() {
            Some(value) if value.is_finite() => {
                if value < min {
                    Err(format!("{path}: Too small: expected number to be >={min}"))
                } else if value > max {
                    Err(format!("{path}: Too big: expected number to be <={max}"))
                } else {
                    Ok(Some(Value::Number(number.clone())))
                }
            }
            _ => Err(format!("{path}: Invalid input: expected number, received number")),
        },
        Some(other) => Err(format!(
            "{path}: Invalid input: expected number, received {}",
            received(other)
        )),
    }
}

fn string_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    required: bool,
    min: usize,
    max: usize,
) -> Result<Option<Value>, String> {
    match object.get(key) {
        None => {
            if required {
                Err(format!("{path}: Invalid input: expected string, received undefined"))
            } else {
                Ok(None)
            }
        }
        Some(Value::String(text)) => {
            let len = text.encode_utf16().count();
            if len < min {
                Err(format!("{path}: Too small: expected string to have >={min} characters"))
            } else if len > max {
                Err(format!("{path}: Too big: expected string to have <={max} characters"))
            } else {
                Ok(Some(Value::String(text.clone())))
            }
        }
        Some(other) => Err(format!(
            "{path}: Invalid input: expected string, received {}",
            received(other)
        )),
    }
}

fn bool_field(object: &Map<String, Value>, key: &str, path: &str) -> Result<Option<Value>, String> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(Value::Bool(*flag))),
        Some(other) => Err(format!(
            "{path}: Invalid input: expected boolean, received {}",
            received(other)
        )),
    }
}

fn enum_field(
    object: &Map<String, Value>,
    key: &str,
    path: &str,
    required: bool,
    options: &[&str],
) -> Result<Option<Value>, String> {
    match object.get(key) {
        None => {
            if required {
                Err(format!("{path}: Invalid input: expected string, received undefined"))
            } else {
                Ok(None)
            }
        }
        Some(Value::String(text)) if options.contains(&text.as_str()) => {
            Ok(Some(Value::String(text.clone())))
        }
        Some(Value::String(_)) => Err(format!(
            "{path}: Invalid option: expected one of {}",
            options
                .iter()
                .map(|option| format!("\"{option}\""))
                .collect::<Vec<_>>()
                .join("|")
        )),
        Some(other) => Err(format!(
            "{path}: Invalid input: expected string, received {}",
            received(other)
        )),
    }
}

fn put(object: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    if let Some(value) = value {
        object.insert(key.to_owned(), value);
    }
}

/// Validate one action (H:15-48) into its cleaned
/// form: known fields only, in schema order.
fn validate_action(index: usize, action: &Value) -> Result<Value, String> {
    let base = format!("actions.{index}");
    let Some(object) = action.as_object() else {
        return Err(format!(
            "{base}: Invalid input: expected object, received {}",
            received(action)
        ));
    };
    let kind_path = format!("{base}.kind");
    let kind = match object.get("kind") {
        None => {
            return Err(format!(
                "{kind_path}: Invalid input: expected string, received undefined"
            ))
        }
        Some(Value::String(text)) => text.clone(),
        Some(other) => {
            return Err(format!(
                "{kind_path}: Invalid input: expected string, received {}",
                received(other)
            ))
        }
    };
    let element = |out: &mut Map<String, Value>| -> Result<(), String> {
        put(
            out,
            "element",
            int_field(object, "element", &format!("{base}.element"), false, 0, 100_000)?,
        );
        Ok(())
    };
    let coordinates = |out: &mut Map<String, Value>| -> Result<(), String> {
        put(
            out,
            "x",
            number_field(object, "x", &format!("{base}.x"), false, 0.0, 20_000.0)?,
        );
        put(
            out,
            "y",
            number_field(object, "y", &format!("{base}.y"), false, 0.0, 20_000.0)?,
        );
        Ok(())
    };
    let mut out = Map::new();
    out.insert("kind".to_owned(), Value::String(kind.clone()));
    match kind.as_str() {
        "click" => {
            element(&mut out)?;
            coordinates(&mut out)?;
            put(
                &mut out,
                "button",
                enum_field(object, "button", &format!("{base}.button"), false, &["left", "right"])?,
            );
            put(
                &mut out,
                "double",
                bool_field(object, "double", &format!("{base}.double"))?,
            );
        }
        "type" => {
            put(
                &mut out,
                "text",
                string_field(object, "text", &format!("{base}.text"), true, 0, 10_000)?,
            );
            element(&mut out)?;
        }
        "set" => {
            put(
                &mut out,
                "element",
                int_field(object, "element", &format!("{base}.element"), true, 0, 100_000)?,
            );
            put(
                &mut out,
                "value",
                string_field(object, "value", &format!("{base}.value"), true, 0, 10_000)?,
            );
        }
        "key" => {
            put(
                &mut out,
                "key",
                string_field(object, "key", &format!("{base}.key"), true, 1, 32)?,
            );
            match object.get("modifiers") {
                None => {}
                Some(Value::Array(items)) => {
                    if items.len() > 4 {
                        return Err(format!(
                            "{base}.modifiers: Too big: expected array to have <=4 items"
                        ));
                    }
                    for (i, item) in items.iter().enumerate() {
                        let path = format!("{base}.modifiers.{i}");
                        match item {
                            Value::String(text)
                                if ["cmd", "shift", "option", "ctrl"].contains(&text.as_str()) => {}
                            Value::String(_) => {
                                return Err(format!(
                                    "{path}: Invalid option: expected one of \"cmd\"|\"shift\"|\"option\"|\"ctrl\""
                                ))
                            }
                            other => {
                                return Err(format!(
                                    "{path}: Invalid input: expected string, received {}",
                                    received(other)
                                ))
                            }
                        }
                    }
                    out.insert("modifiers".to_owned(), Value::Array(items.clone()));
                }
                Some(other) => {
                    return Err(format!(
                        "{base}.modifiers: Invalid input: expected array, received {}",
                        received(other)
                    ))
                }
            }
            element(&mut out)?;
        }
        "scroll" => {
            put(
                &mut out,
                "direction",
                enum_field(
                    object,
                    "direction",
                    &format!("{base}.direction"),
                    true,
                    &["up", "down", "left", "right"],
                )?,
            );
            put(
                &mut out,
                "amount",
                int_field(object, "amount", &format!("{base}.amount"), false, 1, 20)?,
            );
            element(&mut out)?;
            coordinates(&mut out)?;
        }
        "menu" => {
            let path = format!("{base}.path");
            match object.get("path") {
                None => {
                    return Err(format!(
                        "{path}: Invalid input: expected array, received undefined"
                    ))
                }
                Some(Value::Array(items)) => {
                    if items.is_empty() {
                        return Err(format!(
                            "{path}: Too small: expected array to have >=1 items"
                        ));
                    }
                    if items.len() > 8 {
                        return Err(format!(
                            "{path}: Too big: expected array to have <=8 items"
                        ));
                    }
                    for (i, item) in items.iter().enumerate() {
                        let item_path = format!("{path}.{i}");
                        match item {
                            Value::String(text) => {
                                let len = text.encode_utf16().count();
                                if len == 0 {
                                    return Err(format!(
                                        "{item_path}: Too small: expected string to have >=1 characters"
                                    ));
                                }
                                if len > 200 {
                                    return Err(format!(
                                        "{item_path}: Too big: expected string to have <=200 characters"
                                    ));
                                }
                            }
                            other => {
                                return Err(format!(
                                    "{item_path}: Invalid input: expected string, received {}",
                                    received(other)
                                ))
                            }
                        }
                    }
                    out.insert("path".to_owned(), Value::Array(items.clone()));
                }
                Some(other) => {
                    return Err(format!(
                        "{path}: Invalid input: expected array, received {}",
                        received(other)
                    ))
                }
            }
        }
        "wait" => {
            put(
                &mut out,
                "ms",
                int_field(object, "ms", &format!("{base}.ms"), true, 0, 5_000)?,
            );
        }
        _ => {
            return Err(format!(
                "{kind_path}: Invalid option: expected one of \"click\"|\"type\"|\"set\"|\"key\"|\"scroll\"|\"menu\"|\"wait\""
            ))
        }
    }
    Ok(Value::Object(out))
}

/// Validate the `actions` argument (Y1): 1 to 24
/// actions, first problem only. Returns the cleaned
/// actions to send to the computer.
pub fn validate_actions(value: &Value) -> Result<Vec<Value>, String> {
    let Some(items) = value.as_array() else {
        return Err(format!(
            "actions: Invalid input: expected array, received {}",
            received(value)
        ));
    };
    if items.is_empty() {
        return Err("actions: Too small: expected array to have >=1 items".to_owned());
    }
    if items.len() > HOST_SCREEN_MAX_ACTIONS {
        return Err(format!(
            "actions: Too big: expected array to have <={} items",
            HOST_SCREEN_MAX_ACTIONS
        ));
    }
    items.iter().enumerate().map(|(i, a)| validate_action(i, a)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn app_names_clean_and_match() {
        assert_eq!(app_name(&json!("Notes")), "Notes");
        assert_eq!(app_name(&json!("notes ")), "notes");
        assert_eq!(app_name(&json!("No*tes")), "Notes");
        assert_eq!(app_name(&json!("  My   App  ")), "My App");
        assert_eq!(app_name(&json!("A&B + Co.")), "A&B + Co.");
        assert_eq!(app_name(&Value::Null), "");
        assert_eq!(app_name(&json!(42)), "42");
        assert_eq!(app_name(&json!([1, 2])), "12");
        assert_eq!(app_name(&json!({ "a": 1 })), "object Object");
        let long = "x".repeat(70);
        assert_eq!(app_name(&json!(long)).chars().count(), 60);
    }

    #[test]
    fn actions_validate_and_clean() {
        let ok = validate_actions(&json!([
            { "kind": "click", "element": 3, "extra": true },
            { "kind": "type", "text": "hi" },
            { "kind": "wait", "ms": 100 },
        ]))
        .unwrap();
        assert_eq!(ok[0], json!({ "kind": "click", "element": 3 }));
        assert_eq!(ok[1], json!({ "kind": "type", "text": "hi" }));
        assert_eq!(
            validate_actions(&json!({})).unwrap_err(),
            "actions: Invalid input: expected array, received object"
        );
        assert_eq!(
            validate_actions(&json!([])).unwrap_err(),
            "actions: Too small: expected array to have >=1 items"
        );
        let many: Vec<Value> = (0..25).map(|_| json!({ "kind": "wait", "ms": 1 })).collect();
        assert_eq!(
            validate_actions(&Value::Array(many)).unwrap_err(),
            "actions: Too big: expected array to have <=24 items"
        );
        assert_eq!(
            validate_actions(&json!([{ "kind": "fly" }])).unwrap_err(),
            "actions.0.kind: Invalid option: expected one of \"click\"|\"type\"|\"set\"|\"key\"|\"scroll\"|\"menu\"|\"wait\""
        );
        assert_eq!(
            validate_actions(&json!([{ "kind": "click", "element": -1 }])).unwrap_err(),
            "actions.0.element: Too small: expected number to be >=0"
        );
        assert_eq!(
            validate_actions(&json!([{ "kind": "set", "value": "x" }])).unwrap_err(),
            "actions.0.element: Invalid input: expected integer, received undefined"
        );
        assert_eq!(
            validate_actions(&json!([{ "kind": "wait", "ms": 6000 }])).unwrap_err(),
            "actions.0.ms: Too big: expected number to be <=5000"
        );
        assert!(validate_actions(&json!([{ "kind": "menu", "path": [] }])).is_err());
        assert!(validate_actions(&json!([{ "kind": "scroll", "direction": "up", "amount": 21 }])).is_err());
        assert!(validate_actions(&json!([{ "kind": "key", "key": "a", "modifiers": ["hyper"] }])).is_err());
    }
}
