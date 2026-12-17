//! The account archive's shape (ACC-19, A4/A5, S11):
//! entry-name forms, the order state machine the importer
//! drives, and the message id rewrites. Pure. TS source:
//! `apps/api/src/account/account-import.ts`
//! (`parseEntryName`, `AccountImporter.open`, `remapIds`,
//! `remapPageLinks`, `settleRunningHelpers`),
//! `apps/api/src/account/account-home-path.ts`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;

use crate::runs::STOPPED_HELPER_RESULT;

/// One archive entry by its documented form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArchiveEntry {
    Manifest,
    Records { space_id: String },
    Artifact {
        space_id: String,
        artifact_id: String,
    },
    Home {
        space_id: String,
        bot_id: String,
        path: String,
    },
    Executables {
        space_id: String,
    },
}

impl ArchiveEntry {
    pub fn space_id(&self) -> Option<&str> {
        match self {
            Self::Manifest => None,
            Self::Records { space_id }
            | Self::Artifact { space_id, .. }
            | Self::Home { space_id, .. }
            | Self::Executables { space_id } => Some(space_id),
        }
    }
}

/// Why an archive was refused (message texts are TS's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveRefusal {
    /// Not a readable Rakazo export.
    Unreadable,
    /// An unexpected file.
    Unexpected,
    /// Files out of order.
    OutOfOrder,
}

impl ArchiveRefusal {
    pub fn text(self) -> &'static str {
        match self {
            Self::Unreadable => "The file is not a readable Rakazo export.",
            Self::Unexpected => "The export contains an unexpected file.",
            Self::OutOfOrder => "The export's files are out of order.",
        }
    }
}

impl std::fmt::Display for ArchiveRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.text())
    }
}

impl std::error::Error for ArchiveRefusal {}

/// `isAccountHomePath` on a POSIX host: no NUL, no
/// Windows root, no empty, `.` or `..` segments (the same
/// rule `account_export_routes` applies on export).
pub fn is_account_home_path(value: &str) -> bool {
    if value.contains('\0') || value.starts_with('\\') {
        return false;
    }
    let bytes = value.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    if !value.split('/').all(|part| !part.is_empty()) {
        return false;
    }
    !value
        .split(['/', '\\'])
        .any(|part| part == "." || part == "..")
}

/// Only the documented layout is accepted (A4); anything
/// else, including `..` or absolute paths, is unexpected.
/// The first entry must be the manifest, else unreadable.
pub fn parse_entry_name(name: &str, index: usize) -> Result<ArchiveEntry, ArchiveRefusal> {
    use ArchiveRefusal::{Unreadable, Unexpected};
    if index == 0 {
        if name != rakazo_contracts::account::ACCOUNT_EXPORT_MANIFEST_PATH {
            return Err(Unreadable);
        }
        return Ok(ArchiveEntry::Manifest);
    }
    if name.contains('\0') {
        return Err(Unexpected);
    }
    let segments: Vec<&str> = name.split('/').collect();
    if segments
        .iter()
        .any(|segment| segment.is_empty() || *segment == "." || *segment == "..")
    {
        return Err(Unexpected);
    }
    let root = segments.first().copied();
    let space_id = segments.get(1).copied();
    let section = segments.get(2).copied();
    let id = segments.get(3).copied();
    let rest = &segments[4.min(segments.len())..];
    let has_backslash = |part: Option<&str>| part.is_some_and(|part| part.contains('\\'));
    if root != Some("spaces")
        || space_id.is_none()
        || has_backslash(space_id)
        || has_backslash(id)
    {
        return Err(Unexpected);
    }
    let space_id = space_id.unwrap().to_owned();
    match section {
        Some("records.jsonl") if id.is_none() => {
            Ok(ArchiveEntry::Records { space_id })
        }
        Some("executables.json") if id.is_none() => {
            Ok(ArchiveEntry::Executables { space_id })
        }
        Some("artifacts") if id.is_some() && rest.is_empty() => Ok(ArchiveEntry::Artifact {
            space_id,
            artifact_id: id.unwrap().to_owned(),
        }),
        Some("homes") if id.is_some() => {
            let path = rest.join("/");
            if is_account_home_path(&path) {
                Ok(ArchiveEntry::Home {
                    space_id,
                    bot_id: id.unwrap().to_owned(),
                    path,
                })
            } else {
                Err(Unexpected)
            }
        }
        _ => Err(Unexpected),
    }
}

