//! TOOL-50 acceptance tests: a local HTTP server plays the E2B
//! and Novita control planes and envd (Connect JSON streaming
//! included). Named cases: create answered 503 is exactly one
//! request; a Novita pause whose answer is lost still confirms
//! by reading; an unconfirmed Novita delete fences, pauses and
//! answers UnsafeStop; a Novita command whose start fails (the
//! process may run) fences and pauses instead of reporting.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use rakazo_adapters::computers::SandboxError;
use rakazo_adapters::sandbox::e2b::E2bSdk;
use rakazo_adapters::sandbox::novita::NovitaSdk;
use rakazo_adapters::sandbox::remote_desktop::{
    CreateOptions, RemoteDesktopSdk, RunOptions, remote_desktop_create_options,
};
use rakazo_adapters::sandbox::{OnUnsafeStop, envd};
use rakazo_adapters::types::AbortSignal;
use rakazo_contracts::runs::COMPUTER_RATE_LIMIT_ERROR;

#[derive(Default, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

impl Recorded {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct Stub {
    addr: String,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Stub {
    fn requests(&self) -> Vec<Recorded> {
        self.requests.lock().unwrap().clone()
    }
    fn paths(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| format!("{} {}", r.method, r.path))
            .collect()
    }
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
        if let Some(pos) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let headers_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut method = String::new();
    let mut path = String::new();
    let mut headers: HashMap<String, String> = HashMap::new();
    for (i, line) in headers_text.lines().enumerate() {
        if i == 0 {
            let mut parts = line.split_whitespace();
            method = parts.next().unwrap_or_default().to_owned();
            path = parts.next().unwrap_or_default().to_owned();
        } else if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buffer[header_end..].to_vec();
    while body.len() < length {
        let count = stream.read(&mut chunk).await.ok()?;
        if count == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..count]);
    }
    body.truncate(length);
    Some(Recorded {
        method,
        path,
        headers,
        body,
    })
}

async fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

fn frame(payload: &Value) -> Vec<u8> {
    let bytes = payload.to_string().into_bytes();
    let mut out = vec![0u8];
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&bytes);
    out
}

fn trailer_frame(payload: &Value) -> Vec<u8> {
    let bytes = payload.to_string().into_bytes();
    let mut out = vec![2u8];
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&bytes);
    out
}

fn start_frames(pid: u32, stdout: &str, stderr: &str, exit_code: i64) -> Vec<u8> {
    let mut out = frame(&json!({"event": {"start": {"pid": pid}}}));
    if !stdout.is_empty() {
        out.extend(frame(&json!({"event": {"data": {"stdout": b64(stdout)}}})));
    }
    if !stderr.is_empty() {
        out.extend(frame(&json!({"event": {"data": {"stderr": b64(stderr)}}})));
    }
    out.extend(frame(
        &json!({"event": {"end": {"exitCode": exit_code, "exited": true}}}),
    ));
    out.extend(trailer_frame(&json!({})));
    out
}

fn b64(text: &str) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(text)
}

type Handler = Arc<
    dyn Fn(
            Recorded,
            &Arc<Mutex<Vec<Recorded>>>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<(u16, String, Vec<u8>)>> + Send>,
        > + Send
        + Sync,
>;

async fn start<F>(handler: F) -> Stub
where
    F: Fn(
            Recorded,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Option<(u16, String, Vec<u8>)>> + Send>,
        > + Send
        + Sync
        + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let handler: Handler = Arc::new(move |req, _| handler(req));
    let recorded_clone = recorded.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = handler.clone();
            let recorded = recorded_clone.clone();
            tokio::spawn(async move {
                let Some(req) = read_request(&mut stream).await else {
                    return;
                };
                recorded.lock().unwrap().push(req.clone());
                if let Some((status, content_type, body)) = handler(req, &recorded).await {
                    respond(&mut stream, status, &content_type, &body).await;
                }
            });
        }
    });
    Stub {
        addr: format!("http://{addr}"),
        requests: recorded,
    }
}

fn create_options() -> CreateOptions {
    remote_desktop_create_options("bot-1")
}

fn sandbox_body() -> Vec<u8> {
    json!({
        "sandboxID": "sbx-1",
        "domain": "e2b.app",
        "envdVersion": "0.5.0",
        "envdAccessToken": "envd-token",
        "trafficAccessToken": "traffic-1",
        "state": "running",
        "cpuCount": 2,
        "memoryMB": 4096,
    })
    .to_string()
    .into_bytes()
}

