//! Cursor provider against a loopback wire fake,
//! plus the Cursor conformance row against the
//! emulator provider (TOOL-24 T24-30). Ported
//! from TS `cursor-cloud-agent.test.ts` and
//! `cloud-agent-conformance.test.ts` (Cursor row).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakazo_adapters::cloud_agents::cursor::CursorCloudAgentProvider;
use rakazo_adapters::cloud_agents::emulator::EmulatorCloudAgentProvider;
use rakazo_adapters::cloud_agents::{
    CloudAgentError, CloudAgentProvider, CloudAgentStatus, CloudCallContext, LaunchRequest,
    RejectReason, ReplyRequest, RetryReason,
};
use serde_json::{Value, json};

const KEY: &str = "fake-key";

fn secretish() -> String {
    format!("{}-{} and {}-{}", "fake", "key", "fake", "secret")
}

#[derive(Clone, Debug)]
struct WireRun {
    id: String,
    status: String,
}

#[derive(Clone, Debug)]
struct WireAgent {
    id: String,
    name: String,
    repository: Option<String>,
    auto_create_pr: bool,
    archived: bool,
    latest_run_id: String,
    runs: Vec<WireRun>,
    branch: Option<String>,
    pr_url: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Mode {
    #[default]
    Wire,
    FixedStatus(u16),
    FixedBody(String),
    HangBody,
    ConflictUnreadable,
    CompleteOnCancel,
}

#[derive(Debug, Default)]
struct FakeState {
    agents: HashMap<String, WireAgent>,
    sequence: usize,
    api_key: String,
    stale_latest_run_id: Option<String>,
    lose_next_launch_response: bool,
    lose_next_reply_response: bool,
    fail_next_request: Option<u16>,
    cancel_pending: bool,
    requests: Vec<(String, String, Option<Value>)>,
    mode: Mode,
}

impl FakeState {
    fn new() -> Self {
        Self {
            api_key: KEY.to_owned(),
            mode: Mode::Wire,
            ..Self::default()
        }
    }
}


fn active(status: &str) -> bool {
    matches!(status, "CREATING" | "RUNNING")
}

fn agent_json(state: &FakeState, agent: &WireAgent) -> Value {
    let status = if agent.archived {
        "ARCHIVED"
    } else if agent
        .runs
        .iter()
        .find(|run| run.id == agent.latest_run_id)
        .is_some_and(|run| active(&run.status))
    {
        "ACTIVE"
    } else {
        "IDLE"
    };
    json!({
        "id": agent.id,
        "name": agent.name,
        "status": status,
        "url": format!("https://cursor.com/agents/{}", agent.id),
        "latestRunId": state.stale_latest_run_id.clone()
            .unwrap_or_else(|| agent.latest_run_id.clone()),
    })
}

fn run_json(agent: &WireAgent, run: &WireRun) -> Value {
    let mut value = json!({ "id": run.id, "agentId": agent.id, "status": run.status });
    if let Some(branch) = &agent.branch {
        value["git"] = json!({
            "branches": [{ "repoUrl": agent.repository, "branch": branch, "prUrl": agent.pr_url }]
        });
    }
    value
}

type Routed = (u16, Value, Vec<(String, String)>);

fn err(status: u16, code: &str) -> Routed {
    (
        status,
        json!({ "error": { "code": code, "message": code } }),
        Vec::new(),
    )
}

fn start_run(state: &mut FakeState, agent: &mut WireAgent) -> WireRun {
    state.sequence += 1;
    let run = WireRun {
        id: format!("run-{}", state.sequence),
        status: "CREATING".to_owned(),
    };
    agent.latest_run_id = run.id.clone();
    agent.runs.push(run.clone());
    run
}

fn complete(state: &mut FakeState, id: &str, failed: bool) {
    let Some(agent) = state.agents.get_mut(id) else {
        return;
    };
    let latest = agent.latest_run_id.clone();
    for run in agent.runs.iter_mut() {
        if run.id == latest {
            run.status = if failed { "ERROR" } else { "FINISHED" }.to_owned();
        }
    }
    agent.branch = Some("emulator/task".to_owned());
    agent.pr_url = if agent.auto_create_pr {
        agent.repository.as_ref().map(|repo| {
            format!("{}/pull/1", repo.strip_suffix(".git").unwrap_or(repo))
        })
    } else {
        None
    };
}

/// One routed request. Returns (status, body,
/// louder headers) or `None` to drop the socket.
fn route(
    state: &mut FakeState,
    method: &str,
    raw_path: &str,
    body: &Value,
    auth_ok: bool,
) -> Option<Routed> {
    match &state.mode {
        Mode::FixedStatus(status) => {
            return Some((*status, Value::String(secretish()), Vec::new()));
        }
        Mode::FixedBody(text) => {
            return Some((200, Value::String(text.clone()), Vec::new()));
        }
        Mode::ConflictUnreadable => {
            if method == "POST" && raw_path == "/v1/agents" {
                return Some(err(409, "agent_id_conflict"));
            }
            if method == "GET" {
                return Some(err(404, "agent_not_found"));
            }
        }
        _ => {}
    }
    if !auth_ok {
        return Some((
            401,
            json!({ "code": "unauthorized", "message": "Unauthorized" }),
            Vec::new(),
        ));
    }
    let path = raw_path.split('?').next().unwrap_or(raw_path);
    state.requests.push((
        method.to_owned(),
        path.to_owned(),
        if body.is_null() { None } else { Some(body.clone()) },
    ));
    if let Some(status) = state.fail_next_request.take() {
        let mut headers = Vec::new();
        if status == 429 {
            headers.push(("Retry-After".to_owned(), "30".to_owned()));
        }
        return Some((status, Value::String(secretish()), headers));
    }
    if state.mode == Mode::CompleteOnCancel && path.ends_with("/cancel") {
        let segments: Vec<&str> = path.split('/').collect();
        if segments.len() > 3 {
            let id = percent_decode(segments[3]);
            complete(state, &id, false);
        }
    }
    if path == "/v1/agents" && method == "POST" {
        let agent_id = body.get("agentId").and_then(Value::as_str).unwrap_or_default().to_owned();
        if state.agents.contains_key(&agent_id) {
            return Some(err(409, "agent_id_conflict"));
        }
        let prompt = body
            .pointer("/prompt/text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if prompt.trim().is_empty() {
            return Some(err(400, "validation_error"));
        }
        let name: String =
            prompt.split(['\n', '\r']).next().unwrap_or_default().chars().take(80).collect();
        let mut agent = WireAgent {
            id: agent_id.clone(),
            name,
            repository: body
                .pointer("/repos/0/url")
                .and_then(Value::as_str)
                .map(str::to_owned),
            auto_create_pr: body.get("autoCreatePR").and_then(Value::as_bool).unwrap_or(false),
            archived: false,
            latest_run_id: String::new(),
            runs: Vec::new(),
            branch: None,
            pr_url: None,
        };
        let run = start_run(state, &mut agent);
        let payload = json!({ "agent": agent_json(state, &agent), "run": run_json(&agent, &run) });
        state.agents.insert(agent_id, agent);
        if state.lose_next_launch_response {
            state.lose_next_launch_response = false;
            return None;
        }
        return Some((200, payload, Vec::new()));
    }
    let segments: Vec<&str> = path.split('/').collect();
    let agent_id = if segments.len() > 3 {
        percent_decode(segments[3])
    } else {
        String::new()
    };
    let agent = match state.agents.get(&agent_id) {
        Some(agent) => agent.clone(),
        None => return Some(err(404, "agent_not_found")),
    };
    if method == "GET" && !path.contains("/runs") {
        return Some((200, agent_json(state, &agent), Vec::new()));
    }
    if method == "GET" && segments.len() == 5 {
        let limit: usize = raw_path
            .split("limit=")
            .nth(1)
            .and_then(|text| text.split('&').next())
            .and_then(|text| text.parse().ok())
            .unwrap_or(20);
        let items: Vec<Value> =
            agent.runs.iter().rev().take(limit).map(|run| run_json(&agent, run)).collect();
        return Some((200, json!({ "items": items }), Vec::new()));
    }
    if method == "POST" && segments.len() == 5 {
        if agent.archived {
            return Some(err(409, "agent_archived"));
        }
        if agent.runs.last().is_some_and(|run| active(&run.status)) {
            return Some(err(409, "agent_busy"));
        }
        let prompt = body
            .pointer("/prompt/text")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if prompt.trim().is_empty() {
            return Some(err(400, "validation_error"));
        }
        let FakeState {
            sequence,
            agents,
            lose_next_reply_response,
            ..
        } = state;
        *sequence += 1;
        let run = WireRun {
            id: format!("run-{sequence}"),
            status: "CREATING".to_owned(),
        };
        let agent = agents.get_mut(&agent_id).expect("agent");
        agent.latest_run_id = run.id.clone();
        agent.runs.push(run.clone());
        let payload = json!({ "run": run_json(agent, &run) });
        if *lose_next_reply_response {
            *lose_next_reply_response = false;
            return None;
        }
        return Some((200, payload, Vec::new()));
    }
    let run_id = if segments.len() > 5 { percent_decode(segments[5]) } else { String::new() };
    let run = match agent.runs.iter().find(|run| run.id == run_id) {
        Some(run) => run.clone(),
        None => return Some(err(404, "run_not_found")),
    };
    if method == "GET" {
        let status = {
            let agent = state.agents.get_mut(&agent_id).expect("agent");
            let run = agent
                .runs
                .iter_mut()
                .find(|item| item.id == run_id)
                .expect("run");
            if run.status == "CREATING" {
                run.status = "RUNNING".to_owned();
            }
            run.status.clone()
        };
        let agent = state.agents.get(&agent_id).expect("agent");
        let updated = WireRun { id: run_id.clone(), status };
        return Some((200, run_json(agent, &updated), Vec::new()));
    }
    if method == "POST" && segments.len() == 7 {
        if !active(&run.status) {
            return Some(err(409, "run_not_cancellable"));
        }
        if !state.cancel_pending {
            let agent = state.agents.get_mut(&agent_id).expect("agent");
            for item in agent.runs.iter_mut() {
                if item.id == run_id {
                    item.status = "CANCELLED".to_owned();
                }
            }
        }
        return Some((200, json!({ "id": run_id }), Vec::new()));
    }
    Some(err(404, "not_found"))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or_default(),
                16,
            )
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct Fake {
    base: String,
    state: Arc<Mutex<FakeState>>,
}

fn start_fake() -> Fake {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let state = Arc::new(Mutex::new(FakeState::new()));
    let shared = Arc::clone(&state);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || handle_connection(&mut stream, &shared));
        }
    });
    Fake {
        base: format!("http://127.0.0.1:{port}"),
        state,
    }
}