/// The order state machine (A5) the importer drives:
/// `records.jsonl` of a space opens it after the previous
/// space is finished, other entries of the open space
/// follow its records, and `executables.json` comes once.
#[derive(Debug)]
pub struct EntrySequencer {
    known: HashSet<String>,
    finished: HashSet<String>,
    current: Option<String>,
    records_done: bool,
    executables_done: bool,
}

impl EntrySequencer {
    pub fn new(space_ids: impl IntoIterator<Item = String>) -> Self {
        Self {
            known: space_ids.into_iter().collect(),
            finished: HashSet::new(),
            current: None,
            records_done: false,
            executables_done: false,
        }
    }

    /// The open space's source id, if any.
    pub fn current(&self) -> Option<&str> {
        self.current.as_deref()
    }

    pub fn records_done(&self) -> bool {
        self.records_done
    }

    /// A `records.jsonl` entry opens its space (TS
    /// `open`, after the previous space was finished): a
    /// space already finished or open is out of order, an
    /// unknown one unexpected.
    pub fn records_opened(&mut self, space_id: &str) -> Result<(), ArchiveRefusal> {
        if self.finished.contains(space_id)
            || self.current.is_some()
            || !self.known.contains(space_id)
        {
            return Err(if self.known.contains(space_id) {
                ArchiveRefusal::OutOfOrder
            } else {
                ArchiveRefusal::Unexpected
            });
        }
        self.current = Some(space_id.to_owned());
        self.records_done = false;
        self.executables_done = false;
        Ok(())
    }

    /// The open space's records are fully read (TS
    /// `closeRecords`): its files may now follow.
    pub fn records_closed(&mut self) {
        self.records_done = true;
    }

    /// An executables, artifact or home entry of the
    /// open space (TS `open` for the non-records kinds):
    /// the space must be the open one with records done,
    /// and `executables.json` comes only once.
    pub fn space_entry(&mut self, entry: &ArchiveEntry) -> Result<(), ArchiveRefusal> {
        let in_open_space = self.current.is_some()
            && entry.space_id() == self.current.as_deref()
            && self.records_done;
        if !in_open_space {
            return Err(ArchiveRefusal::OutOfOrder);
        }
        if matches!(entry, ArchiveEntry::Executables { .. }) {
            if self.executables_done {
                return Err(ArchiveRefusal::Unexpected);
            }
            self.executables_done = true;
        }
        Ok(())
    }

    /// Finishing the open space (TS `finishSpace`): its
    /// records must be done, else unreadable. Returns the
    /// finished space's source id.
    pub fn finish_space(&mut self) -> Result<Option<String>, ArchiveRefusal> {
        if self.current.is_some() && !self.records_done {
            return Err(ArchiveRefusal::Unreadable);
        }
        let Some(current) = self.current.take() else {
            return Ok(None);
        };
        self.finished.insert(current.clone());
        self.records_done = false;
        self.executables_done = false;
        Ok(Some(current))
    }

    /// Manifest spaces never opened (TS `finish` creates
    /// them empty, after the others), in manifest order.
    pub fn unopened(&self, manifest_ids: &[String]) -> Vec<String> {
        manifest_ids
            .iter()
            .filter(|id| !self.finished.contains(*id))
            .cloned()
            .collect()
    }
}

/// Replaces every string that is exactly a mapped id;
/// ids are random, so plain text never collides (S11).
pub fn remap_ids(value: &Value, ids: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) => ids
            .get(text)
            .map_or_else(|| value.clone(), |next| Value::String(next.clone())),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| remap_ids(item, ids)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), remap_ids(item, ids)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Bots name pages inside their words as `[title](page:id)`,
