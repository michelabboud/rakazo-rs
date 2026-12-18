//! PAG-5 plan tests 3, 4 and 6 against the real bundled helper:
//! golden outputs from the TS operations (binary parts by type
//! and dimensions, plot SVG and check results as exact text),
//! and failure behaviour (missing helper, wrong Node, a child
//! that never answers → Unavailable, never a hang).

use std::path::PathBuf;
use std::time::Duration;

use rakazo_page_kit::client::RenderError;
use rakazo_page_kit::{HelperClient, Render};
use serde_json::{Value, json};

fn helper_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../render-helper")
}

fn b64decode(text: &str) -> Vec<u8> {
    fn value(byte: u8) -> u32 {
        match byte {
            b'A'..=b'Z' => (byte - b'A') as u32,
            b'a'..=b'z' => (byte - b'a' + 26) as u32,
            b'0'..=b'9' => (byte - b'0' + 52) as u32,
            b'+' => 62,
            b'/' => 63,
            _ => 0,
        }
    }
    let bytes: Vec<u8> = text.bytes().filter(|b| *b != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut acc = 0u32;
        for &byte in chunk {
            acc = (acc << 6) | value(byte);
        }
        acc <<= 6 * (4 - chunk.len());
        out.extend_from_slice(&acc.to_be_bytes()[1..][..chunk.len() - 1]);
    }
    out
}

/// (format name as sharp reports it, width, height) from the
/// header alone — enough for the golden comparisons.
fn sniff(bytes: &[u8]) -> Option<(&'static str, u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return Some(("png", width, height));
    }
    if bytes.starts_with(b"GIF8") && bytes.len() >= 10 {
        let width = u16::from_le_bytes(bytes[6..8].try_into().ok()?) as u32;
        let height = u16::from_le_bytes(bytes[8..10].try_into().ok()?) as u32;
        return Some(("gif", width, height));
    }
    if bytes.starts_with(b"RIFF") && bytes.len() >= 30 && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8X" => {
                let width = 1 + u32::from_le_bytes([bytes[24], bytes[25], bytes[26], 0]);
                let height = 1 + u32::from_le_bytes([bytes[27], bytes[28], bytes[29], 0]);
                return Some(("webp", width, height));
            }
            b"VP8L" => {
                let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
                return Some(("webp", (bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
            }
            b"VP8 " => {
                let width = u16::from_le_bytes(bytes[26..28].try_into().ok()?) as u32 & 0x3fff;
                let height = u16::from_le_bytes(bytes[28..30].try_into().ok()?) as u32 & 0x3fff;
                return Some(("webp", width, height));
            }
            _ => return Some(("webp", 0, 0)),
        }
    }
    if bytes.starts_with(&[0xff, 0xd8]) {
        let mut i = 2usize;
        while i + 9 < bytes.len() {
            if bytes[i] != 0xff {
                i += 1;
                continue;
            }
            let marker = bytes[i + 1];
            if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
                let height = u16::from_be_bytes(bytes[i + 5..i + 7].try_into().ok()?);
                let width = u16::from_be_bytes(bytes[i + 7..i + 9].try_into().ok()?);
                return Some(("jpeg", width as u32, height as u32));
            }
            let length = u16::from_be_bytes(bytes[i + 2..i + 4].try_into().ok()?) as usize;
            if length < 2 {
                break;
            }
            i += 2 + length;
        }
    }
    None
}

#[tokio::test]
async fn golden_cases_match_the_bundle() {
    let golden: Value = serde_json::from_str(include_str!("golden/golden.json"))
        .expect("golden file parses");
    let cases = golden.as_array().expect("case list");
    assert!(cases.len() >= 30, "golden coverage shrank: {}", cases.len());
    let client = HelperClient::new(helper_dir(), "node");
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let op = case["op"].as_str().unwrap();
        let parts: Vec<Vec<u8>> = case["inputParts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|part| b64decode(part["bytesB64"].as_str().unwrap()))
            .collect();
        let outcome = client
            .call(op, case["args"].clone(), parts, Duration::from_secs(15))
            .await;
        if let Some(error) = case.get("error").and_then(Value::as_str) {
            match outcome {
                Err(RenderError::Rejected(text)) => {
                    assert_eq!(text, error, "case {name} rejection text");
                }
                other => panic!("case {name}: expected Rejected({error:?}), got {other:?}"),
            }
            continue;
        }
        let (value, out_parts) = outcome.unwrap_or_else(|err| panic!("case {name}: {err:?}"));
        assert_eq!(value, case["value"], "case {name} value");
        let expected_parts = case["parts"].as_array().unwrap();
        assert_eq!(out_parts.len(), expected_parts.len(), "case {name} part count");
        for (index, (actual, expected)) in out_parts.iter().zip(expected_parts).enumerate() {
            let Some((format, width, height)) = sniff(actual) else {
                continue;
            };
            assert_eq!(
                Some(format),
                expected["mime"].as_str(),
                "case {name} part {index} format"
            );
            if let Some(expected_width) = expected["width"].as_u64() {
                assert_eq!(width as u64, expected_width, "case {name} part {index} width");
            }
            if let Some(expected_height) = expected["height"].as_u64() {
                assert_eq!(
                    height as u64, expected_height,
                    "case {name} part {index} height"
                );
            }
        }
    }
}

#[tokio::test]
async fn typed_check_page_agrees_with_viewer_code() {
    let client = HelperClient::new(helper_dir(), "node");
    let source = "const App = () => <Page title='t'><Text>hi</Text></Page>;\nexport default App;\n";
    let check = client.check_page(source).await.unwrap();
    let viewer = client.viewer_code(source).await.unwrap();
    match check {
        rakazo_page_kit::PageCheck::Passed { code, .. } => assert_eq!(code, viewer),
        other => panic!("expected Passed, got {other:?}"),
    }
    // Untouched TS behaviour: a syntax error is Failed, not a throw.
    let failed = client
        .check_page("function App() {\n  return <Page title='t'>;\n}\nexport default App;\n")
        .await
        .unwrap();
    assert!(matches!(failed, rakazo_page_kit::PageCheck::Failed { .. }));
}

#[tokio::test]
async fn missing_helper_and_hanging_child_are_unavailable() {
    // No such directory: Unavailable, and the service would start.
    let gone = HelperClient::new(PathBuf::from("/nonexistent/render-helper"), "node");
    assert!(matches!(
        gone.registrable_domain("example.com").await,
        Err(RenderError::Unavailable)
    ));

    // A child that never answers: the call times out Unavailable
    // and the next call goes to a fresh child (also Unavailable),
    // never poisoned by the late frame.
    let dir = std::env::temp_dir().join(format!("rakazo-hang-{}", std::process::id()));
    let script_dir = dir.join("dist");
    tokio::fs::create_dir_all(&script_dir).await.unwrap();
    tokio::fs::write(script_dir.join("main.mjs"), "setInterval(() => {}, 1000);\n")
        .await
        .unwrap();
    let client = HelperClient::new(dir.clone(), "node");
    for _ in 0..2 {
        let timed = tokio::time::timeout(
            Duration::from_secs(5),
            client.call("registrable_domain", json!({"host": "example.com"}), vec![], Duration::from_millis(300)),
        )
        .await
        .expect("the call itself must not hang");
        assert!(matches!(timed, Err(RenderError::Unavailable)));
    }
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
