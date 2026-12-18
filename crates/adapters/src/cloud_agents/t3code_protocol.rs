//! The T3 Code protocol fingerprint (TOOL-26):
//! representative calls checked against the tools
//! a server advertises, by a conservative schema
//! walk — unfamiliar schema forms fail closed,
//! explicitly unconstrained schemas accept leaf
//! values only. TS source: `t3code-connections.ts`
//! (`PROTOCOL`, `matchesProtocol`, `acceptsInput`).

use serde_json::{Value, json};

/// Representative calls per required tool.
fn protocol() -> Vec<(&'static str, Vec<Value>)> {
    vec![
        ("t3_project_list", vec![json!({ "cursor": 0, "limit": 100 })]),
        (
            "t3_thread_launch",
            vec![
                json!({ "title": "Task", "message": "Prompt", "clientRequestId": "request", "scratch": true }),
                json!({
                    "title": "Task",
                    "message": "Prompt",
                    "clientRequestId": "request",
                    "projectId": "project",
                    "workspaceStrategy": { "type": "worktree", "baseRef": "HEAD" },
                }),
                json!({
                    "title": "Task",
                    "message": "Prompt",
                    "clientRequestId": "request",
                    "scratch": true,
                    "modelSelection": { "instanceId": "provider", "model": "model" },
                }),
            ],
        ),
        (
            "t3_thread_read",
            vec![json!({ "threadId": "thread", "limit": 1, "runLimit": 50 })],
        ),
        (
            "t3_thread_send",
            vec![json!({ "threadId": "thread", "message": "Prompt", "mode": "queue" })],
        ),
        (
            "t3_thread_interrupt",
            vec![json!({ "threadId": "thread", "runId": "run" })],
        ),
        (
            "t3_queue",
            vec![json!({ "action": "cancel", "threadId": "thread", "queuedRunId": "run" })],
        ),
        ("orchestrator_capabilities", vec![json!({})]),
    ]
}

/// The tool names the protocol requires (also the
/// per-bot completeness set for assignments).
pub fn protocol_tools() -> Vec<&'static str> {
    protocol().into_iter().map(|(name, _)| name).collect()
}

/// Whether advertised tools (name, input schema)
/// accept every representative call.
pub fn matches_protocol(tools: &[(String, Value)]) -> bool {
    protocol().iter().all(|(name, calls)| {
        let schema = tools
            .iter()
            .find(|(tool_name, _)| tool_name == name)
            .map(|(_, schema)| schema);
        calls.iter().all(|args| match schema {
            Some(schema) => accepts_input(schema, args, schema, 0, &mut 1024),
            None => false,
        })
    })
}

const ANNOTATION_KEYS: [&str; 8] = [
    "description", "title", "default", "examples", "$comment", "deprecated", "readOnly",
    "writeOnly",
];