impl Fake {
    fn provider(&self) -> CursorCloudAgentProvider {
        CursorCloudAgentProvider::with_base(KEY, Some(&self.base)).expect("provider")
    }

    fn with<T>(&self, edit: impl FnOnce(&mut FakeState) -> T) -> T {
        edit(&mut self.state.lock().expect("fake lock"))
    }

    fn requests(&self) -> Vec<(String, String, Option<Value>)> {
        self.state.lock().expect("fake lock").requests.clone()
    }
}

fn handle_connection(stream: &mut std::net::TcpStream, state: &Arc<Mutex<FakeState>>) {
    let mut buffer: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => {
                buffer.extend_from_slice(&chunk[..read]);
                if let Some(at) = find(&buffer, b"\r\n\r\n") {
                    break at + 4;
                }
                if buffer.len() > 1_000_000 {
                    return;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut content_length = 0usize;
    let mut auth_ok = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("authorization") {
                auth_ok = value == format!("Bearer {KEY}");
            }
        }
    }
    let mut body_bytes = buffer[header_end..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => body_bytes.extend_from_slice(&chunk[..read]),
        }
    }
    let body: Value =
        serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
    let hang = state.lock().expect("fake lock").mode == Mode::HangBody;
    if hang {
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\npartial",
        );
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(10));
        return;
    }
    let outcome = {
        let mut guard = state.lock().expect("fake lock");
        let expected = guard.api_key.clone();
        let ok = auth_ok && expected == KEY;
        route(&mut guard, &method, &path, &body, ok)
    };
    let Some((status, payload, headers)) = outcome else {
        return;
    };
    let text = payload.to_string();
    let mut response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
        text.len()
    );
    for (name, value) in &headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    response.push_str(&text);
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

