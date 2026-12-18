//! MEM-20 acceptance for the pure watch core: the
//! `routine-watch.test.ts` schema and reading cases, plus
//! fingerprint fixtures computed by running the TS algorithms
//! (Node) over the same inputs.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use rakazo_contracts::routines::{
    RoutineEventFilter, RoutineWatchOutcome, RoutineWatchState,
};
use rakazo_core::routines::watch::{
    MAX_TRACKED_ENTRIES, compare_reading, describe_entry_changes, parse_routine_watch,
    read_items, sha256, stable_stringify,
};

const NOW: &str = "2026-10-16T12:00:00.000Z";

fn prev_state(outcome: RoutineWatchOutcome, fingerprint: Option<&str>) -> RoutineWatchState {
    RoutineWatchState {
        checked_at: "x".to_owned(),
        outcome,
        retrying: None,
        fingerprint: fingerprint.map(str::to_owned),
        entries: None,
        detail: None,
        restock: None,
    }
}

#[test]
fn schema_defaults_and_kind_requirements() {
    let watch = parse_routine_watch(&json!({ "kind": "files", "paths": ["inbox"] }))
        .expect("files watch parses");
    assert_eq!(watch.every_minutes, 15);
    assert!(!watch.loud);

    assert!(parse_routine_watch(&json!({ "kind": "files" })).is_none());
    assert!(parse_routine_watch(&json!({ "kind": "command" })).is_none());
    assert!(parse_routine_watch(&json!({ "kind": "tool" })).is_none());

    let tool = json!({ "kind": "tool", "tool": "list_tasks", "track": ["id", "date_updated"] });
    assert_eq!(
        parse_routine_watch(&tool).expect("tool watch parses").track,
        Some(vec!["id".to_owned(), "date_updated".to_owned()])
    );
    let empty_track = json!({ "kind": "tool", "tool": "list_tasks", "track": [] });
    assert!(parse_routine_watch(&empty_track).is_none());
    let files_track = json!({ "kind": "files", "paths": ["a"], "track": ["id"] });
    assert!(parse_routine_watch(&files_track).is_none());

    assert!(parse_routine_watch(&json!({ "kind": "nope" })).is_none());
    assert!(parse_routine_watch(&Value::Null).is_none());
}

#[test]
fn compare_reading_baseline_unchanged_changed() {
    let reading = || rakazo_core::routines::watch::Reading {
        fingerprint: "b".to_owned(),
        entries: None,
        detail: Some("new output".to_owned()),
        secrets: Vec::new(),
        items: None,
    };
    let (changed, state) = compare_reading(None, reading(), NOW, None).expect("compare");
    assert!(!changed);
    assert_eq!(state.outcome, RoutineWatchOutcome::Baseline);
    assert_eq!(state.fingerprint.as_deref(), Some("b"));

    let (changed, state) = compare_reading(
        Some(&prev_state(RoutineWatchOutcome::Unchanged, Some("b"))),
        reading(),
        NOW,
        None,
    )
    .expect("compare");
    assert!(!changed);
    assert_eq!(state.outcome, RoutineWatchOutcome::Unchanged);

    let (changed, state) = compare_reading(
        Some(&prev_state(RoutineWatchOutcome::Unchanged, Some("a"))),
        reading(),
        NOW,
        None,
    )
    .expect("compare");
    assert!(changed);
    assert_eq!(state.outcome, RoutineWatchOutcome::Changed);
    assert_eq!(state.detail.as_deref(), Some("new output"));

    // After a failed check the last good fingerprint still compares.
    let failed = prev_state(RoutineWatchOutcome::Failed, Some("b"));
    let (changed, _) = compare_reading(Some(&failed), reading(), NOW, None).expect("compare");
    assert!(!changed);
}

fn read(items: &Value) -> rakazo_core::routines::watch::Reading {
    read_items(
        items,
        &["id".to_owned(), "status".to_owned()],
        &[],
    )
    .expect("items read")
}