fn accepts_input(
    schema: &Value,
    input: &Value,
    root: &Value,
    depth: usize,
    work: &mut i64,
) -> bool {
    *work -= 1;
    if *work < 0 || depth > 12 {
        return false;
    }
    // Unconstrained schemas accept leaf values
    // only: an object argument, including a whole
    // tool input, must be described as one.
    let leaf = input.is_null() || !input.is_object();
    if let Some(flag) = schema.as_bool() {
        return flag && leaf;
    }
    let Some(value) = schema.as_object() else {
        return false;
    };
    if value.keys().all(|key| ANNOTATION_KEYS.contains(&key.as_str())) {
        return leaf;
    }
    if let Some(reference) = value.get("$ref").and_then(Value::as_str) {
        let Some(rest) = reference.strip_prefix("#/") else {
            return false;
        };
        let mut target = root;
        for part in rest.split('/') {
            let key = part.replace("~1", "/").replace("~0", "~");
            let Some(object) = target.as_object() else {
                return false;
            };
            let Some(next) = object.get(&key) else {
                return false;
            };
            target = next;
        }
        return accepts_input(target, input, root, depth + 1, work);
    }
    if value.contains_key("not") || value.contains_key("if") {
        return false;
    }
    if let Some(all_of) = value.get("allOf").and_then(Value::as_array)
        && !all_of.iter().all(|part| accepts_input(part, input, root, depth + 1, work))
    {
        return false;
    }
    let alternatives = value
        .get("anyOf")
        .or_else(|| value.get("oneOf"))
        .and_then(Value::as_array);
    if let Some(alternatives) = alternatives {
        return alternatives
            .iter()
            .any(|part| accepts_input(part, input, root, depth + 1, work));
    }
    if let Some(wanted) = value.get("const") {
        return wanted == input;
    }
    if let Some(choices) = value.get("enum").and_then(Value::as_array) {
        return choices.iter().any(|choice| choice == input);
    }
    let schema_type = value.get("type").and_then(Value::as_str);
    if input.is_object() {
        if schema_type != Some("object") {
            return false;
        }
        let args = input.as_object().expect("object checked");
        let required_ok = match value.get("required") {
            None => true,
            Some(Value::Array(required)) => required.iter().all(|key| {
                key.as_str().is_some_and(|key| args.contains_key(key))
            }),
            Some(_) => false,
        };
        if !required_ok {
            return false;
        }
        let properties = value.get("properties").and_then(Value::as_object);
        return args.iter().all(|(key, item)| {
            let property = properties.and_then(|props| props.get(key));
            match property {
                Some(property) => accepts_input(property, item, root, depth + 1, work),
                None => accepts_input(&Value::Null, item, root, depth + 1, work),
            }
        });
    }
    if let Some(number) = input.as_f64() {
        let bounds = |key: &str| value.get(key).and_then(Value::as_f64);
        return (schema_type == Some("number") || schema_type == Some("integer"))
            && bounds("minimum").is_none_or(|min| number >= min)
            && bounds("maximum").is_none_or(|max| number <= max);
    }
    if let Some(text) = input.as_str() {
        let length = text.encode_utf16().count() as f64;
        return schema_type == Some("string")
            && value
                .get("minLength")
                .and_then(Value::as_f64)
                .is_none_or(|min| length >= min)
            && value
                .get("maxLength")
                .and_then(Value::as_f64)
                .is_none_or(|max| length <= max);
    }
    input.is_boolean() && schema_type == Some("boolean")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tools_with(schema: Value) -> Vec<(String, Value)> {
        protocol_tools()
            .into_iter()
            .map(|name| (name.to_owned(), schema.clone()))
            .collect()
    }

    fn unconstrained() -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": { "type": "string" },
                "message": { "type": "string" },
                "clientRequestId": { "type": "string" },
                "scratch": { "type": "boolean" },
                "projectId": { "type": "string" },
                "workspaceStrategy": {
                    "type": "object",
                    "properties": {
                        "type": { "type": "string" },
                        "baseRef": { "type": "string" },
                    },
                },
                "modelSelection": {
                    "type": "object",
                    "properties": {
                        "instanceId": { "type": "string" },
                        "model": { "type": "string" },
                    },
                },
                "threadId": { "type": "string" },
                "limit": { "type": "integer" },
                "runLimit": { "type": "integer" },
                "cursor": { "type": "integer" },
                "mode": { "type": "string" },
                "runId": { "type": "string" },
                "action": { "type": "string" },
                "queuedRunId": { "type": "string" },
            },
        })
    }

    #[test]
    fn unconstrained_leaf_schemas_accept() {
        // {} describes nothing: every representative
        // object input must fail.
        assert!(!matches_protocol(&tools_with(json!({}))));
        assert!(matches_protocol(&tools_with(unconstrained())));
    }

    #[test]
    fn annotation_only_properties_accept_leaves() {
        let mut schema = unconstrained();
        schema["properties"]["instanceId"] =
            json!({ "description": "Model", "title": "Model", "default": null, "examples": ["model"] });
        let mut launch_schema = schema.clone();
        launch_schema["properties"]["modelSelection"]["properties"]["instanceId"] =
            json!({ "description": "Model" });
        let tools: Vec<(String, Value)> = protocol_tools()
            .into_iter()
            .map(|name| {
                let value = if name == "t3_thread_launch" {
                    launch_schema.clone()
                } else {
                    schema.clone()
                };
                (name.to_owned(), value)
            })
            .collect();
        assert!(matches_protocol(&tools));
        // A boolean schema as a leaf property passes;
        // a bounded number schema does not describe a string.
        let mut bounded = unconstrained();
        bounded["properties"]["modelSelection"]["properties"]["instanceId"] =
            json!({ "minimum": 1 });
        let tools: Vec<(String, Value)> = protocol_tools()
            .into_iter()
            .map(|name| {
                let value = if name == "t3_thread_launch" {
                    bounded.clone()
                } else {
                    schema.clone()
                };
                (name.to_owned(), value)
            })
            .collect();
        assert!(!matches_protocol(&tools));
    }

    #[test]
    fn local_refs_resolve_external_do_not() {
        let mut schema = unconstrained();
        schema["$defs"] = json!({ "id": { "type": "string" } });
        schema["properties"]["threadId"] = json!({ "$ref": "#/$defs/id" });
        assert!(matches_protocol(&tools_with(schema.clone())));
        schema["properties"]["threadId"] = json!({ "$ref": "https://schemas.example.test/id" });
        assert!(!matches_protocol(&tools_with(schema)));
    }

    #[test]
    fn branching_refs_are_bounded() {
        for cyclic in [true, false] {
            let mut definitions = serde_json::Map::new();
            for i in 0..8 {
                let target = if cyclic { 0 } else { i + 1 };
                let refs: Vec<Value> = (0..16)
                    .map(|_| json!({ "$ref": format!("#/$defs/level{target}") }))
                    .collect();
                definitions.insert(format!("level{i}"), json!({ "anyOf": refs }));
            }
            definitions.insert("level8".to_owned(), json!(false));
            let mut schema = unconstrained();
            schema["$defs"] = Value::Object(definitions);
            schema["$ref"] = json!("#/$defs/level0");
            assert!(!matches_protocol(&tools_with(schema)), "cyclic={cyclic}");
        }
    }

    #[test]
    fn enum_and_required_are_checked() {
        let mut schema = unconstrained();
        schema["properties"]["mode"] = json!({ "enum": ["steer"] });
        assert!(!matches_protocol(&tools_with(schema)));
        let mut schema = unconstrained();
        schema["required"] = json!(["unsupported"]);
        assert!(!matches_protocol(&tools_with(schema)));
    }
}
