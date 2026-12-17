//! Effect keys and their occurrences (TOOL-1 T1-8/T1-9):
//! TS `approvalEffectKey`/`toolEffectIdempotencyKey` over a
//! stable JSON whose object keys sort by UTF-16 code units
//! at every depth (JavaScript's default sort) and whose
//! numbers print as JavaScript prints them. The first call
//! keeps the unsuffixed key; later identical calls in the
//! same live run append `:1`, `:2`, …

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::Value;

pub use rakazo_core::approval_effect_key::{effect_key, js_number, stable_json_utf16};

/// Counts identical calls per run, tool and argument digest
/// in call order within one live attempt.
#[derive(Default)]
pub struct Occurrences {
    counts: Mutex<HashMap<(String, String, String), u64>>,
}

impl Occurrences {
    pub fn new() -> Self {
        Self::default()
    }

    /// The occurrence index for this call: 0 first, then 1, 2…
    pub fn next(&self, run_id: &str, tool_name: &str, digest: &str) -> u64 {
        let key = (run_id.to_owned(), tool_name.to_owned(), digest.to_owned());
        let mut counts = self.counts.lock().expect("occurrence lock");
        let entry = counts.entry(key).or_insert(0);
        let occurrence = *entry;
        *entry += 1;
        occurrence
    }

    /// Saved-turn snapshot (TS `effectOccurrences`):
    /// `{executionId, fingerprint, occurrence}` per handed
    /// assignment for this run, occurrence being the last
    /// index handed out. Fingerprint is the base key
    /// `run:tool:digest`, which binds the triple.
    pub fn snapshot(&self, run_id: &str) -> Vec<Value> {
        let counts = self.counts.lock().expect("occurrence lock");
        let mut entries: Vec<(String, u64)> = counts
            .iter()
            .filter(|((run, _, _), count)| run == run_id && **count > 0)
            .map(|((run, tool, digest), count)| {
                (format!("{run}:{tool}:{digest}"), count - 1)
            })
            .collect();
        entries.sort();
        entries
            .into_iter()
            .map(|(base, occurrence)| {
                serde_json::json!({
                    "executionId": base,
                    "fingerprint": base,
                    "occurrence": occurrence,
                })
            })
            .collect()
    }

    /// Restore saved assignments: each fingerprint's next
    /// index becomes `max(current, occurrence + 1)`.
    pub fn restore(&self, run_id: &str, entries: &[Value]) {
        let mut counts = self.counts.lock().expect("occurrence lock");
        for entry in entries {
            let Some(fingerprint) = entry.get("fingerprint").and_then(Value::as_str) else {
                continue;
            };
            let Some(occurrence) = entry.get("occurrence").and_then(Value::as_u64) else {
                continue;
            };
            let Some((rest, digest)) = fingerprint.rsplit_once(':') else {
                continue;
            };
            let Some((run_part, tool)) = rest.rsplit_once(':') else {
                continue;
            };
            if run_part != run_id {
                continue;
            }
            let key = (run_id.to_owned(), tool.to_owned(), digest.to_owned());
            let slot = counts.entry(key).or_insert(0);
            *slot = (*slot).max(occurrence + 1);
        }
    }

    /// The idempotency key for occurrence `n` of a base key.
    pub fn key_for(base: &str, occurrence: u64) -> String {
        if occurrence > 0 {
            format!("{base}:{occurrence}")
        } else {
            base.to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn js_number_printing() {
        assert_eq!(js_number(1.0).unwrap(), "1");
        assert_eq!(js_number(1e21).unwrap(), "1e+21");
        assert_eq!(js_number(1e20).unwrap(), "100000000000000000000");
        assert_eq!(js_number(1.5).unwrap(), "1.5");
        assert_eq!(js_number(-2.5).unwrap(), "-2.5");
        assert_eq!(js_number(0.000001).unwrap(), "0.000001");
        assert_eq!(js_number(0.0000001).unwrap(), "1e-7");
        assert_eq!(js_number(123456789.123).unwrap(), "123456789.123");
        assert_eq!(js_number(0.0).unwrap(), "0");
        assert_eq!(js_number(f64::INFINITY), None);
    }

    #[test]
    fn keys_sort_by_utf16_units() {
        // U+10000 is the surrogate pair D800 DC00, so by
        // UTF-16 units it sorts before U+E000; by UTF-8 bytes
        // (EE.. < F0..) it sorts after. JavaScript sorts by
        // UTF-16 units, so U+10000 comes first.
        let value = json!({"\u{10000}": 1, "\u{e000}": 2});
        assert_eq!(
            stable_json_utf16(&value).unwrap(),
            "{\"\u{10000}\":1,\"\u{e000}\":2}"
        );
    }

    #[test]
    fn nested_and_empty_objects() {
        assert_eq!(stable_json_utf16(&json!({})).unwrap(), "{}");
        assert_eq!(
            stable_json_utf16(&json!({"b": [1, {"d": 4, "c": 3}], "a": null})).unwrap(),
            "{\"a\":null,\"b\":[1,{\"c\":3,\"d\":4}]}"
        );
    }

    #[test]
    fn number_forms_inside_objects() {
        assert_eq!(
            stable_json_utf16(&json!({"x": 1.0, "y": 1e21})).unwrap(),
            "{\"x\":1,\"y\":1e+21}"
        );
    }

    #[test]
    fn occurrence_suffixes() {
        let counter = Occurrences::new();
        assert_eq!(counter.next("run1", "tool", "abc"), 0);
        assert_eq!(counter.next("run1", "tool", "abc"), 1);
        assert_eq!(counter.next("run1", "tool", "abc"), 2);
        assert_eq!(counter.next("run1", "tool", "other"), 0);
        assert_eq!(counter.next("run2", "tool", "abc"), 0);
        assert_eq!(Occurrences::key_for("run:tool:abc", 0), "run:tool:abc");
        assert_eq!(Occurrences::key_for("run:tool:abc", 2), "run:tool:abc:2");
    }

    #[test]
    fn effect_key_uses_stable_digest() {
        let (digest, base) = effect_key("run1", "tool", &json!({"b": 1, "a": 2})).unwrap();
        let (digest2, base2) = effect_key("run1", "tool", &json!({"a": 2, "b": 1})).unwrap();
        assert_eq!(digest, digest2);
        assert_eq!(base, base2);
        assert!(base.starts_with("run1:tool:"));
        assert_eq!(digest.len(), 64);
    }

    #[test]
    fn snapshot_restore_continues_numbering() {
        let first = Occurrences::new();
        assert_eq!(first.next("run_1", "shell", "abc"), 0);
        assert_eq!(first.next("run_1", "shell", "abc"), 1);
        assert_eq!(first.next("run_1", "fetch", "def"), 0);
        assert_eq!(first.next("run_2", "shell", "abc"), 0);
        let saved = first.snapshot("run_1");
        assert_eq!(saved.len(), 2, "other run excluded: {saved:?}");
        assert_eq!(saved[0]["fingerprint"], json!("run_1:fetch:def"));
        assert_eq!(saved[0]["occurrence"], json!(0));
        assert_eq!(saved[1]["fingerprint"], json!("run_1:shell:abc"));
        assert_eq!(saved[1]["occurrence"], json!(1));

        let restored = Occurrences::new();
        restored.restore("run_1", &saved);
        assert_eq!(restored.next("run_1", "shell", "abc"), 2);
        assert_eq!(restored.next("run_1", "fetch", "def"), 1);
        assert_eq!(restored.next("run_1", "shell", "xyz"), 0, "unseen digest starts at 0");
    }
}
