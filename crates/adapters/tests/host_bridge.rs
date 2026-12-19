//! TOOL-59 bridge client against a local stub server (TS
//! `host-computer-sandbox.ts`): authenticated frames, error
//! texts, disconnect and abort endings.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use base64::{Engine as _, engine::general_purpose::STANDARD};

use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, PortableFile, ProcessEvent, SandboxError, SandboxProvider,
};
use rakazo_adapters::sandbox::host_bridge::HostBridgeSandbox;
use rakazo_adapters::types::{AbortSignal, AdapterContext};

const TOKEN: &str = "test-token-123";

#[derive(Default)]
struct Recorded {
    authorization: Option<String>,
    body: Value,
}

struct Stub {
    addr: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

async fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..count]);
        if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let authorization = headers.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name.trim().eq_ignore_ascii_case("authorization") {
            Some(value.trim().to_owned())
        } else {
            None
        }
    });
    let length: usize = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    let mut body = buffer[header_end..].to_vec();
    while body.len() < length {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..count]);
    }
    let parsed = serde_json::from_slice(&body).unwrap_or(Value::Null);
    Some(Recorded {
        authorization,
        body: parsed,
    })
}

async fn start_with<F>(handler: F) -> Stub
where
    F: Fn(
            Arc<Mutex<Vec<Recorded>>>,
            TcpStream,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>
        + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let handler = Arc::new(handler);
    let recorded_clone = recorded.clone();
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            let recorded = recorded_clone.clone();
            tokio::spawn(async move {
                handler(recorded, stream).await;
            });
        }
    });
    Stub {
        addr: format!("http://{addr}"),
        requests: recorded,
    }
}

async fn respond(
    recorded: Arc<Mutex<Vec<Recorded>>>,
    mut stream: TcpStream,
    status: u16,
    body: String,
) {
    if let Some(request) = read_request(&mut stream).await {
        recorded.lock().unwrap().push(request);
    }
    let reason = if status == 200 { "OK" } else { "Error" };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.flush().await;
}

fn frames(values: &[Value]) -> String {
    let mut out = String::new();
    for value in values {
        out.push_str(&json!({ "value": value }).to_string());
        out.push('\n');
    }
    out.push_str("{\"done\":true}\n");
    out
}

fn context() -> AdapterContext {
    let mut ctx = AdapterContext::new("op-1", "space-1", "user-1");
    ctx.run_id = Some("run-9".to_owned());
    ctx
}

