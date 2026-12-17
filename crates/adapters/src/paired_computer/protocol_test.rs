//! Fixtures for the paired-computer protocol: one valid request
//! per method (the TS shapes), the refusals the zod schemas give,
//! frame classification, and the deadline arithmetic.

use super::*;

fn parse(text: &str) -> Result<HostComputerRequest, serde_json::Error> {
    serde_json::from_str(text)
}

#[test]
fn every_method_parses_and_round_trips() {
    let cases: &[(&str, &str)] = &[
        ("provision", r#"{"method":"provision","botId":"b1"}"#),
        (
            "prepare",
            r#"{"method":"prepare","botId":"b1","runId":"r1"}"#,
        ),
        ("isRunning", r#"{"method":"isRunning","botId":"b1"}"#),
        (
            "exportWorkspace",
            r#"{"method":"exportWorkspace","botId":"b1"}"#,
        ),
        ("snapshot", r#"{"method":"snapshot","botId":"b1"}"#),
        ("stop", r#"{"method":"stop","botId":"b1"}"#),
        ("destroy", r#"{"method":"destroy","botId":"b1"}"#),
        ("environment", r#"{"method":"environment","botId":"b1"}"#),
        (
            "execute",
            r#"{"method":"execute","botId":"b1","command":{"argv":["echo","hi"],"cwd":"/tmp","env":{"A":"1"},"unsetEnv":["B"],"timeoutMs":5000}}"#,
        ),
        (
            "workspaceDirectories",
            r#"{"method":"workspaceDirectories","botId":"b1","directories":{"action":"ensure","paths":["a/b"]}}"#,
        ),
        (
            "workspaceDirectories",
            r#"{"method":"workspaceDirectories","botId":"b1","directories":{"action":"list"}}"#,
        ),
        (
            "workspaceDirectories",
            r#"{"method":"workspaceDirectories","botId":"b1","directories":{"action":"remove","parent":".browser-profiles","names":["p1"]}}"#,
        ),
        (
            "cancelRunWork",
            r#"{"method":"cancelRunWork","botId":"b1","targetRunId":"r9"}"#,
        ),
        (
            "listFiles",
            r#"{"method":"listFiles","botId":"b1","path":"bots/x"}"#,
        ),
        (
            "readFile",
            r#"{"method":"readFile","botId":"b1","path":"a.txt","maxBytes":1024}"#,
        ),
        (
            "writeFile",
            r#"{"method":"writeFile","botId":"b1","file":{"path":"a.txt","content":"hi","executable":true}}"#,
        ),
        (
            "screenObserve",
            r#"{"method":"screenObserve","botId":"b1","app":" Finder ","query":"OK"}"#,
        ),
        (
            "screenAct",
            r#"{"method":"screenAct","botId":"b1","app":"Finder","actions":[{"kind":"click","element":3},{"kind":"type","text":"x"},{"kind":"set","element":1,"value":"v"},{"kind":"key","key":"a","modifiers":["cmd"]},{"kind":"scroll","direction":"up","amount":2},{"kind":"menu","path":["File","Open"]},{"kind":"wait","ms":10}]}"#,
        ),
        (
            "browserEgress",
            r#"{"method":"browserEgress","botId":"b1","host":"EXAMPLE.com","approvedHosts":["api.example.org"],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t1"}"#,
        ),
        (
            "browserEgressStatus",
            r#"{"method":"browserEgressStatus","botId":"b1","approvedHosts":[],"consent":{"expectedRevision":"123e4567-e89b-42d3-a456-426614174000","nonce":"123e4567-e89b-42d3-a456-426614174000"}}"#,
        ),
    ];
    for (method, text) in cases {
        let request = parse(text).unwrap_or_else(|error| panic!("{method} must parse: {error}"));
        assert_eq!(request.method(), *method);
        let encoded = serde_json::to_string(&request).unwrap();
        let again = parse(&encoded).unwrap();
        assert_eq!(request, again, "{method} round trip");
    }
    // Transforms: app trims, egress host lowercases.
    let observe = parse(cases[16].1).unwrap();
    match observe {
        HostComputerRequest::ScreenObserve { app, .. } => assert_eq!(app, "Finder"),
        other => panic!("wrong variant {other:?}"),
    }
    let egress = parse(cases[18].1).unwrap();
    match egress {
        HostComputerRequest::BrowserEgress { host, .. } => assert_eq!(host, "example.com"),
        other => panic!("wrong variant {other:?}"),
    }
}

#[test]
fn refusals_match_the_schemas() {
    let bad: &[&str] = &[
        r#"{"method":"nope","botId":"b1"}"#,
        r#"{"method":"provision","botId":""}"#,
        r#"{"method":"provision"}"#,
        r#"{"method":"execute","botId":"b1","command":{"argv":[]}}"#,
        r#"{"method":"execute","botId":"b1","command":{"argv":["x"],"timeoutMs":0}}"#,
        r#"{"method":"execute","botId":"b1","command":{"argv":["x"],"timeoutMs":1.5}}"#,
        r#"{"method":"readFile","botId":"b1","path":"a","maxBytes":0}"#,
        r#"{"method":"readFile","botId":"b1","path":"a","maxBytes":8388609}"#,
        r#"{"method":"screenAct","botId":"b1","app":"F","actions":[]}"#,
        r#"{"method":"screenAct","botId":"b1","app":"F","actions":[{"kind":"wait","ms":5001}]}"#,
        r#"{"method":"screenAct","botId":"b1","app":"F","actions":[{"kind":"click","element":-1}]}"#,
        r#"{"method":"screenAct","botId":"b1","app":"F","actions":[{"kind":"click","x":20001}]}"#,
        r#"{"method":"screenAct","botId":"b1","app":"  ","actions":[{"kind":"wait","ms":1}]}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"127.0.0.1","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"a.localhost","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"metadata.goog","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"example.123","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"ok.example.com","approvedHosts":[],"consent":{"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"ok.example.com","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"nope"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"ok.example.com","approvedHosts":[],"consent":{"expectedRevision":"123e4567-e89b-92d3-a456-426614174000","nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#,
        r#"{"method":"browserEgress","botId":"b1","host":"ok.example.com","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":""}"#,
        r#"{"method":"workspaceDirectories","botId":"b1","directories":{"action":"remove","parent":"elsewhere","names":[]}}"#,
    ];
    for text in bad {
        assert!(parse(text).is_err(), "must refuse: {text}");
    }
    // Over-long path (4097 units).
    let long = format!(
        r#"{{"method":"listFiles","botId":"b1","path":"{}"}}"#,
        "a".repeat(4097)
    );
    assert!(parse(&long).is_err());
    // Unknown fields are dropped, not refused.
    let ok = parse(r#"{"method":"provision","botId":"b1","surprise":true}"#).unwrap();
    assert_eq!(ok.method(), "provision");
}

#[test]
fn frames_classify_in_ts_order() {
    let value = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    assert_eq!(
        classify_frame(&value(r#"{"error":"boom","done":true}"#)),
        FrameKind::Error("boom")
    );
    assert_eq!(
        classify_frame(&value(r#"{"heartbeat":true,"done":true}"#)),
        FrameKind::Heartbeat
    );
    assert_eq!(classify_frame(&value(r#"{"done":true}"#)), FrameKind::Done);
    assert_eq!(
        classify_frame(&value(r#"{"value":1,"done":false}"#)),
        FrameKind::Value(&value("1"))
    );
    assert_eq!(
        classify_frame(&value(r#"{"done":false}"#)),
        FrameKind::Invalid
    );
    assert_eq!(classify_frame(&value(r#"{"error":3}"#)), FrameKind::Invalid);
    assert!(frame_is_terminal(&value(r#"{"nope":1}"#)));
    assert!(!frame_is_terminal(&value(r#"{"value":null}"#)));
}

#[test]
fn client_frames_and_server_messages() {
    let msg = serde_json::from_str::<Value>(
        r#"{"type":"frame","id":"abc","frame":{"value":1},"extra":2}"#,
    )
    .unwrap();
    let (id, frame) = client_frame(&msg).unwrap();
    assert_eq!(id, "abc");
    assert_eq!(frame, serde_json::json!({"value": 1}));
    let bad = serde_json::from_str::<Value>(r#"{"type":"frame","id":"","frame":{}}"#).unwrap();
    assert!(client_frame(&bad).is_none());
    let bad = serde_json::from_str::<Value>(r#"{"type":"frame","id":"x"}"#).unwrap();
    assert!(client_frame(&bad).is_none());

    let revoked = serde_json::to_string(&ServerMessage::Revoked {
        reason: Some(RevokeReason::SessionEnded),
    })
    .unwrap();
    assert_eq!(revoked, r#"{"type":"revoked","reason":"session-ended"}"#);
    let plain = serde_json::to_string(&ServerMessage::Revoked { reason: None }).unwrap();
    assert_eq!(plain, r#"{"type":"revoked"}"#);
    let cancel = serde_json::to_string(&ServerMessage::Cancel { id: "r1".into() }).unwrap();
    assert_eq!(cancel, r#"{"type":"cancel","id":"r1"}"#);
}

#[test]
fn deadlines_follow_the_command_rules() {
    let execute =
        parse(r#"{"method":"execute","botId":"b1","command":{"argv":["x"],"timeoutMs":1000}}"#)
            .unwrap();
    assert_eq!(deadline(&execute), Some(Duration::from_millis(31_000)));
    assert_eq!(
        bounded_command_timeout_ms(Some(0)),
        sandbox_command_timeout_ms()
    );
    assert_eq!(
        sandbox_command_timeout_from(Some("70000000")),
        MAX_COMMAND_TIMEOUT_MS
    );
    assert_eq!(
        sandbox_command_timeout_from(Some("abc")),
        DEFAULT_COMMAND_TIMEOUT_MS
    );
    assert_eq!(sandbox_command_timeout_from(Some("250")), 250);
    let screen = parse(r#"{"method":"screenObserve","botId":"b1","app":"F"}"#).unwrap();
    assert_eq!(deadline(&screen), Some(Duration::from_secs(120)));
    let plain = parse(r#"{"method":"provision","botId":"b1"}"#).unwrap();
    assert_eq!(deadline(&plain), Some(Duration::from_secs(600)));
    let egress = parse(cases_egress()).unwrap();
    assert_eq!(deadline(&egress), None);
    assert_eq!(file_too_large_limit(&file_too_large_message(42)), Some(42));
    assert_eq!(file_too_large_limit("computer file exceeds x bytes"), None);
    assert_eq!(
        egress_host("  WWW.Example.COM "),
        Ok("www.example.com".to_string())
    );
}

fn cases_egress() -> &'static str {
    r#"{"method":"browserEgress","botId":"b1","host":"ok.example.com","approvedHosts":[],"consent":{"expectedRevision":null,"nonce":"123e4567-e89b-42d3-a456-426614174000"},"ticket":"t"}"#
}
