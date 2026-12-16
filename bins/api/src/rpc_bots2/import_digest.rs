use rakazo_contracts::integrations::AgentImportManyAgent;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{AgentImportCreateInput, AgentImportFile, RpcError, fnv_hex, trim_import_field};

pub(super) fn single(input: &AgentImportCreateInput) -> Result<String, RpcError> {
    let Value::Object(mut request) = serde_json::to_value(input).map_err(|_| digest_error())?
    else {
        return Err(digest_error());
    };
    request.remove("importKey");
    request.insert("name".into(), trim_import_field(&input.name).into());
    request.insert(
        "description".into(),
        trim_import_field(&input.description).into(),
    );
    Ok(digest(Value::Object(request)))
}

pub(super) fn batch(agent: &AgentImportManyAgent) -> String {
    digest(match agent.workspace_files.as_deref() {
        Some(ids) if !ids.is_empty() => json!({ "files": agent.files, "workspaceFiles": ids }),
        _ => json!({ "files": agent.files }),
    })
}

fn digest(value: Value) -> String {
    format!("{:x}", Sha256::digest(canonical_json(value).as_bytes()))
}

// JSON.stringify enumerates integer-index keys first. Its sort order is UTF-16.
fn canonical_json(value: Value) -> String {
    match value {
        Value::Array(values) => {
            let mut entries: Vec<_> = values.into_iter().map(canonical_json).collect();
            entries.sort_unstable_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            format!("[{}]", entries.join(","))
        }
        Value::Object(object) => canonical_object(object),
        primitive => primitive.to_string(),
    }
}

fn canonical_object(object: Map<String, Value>) -> String {
    let mut entries: Vec<_> = object.into_iter().collect();
    entries.sort_unstable_by(|(a, _), (b, _)| {
        js_property_index(a)
            .cmp(&js_property_index(b))
            .then_with(|| a.encode_utf16().cmp(b.encode_utf16()))
    });
    let members: Vec<_> = entries
        .into_iter()
        .map(|(key, value)| format!("{}:{}", Value::String(key), canonical_json(value)))
        .collect();
    format!("{{{}}}", members.join(","))
}

fn js_property_index(key: &str) -> u32 {
    key.parse::<u32>()
        .ok()
        .filter(|index| index.to_string() == key)
        .unwrap_or(u32::MAX)
}

fn digest_error() -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Could not prepare the import".into(),
        status: 500,
    }
}

// Match the earlier Rust digest only when replaying an existing row.
pub(super) fn legacy(files: &[AgentImportFile], extra: &str) -> String {
    let mut text = extra.to_owned();
    for file in files {
        text.push('\n');
        text.push_str(&file.path);
        text.push('\n');
        text.push_str(&file.content);
    }
    fnv_hex(&text)
}

/// Legacy single-import digest. The earlier implementation serialized
/// the extra object through a BTreeMap, so its keys were sorted; this
/// workspace now uses serde_json's preserve_order, so sort explicitly
/// (object keys only, array order preserved) to keep matching rows
/// written before that flip.
pub(super) fn legacy_single(input: &AgentImportCreateInput) -> String {
    let extra = json!({
        "name": input.name.trim(),
        "description": input.description,
        "selection": input.selection,
    });
    legacy(&input.files, &sorted_keys_json(&extra))
}

fn sorted_keys_json(value: &Value) -> String {
    match value {
        Value::Array(values) => {
            let entries: Vec<String> = values.iter().map(sorted_keys_json).collect();
            format!("[{}]", entries.join(","))
        }
        Value::Object(object) => {
            let mut keys: Vec<&String> = object.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            let members: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}:{}", Value::String(key.clone()), sorted_keys_json(&object[key])))
                .collect();
            format!("{{{}}}", members.join(","))
        }
        primitive => primitive.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_digest_matches_typescript_string_and_property_order() {
        let files = json!([
            {"path": "😀.md", "content": "✨\n"},
            {"path": "\u{e000}.md", "content": "second"},
        ]);
        let skills = json!({ "😀": [], "\u{e000}": [], "10": [], "2": [] });
        let reference = "a834006ff5ef492e30ea64c482354fb73a3d2d66df63ef51c43f1e8b6b2c72a4";
        assert_eq!(
            digest(json!({ "files": files, "skillFiles": skills })),
            reference
        );
        let reordered = files.as_array().unwrap().iter().rev().collect::<Vec<_>>();
        assert_eq!(
            digest(json!({ "skillFiles": skills, "files": reordered })),
            reference
        );
    }
}