/// Answers envd process starts for the desktop bring-up and any
/// later command: start event, optional output, exit 0.
fn envd_process_answer(req: &Recorded) -> Option<(u16, String, Vec<u8>)> {
    if req.path.starts_with("/process.Process/Start") {
        let command = first_frame_json(&req.body)
            .get("process")
            .and_then(|p| p.get("args"))
            .and_then(Value::as_array)
            .and_then(|args| args.last())
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let (stdout, code) = if command.contains("echo hello") {
            ("hello\n".to_owned(), 0)
        } else if command.contains("exit 3") {
            ("".to_owned(), 3)
        } else {
            ("".to_owned(), 0)
        };
        return Some((
            200,
            "application/connect+json".to_owned(),
            start_frames(42, &stdout, "", code),
        ));
    }
    None
}

fn first_frame_json(body: &[u8]) -> Value {
    if body.len() < 5 {
        return Value::Null;
    }
    let len = u32::from_be_bytes([body[1], body[2], body[3], body[4]]) as usize;
    let end = (5 + len).min(body.len());
    serde_json::from_slice(&body[5..end]).unwrap_or(Value::Null)
}

fn err<T>(result: Result<T, SandboxError>) -> SandboxError {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(error) => error,
    }
}

#[tokio::test]
async fn e2b_create_starts_desktop_and_runs() {
    let stub = start(|req: Recorded| {
        Box::pin(async move {
            if req.method == "POST" && req.path == "/v2/sandboxes" {
                return Some((200, "application/json".to_owned(), sandbox_body()));
            }
            if let Some(answer) = envd_process_answer(&req) {
                return Some(answer);
            }
            if req.path.starts_with("/filesystem.Filesystem/ListDir") {
                return Some((
                    200,
                    "application/json".to_owned(),
                    json!({"entries": [
                        {"name": "a.txt", "type": 1, "path": "/home/user/a.txt", "size": 5, "mode": 420},
                        {"name": "sub", "type": 2, "path": "/home/user/sub", "size": 0, "mode": 493},
                        {"name": "mystery", "type": 0, "path": "/home/user/mystery"},
                    ]})
                    .to_string()
                    .into_bytes(),
                ));
            }
            if req.path.starts_with("/files") && req.method == "GET" {
                return Some((200, "application/octet-stream".to_owned(), b"bytes".to_vec()));
            }
            Some((404, "application/json".to_owned(), json!({"code":404,"message":"nope"}).to_string().into_bytes()))
        })
    })
    .await;
    let sdk = E2bSdk::with_urls("key-1", &stub.addr, &stub.addr);
    let desktop = sdk
        .create("rakazo-computer", &create_options(), None)
        .await
        .unwrap();
    assert_eq!(desktop.id(), "sbx-1");
    assert_eq!(desktop.traffic_access_token(), Some("traffic-1"));
    assert_eq!(desktop.host(5900), "5900-sbx-1.e2b.app");

    let create_req = &stub.requests()[0];
    assert_eq!(create_req.header("x-api-key"), Some("key-1"));
    let body = create_req.json();
    assert_eq!(body["templateID"], "rakazo-computer");
    assert_eq!(body["autoPause"], true);
    assert_eq!(body["autoResume"]["enabled"], false);
    assert_eq!(body["envVars"]["DISPLAY"], ":0");
    assert!(body["timeout"].as_u64().unwrap() > 0);

    let result = desktop
        .run("echo hello", &RunOptions::default())
        .await
        .unwrap();
    assert_eq!(result.exit_code, 0);
    assert_eq!(result.stdout, "hello\n");

    // T50-4: a command without a time limit still sends one.
    let all = stub.requests();
    let echo_req = all
        .iter()
        .rev()
        .find(|r| r.path.starts_with("/process.Process/Start"))
        .unwrap();
    assert_eq!(echo_req.header("connect-timeout-ms"), Some("60000"));

    let failed = desktop.run("exit 3", &RunOptions::default()).await.unwrap();
    assert_eq!(failed.exit_code, 3);

    let entries = desktop.list("/home/user", None).await.unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].entry_type.as_deref(), Some("file"));
    assert_eq!(entries[1].entry_type.as_deref(), Some("dir"));

    let bytes = desktop.read("/home/user/a.txt", None).await.unwrap();
    assert_eq!(bytes, b"bytes");
}