fn cx() -> CloudCallContext {
    CloudCallContext::new("test", "test-space", "test-user", "test-bot")
}

fn launch(key: &str, prompt: &str) -> LaunchRequest {
    LaunchRequest {
        idempotency_key: key.to_owned(),
        prompt: prompt.to_owned(),
        repository: None,
        images: Vec::new(),
        open_pr: None,
    }
}

#[tokio::test]
async fn duplicate_create_unreadable_is_unclear_not_rejected() {
    let fake = start_fake();
    fake.with(|state| state.mode = Mode::ConflictUnreadable);
    let error = fake
        .provider()
        .launch(&launch("operation", "Task"), &cx())
        .await
        .expect_err("duplicate unreadable");
    assert_eq!(error, CloudAgentError::Unclear, "{error}");
}

#[tokio::test]
async fn create_sends_documented_shape_with_stable_id() {
    let fake = start_fake();
    let mut request = launch("operation", "Task");
    request.repository = Some("https://github.com/example/demo".to_owned());
    request.open_pr = Some(false);
    request.images = vec![rakazo_adapters::cloud_agents::CloudAgentImage::Data {
        mime_type: "image/png".to_owned(),
        data: "ZmFrZQ==".to_owned(),
    }];
    let result = fake.provider().launch(&request, &cx()).await.expect("launch");
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    let (method, path, body) = &requests[0];
    assert_eq!((method.as_str(), path.as_str()), ("POST", "/v1/agents"));
    assert_eq!(
        body.clone().expect("body"),
        json!({
            "agentId": result.id,
            "prompt": { "text": "Task", "images": [{ "data": "ZmFrZQ==", "mimeType": "image/png" }] },
            "repos": [{ "url": "https://github.com/example/demo" }],
            "autoCreatePR": false,
        })
    );
    let id = &result.id;
    assert!(id.starts_with("bc-"), "{id}");
    let hex: Vec<&str> = id[3..].split('-').collect();
    assert_eq!(hex.iter().map(|part| part.len()).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
    assert!(hex[2].starts_with('4'), "{id}");
}

#[tokio::test]
async fn error_bodies_never_reach_the_caller() {
    for status in [400u16, 401, 403, 404, 422, 429, 500, 503] {
        let fake = start_fake();
        fake.with(|state| state.mode = Mode::FixedStatus(status));
        let error = fake
            .provider()
            .get("test-agent", None, &cx())
            .await
            .expect_err("status");
        let text = error.to_string();
        assert!(!text.contains("fake"), "{status}: {text}");
        assert!(!text.contains("secret"), "{status}: {text}");
    }
}

#[tokio::test]
async fn malformed_and_oversized_bodies_are_refused() {
    for body in ["{\"bad\":true}", "not json at all", &" ".repeat(1_000_001)] {
        let fake = start_fake();
        fake.with(|state| state.mode = Mode::FixedBody((*body).to_owned()));
        let error = fake
            .provider()
            .get("test-agent", None, &cx())
            .await
            .expect_err("body");
        assert_eq!(error, CloudAgentError::Unclear);
    }
}

#[tokio::test]
async fn hanging_bodies_are_bounded_by_timeout() {
    let fake = start_fake();
    fake.with(|state| state.mode = Mode::HangBody);
    let provider = CursorCloudAgentProvider::with_options(
        KEY,
        Some(&fake.base),
        Duration::from_millis(50),
    )
    .expect("provider");
    let error = provider.get("test-agent", None, &cx()).await.expect_err("hang");
    assert_eq!(error, CloudAgentError::Unclear);
}

#[tokio::test]
async fn redirects_are_refused() {
    let fake = start_fake();
    fake.with(|state| state.mode = Mode::FixedStatus(302));
    let error = fake.provider().get("test-agent", None, &cx()).await.expect_err("redirect");
    assert_eq!(error, CloudAgentError::Unclear);
}

#[tokio::test]
async fn reply_is_get_then_post_and_reads_newest_run() {
    let fake = start_fake();
    let provider = fake.provider();
    let agent = provider.launch(&launch("follow-up", "Task"), &cx()).await.expect("launch");
    fake.with(|state| complete(state, &agent.id.clone(), false));
    let requests_before = fake.requests().len();
    let followup = provider
        .reply(&agent.id, &ReplyRequest { prompt: "Tests".to_owned(), images: Vec::new() }, &cx())
        .await
        .expect("reply");
    let methods: Vec<String> = fake.requests()[requests_before..]
        .iter()
        .map(|(method, _, _)| method.clone())
        .collect();
    assert_eq!(methods, vec!["GET".to_owned(), "POST".to_owned()]);
    // Stale agent metadata must not win over the run list.
    fake.with(|state| {
        state.stale_latest_run_id = agent.latest_run_id.clone();
    });
    let read = provider.get(&agent.id, None, &cx()).await.expect("get");
    assert_eq!(read.latest_run_id, followup.latest_run_id);
}

#[tokio::test]
async fn failed_presend_read_reports_never_sent() {
    let fake = start_fake();
    let provider = fake.provider();
    let agent = provider.launch(&launch("unsent", "Task"), &cx()).await.expect("launch");
    fake.with(|state| {
        complete(state, &agent.id.clone(), false);
        state.fail_next_request = Some(503);
    });
    let error = provider
        .reply(&agent.id, &ReplyRequest { prompt: "Tests".to_owned(), images: Vec::new() }, &cx())
        .await
        .expect_err("reply");
    assert_eq!(
        error,
        CloudAgentError::retry_later(RetryReason::Unavailable, None)
    );
    let posts = fake
        .requests()
        .iter()
        .filter(|(method, _, _)| method == "POST")
        .count();
    assert_eq!(posts, 1, "only the launch POST was sent");
}

#[tokio::test]
async fn busy_followup_is_unclear_not_rejected() {
    let fake = start_fake();
    let provider = fake.provider();
    let agent = provider.launch(&launch("busy", "Task"), &cx()).await.expect("launch");
    let error = provider
        .reply(&agent.id, &ReplyRequest { prompt: "Tests".to_owned(), images: Vec::new() }, &cx())
        .await
        .expect_err("busy");
    assert_ne!(error, CloudAgentError::rejected(RejectReason::Invalid));
    assert_eq!(error, CloudAgentError::Unclear);
}

#[tokio::test]
async fn run_statuses_map_like_ts() {
    for (wire, expected) in [
        ("CREATING", CloudAgentStatus::Running),
        ("RUNNING", CloudAgentStatus::Running),
        ("FINISHED", CloudAgentStatus::Finished),
        ("ERROR", CloudAgentStatus::Failed),
        ("CANCELLED", CloudAgentStatus::Cancelled),
        ("EXPIRED", CloudAgentStatus::Expired),
        ("SOME_FUTURE_STATUS", CloudAgentStatus::Running),
    ] {
        let fake = start_fake();
        let provider = fake.provider();
        let agent = provider
            .launch(&launch(wire, "Task"), &cx())
            .await
            .expect("launch");
        fake.with(|state| {
            let target = state.agents.get_mut(&agent.id).expect("agent");
            let latest = target.latest_run_id.clone();
            for run in target.runs.iter_mut() {
                if run.id == latest {
                    run.status = wire.to_owned();
                }
            }
        });
        let read = provider.get(&agent.id, None, &cx()).await.expect("get");
        assert_eq!(read.status, expected, "{wire}");
    }
}

#[tokio::test]
async fn archived_is_expired_and_refuses_followup() {
    let fake = start_fake();
    let provider = fake.provider();
    let agent = provider.launch(&launch("archived", "Task"), &cx()).await.expect("launch");
    fake.with(|state| {
        state.agents.get_mut(&agent.id).expect("agent").archived = true;
    });
    let read = provider.get(&agent.id, None, &cx()).await.expect("get");
    assert_eq!(read.status, CloudAgentStatus::Expired);
    fake.with(|state| {
        let target = state.agents.get_mut(&agent.id).expect("agent");
        let latest = target.latest_run_id.clone();
        for run in target.runs.iter_mut() {
            if run.id == latest {
                run.status = "FINISHED".to_owned();
            }
        }
    });
    let read = provider.get(&agent.id, None, &cx()).await.expect("get");
    assert_eq!(read.status, CloudAgentStatus::Finished);
    let error = provider
        .reply(&agent.id, &ReplyRequest { prompt: "More".to_owned(), images: Vec::new() }, &cx())
        .await
        .expect_err("reply");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Expired));
    assert_eq!(fake.requests().last().expect("request").0, "GET");
}