#[test]
fn compare_reading_with_condition() {
    let filter = RoutineEventFilter {
        contains: None,
        r#where: Some(
            [("status".to_owned(), vec!["urgent".to_owned()])]
                .into_iter()
                .collect(),
        ),
    };
    let previous = compare_reading(
        None,
        read(&json!([
            { "id": 1, "status": "open", "title": "Refund" },
            { "id": 2, "status": "open", "title": "Bug" },
            { "id": 3, "status": "urgent", "title": "Outage" },
        ])),
        NOW,
        None,
    )
    .expect("baseline")
    .1;

    // Across the tracking limit: recorded unchanged, then a new baseline.
    let large_items: Vec<Value> = (0..=MAX_TRACKED_ENTRIES)
        .map(|id| json!({ "id": id }))
        .collect();
    let large = read(&Value::Array(large_items));
    let (changed, overflow) =
        compare_reading(Some(&previous), large, NOW, Some(&filter)).expect("overflow");
    assert!(!changed);
    assert_eq!(overflow.outcome, RoutineWatchOutcome::Unchanged);
    assert_eq!(
        overflow.detail.as_deref(),
        Some("Too many watched items to check the condition.")
    );
    let (changed, recovered) = compare_reading(
        Some(&overflow),
        read(&json!([{ "id": 1, "status": "open" }])),
        NOW,
        Some(&filter),
    )
    .expect("recovered");
    assert!(!changed);
    assert_eq!(recovered.outcome, RoutineWatchOutcome::Baseline);
    assert_eq!(recovered.detail, None);
    let (changed, _) = compare_reading(
        Some(&recovered),
        read(&json!([{ "id": 1, "status": "urgent" }])),
        NOW,
        Some(&filter),
    )
    .expect("match");
    assert!(changed);
    let (changed, _) = compare_reading(
        Some(&previous),
        read(&Value::Array(
            (0..=MAX_TRACKED_ENTRIES).map(|id| json!({ "id": id })).collect(),
        )),
        NOW,
        None,
    )
    .expect("no filter");
    assert!(changed);

    // A new or updated item that matches runs, naming only those.
    let after = read(&json!([
        { "id": 1, "status": "urgent", "title": "Refund" },
        { "id": 2, "status": "closed", "title": "Bug" },
        { "id": 3, "status": "urgent", "title": "Outage" },
    ]));
    let (changed, state) =
        compare_reading(Some(&previous), after, NOW, Some(&filter)).expect("match");
    assert!(changed);
    assert_eq!(state.detail.as_deref(), Some("Updated: Refund"));

    // An id that is also an object member name still counts as new.
    let after = read(&json!([
        { "id": 1, "status": "open", "title": "Refund" },
        { "id": 2, "status": "open", "title": "Bug" },
        { "id": 3, "status": "urgent", "title": "Outage" },
        { "id": "constructor", "status": "urgent", "title": "Odd" },
    ]));
    let (changed, _) = compare_reading(Some(&previous), after, NOW, Some(&filter)).expect("odd id");
    assert!(changed);

    // Only the changed copy of a repeated id is judged.
    let twice = read(&json!([
        { "id": 4, "status": "open", "title": "Order" },
        { "id": 4, "status": "urgent", "title": "Order" },
    ]));
    let before = compare_reading(Some(&previous), twice, NOW, None)
        .expect("before")
        .1;
    let after = read(&json!([
        { "id": 4, "status": "closed", "title": "Order" },
        { "id": 4, "status": "urgent", "title": "Order" },
    ]));
    let (changed, state) =
        compare_reading(Some(&before), after, NOW, Some(&filter)).expect("repeat");
    assert!(!changed);
    assert_eq!(
        state.detail.as_deref(),
        Some("No new or updated item matched the condition.")
    );

    // A change no new or updated item matches is recorded, never run;
    // a removed item never counts.
    let after = read(&json!([
        { "id": 1, "status": "open", "title": "Refund" },
        { "id": 2, "status": "closed", "title": "Bug" },
    ]));
    assert_ne!(after.fingerprint, previous.fingerprint.clone().unwrap_or_default());
    let (changed, state) =
        compare_reading(Some(&previous), after.clone(), NOW, Some(&filter)).expect("no match");
    assert!(!changed);
    assert_eq!(state.outcome, RoutineWatchOutcome::Unchanged);
    assert_eq!(state.fingerprint.as_deref(), Some(after.fingerprint.as_str()));
    assert_eq!(
        state.detail.as_deref(),
        Some("No new or updated item matched the condition.")
    );
}