#[tokio::test]
async fn e2b_create_503_is_one_request() {
    let stub = start(|_req: Recorded| {
        Box::pin(async move {
            Some((
                503,
                "application/json".to_owned(),
                json!({"code":503,"message":"busy"})
                    .to_string()
                    .into_bytes(),
            ))
        })
    })
    .await;
    let sdk = E2bSdk::with_urls("key-1", &stub.addr, &stub.addr);
    let error = err(sdk.create("rakazo-computer", &create_options(), None).await);
    assert_eq!(stub.requests().len(), 1);
    assert!(error.to_string().starts_with("503:"), "{error}");
}

#[tokio::test]
async fn e2b_rate_limit_and_not_found_wordings() {
    let stub = start(|req: Recorded| {
        Box::pin(async move {
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/v2/sandboxes") => Some((
                    429,
                    "application/json".to_owned(),
                    json!({"code":429,"message":"slow down"})
                        .to_string()
                        .into_bytes(),
                )),
                ("POST", path) if path.ends_with("/connect") => Some((
                    404,
                    "application/json".to_owned(),
                    json!({"code":404,"message":"gone"})
                        .to_string()
                        .into_bytes(),
                )),
                ("POST", path) if path.ends_with("/pause") => {
                    Some((409, "application/json".to_owned(), Vec::new()))
                }
                ("DELETE", _) => Some((
                    404,
                    "application/json".to_owned(),
                    json!({"code":404,"message":"gone"})
                        .to_string()
                        .into_bytes(),
                )),
                _ => Some((404, "application/json".to_owned(), Vec::new())),
            }
        })
    })
    .await;
    let sdk = E2bSdk::with_urls("key-1", &stub.addr, &stub.addr);
    let error = err(sdk.create("rakazo-computer", &create_options(), None).await);
    assert_eq!(error.to_string(), COMPUTER_RATE_LIMIT_ERROR);
    let error = err(sdk.connect("sbx-9", 1000).await);
    assert_eq!(
        error.to_string(),
        "SandboxNotFoundError: Paused sandbox sbx-9 not found"
    );
    sdk.pause("sbx-9").await.unwrap();
    assert!(!sdk.kill("sbx-9").await.unwrap());
}

#[tokio::test]
async fn e2b_envd_proxy_502_reads_not_running() {
    let stub = start(|req: Recorded| {
        Box::pin(async move {
            if req.method == "POST" && req.path == "/v2/sandboxes" {
                return Some((200, "application/json".to_owned(), sandbox_body()));
            }
            if req.path.starts_with("/process.Process/Start") {
                return Some((
                    502,
                    "text/plain".to_owned(),
                    b"sandbox sbx-1 was not found".to_vec(),
                ));
            }
            Some((404, "application/json".to_owned(), Vec::new()))
        })
    })
    .await;
    let sdk = E2bSdk::with_urls("key-1", &stub.addr, &stub.addr);
    match sdk.create("rakazo-computer", &create_options(), None).await {
        Ok(_) => panic!("desktop start must fail when envd answers 502"),
        Err(error) => {
            let text = error.to_string();
            assert!(text.starts_with("SandboxNotRunningError:"), "{text}");
            assert!(text.contains("was not found"), "{text}");
        }
    }
    // The failed start kills the sandbox exactly once.
    assert_eq!(
        stub.paths()
            .iter()
            .filter(|p| p.starts_with("DELETE"))
            .count(),
        1
    );
}

