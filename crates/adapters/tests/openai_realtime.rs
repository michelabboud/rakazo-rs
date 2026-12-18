//! MTG-17 loopback cases for the OpenAI realtime client:
//! the session.update shape, event mapping, open refusal,
//! handshake status mapping, and close semantics. Mirrors
//! `openai-realtime.test.ts`.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use rakazo_adapters::voice::openai_realtime::{OPENAI_REALTIME_MODEL, OpenAiRealtimeProvider};
use rakazo_core::realtime_voice::{
    RealtimeSessionRequest, RealtimeVoiceEvent, RealtimeVoiceProvider,
};
use rakazo_core::telephony::LineSpeaker;

struct FakeServer {
    received: Arc<tokio::sync::Mutex<Vec<Value>>>,
    addr: String,
}

async fn spawn_server(
    script: Vec<Value>,
    handshake_status: Option<u16>,
) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let received = Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let received_out = Arc::clone(&received);
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        handle(stream, script, handshake_status, received_out).await;
    });
    FakeServer {
        received,
        addr: format!("ws://{addr}/v1/realtime"),
    }
}

async fn wait_frames(server: &FakeServer, count: usize) -> Vec<Value> {
    for _ in 0..80 {
        let frames = server.received.lock().await.clone();
        if frames.len() >= count {
            return frames;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    server.received.lock().await.clone()
}

async fn handle(
    stream: TcpStream,
    script: Vec<Value>,
    handshake_status: Option<u16>,
    received: Arc<tokio::sync::Mutex<Vec<Value>>>,
) {
    if let Some(status) = handshake_status {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = stream;
        let mut buf = vec![0u8; 8192];
        let mut read_total = 0usize;
        while read_total < buf.len() {
            match stream.read(&mut buf[read_total..]).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    read_total += n;
                    if buf[..read_total].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
            }
        }
        let reason = if status == 401 { "Unauthorized" } else { "Error" };
        let _ = stream
            .write_all(format!("HTTP/1.1 {status} {reason}\r\ncontent-length: 0\r\n\r\n").as_bytes())
            .await;
        return;
    }

    let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
    for value in &script {
        if value.get("__close").is_some() {
            // Record the client's opening frames briefly, then close.
            let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
            while tokio::time::Instant::now() < deadline {
                match tokio::time::timeout(Duration::from_millis(50), ws.next()).await {
                    Ok(Some(Ok(tokio_tungstenite::tungstenite::protocol::Message::Text(text)))) => {
                        if let Ok(value) = serde_json::from_str::<Value>(&text) {
                            received.lock().await.push(value);
                        }
                    }
                    Ok(Some(Ok(_))) => {}
                    _ => break,
                }
            }
            let _ = ws.send(tokio_tungstenite::tungstenite::protocol::Message::Close(None)).await;
            return;
        }
        if value.get("__binary").is_some() {
            let _ = ws
                .send(tokio_tungstenite::tungstenite::protocol::Message::Binary(vec![1, 2, 3].into()))
                .await;
            continue;
        }
        let _ = ws
            .send(tokio_tungstenite::tungstenite::protocol::Message::Text(value.to_string().into()))
            .await;
    }
    // Record what the client sends until it goes away (echo
    // nothing; tests drive replies by reopening).
    while let Some(frame) = ws.next().await {
        if let Ok(tokio_tungstenite::tungstenite::protocol::Message::Text(text)) = frame
            && let Ok(value) = serde_json::from_str::<Value>(&text)
        {
            received.lock().await.push(value);
        }
    }
}

fn request() -> RealtimeSessionRequest {
    RealtimeSessionRequest {
        api_key: "test-key".to_owned(),
        model: None,
        voice_id: None,
        instructions: "Be brief.".to_owned(),
        tools: vec![],
        language: None,
        cancelled: None,
    }
}

#[tokio::test]
async fn session_update_shape_and_event_mapping() {
    let server = spawn_server(
        vec![
            json!({ "type": "session.updated" }),
            json!({ "type": "response.output_audio.delta", "delta": "AAAA" }),
            json!({ "type": "__binary" }),
            json!({ "type": "input_audio_buffer.speech_started" }),
            json!({ "type": "response.output_audio_transcript.done", "transcript": "  Hello from the agent  " }),
            json!({ "type": "conversation.item.input_audio_transcription.completed", "transcript": "Hello back" }),
            json!({ "type": "response.done", "response": { "output": [
                { "type": "function_call", "call_id": "call_1", "name": "press_keys", "arguments": "{\"digits\":\"1\"}" },
                { "type": "message", "call_id": "call_2", "name": "ignored" },
                { "type": "function_call", "name": "no-id" },
            ]}}),
            json!({ "type": "error", "error": { "type": "server_error", "code": "oops", "message": "secret internals" } }),
            json!({ "type": "response.audio.delta", "delta": "BBBB" }),
        ],
        None,
    )
    .await;
    let provider = OpenAiRealtimeProvider::new(server.addr.clone());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut req = request();
    req.language = Some("es".to_owned());
    req.voice_id = Some("nova".to_owned()); // not a realtime voice
    let session = provider
        .open_realtime_session(req, tx)
        .await
        .expect("session.updated resolves open");

    // session.update shape (arrives as the first frame).
    let received = wait_frames(&server, 1).await;
    assert!(!received.is_empty(), "client sent frames");
    let update = &received[0];
    assert_eq!(update["type"], "session.update");
    let session_json = &update["session"];
    assert_eq!(session_json["model"], OPENAI_REALTIME_MODEL);
    assert_eq!(session_json["instructions"], "Be brief.");
    assert_eq!(session_json["output_modalities"], json!(["audio"]));
    assert_eq!(session_json["audio"]["input"]["format"]["type"], "audio/pcmu");
    assert_eq!(session_json["audio"]["input"]["transcription"]["model"], "gpt-4o-mini-transcribe");
    assert_eq!(session_json["audio"]["input"]["transcription"]["language"], "es");
    assert_eq!(session_json["audio"]["input"]["turn_detection"]["type"], "semantic_vad");
    assert_eq!(session_json["audio"]["output"]["format"]["type"], "audio/pcmu");
    assert_eq!(session_json["audio"]["output"]["voice"], "marin", "non-realtime voice falls back");
    drop(received);

    // Events arrive in order; the post-open error event maps
    // to nothing.
    session.append_audio("CCCC");
    session.instruct("Say hi");
    session.tool_result("call_1", "Pressed.", false);
    let mut events = Vec::new();
    while events.len() < 6 {
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("event in time")
            .expect("channel open");
        events.push(event);
    }
    assert_eq!(events[0], RealtimeVoiceEvent::Audio { payload: "AAAA".into() });
    assert_eq!(events[1], RealtimeVoiceEvent::SpeechStarted);
    assert_eq!(
        events[2],
        RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Agent, text: "Hello from the agent".into() }
    );
    assert_eq!(
        events[3],
        RealtimeVoiceEvent::Transcript { speaker: LineSpeaker::Party, text: "Hello back".into() }
    );
    assert_eq!(
        events[4],
        RealtimeVoiceEvent::ToolCall {
            call_id: "call_1".into(),
            name: "press_keys".into(),
            arguments: "{\"digits\":\"1\"}".into(),
        }
    );
    assert_eq!(events[5], RealtimeVoiceEvent::Audio { payload: "BBBB".into() }, "error event emits nothing");

    // Outbound frames shaped as TS sends them.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let received = server.received.lock().await.clone();
    let types: Vec<&str> = received.iter().filter_map(|v| v["type"].as_str()).collect();
    assert!(types.contains(&"input_audio_buffer.append"), "{types:?}");
    assert!(types.contains(&"conversation.item.create"), "{types:?}");
    assert!(types.contains(&"response.create"), "{types:?}");
    let item = received
        .iter()
        .find(|v| v["type"] == "conversation.item.create" && v["item"]["type"] == "function_call_output")
        .expect("tool result frame");
    assert_eq!(item["item"]["call_id"], "call_1");
    assert_eq!(item["item"]["output"], "Pressed.");

    // Purpose close: Closed carries no error.
    session.close().await;
    let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("closed in time")
        .expect("channel open");
    assert_eq!(closed, RealtimeVoiceEvent::Closed { error: None });
}