#[tokio::test]
async fn statuses_classify_like_ts() {
    for (status, expected) in [
        (400u16, CloudAgentError::rejected(RejectReason::Invalid)),
        (409, CloudAgentError::rejected(RejectReason::Invalid)),
        (422, CloudAgentError::rejected(RejectReason::Invalid)),
        (404, CloudAgentError::rejected(RejectReason::NotFound)),
        (401, CloudAgentError::retry_later(RetryReason::Credential, None)),
        (403, CloudAgentError::retry_later(RetryReason::Credential, None)),
        (
            429,
            CloudAgentError::retry_later(RetryReason::RateLimited, Some(Duration::from_secs(30))),
        ),
    ] {
        let fake = start_fake();
        let provider = fake.provider();
        let agent = provider.launch(&launch("classify", "Task"), &cx()).await.expect("launch");
        fake.with(|state| state.fail_next_request = Some(status));
        let error = provider.get(&agent.id, None, &cx()).await.expect_err("get");
        assert_eq!(error, expected, "{status}");
    }
}

#[tokio::test]
async fn removed_run_revoked_key_and_removed_agent_classify() {
    let fake = start_fake();
    let provider = fake.provider();
    let agent = provider.launch(&launch("gone", "Task"), &cx()).await.expect("launch");
    let error = provider
        .get(&agent.id, Some("missing-run"), &cx())
        .await
        .expect_err("missing run");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::NotFound));
    fake.with(|state| state.api_key = "rotated-key".to_owned());
    let error = provider.get(&agent.id, None, &cx()).await.expect_err("revoked");
    assert_eq!(error, CloudAgentError::retry_later(RetryReason::Credential, None));
    fake.with(|state| {
        state.api_key = KEY.to_owned();
        state.agents.remove(&agent.id);
    });
    let error = provider.cancel(&agent.id, None, &cx()).await.expect_err("cancel");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::NotFound));
}