fn computer() -> ComputerRef {
    ComputerRef {
        id: "desktop-bot-1".to_owned(),
        bot_id: "bot-1".to_owned(),
        kind: "desktop".to_owned(),
        provider_ref: "/home/user/rakazo-home".to_owned(),
        fresh: None,
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

fn provision_request() -> rakazo_adapters::computers::ProvisionRequest {
    rakazo_adapters::computers::ProvisionRequest {
        bot_id: "bot-1".to_owned(),
        home_path: "/unused".to_owned(),
        provider_ref: None,
        provider_kind: None,
        saved_at: None,
        size: None,
        trial: None,
        timezone: None,
        language: None,
    }
}

#[tokio::test]
async fn provision_round_trip_carries_auth_and_run_id() {
    let body = frames(&[json!({
        "id": "desktop-bot-1",
        "botId": "bot-1",
        "kind": "desktop",
        "providerRef": "/home/user/desktop-computers/bot-1",
        "fresh": true,
    })]);
    let stub = start_with(move |recorded, stream| {
        let body = body.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let computer = provider
        .provision(provision_request(), &context())
        .await
        .unwrap();
    assert_eq!(computer.id, "desktop-bot-1");
    assert_eq!(computer.bot_id, "bot-1");
    assert_eq!(computer.provider_ref, "/home/user/desktop-computers/bot-1");
    assert_eq!(computer.fresh, Some(true));

    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let space = " ";
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some(format!("Bearer{space}{TOKEN}").as_str())
    );
    assert_eq!(requests[0].body["method"], "provision");
    assert_eq!(requests[0].body["botId"], "bot-1");
    assert_eq!(requests[0].body["runId"], "run-9");
}

#[tokio::test]
async fn execute_streams_events_and_heartbeats() {
    let mut body = String::from("{\"heartbeat\":true}\n");
    body.push_str(&frames(&[
        json!({ "type": "stdout", "data": "hi\n" }),
        json!({ "type": "exit", "code": 3 }),
    ]));
    let stub = start_with(move |recorded, stream| {
        let body = body.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let events = provider
        .execute(
            &computer(),
            CommandRequest {
                argv: vec!["echo".to_owned(), "hi".to_owned()],
                ..Default::default()
            },
            &context(),
        )
        .await
        .unwrap();
    assert_eq!(
        events,
        vec![
            ProcessEvent::Stdout {
                data: "hi\n".to_owned()
            },
            ProcessEvent::Exit { code: 3 },
        ]
    );
    let requests = stub.requests.lock().unwrap();
    assert_eq!(requests[0].body["method"], "execute");
    assert!(requests[0].body["command"]["timeoutMs"].as_u64().is_some());
}

#[tokio::test]
async fn error_frames_map_to_errors() {
    let plain = "{\"error\":\"no such bot\"}\n".to_owned();
    let stub = start_with(move |recorded, stream| {
        let body = plain.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let error = provider
        .read_file(&computer(), "notes.txt", &context(), None)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "no such bot");

    let limited = "{\"error\":\"computer file exceeds 8388608 bytes\"}\n".to_owned();
    let stub = start_with(move |recorded, stream| {
        let body = limited.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let error = provider
        .read_file(&computer(), "notes.txt", &context(), None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            error,
            SandboxError::FileTooLarge {
                max_bytes: 8_388_608
            }
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn disconnect_without_done_reports_check_before_retrying() {
    let body = format!("{}\n", json!({ "value": { "type": "exit", "code": 0 } }));
    let stub = start_with(move |recorded, stream| {
        let body = body.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let error = provider
        .execute(
            &computer(),
            CommandRequest {
                argv: vec!["echo".to_owned()],
                ..Default::default()
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Local computer disconnected. Check the result before retrying."
    );
}

#[tokio::test]
async fn http_failure_reports_unavailable() {
    let stub = start_with(|recorded, stream| {
        Box::pin(async move { respond(recorded, stream, 500, "{}".to_owned()).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let error = provider
        .execute(
            &computer(),
            CommandRequest {
                argv: vec!["echo".to_owned()],
                ..Default::default()
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Local computer unavailable. Open the desktop app and enable local computer access."
    );
}

#[tokio::test]
async fn unconfigured_bridge_names_the_desktop_app() {
    let provider = HostBridgeSandbox::new("", "");
    let error = provider
        .execute(
            &computer(),
            CommandRequest {
                argv: vec!["echo".to_owned()],
                ..Default::default()
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Local computer access requires the desktop app. Enable it in the app menu."
    );
}

#[tokio::test]
async fn oversized_request_is_refused_locally() {
    let provider = HostBridgeSandbox::new("http://127.0.0.1:9", TOKEN);
    let error = provider
        .write_file(
            &computer(),
            PortableFile {
                path: "big.bin".to_owned(),
                content: vec![b'x'; 13 * 1024 * 1024],
                executable: false,
            },
            &context(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Local computer request is too large");
}

#[tokio::test]
async fn caller_abort_ends_the_stream() {
    let stub = start_with(|recorded, mut stream| {
        Box::pin(async move {
            if let Some(request) = read_request(&mut stream).await {
                recorded.lock().unwrap().push(request);
            }
            let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 99999\r\nconnection: close\r\n\r\n{\"heartbeat\":true}\n";
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.flush().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        })
    })
    .await;
    let provider = Arc::new(HostBridgeSandbox::new(stub.addr.clone(), TOKEN));
    let signal = AbortSignal::new();
    let mut ctx = context();
    ctx.signal = signal.clone();
    let running = {
        let provider = provider.clone();
        tokio::spawn(async move {
            provider
                .execute(
                    &computer(),
                    CommandRequest {
                        argv: vec!["sleep".to_owned(), "30".to_owned()],
                        ..Default::default()
                    },
                    &ctx,
                )
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(150)).await;
    signal.abort();
    let error = running.await.unwrap().unwrap_err();
    assert_eq!(error.to_string(), "aborted");
}

#[tokio::test]
async fn file_round_trip_and_export_skip() {
    // readFile returns base64.
    let body = frames(&[json!(STANDARD.encode(b"hello"))]);
    let stub = start_with(move |recorded, stream| {
        let body = body.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let bytes = provider
        .read_file(&computer(), "notes.txt", &context(), None)
        .await
        .unwrap();
    assert_eq!(bytes, b"hello");

    // exportWorkspace: skipped names never reach the caller.
    let body = frames(&[
        json!({ "path": ".cache/junk.txt", "content": STANDARD.encode(b"x") }),
        json!({ "path": "notes.txt", "content": STANDARD.encode(b"keep"), "executable": true }),
    ]);
    let stub = start_with(move |recorded, stream| {
        let body = body.clone();
        Box::pin(async move { respond(recorded, stream, 200, body).await })
    })
    .await;
    let provider = HostBridgeSandbox::new(stub.addr.clone(), TOKEN);
    let files = provider
        .export_workspace(&computer(), &context(), None)
        .await
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "notes.txt");
    assert_eq!(files[0].content, b"keep");
    assert!(files[0].executable);
}