#[tokio::test]
async fn language_hint_rules() {
    for (language, expected) in [
        ("es", Some("es")),
        ("en-US", Some("en")),
        ("Spanish", None),
        ("e", None),
        ("zh-Hant", Some("zh")),
        ("", None),
    ] {
        let server = spawn_server(vec![json!({ "type": "session.updated" }), json!({ "__close": true })], None).await;
        let provider = OpenAiRealtimeProvider::new(server.addr.clone());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut req = request();
        req.language = Some(language.to_owned());
        let session = provider.open_realtime_session(req, tx).await.expect("opens");
        let received = wait_frames(&server, 1).await;
        let transcription = &received[0]["session"]["audio"]["input"]["transcription"];
        match expected {
            Some(lang) => assert_eq!(transcription["language"], lang, "{language}"),
            None => assert!(transcription.get("language").is_none(), "{language}: {transcription}"),
        }
        session.close().await;
        let _ = rx.recv().await;
    }
}

#[tokio::test]
async fn refused_open_and_handshake_status() {
    // Error event before session.updated refuses the open.
    let server = spawn_server(
        vec![json!({ "type": "error", "error": { "type": "invalid_request", "code": "bad", "message": "nope" } })],
        None,
    )
    .await;
    let provider = OpenAiRealtimeProvider::new(server.addr.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = provider
        .open_realtime_session(request(), tx)
        .await
        .map(|_| unreachable!("open must refuse"))
        .expect_err("pre-open error refuses");
    assert_eq!(err, "The voice service is not responding. Try again in a moment.");

    // A 401 handshake maps like TS voiceRequestError.
    let server = spawn_server(vec![], Some(401)).await;
    let provider = OpenAiRealtimeProvider::new(server.addr.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = provider
        .open_realtime_session(request(), tx)
        .await
        .map(|_| unreachable!("open must refuse"))
        .expect_err("401 refuses");
    assert_eq!(err, "OpenAI rejected that key. Check the key and that it has speech permissions.");

    // Provider closes without session.updated: unavailable.
    let server = spawn_server(vec![json!({ "__close": true })], None).await;
    let provider = OpenAiRealtimeProvider::new(server.addr.clone());
    let (tx, _rx) = mpsc::unbounded_channel();
    let err = provider
        .open_realtime_session(request(), tx)
        .await
        .map(|_| unreachable!("open must refuse"))
        .expect_err("close before open refuses");
    assert_eq!(err, "The voice service is not responding. Try again in a moment.");
}

#[tokio::test]
async fn provider_close_after_open_reports_error() {
    let server = spawn_server(
        vec![json!({ "type": "session.updated" }), json!({ "__close": true })],
        None,
    )
    .await;
    let provider = OpenAiRealtimeProvider::new(server.addr.clone());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _session = provider
        .open_realtime_session(request(), tx)
        .await
        .expect("opens");
    let closed = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("closed in time")
        .expect("channel open");
    match closed {
        RealtimeVoiceEvent::Closed { error: Some(text) } => {
            assert!(text.contains("hung up"), "{text}");
        }
        other => panic!("expected errored close, got {other:?}"),
    }
}

#[tokio::test]
async fn cancelled_before_open_refuses() {
    let provider = OpenAiRealtimeProvider::new("ws://127.0.0.1:1/unused");
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut req = request();
    req.cancelled = Some(Arc::new(AtomicBool::new(true)));
    let err = provider
        .open_realtime_session(req, tx)
        .await
        .map(|_| unreachable!("open must refuse"))
        .expect_err("cancelled refuses");
    assert_eq!(err, "The call was cancelled.");
}