#[tokio::test]
async fn cancel_observes_a_run_that_ended_first() {
    let fake = start_fake();
    fake.with(|state| state.mode = Mode::CompleteOnCancel);
    let provider = fake.provider();
    let agent = provider.launch(&launch("race", "Task"), &cx()).await.expect("launch");
    let cancelled = provider.cancel(&agent.id, None, &cx()).await.expect("cancel");
    assert_eq!(cancelled.status, CloudAgentStatus::Finished);
}

#[tokio::test]
async fn conformance_cursor_row_over_emulator() {
    let provider = EmulatorCloudAgentProvider::default()
        .with_auto_finish_after_gets(None);
    let mut request = launch("create-1", "Add a README");
    request.repository = Some("https://github.com/example/demo".to_owned());
    request.open_pr = Some(true);
    let first = provider.launch(&request, &cx()).await.expect("launch");
    assert_eq!(first.status, CloudAgentStatus::Running);
    let replay = provider.launch(&request, &cx()).await.expect("replay");
    assert_eq!(replay.id, first.id);
    assert_eq!(provider.agent_count(), 1);
    provider.complete(&first.id, false, None);
    let done = provider.get(&first.id, None, &cx()).await.expect("get");
    assert_eq!(done.status, CloudAgentStatus::Finished);
    assert_eq!(done.branch.as_deref(), Some("emulator/task"));
    assert!(done.pr_url.as_deref().is_some_and(|url| url.contains("/pull/")));
    let followup = provider
        .reply(
            &first.id,
            &ReplyRequest { prompt: "Also add tests".to_owned(), images: Vec::new() },
            &cx(),
        )
        .await
        .expect("reply");
    assert_ne!(followup.latest_run_id, first.latest_run_id);
    let old = provider
        .get(&first.id, first.latest_run_id.as_deref(), &cx())
        .await
        .expect("old run");
    assert_eq!(old.status, CloudAgentStatus::Finished);
    let new = provider
        .get(&first.id, followup.latest_run_id.as_deref(), &cx())
        .await
        .expect("new run");
    assert_eq!(new.status, CloudAgentStatus::Running);
    let _ = provider.cancel(&first.id, None, &cx()).await.expect("cancel");
    let cancelled = provider.cancel(&first.id, None, &cx()).await.expect("cancel again");
    assert_eq!(cancelled.status, CloudAgentStatus::Cancelled);
}