/// which whole-value ids miss: every `(page:<id>)` in
/// every string is rewritten (S11).
pub fn remap_page_links(value: &Value, ids: &HashMap<String, String>) -> Value {
    match value {
        Value::String(text) => Value::String(remap_page_links_in(text, ids)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|item| remap_page_links(item, ids)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| (key.clone(), remap_page_links(item, ids)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn remap_page_links_in(text: &str, ids: &HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("(page:") {
        out.push_str(&rest[..start + 6]);
        let after = &rest[start + 6..];
        let id_len = after
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || *byte == b'_' || *byte == b'-')
            .count();
        let id = &after[..id_len];
        if (1..=64).contains(&id_len) && after[id_len..].starts_with(')') {
            out.push_str(ids.get(id).map_or(id, String::as_str));
            out.push(')');
            rest = &after[id_len + 1..];
        } else {
            out.push_str(id);
            rest = &after[id_len..];
        }
    }
    out.push_str(rest);
    out
}

/// No run comes across with an archive, so a helper card
/// still working there shows as stopped (S11).
pub fn settle_running_helpers(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| {
            let running = block.as_object().is_some_and(|fields| {
                fields.get("kind").and_then(Value::as_str) == Some("subagent")
                    && fields.get("status").and_then(Value::as_str) == Some("running")
            });
            if !running {
                return block.clone();
            }
            let mut fields = block.as_object().unwrap().clone();
            fields.insert(
                "status".to_owned(),
                Value::String("failed".to_owned()),
            );
            fields.insert(
                "result".to_owned(),
                Value::String(STOPPED_HELPER_RESULT.to_owned()),
            );
            Value::Object(fields)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn entry_name_forms() {
        assert_eq!(
            parse_entry_name("manifest.json", 0),
            Ok(ArchiveEntry::Manifest)
        );
        assert_eq!(
            parse_entry_name("spaces/s1/records.jsonl", 1),
            Ok(ArchiveEntry::Records {
                space_id: "s1".to_owned()
            })
        );
        assert_eq!(
            parse_entry_name("spaces/s1/executables.json", 1),
            Ok(ArchiveEntry::Executables {
                space_id: "s1".to_owned()
            })
        );
        assert_eq!(
            parse_entry_name("spaces/s1/artifacts/a1", 1),
            Ok(ArchiveEntry::Artifact {
                space_id: "s1".to_owned(),
                artifact_id: "a1".to_owned()
            })
        );
        assert_eq!(
            parse_entry_name("spaces/s1/homes/b1/docs/readme.md", 1),
            Ok(ArchiveEntry::Home {
                space_id: "s1".to_owned(),
                bot_id: "b1".to_owned(),
                path: "docs/readme.md".to_owned()
            })
        );
    }

    #[test]
    fn entry_name_refusals() {
        use ArchiveRefusal::{Unreadable, Unexpected};
        // First entry must be the manifest.
        assert_eq!(
            parse_entry_name("spaces/s1/records.jsonl", 0),
            Err(Unreadable)
        );
        for name in [
            "manifest.json",
            "spaces/s1/records.jsonl/extra",
            "spaces//records.jsonl",
            "spaces/s1/../records.jsonl",
            "spaces/./records.jsonl",
            "/spaces/s1/records.jsonl",
            "spaces/s\\1/records.jsonl",
            "spaces/s1/artifacts/a\\1",
            "spaces/s1/artifacts/",
            "spaces/s1/artifacts/a1/extra",
            "spaces/s1/homes/b1/../escape",
            "spaces/s1/homes/b1/",
            "spaces/s1/unknown.jsonl",
            "other/s1/records.jsonl",
        ] {
            assert_eq!(
                parse_entry_name(name, 3),
                Err(Unexpected),
                "name: {name}"
            );
        }
        assert_eq!(
            parse_entry_name("spaces/s1/records.jsonl\0", 3),
            Err(Unexpected)
        );
    }

    #[test]
    fn home_path_rule() {
        assert!(is_account_home_path("docs/readme.md"));
        assert!(is_account_home_path("a\\b")); // literal backslash kept
        assert!(!is_account_home_path("../x"));
        assert!(!is_account_home_path("a//b"));
        assert!(!is_account_home_path("/abs"));
        assert!(!is_account_home_path("C:\\x"));
        assert!(!is_account_home_path("a\0b"));
    }

    #[test]
    fn sequencer_order() {
        use ArchiveRefusal::{Unreadable, Unexpected};
        let mut seq = EntrySequencer::new(["s1".to_owned(), "s2".to_owned()]);
        // Files before records: out of order.
        assert_eq!(
            seq.space_entry(&ArchiveEntry::Artifact {
                space_id: "s1".to_owned(),
                artifact_id: "a1".to_owned()
            }),
            Err(ArchiveRefusal::OutOfOrder)
        );
        // Unknown space records: unexpected.
        assert_eq!(
            seq.records_opened("nope"),
            Err(Unexpected)
        );
        seq.records_opened("s1").unwrap();
        // Second records of the open space: out of order.
        assert_eq!(
            seq.records_opened("s1"),
            Err(ArchiveRefusal::OutOfOrder)
        );
        // Finish before records closed: unreadable.
        assert_eq!(seq.finish_space(), Err(Unreadable));
        seq.records_closed();
        // Another space's files while s1 is open: out of order.
        assert_eq!(
            seq.space_entry(&ArchiveEntry::Artifact {
                space_id: "s2".to_owned(),
                artifact_id: "a1".to_owned()
            }),
            Err(ArchiveRefusal::OutOfOrder)
        );
        seq.space_entry(&ArchiveEntry::Artifact {
            space_id: "s1".to_owned(),
            artifact_id: "a1".to_owned(),
        })
        .unwrap();
        seq.space_entry(&ArchiveEntry::Executables {
            space_id: "s1".to_owned(),
        })
        .unwrap();
        assert_eq!(
            seq.space_entry(&ArchiveEntry::Executables {
                space_id: "s1".to_owned()
            }),
            Err(Unexpected),
            "second executables"
        );
        assert_eq!(seq.finish_space().unwrap().as_deref(), Some("s1"));
        // Reopening a finished space: out of order.
        assert_eq!(
            seq.records_opened("s1"),
            Err(ArchiveRefusal::OutOfOrder)
        );
        seq.records_opened("s2").unwrap();
        seq.records_closed();
        seq.finish_space().unwrap();
        assert!(seq.unopened(&["s1".to_owned(), "s2".to_owned()]).is_empty());
    }

    #[test]
    fn sequencer_reports_unopened_spaces() {
        let mut seq = EntrySequencer::new(["s1".to_owned(), "s2".to_owned()]);
        seq.records_opened("s2").unwrap();
        seq.records_closed();
        seq.finish_space().unwrap();
        assert_eq!(seq.unopened(&["s1".to_owned(), "s2".to_owned()]), ["s1"]);
    }

    #[test]
    fn remap_only_exact_strings() {
        let ids: HashMap<String, String> =
            HashMap::from([("old1".to_owned(), "new1".to_owned())]);
        let value = json!({"a": "old1", "b": "xold1x", "c": ["old1", 3, null], "old1": "key"});
        let out = remap_ids(&value, &ids);
        assert_eq!(out["a"], "new1");
        assert_eq!(out["b"], "xold1x", "embedded ids stay");
        assert_eq!(out["c"][0], "new1");
        assert_eq!(out["c"][1], 3);
        assert_eq!(out["old1"], "key", "object keys are not values");
    }

    #[test]
    fn page_links_rewrite_inside_text() {
        let ids: HashMap<String, String> =
            HashMap::from([("p1".to_owned(), "np1".to_owned())]);
        let value = json!({
            "text": "see [Title](page:p1) and (page:other) and page:p1 bare",
            "list": ["(page:p1)"]
        });
        let out = remap_page_links(&value, &ids);
        assert_eq!(
            out["text"],
            "see [Title](page:np1) and (page:other) and page:p1 bare"
        );
        assert_eq!(out["list"][0], "(page:np1)");
        // 65-char ids are not links (the TS pattern caps at 64).
        let long = format!("(page:{})", "a".repeat(65));
        assert_eq!(
            remap_page_links(&json!(long), &ids),
            json!(format!("(page:{})", "a".repeat(65)))
        );
    }

    #[test]
    fn running_helpers_settle() {
        let blocks = vec![
            json!({"kind": "subagent", "status": "running", "result": null}),
            json!({"kind": "subagent", "status": "done"}),
            json!({"kind": "text", "status": "running"}),
            json!("plain"),
        ];
        let out = settle_running_helpers(&blocks);
        assert_eq!(out[0]["status"], "failed");
        assert_eq!(out[0]["result"], STOPPED_HELPER_RESULT);
        assert_eq!(out[1], blocks[1]);
        assert_eq!(out[2], blocks[2]);
        assert_eq!(out[3], blocks[3]);
    }
}