#[derive(Default)]
struct Fences {
    calls: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl OnUnsafeStop for Fences {
    async fn on_unsafe_stop(&self, provider_ref: &str) {
        self.calls.lock().unwrap().push(provider_ref.to_owned());
    }
}

fn novita_sdk(stub: &Stub) -> NovitaSdk {
    NovitaSdk::with_urls("nkey-1", &stub.addr, &stub.addr)
}

#[tokio::test]
async fn novita_create_starts_desktop() {
    let stub = start(|req: Recorded| {
        Box::pin(async move {
            if req.method == "POST" && req.path == "/sandboxes" {
                return Some((200, "application/json".to_owned(), sandbox_body()));
            }
            envd_process_answer(&req)
        })
    })
    .await;
    let sdk = novita_sdk(&stub);
    let desktop = sdk
        .create("rakazo-computer", &create_options(), None)
        .await
        .unwrap();
    assert_eq!(desktop.id(), "sbx-1");
    let body = stub.requests()[0].json();
    assert_eq!(body["secure"], true);
    assert_eq!(body["allow_internet_access"], true);
    assert_eq!(body["autoPause"], true);
    let result = desktop
        .run("echo hello", &RunOptions::default())
        .await
        .unwrap();
    assert_eq!(result.stdout, "hello\n");
}

#[tokio::test]
async fn novita_connect_running_never_resumes() {
    let state = Arc::new(Mutex::new("paused".to_owned()));
    let state_srv = state.clone();
    let stub = start(move |req: Recorded| {
        let state = state_srv.clone();
        Box::pin(async move {
            if req.method == "GET" && req.path == "/sandboxes/sbx-1" {
                let info = json!({
                    "sandboxID": "sbx-1", "domain": "e2b.app", "envdVersion": "0.5.0",
                    "envdAccessToken": "envd-token", "state": *state.lock().unwrap(),
                });
                return Some((
                    200,
                    "application/json".to_owned(),
                    info.to_string().into_bytes(),
                ));
            }
            if req.path.starts_with("/process.Process/Start") {
                return Some((
                    200,
                    "application/connect+json".to_owned(),
                    start_frames(7, "ran\n", "", 0),
                ));
            }
            Some((
                200,
                "application/json".to_owned(),
                json!({}).to_string().into_bytes(),
            ))
        })
    })
    .await;
    let sdk = novita_sdk(&stub);
    let error = err(sdk.connect_running("sbx-1", 1000).await);
    assert_eq!(
        error.to_string(),
        "Novita computer is paused; start it before using it"
    );
    assert!(
        stub.paths().iter().all(|p| !p.contains("connect")),
        "{:?}",
        stub.paths()
    );

    *state.lock().unwrap() = "running".to_owned();
    let desktop = sdk.connect_running("sbx-1", 1000).await.unwrap();
    // The idle timeout was extended, then a local handle ran.
    assert!(
        stub.paths()
            .iter()
            .any(|p| p == "POST /sandboxes/sbx-1/timeout")
    );
    assert!(
        stub.paths().iter().all(|p| !p.contains("/connect")),
        "{:?}",
        stub.paths()
    );
    let result = desktop
        .run("echo hello", &RunOptions::default())
        .await
        .unwrap();
    assert_eq!(result.stdout, "ran\n");
}

#[tokio::test]
async fn novita_pause_lost_acknowledgement_reads_back() {
    let pause_calls = Arc::new(Mutex::new(0));
    let pause_srv = pause_calls.clone();
    let stub = start(move |req: Recorded| {
        let pause_calls = pause_srv.clone();
        Box::pin(async move {
            if req.method == "POST" && req.path == "/sandboxes/sbx-1/pause" {
                let mut calls = pause_calls.lock().unwrap();
                *calls += 1;
                if *calls == 1 {
                    // The answer is lost on the wire.
                    return Some((
                        500,
                        "application/json".to_owned(),
                        json!({"code":500,"message":"dropped"})
                            .to_string()
                            .into_bytes(),
                    ));
                }
                return Some((
                    200,
                    "application/json".to_owned(),
                    json!({}).to_string().into_bytes(),
                ));
            }
            if req.method == "GET" && req.path == "/sandboxes/sbx-1" {
                let paused = *pause_calls.lock().unwrap() >= 1;
                let info = json!({
                    "sandboxID": "sbx-1", "envdVersion": "0.5.0",
                    "state": if paused { "paused" } else { "running" },
                });
                return Some((
                    200,
                    "application/json".to_owned(),
                    info.to_string().into_bytes(),
                ));
            }
            Some((
                200,
                "application/json".to_owned(),
                json!({}).to_string().into_bytes(),
            ))
        })
    })
    .await;
    let sdk = novita_sdk(&stub);
    sdk.pause("sbx-1").await.unwrap();
    assert_eq!(
        stub.paths(),
        vec![
            "POST /sandboxes/sbx-1/pause".to_owned(),
            "GET /sandboxes/sbx-1".to_owned(),
        ]
    );
}

#[tokio::test]
async fn novita_delete_not_confirmed_fences_pauses_unsafe() {
    let fences = Arc::new(Fences::default());
    let paused = Arc::new(Mutex::new(false));
    let paused_srv = paused.clone();
    let stub = start(move |req: Recorded| {
        let paused = paused_srv.clone();
        Box::pin(async move {
            match (req.method.as_str(), req.path.as_str()) {
                ("DELETE", "/sandboxes/sbx-1") => Some((
                    200,
                    "application/json".to_owned(),
                    json!({}).to_string().into_bytes(),
                )),
                ("GET", "/sandboxes/sbx-1") => {
                    let state = if *paused.lock().unwrap() {
                        "paused"
                    } else {
                        "running"
                    };
                    Some((
                        200,
                        "application/json".to_owned(),
                        json!({"sandboxID":"sbx-1","envdVersion":"0.5.0","state":state})
                            .to_string()
                            .into_bytes(),
                    ))
                }
                ("POST", "/sandboxes/sbx-1/pause") => {
                    *paused.lock().unwrap() = true;
                    Some((
                        200,
                        "application/json".to_owned(),
                        json!({}).to_string().into_bytes(),
                    ))
                }
                _ => Some((
                    200,
                    "application/json".to_owned(),
                    json!({}).to_string().into_bytes(),
                )),
            }
        })
    })
    .await;
    let sdk = novita_sdk(&stub).with_unsafe_stop_hook(fences.clone());
    let error = sdk.kill("sbx-1").await.unwrap_err();
    match &error {
        SandboxError::UnsafeStop(message) => {
            assert_eq!(
                message,
                "Novita computer deletion was not confirmed; the computer was paused instead"
            );
        }
        other => panic!("expected UnsafeStop, got {other:?}"),
    }
    assert_eq!(fences.calls.lock().unwrap().as_slice(), ["sbx-1"]);
    assert!(
        stub.paths()
            .iter()
            .any(|p| p == "POST /sandboxes/sbx-1/pause")
    );
}

/// A Novita-shaped stub: create/connect/timeout/getInfo plus
/// envd process starts with scripted answers per test below.
#[tokio::test]
async fn novita_command_failure_kills_then_fences() {
    let fences = Arc::new(Fences::default());
    let signal_calls = Arc::new(Mutex::new(0));
    let signal_srv = signal_calls.clone();
    let stub = start(move |req: Recorded| {
        let signal_calls = signal_srv.clone();
        Box::pin(async move {
            if req.method == "POST" && req.path == "/sandboxes/sbx-1/connect" {
                return Some((200, "application/json".to_owned(), sandbox_body()));
            }
            if req.path.starts_with("/process.Process/Start") {
                // A broken stream: trailer error, no end event.
                let mut body = frame(&json!({"event": {"start": {"pid": 9}}}));
                body.extend(trailer_frame(
                    &json!({"error": {"code": "internal", "message": "stream broke"}}),
                ));
                return Some((200, "application/connect+json".to_owned(), body));
            }
            if req.path.starts_with("/process.Process/SendSignal") {
                *signal_calls.lock().unwrap() += 1;
                return Some((
                    500,
                    "application/json".to_owned(),
                    json!({"code":"internal","message":"cannot kill"})
                        .to_string()
                        .into_bytes(),
                ));
            }
            if req.method == "GET" && req.path == "/sandboxes/sbx-1" {
                return Some((
                    200,
                    "application/json".to_owned(),
                    json!({"sandboxID":"sbx-1","envdVersion":"0.5.0","state":"running"})
                        .to_string()
                        .into_bytes(),
                ));
            }
            // Pause attempts answer fine; the following read still says running,
            // so the safety pause fails after its own retries... except that getInfo
            // above always says running, which makes pause fail: termination and
            // safety stop both failed.
            Some((
                200,
                "application/json".to_owned(),
                json!({}).to_string().into_bytes(),
            ))
        })
    })
    .await;
    let sdk = novita_sdk(&stub).with_unsafe_stop_hook(fences.clone());
    let desktop = sdk.connect("sbx-1", 1000).await.unwrap();
    let error = desktop
        .run("echo hello", &RunOptions::default())
        .await
        .unwrap_err();
    match &error {
        SandboxError::UnsafeStop(message) => {
            assert!(
                message.contains("safety stop could not be completed"),
                "{message}"
            );
        }
        other => panic!("expected UnsafeStop, got {other:?}"),
    }
    assert_eq!(*signal_calls.lock().unwrap(), 3);
    assert_eq!(fences.calls.lock().unwrap().as_slice(), ["sbx-1"]);
}

#[tokio::test]
async fn novita_command_start_failure_fences_and_pauses() {
    let fences = Arc::new(Fences::default());
    let paused = Arc::new(Mutex::new(false));
    let paused_srv = paused.clone();
    let stub = start(move |req: Recorded| {
        let paused = paused_srv.clone();
        Box::pin(async move {
            if req.method == "POST" && req.path == "/sandboxes/sbx-1/connect" {
                return Some((200, "application/json".to_owned(), sandbox_body()));
            }
            if req.path.starts_with("/process.Process/Start") {
                // Transport failure after the request was sent: no status the
                // client can read (500 with a plain body).
                return Some((500, "text/plain".to_owned(), b"boom".to_vec()));
            }
            if req.method == "POST" && req.path == "/sandboxes/sbx-1/pause" {
                *paused.lock().unwrap() = true;
                return Some((
                    200,
                    "application/json".to_owned(),
                    json!({}).to_string().into_bytes(),
                ));
            }
            if req.method == "GET" && req.path == "/sandboxes/sbx-1" {
                let state = if *paused.lock().unwrap() {
                    "paused"
                } else {
                    "running"
                };
                return Some((
                    200,
                    "application/json".to_owned(),
                    json!({"sandboxID":"sbx-1","envdVersion":"0.5.0","state":state})
                        .to_string()
                        .into_bytes(),
                ));
            }
            Some((
                200,
                "application/json".to_owned(),
                json!({}).to_string().into_bytes(),
            ))
        })
    })
    .await;
    let sdk = novita_sdk(&stub).with_unsafe_stop_hook(fences.clone());
    let desktop = sdk.connect("sbx-1", 1000).await.unwrap();
    let error = desktop
        .run("echo hello", &RunOptions::default())
        .await
        .unwrap_err();
    match &error {
        SandboxError::UnsafeStop(message) => {
            assert_eq!(
                message,
                "Novita computer was paused after command termination failed; the command may remain suspended"
            );
        }
        other => panic!("expected UnsafeStop, got {other:?}"),
    }
    assert_eq!(fences.calls.lock().unwrap().as_slice(), ["sbx-1"]);
}

#[tokio::test]
async fn novita_aborted_before_start_sends_nothing() {
    let stub = start(|_req: Recorded| {
        Box::pin(async move { Some((200, "application/json".to_owned(), sandbox_body())) })
    })
    .await;
    let sdk = novita_sdk(&stub);
    let desktop = sdk.connect("sbx-1", 1000).await.unwrap();
    let before = stub.requests().len();
    let signal = AbortSignal::new();
    signal.abort();
    let options = RunOptions {
        signal: Some(signal),
        ..Default::default()
    };
    let error = desktop.run("echo hello", &options).await.unwrap_err();
    assert_eq!(error.to_string(), "command aborted");
    assert_eq!(stub.requests().len(), before);
}

#[tokio::test]
async fn envd_error_maps_keep_sdk_wordings() {
    let deadline = envd::map_connect_error("deadline_exceeded", "too slow");
    assert!(
        deadline.to_string().contains("exceeding 'timeoutMs'"),
        "{deadline}"
    );
    let canceled = envd::map_connect_error("canceled", "stop");
    assert!(
        canceled
            .to_string()
            .contains("exceeding 'requestTimeoutMs'"),
        "{canceled}"
    );
    let exhausted = envd::map_connect_error("resource_exhausted", "slow down");
    assert_eq!(exhausted.to_string(), COMPUTER_RATE_LIMIT_ERROR);
    let not_found = envd::unavailable_error("sandbox sbx was not found");
    assert!(
        not_found.to_string().starts_with("SandboxNotRunningError:"),
        "{not_found}"
    );
    let port = envd::unavailable_error("the sandbox's port is not open");
    assert!(
        port.to_string().starts_with("SandboxUnreachableError:"),
        "{port}"
    );
}