#[tokio::test]
async fn conformance_busy_abort_and_no_pr() {
    let provider =
        EmulatorCloudAgentProvider::default().with_auto_finish_after_gets(None);
    let first = provider.launch(&launch("busy", "Task"), &cx()).await.expect("launch");
    let error = provider
        .reply(&first.id, &ReplyRequest { prompt: "Busy".to_owned(), images: Vec::new() }, &cx())
        .await
        .expect_err("busy");
    assert_eq!(error, CloudAgentError::Unclear);
    provider.complete(&first.id, true, None);
    let failed = provider
        .get(&first.id, first.latest_run_id.as_deref(), &cx())
        .await
        .expect("get");
    assert_eq!(failed.status, CloudAgentStatus::Failed);

    let aborted = rakazo_adapters::types::AbortSignal::new();
    aborted.abort();
    let error = provider
        .launch(&launch("aborted", "Task"), &cx().with_signal(aborted))
        .await
        .expect_err("aborted");
    assert_eq!(error, CloudAgentError::Unclear);

    let mut no_pr = launch("no-pr", "Task");
    no_pr.open_pr = Some(false);
    no_pr.repository = Some("https://github.com/example/demo".to_owned());
    let launched = provider.launch(&no_pr, &cx()).await.expect("launch");
    provider.complete(&launched.id, false, None);
    let done = provider.get(&launched.id, None, &cx()).await.expect("get");
    assert_eq!(done.pr_url, None);
}