#[test]
fn describe_entry_changes_names() {
    let before: BTreeMap<String, String> = [
        ("a.txt".to_owned(), "1:1".to_owned()),
        ("b.txt".to_owned(), "1:1".to_owned()),
        ("c.txt".to_owned(), "1:1".to_owned()),
    ]
    .into_iter()
    .collect();
    let after: BTreeMap<String, String> = [
        ("a.txt".to_owned(), "1:1".to_owned()),
        ("b.txt".to_owned(), "2:2".to_owned()),
        ("d.txt".to_owned(), "1:1".to_owned()),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        describe_entry_changes(&before, &after).expect("describe"),
        "New: d.txt\nEdited: b.txt\nRemoved: c.txt"
    );
}

#[test]
fn stable_stringify_matches_js_oracle() {
    // Fixtures computed by running the TS algorithms under Node.
    let value = json!({ "b": 1, "a": [{ "d": 2, "c": 3 }] });
    assert_eq!(stable_stringify(&value), "{\"a\":[{\"c\":3,\"d\":2}],\"b\":1}");
    assert_eq!(
        sha256(&stable_stringify(&value)),
        "aa0fff90b247460fff3592ff491ac879c69b05ee5efa14393d3154bd9199273f"
    );
    // (A >u64 integer literal would diverge at parse time:
    // serde_json's overflow path mis-rounds it where JS parses
    // correctly — recorded seam, tracked fields in practice carry
    // u64-range numbers.)
    let numbers: Value = serde_json::from_str(
        "{\"x\":1.0,\"y\":1e21,\"z\":0.1,\"w\":-0,\"big\":9007199254740993,\"small\":1e-7}",
    )
    .expect("json");
    assert_eq!(
        stable_stringify(&numbers),
        "{\"big\":9007199254740992,\"small\":1e-7,\"w\":0,\"x\":1,\"y\":1e+21,\"z\":0.1}"
    );
    let unicode = json!({ "\u{1F600}": 1, "\u{FFFD}": 2, "z": 3 });
    assert_eq!(
        stable_stringify(&unicode),
        "{\"z\":3,\"\u{1F600}\":1,\"\u{FFFD}\":2}"
    );
    let files: BTreeMap<String, String> = [
        ("a.txt".to_owned(), "1:1".to_owned()),
        ("b.txt".to_owned(), "20:1700000000.5".to_owned()),
    ]
    .into_iter()
    .collect();
    let files_value = Value::Object(
        files.into_iter().map(|(k, v)| (k, Value::String(v))).collect(),
    );
    assert_eq!(
        sha256(&stable_stringify(&files_value)),
        "3c63e7b99d7b1be0b0a2299332bf5afd3b9495cfc15b39f294f1974a8b049cda"
    );
}

#[test]
fn tracked_fingerprints_match_js_oracle() {
    let reading = read_items(
        &json!([
            { "id": 1, "status": "open", "title": "Refund" },
            { "id": 2, "status": "closed" },
        ]),
        &["id".to_owned(), "status".to_owned()],
        &[],
    )
    .expect("read");
    let entries = reading.entries.expect("entries kept");
    assert_eq!(
        entries["1"],
        "item:{\"fields\":[\"[\\\"open\\\"]\"],\"title\":\"Refund\"}"
    );
    assert_eq!(
        entries["2"],
        "item:{\"fields\":[\"[\\\"closed\\\"]\"],\"title\":null}"
    );
    assert_eq!(
        reading.fingerprint,
        "70ebee6a7084fed69a2e1fa6a33efdac487b00ea38a1926ae139a549259c3cf7"
    );

    let reading = read_items(
        &json!({
            "results": [
                { "id": "a", "n": 1.0, "name": "First" },
                { "id": "a", "n": 2, "name": "Second" },
            ],
            "meta": { "id": "a", "n": 3 },
        }),
        &["id".to_owned(), "n".to_owned()],
        &[],
    )
    .expect("read");
    let entries = reading.entries.expect("entries kept");
    assert_eq!(
        entries["a"],
        "item:{\"fields\":[\"[1]\",\"[2]\",\"[3]\"],\"title\":\"First\"}"
    );
    assert_eq!(
        reading.fingerprint,
        "ebc046034caf7648d2c00a822c292bb4e870089ff2bd083bd47c363a27fc97b3"
    );
}
