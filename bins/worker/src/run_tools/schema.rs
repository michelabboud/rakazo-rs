//! Argument checking against a tool's JSON Schema (TOOL-1
//! T1-6): required fields, types, enums, string and array
//! limits, `additionalProperties: false`, nested objects and
//! items. A failure names one field path with no value:
//! `Tool arguments are invalid: <path>: <reason>`, the root
//! path being `input`.

use serde_json::Value;

fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn matches_type(value: &Value, expected: &str) -> bool {
    match expected {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => {
            value.as_i64().is_some()
                || value.as_u64().is_some()
                || value
                    .as_f64()
                    .is_some_and(|n| n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_992.0)
        }
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// Validate `args` against `schema`; the error is the
/// `<path>: <reason>` text (no values in it).
pub fn validate(schema: &Value, args: &Value) -> Result<(), String> {
    validate_at(schema, args, "input")
}

fn validate_at(schema: &Value, value: &Value, path: &str) -> Result<(), String> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };

    if let Some(combinator) = ["anyOf", "oneOf"].into_iter().find(|key| schema.contains_key(*key)) {
        let options = schema[combinator].as_array().cloned().unwrap_or_default();
        let matches = options
            .iter()
            .filter(|option| validate_at(option, value, path).is_ok())
            .count();
        let holds = if combinator == "anyOf" { matches >= 1 } else { matches == 1 };
        if !holds {
            return Err(format!("{path}: does not match the schema"));
        }
    }
    if let Some(all_of) = schema.get("allOf").and_then(Value::as_array) {
        for option in all_of {
            validate_at(option, value, path)?;
        }
    }

    if let Some(expected) = schema.get("type") {
        let ok = match expected {
            Value::String(name) => matches_type(value, name),
            Value::Array(names) => names
                .iter()
                .filter_map(Value::as_str)
                .any(|name| matches_type(value, name)),
            _ => true,
        };
        if !ok {
            let wanted = match expected {
                Value::String(name) => name.clone(),
                Value::Array(names) => names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" or "),
                _ => type_name(value).to_owned(),
            };
            return Err(format!("{path}: expected {wanted}"));
        }
    }

    if let Some(allowed) = schema.get("enum").and_then(Value::as_array)
        && !allowed.iter().any(|candidate| candidate == value)
    {
        return Err(format!("{path}: is not one of the allowed values"));
    }
    if let Some(wanted) = schema.get("const")
        && wanted != value
    {
        return Err(format!("{path}: is not the allowed value"));
    }

    if let Value::String(text) = value {
        let length = text.encode_utf16().count();
        if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
            && (length as u64) < min
        {
            return Err(format!("{path}: is too short"));
        }
        if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
            && (length as u64) > max
        {
            return Err(format!("{path}: is too long"));
        }
    }

    if let Value::Array(items) = value {
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
            && (items.len() as u64) < min
        {
            return Err(format!("{path}: has too few items"));
        }
        if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
            && (items.len() as u64) > max
        {
            return Err(format!("{path}: has too many items"));
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                validate_at(item_schema, item, &format!("{path}[{index}]"))?;
            }
        }
    }

    if let Value::Object(object) = value {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(name) {
                    return Err(format!("{path}.{name}: is required"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        match schema.get("additionalProperties") {
            Some(Value::Bool(false)) => {
                for key in object.keys() {
                    let known = properties.is_some_and(|props| props.contains_key(key));
                    if !known {
                        return Err(format!("{path}.{key}: is not allowed"));
                    }
                }
            }
            Some(additional) if !additional.is_null() && !additional.is_boolean() => {
                for (key, entry) in object {
                    let known = properties.is_some_and(|props| props.contains_key(key));
                    if !known {
                        validate_at(additional, entry, &format!("{path}.{key}"))?;
                    }
                }
            }
            _ => {}
        }
        if let Some(properties) = properties {
            for (key, entry) in object {
                if let Some(property_schema) = properties.get(key) {
                    validate_at(property_schema, entry, &format!("{path}.{key}"))?;
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn required_and_additional_properties() {
        let schema = json!({
            "type": "object",
            "required": ["to"],
            "properties": {"to": {"type": "string"}},
            "additionalProperties": false,
        });
        assert!(validate(&schema, &json!({"to": "x"})).is_ok());
        assert_eq!(
            validate(&schema, &json!({})).unwrap_err(),
            "input.to: is required"
        );
        assert_eq!(
            validate(&schema, &json!({"to": "x", "cc": "y"})).unwrap_err(),
            "input.cc: is not allowed"
        );
    }

    #[test]
    fn types_enums_and_limits() {
        let schema = json!({
            "type": "object",
            "properties": {
                "mode": {"enum": ["a", "b"]},
                "count": {"type": "integer"},
                "name": {"type": "string", "minLength": 2, "maxLength": 3},
                "tags": {"type": "array", "maxItems": 1, "items": {"type": "string"}},
            },
        });
        assert_eq!(
            validate(&schema, &json!({"mode": "z"})).unwrap_err(),
            "input.mode: is not one of the allowed values"
        );
        assert_eq!(
            validate(&schema, &json!({"count": 1.5})).unwrap_err(),
            "input.count: expected integer"
        );
        assert_eq!(
            validate(&schema, &json!({"name": "abcd"})).unwrap_err(),
            "input.name: is too long"
        );
        assert_eq!(
            validate(&schema, &json!({"name": "a"})).unwrap_err(),
            "input.name: is too short"
        );
        assert_eq!(
            validate(&schema, &json!({"tags": ["ok", "extra"]})).unwrap_err(),
            "input.tags: has too many items"
        );
        assert_eq!(
            validate(&schema, &json!({"tags": [7]})).unwrap_err(),
            "input.tags[0]: expected string"
        );
        assert!(validate(&schema, &json!({"mode": "a", "count": 2, "name": "ab"})).is_ok());
    }

    #[test]
    fn errors_carry_no_values() {
        let schema = json!({"type": "object", "properties": {"secret": {"type": "string"}}});
        let error = validate(&schema, &json!({"secret": 42})).unwrap_err();
        assert!(!error.contains("42"), "no value leaked: {error}");
    }
}
