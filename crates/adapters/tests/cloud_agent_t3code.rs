//! The T3 Code provider against a loopback wire
//! fake of T3 Code's orchestrator MCP endpoint
//! (TOOL-26 T24-24..T24-28). Ported from TS
//! `t3code-cloud-agent.test.ts` over the TS
//! emulator's wire behaviors.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use rakazo_adapters::cloud_agents::mcp_transport::{McpCallError, McpTransport};
use rakazo_adapters::cloud_agents::t3code::T3CodeCloudAgentProvider;
use rakazo_adapters::cloud_agents::{
    CloudAgentError, CloudAgentProvider, CloudAgentStatus, CloudCallContext, LaunchRequest,
    RejectReason, ReplyRequest, RetryReason,
};
use rakazo_adapters::types::AbortSignal;

const TOKEN: &str = "fake-t3-token";

fn secretish() -> String {
    format!("{}-{}", "invalid_mcp_credential", "fake-secret")
}

#[derive(Clone, Debug)]
struct Run {
    run_id: String,
    status: String,
    requested_at: String,
    completed_at: Option<String>,
    held: bool,
    interrupt_requested: bool,
}

#[derive(Clone, Debug)]
struct Thread {
    thread_id: String,
    project_id: String,
    title: String,
    message: String,
    runs: Vec<Run>,
    branch: Option<String>,
    pr_url: Option<String>,
    worktree: bool,
    worktree_path: Option<String>,
}

#[derive(Clone, Debug)]
enum Fail {
    Status(u16),
    Failure(String, Option<String>),
    Internal,
    InvalidParams,
}

#[derive(Debug)]
struct FakeState {
    token: String,
    threads: HashMap<String, Thread>,
    launches: HashMap<String, String>,
    calls: Vec<(String, Value)>,
    runs: usize,
    sessions: usize,
    projects: Vec<Value>,
    no_default_model: bool,
    fail_next: Option<(Option<String>, Fail)>,
}

impl FakeState {
    fn new() -> Self {
        Self {
            token: TOKEN.to_owned(),
            threads: HashMap::new(),
            launches: HashMap::new(),
            calls: Vec::new(),
            runs: 0,
            sessions: 0,
            projects: vec![
                json!({ "id": "project-other", "title": "other", "workspaceRoot": "/srv/other", "repositoryIdentity": null }),
                json!({
                    "id": "project-demo", "title": "demo", "workspaceRoot": "/srv/demo",
                    "repositoryIdentity": {
                        "canonicalKey": "github.com/example/demo",
                        "webUrl": "https://github.com/example/demo",
                    },
                }),
            ],
            no_default_model: false,
            fail_next: None,
        }
    }

    fn new_run(&mut self, status: &str) -> Run {
        self.runs += 1;
        Run {
            run_id: format!("run-{}", self.runs),
            status: status.to_owned(),
            requested_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            held: false,
            interrupt_requested: false,
        }
    }
}

fn active(status: &str) -> bool {
    matches!(status, "preparing" | "starting" | "running")
}

fn terminal(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "cancelled" | "interrupted" | "rolled_back")
}

fn end(run: &mut Run, status: &str) {
    run.status = status.to_owned();
    run.completed_at = Some(chrono::Utc::now().to_rfc3339());
}

fn start_next(thread: &mut Thread) {
    if thread.runs.iter().any(|run| active(&run.status)) {
        return;
    }
    if let Some(next) = thread
        .runs
        .iter_mut()
        .find(|run| run.status == "queued" && !run.held)
    {
        next.status = "running".to_owned();
    }
}

fn link(thread_id: &str) -> String {
    format!("https://app.example.test/threads/env-1/{thread_id}")
}

enum Outcome {
    Result(Value),
    Failure(String, Option<String>),
    InvalidParams,
}

fn handle(state: &mut FakeState, tool: &str, args: &Value) -> Outcome {
    let known = [
        "t3_project_list",
        "t3_thread_launch",
        "t3_thread_read",
        "t3_thread_send",
        "t3_thread_interrupt",
        "t3_queue",
        "orchestrator_capabilities",
    ];
    if !known.contains(&tool) {
        return Outcome::InvalidParams;
    }
    match tool {
        "t3_project_list" => {
            let cursor = args.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(20) as usize;
            let slice: Vec<Value> =
                state.projects.iter().skip(cursor).take(limit).cloned().collect();
            let next = if cursor + limit < state.projects.len() {
                json!(cursor + limit)
            } else {
                Value::Null
            };
            Outcome::Result(json!({ "projects": slice, "nextCursor": next }))
        }
        "orchestrator_capabilities" => Outcome::Result(json!({
            "inheritedProviderInstanceId": null,
            "inheritedModel": null,
            "providers": [
                { "providerInstanceId": "off", "models": [{ "id": "model-off" }], "constraints": ["Provider instance is disabled."] },
                { "providerInstanceId": "idle", "models": [], "constraints": [] },
                { "providerInstanceId": "agent-b", "models": [{ "id": "model-a" }, { "id": "model-b" }], "constraints": [] },
            ],
        })),
        "t3_thread_launch" => launch(state, args),
        _ => thread_tool(state, tool, args),
    }
}

fn launch(state: &mut FakeState, args: &Value) -> Outcome {
    let title = args.get("title").and_then(Value::as_str).unwrap_or_default().trim();
    if title.is_empty() || title.len() > 512 {
        return Outcome::InvalidParams;
    }
    let scratch = args.get("scratch").and_then(Value::as_bool) == Some(true);
    if scratch && (args.get("projectId").is_some() || args.get("workspaceStrategy").is_some()) {
        return Outcome::Failure("invalid_request".to_owned(), None);
    }
    if state.no_default_model && args.get("modelSelection").is_none() {
        return Outcome::Failure(
            "invalid_request".to_owned(),
            Some(
                "Pass modelSelection: the project has no default model. \
                 orchestrator_capabilities lists providers and models."
                    .to_owned(),
            ),
        );
    }
    let project_id = if scratch {
        "project-scratch"
    } else {
        args.get("projectId").and_then(Value::as_str).unwrap_or_default()
    };
    if !scratch && !state.projects.iter().any(|project| project.get("id").and_then(Value::as_str) == Some(project_id)) {
        return Outcome::Failure("orchestration_error".to_owned(), None);
    }
    let key = args
        .get("clientRequestId")
        .and_then(Value::as_str)
        .map(|request_id| format!("{}\0{request_id}", state.token));
    let existing = key.as_ref().and_then(|key| state.launches.get(key)).cloned();
    let thread_id = match existing {
        Some(id) => id,
        None => {
            let thread_id = format!("thread-{}", state.threads.len() + 1);
            if let Some(key) = &key {
                state.launches.insert(key.clone(), thread_id.clone());
            }
            let run = state.new_run("preparing");
            let worktree = args
                .pointer("/workspaceStrategy/type")
                .and_then(Value::as_str)
                == Some("worktree");
            state.threads.insert(
                thread_id.clone(),
                Thread {
                    thread_id: thread_id.clone(),
                    project_id: project_id.to_owned(),
                    title: title.to_owned(),
                    message: args.get("message").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    runs: vec![run],
                    branch: None,
                    pr_url: None,
                    worktree,
                    worktree_path: None,
                },
            );
            thread_id
        }
    };
    let thread = state.threads.get(&thread_id).expect("thread");
    let run = &thread.runs[0];
    Outcome::Result(json!({
        "threadId": thread_id,
        "link": link(&thread_id),
        "projectId": thread.project_id,
        "modelSelection": args.get("modelSelection").cloned().unwrap_or_else(|| json!({ "instanceId": "default", "model": "model" })),
        "runId": run.run_id,
        "status": run.status,
    }))
}

fn thread_tool(state: &mut FakeState, tool: &str, args: &Value) -> Outcome {
    let thread_id = args.get("threadId").and_then(Value::as_str).unwrap_or_default().to_owned();
    if !state.threads.contains_key(&thread_id) {
        return Outcome::Failure("thread_not_found".to_owned(), None);
    }
    match tool {
        "t3_thread_read" => {
            let run_limit = args.get("runLimit").and_then(Value::as_u64).unwrap_or(10) as usize;
            let thread = state.threads.get(&thread_id).expect("thread");
            let active_run = thread.runs.iter().rev().find(|run| active(&run.status));
            let latest = thread.runs.last();
            let result = json!({
                "thread": {
                    "threadId": thread.thread_id,
                    "projectId": thread.project_id,
                    "title": thread.title,
                    "link": link(&thread.thread_id),
                    "status": active_run.or(latest).map(|run| run.status.clone()).unwrap_or_else(|| "idle".to_owned()),
                    "latestRunId": latest.map(|run| run.run_id.clone()),
                    "activeRunId": active_run.map(|run| run.run_id.clone()),
                    "pendingRequestCount": 0,
                    "linkedPullRequest": thread.pr_url.as_ref().map(|url| json!({
                        "projectId": thread.project_id, "repository": "example/demo", "number": 1, "url": url,
                    })),
                    "branch": thread.branch,
                    "worktreePath": thread.worktree_path,
                    "settled": false,
                },
                "recentRuns": thread.runs.iter().rev().take(run_limit).map(|run| json!({
                    "runId": run.run_id, "ordinal": 0, "status": run.status,
                    "requestedAt": run.requested_at, "completedAt": run.completed_at,
                    "model": "model",
                })).collect::<Vec<_>>(),
                "items": [],
                "nextPosition": null,
                "hasMore": false,
            });
            // An interrupt lands after this read.
            {
                let thread = state.threads.get_mut(&thread_id).expect("thread");
                for run in thread.runs.iter_mut() {
                    if run.interrupt_requested && !terminal(&run.status) {
                        end(run, "interrupted");
                    }
                }
                start_next(thread);
            }
            Outcome::Result(result)
        }
        "t3_thread_send" => {
            let thread = state.threads.get(&thread_id).expect("thread");
            let has_active = thread.runs.iter().any(|run| active(&run.status));
            let latest = thread.runs.last();
            let worktree_missing = !has_active
                && thread.worktree
                && thread.worktree_path.is_none()
                && latest.is_some_and(|run| matches!(run.status.as_str(), "failed" | "interrupted"));
            let status = if has_active || worktree_missing { "queued" } else { "starting" };
            let mut run = state.new_run(status);
            run.held = worktree_missing;
            let run_id = run.run_id.clone();
            let thread = state.threads.get_mut(&thread_id).expect("thread");
            thread.runs.push(run);
            Outcome::Result(json!({
                "threadId": thread_id,
                "messageId": format!("message-{run_id}"),
                "runId": run_id,
                "status": status,
                "delivery": if has_active { "queued" } else { "started" },
            }))
        }
        "t3_thread_interrupt" => {
            let target_id = args.get("runId").and_then(Value::as_str).map(str::to_owned);
            let thread = state.threads.get_mut(&thread_id).expect("thread");
            let active_index = thread.runs.iter().rposition(|run| active(&run.status));
            let target_index = target_id
                .as_ref()
                .and_then(|want| thread.runs.iter().position(|run| &run.run_id == want));
            if target_id.is_some() && target_index.is_none() {
                return Outcome::Failure("run_not_found".to_owned(), None);
            }
            if let Some(index) = target_index
                && terminal(&thread.runs[index].status)
            {
                let run = &thread.runs[index];
                return Outcome::Result(json!({
                    "threadId": thread_id, "runId": run.run_id, "status": run.status,
                }));
            }
            let Some(active_index) = active_index else {
                return match target_index {
                    Some(index) => {
                        let run = &thread.runs[index];
                        Outcome::Result(json!({
                            "threadId": thread_id, "runId": run.run_id, "status": run.status,
                        }))
                    }
                    None => Outcome::Result(json!({
                        "threadId": thread_id, "runId": null, "status": "no_active_run",
                    })),
                };
            };
            if target_index.is_some_and(|index| index != active_index) {
                return Outcome::Failure("thread_not_interruptible".to_owned(), None);
            }
            let run = &mut thread.runs[active_index];
            run.interrupt_requested = true;
            let run_id = run.run_id.clone();
            Outcome::Result(json!({
                "threadId": thread_id, "runId": run_id, "status": "interrupt_requested",
            }))
        }
        "t3_queue" => {
            if args.get("action").and_then(Value::as_str) != Some("cancel") {
                return Outcome::InvalidParams;
            }
            let queued_id = args.get("queuedRunId").and_then(Value::as_str).unwrap_or_default();
            let thread = state.threads.get_mut(&thread_id).expect("thread");
            let Some(run) = thread.runs.iter_mut().find(|run| run.run_id == queued_id) else {
                return Outcome::Failure("orchestration_error".to_owned(), None);
            };
            if run.status != "queued" {
                return Outcome::Failure("orchestration_error".to_owned(), None);
            }
            end(run, "cancelled");
            Outcome::Result(json!({ "sequence": 1 }))
        }
        _ => Outcome::InvalidParams,
    }
}

fn advertised_tools() -> Vec<Value> {
    let object = |properties: Value| json!({ "type": "object", "properties": properties });
    let string = json!({ "type": "string" });
    vec![
        json!({ "name": "t3_project_list", "inputSchema": object(json!({
            "environmentId": string,
            "cursor": { "type": "integer", "minimum": 0 },
            "limit": { "type": "integer", "minimum": 1, "maximum": 100 },
        })) }),
        json!({ "name": "t3_thread_launch", "inputSchema": json!({
            "type": "object",
            "properties": {
                "title": string, "message": string, "clientRequestId": string,
                "scratch": { "type": "boolean" }, "projectId": string,
                "workspaceStrategy": { "type": "object", "properties": {
                    "type": string, "baseRef": string,
                } },
                "modelSelection": { "type": "object", "properties": {
                    "instanceId": string, "model": string,
                } },
            },
            "required": ["title"],
        }) }),
        json!({ "name": "t3_thread_read", "inputSchema": json!({
            "type": "object",
            "properties": {
                "environmentId": string, "threadId": string,
                "limit": { "type": "integer", "minimum": 1 },
                "runLimit": { "type": "integer", "minimum": 1 },
            },
            "required": ["threadId"],
        }) }),
        json!({ "name": "t3_thread_send", "inputSchema": json!({
            "type": "object",
            "properties": {
                "environmentId": string, "threadId": string, "message": string,
                "mode": { "type": "string", "enum": ["auto", "queue", "steer", "restart"] },
            },
            "required": ["threadId", "message"],
        }) }),
        json!({ "name": "t3_thread_interrupt", "inputSchema": json!({
            "type": "object",
            "properties": {
                "environmentId": string, "threadId": string, "runId": string,
            },
            "required": ["threadId"],
        }) }),
        json!({ "name": "t3_queue", "inputSchema": json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list", "read", "edit", "cancel", "reorder", "promote_to_steer"] },
                "environmentId": string, "threadId": string, "queuedRunId": string,
            },
            "required": ["action"],
        }) }),
        json!({ "name": "orchestrator_capabilities", "inputSchema": object(json!({
            "environmentId": string, "search": string,
        })) }),
    ]
}

struct Fake {
    base: String,
    state: Arc<Mutex<FakeState>>,
}

impl Fake {
    fn with<T>(&self, edit: impl FnOnce(&mut FakeState) -> T) -> T {
        edit(&mut self.state.lock().expect("fake lock"))
    }

    fn calls(&self) -> Vec<(String, Value)> {
        self.state.lock().expect("fake lock").calls.clone()
    }

    fn complete(&self, thread_id: &str, status: &str) {
        self.with(|state| {
            let thread = state.threads.get_mut(thread_id).expect("thread");
            for run in thread.runs.iter_mut() {
                if active(&run.status) {
                    end(run, status);
                }
            }
            if status != "completed" {
                for run in thread.runs.iter_mut() {
                    if run.status == "queued" {
                        run.held = true;
                    }
                }
                return;
            }
            start_next(thread);
            if thread.worktree {
                thread.worktree_path = Some("/srv/worktrees/task".to_owned());
            }
            thread.branch = Some("emulator/task".to_owned());
            if thread.message.to_lowercase().contains("pull request") {
                thread.pr_url = Some("https://github.com/example/demo/pull/1".to_owned());
            }
        });
    }

    fn provider(&self, token: Option<&str>) -> T3CodeCloudAgentProvider {
        T3CodeCloudAgentProvider::new(
            &self.base,
            token.map(str::to_owned),
            Arc::new(LoopbackTransport { base: self.base.clone() }),
        )
    }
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
        base: format!("http://127.0.0.1:{port}/mcp"),
        state,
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
    let mut content_length = 0usize;
    let mut authorization = String::new();
    let mut session_id = String::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            let value = value.trim();
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.parse().unwrap_or(0);
            } else if name.eq_ignore_ascii_case("authorization") {
                authorization = value.to_owned();
            } else if name.eq_ignore_ascii_case("mcp-session-id") {
                session_id = value.to_owned();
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
    let respond = |stream: &mut std::net::TcpStream, status: u16, text: &str, extra: &[(&str, String)]| {
        let mut out = format!(
            "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n",
            text.len()
        );
        for (name, value) in extra {
            out.push_str(&format!("{name}: {value}\r\n"));
        }
        out.push_str("\r\n");
        out.push_str(text);
        let _ = stream.write_all(out.as_bytes());
        let _ = stream.flush();
    };
    let message: Value = serde_json::from_slice(&body_bytes).unwrap_or(Value::Null);
    let rpc_method = message.get("method").and_then(Value::as_str).unwrap_or_default().to_owned();
    let rpc_id = message.get("id").cloned().unwrap_or(Value::Null);
    {
        let mut guard = state.lock().expect("fake lock");
        if authorization != format!("Bearer {}", guard.token) {
            respond(stream, 401, &secretish(), &[]);
            return;
        }
        if method == "DELETE" {
            respond(stream, 202, "", &[]);
            return;
        }
        if method != "POST" {
            respond(stream, 405, "", &[]);
            return;
        }
        if rpc_method == "initialize" {
            guard.sessions += 1;
            let body = json!({
                "jsonrpc": "2.0", "id": rpc_id,
                "result": {
                    "protocolVersion": message.pointer("/params/protocolVersion"),
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "T3 Code", "version": "1" },
                },
            })
            .to_string();
            respond(
                stream,
                200,
                &body,
                &[("mcp-session-id", format!("session-{}", guard.sessions))],
            );
            return;
        }
        if session_id.is_empty() {
            respond(stream, 400, "", &[]);
            return;
        }
        if message.get("id").is_none() {
            respond(stream, 202, "", &[]);
            return;
        }
        if rpc_method == "tools/list" {
            let body = json!({ "jsonrpc": "2.0", "id": rpc_id, "result": { "tools": advertised_tools() } }).to_string();
            respond(stream, 200, &body, &[]);
            return;
        }
        if rpc_method != "tools/call" {
            let body = json!({ "jsonrpc": "2.0", "id": rpc_id, "error": { "code": -32601, "message": "no" } }).to_string();
            respond(stream, 200, &body, &[]);
            return;
        }
        let tool = message.pointer("/params/name").and_then(Value::as_str).unwrap_or_default().to_owned();
        let args = message.pointer("/params/arguments").cloned().unwrap_or(json!({}));
        guard.calls.push((tool.clone(), args.clone()));
        let fail = guard
            .fail_next
            .as_ref()
            .filter(|(only, _)| only.as_deref().is_none_or(|name| name == tool))
            .map(|(_, fail)| fail.clone());
        if fail.is_some() {
            guard.fail_next = None;
        }
        match fail {
            Some(Fail::Status(status)) => {
                respond(stream, status, &secretish(), &[]);
                return;
            }
            Some(Fail::Internal) => {
                let body = json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "result": {
                        "isError": true,
                        "content": [{ "type": "text", "text": "Tool execution failed due to an internal server error." }],
                    },
                })
                .to_string();
                respond(stream, 200, &body, &[]);
                return;
            }
            Some(Fail::InvalidParams) => {
                let body = json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "error": { "code": -32602, "message": format!("Tool '{tool}' not found {}", secretish()) },
                })
                .to_string();
                respond(stream, 200, &body, &[]);
                return;
            }
            Some(Fail::Failure(code, text)) => {
                let body = failure_envelope(&rpc_id, &code, text.as_deref());
                respond(stream, 200, &body, &[]);
                return;
            }
            None => {}
        }
        match handle(&mut guard, &tool, &args) {
            Outcome::Result(result) => {
                let body = json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "result": {
                        "content": [{ "type": "text", "text": result.to_string() }],
                        "structuredContent": result,
                    },
                })
                .to_string();
                respond(stream, 200, &body, &[]);
            }
            Outcome::Failure(code, text) => {
                let body = failure_envelope(&rpc_id, &code, text.as_deref());
                respond(stream, 200, &body, &[]);
            }
            Outcome::InvalidParams => {
                let body = json!({
                    "jsonrpc": "2.0", "id": rpc_id,
                    "error": { "code": -32602, "message": format!("Tool '{tool}' not found {}", secretish()) },
                })
                .to_string();
                respond(stream, 200, &body, &[]);
            }
        }
    }
}

fn failure_envelope(id: &Value, code: &str, message: Option<&str>) -> String {
    json!({
        "jsonrpc": "2.0", "id": id,
        "result": {
            "isError": true,
            "content": [{
                "type": "text",
                "text": json!({
                    "_tag": "OrchestratorMcpFailure",
                    "code": code,
                    "message": message.map(str::to_owned).unwrap_or_else(secretish),
                }).to_string(),
            }],
        },
    })
    .to_string()
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|window| window == needle)
}

/// The test transport: the same initialize-first
/// sequence as the safe client, over plain loopback.
struct LoopbackTransport {
    base: String,
}

impl LoopbackTransport {
    async fn rpc(
        &self,
        client: &reqwest::Client,
        token: Option<&str>,
        payload: &Value,
        session_id: Option<&str>,
    ) -> Result<(Value, Option<String>), McpCallError> {
        let mut request = client
            .post(&self.base)
            .header("Accept", "application/json, text/event-stream")
            .header("Content-Type", "application/json")
            .json(payload);
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        if let Some(session_id) = session_id {
            request = request
                .header("Mcp-Session-Id", session_id)
                .header("MCP-Protocol-Version", "2025-03-26");
        }
        let response = request.send().await.map_err(|_| McpCallError::Transport)?;
        let status = response.status().as_u16();
        let session = response
            .headers()
            .get("mcp-session-id")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if !(200..300).contains(&status) {
            let retry_after = (status == 429).then_some(Duration::from_secs(30));
            return Err(McpCallError::Http { code: status, retry_after });
        }
        let text = response.text().await.map_err(|_| McpCallError::Transport)?;
        if text.is_empty() {
            return Ok((Value::Null, session));
        }
        let value: Value = serde_json::from_str(&text).map_err(|_| McpCallError::Transport)?;
        Ok((value, session))
    }

    async fn operate(
        &self,
        token: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, McpCallError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| McpCallError::Transport)?;
        let (initialized, session) = self
            .rpc(
                &client,
                token,
                &json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26", "capabilities": {},
                        "clientInfo": { "name": "rakazo", "version": "0.1.0" },
                    },
                }),
                None,
            )
            .await?;
        if let Some(error) = initialized.get("error") {
            return Err(McpCallError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            });
        }
        self.rpc(
            &client,
            token,
            &json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            session.as_deref(),
        )
        .await?;
        let (value, _) = self
            .rpc(
                &client,
                token,
                &json!({ "jsonrpc": "2.0", "id": 2, "method": method, "params": params }),
                session.as_deref(),
            )
            .await?;
        if let Some(error) = value.get("error") {
            return Err(McpCallError::Rpc {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
            });
        }
        value.get("result").cloned().ok_or(McpCallError::Transport)
    }
}

#[async_trait]
impl McpTransport for LoopbackTransport {
    async fn list_tools(
        &self,
        _endpoint: &str,
        token: Option<&str>,
        _timeout: Duration,
        _signal: &AbortSignal,
    ) -> Result<Vec<Value>, McpCallError> {
        let result = self.operate(token, "tools/list", json!({})).await?;
        result
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .ok_or(McpCallError::Transport)
    }

    async fn call_tool(
        &self,
        _endpoint: &str,
        token: Option<&str>,
        tool: &str,
        args: &Value,
        _timeout: Duration,
        _signal: &AbortSignal,
    ) -> Result<Value, McpCallError> {
        let mut result = self
            .operate(token, "tools/call", json!({ "name": tool, "arguments": args }))
            .await?;
        if let Some(object) = result.as_object_mut()
            && !object.contains_key("isError")
        {
            object.insert("isError".to_owned(), Value::Bool(false));
        }
        Ok(result)
    }
}

fn cx() -> CloudCallContext {
    CloudCallContext::new("test", "space", "user", "bot")
}

fn launch_req(prompt: &str) -> LaunchRequest {
    LaunchRequest {
        idempotency_key: "request-1".to_owned(),
        prompt: prompt.to_owned(),
        repository: None,
        images: Vec::new(),
        open_pr: None,
    }
}

#[tokio::test]
async fn launch_scratch_repository_and_unknown_project() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let launched = provider.launch(&launch_req("Add README"), &cx()).await.expect("launch");
    assert_eq!(launched.status, CloudAgentStatus::Running);
    assert!(launched.id.starts_with("thread-"), "{}", launched.id);
    assert_eq!(launched.title, "Add README");

    let mut repo = launch_req("Repo task");
    repo.idempotency_key = "request-2".to_owned();
    repo.repository = Some("https://github.com/example/demo.git".to_owned());
    let launched = provider.launch(&repo, &cx()).await.expect("repo launch");
    let all_calls = fake.calls();
    let launch_calls: Vec<&Value> = all_calls
        .iter()
        .filter(|(tool, _)| tool == "t3_thread_launch")
        .map(|(_, args)| args)
        .collect();
    assert_eq!(launch_calls[1]["projectId"], "project-demo");
    assert_eq!(launch_calls[1]["workspaceStrategy"]["type"], "worktree");
    assert!(launched.url.contains(&launched.id));

    let mut unknown = launch_req("Nowhere");
    unknown.idempotency_key = "request-3".to_owned();
    unknown.repository = Some("https://github.com/example/other".to_owned());
    let error = provider.launch(&unknown, &cx()).await.expect_err("unknown project");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Invalid));
    assert_eq!(
        fake.calls().iter().filter(|(tool, _)| tool == "t3_thread_launch").count(),
        2,
        "no launch was attempted for the unknown repository"
    );
}

#[tokio::test]
async fn launch_retries_with_first_offered_model() {
    let fake = start_fake();
    fake.with(|state| state.no_default_model = true);
    let provider = fake.provider(Some(TOKEN));
    let launched = provider.launch(&launch_req("Task"), &cx()).await.expect("launch");
    assert!(launched.id.starts_with("thread-"));
    let calls = fake.calls();
    let launches: Vec<&Value> = calls
        .iter()
        .filter(|(tool, _)| tool == "t3_thread_launch")
        .map(|(_, args)| args)
        .collect();
    assert_eq!(launches.len(), 2);
    assert_eq!(
        launches[1]["modelSelection"],
        json!({ "instanceId": "agent-b", "model": "model-a" })
    );
}

#[tokio::test]
async fn launch_open_pr_note_and_images_refused() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let mut request = launch_req("Ship it");
    request.open_pr = Some(true);
    provider.launch(&request, &cx()).await.expect("launch");
    let launch_args = &fake.calls()[0].1;
    assert!(launch_args["message"].as_str().expect("message").contains("open a pull request"));

    let mut with_image = launch_req("Look");
    with_image.images = vec![rakazo_adapters::cloud_agents::CloudAgentImage::Url {
        url: "https://example.com/i.png".to_owned(),
    }];
    let error = provider.launch(&with_image, &cx()).await.expect_err("images");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Invalid));
    assert_eq!(fake.calls().len(), 1, "the image launch never called out");
}

#[tokio::test]
async fn get_maps_statuses_and_follows_tracked_runs() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let launched = provider.launch(&launch_req("Task"), &cx()).await.expect("launch");
    let running = provider.get(&launched.id, None, &cx()).await.expect("get");
    assert_eq!(running.status, CloudAgentStatus::Running);

    fake.complete(&launched.id, "completed");
    let done = provider.get(&launched.id, None, &cx()).await.expect("get done");
    assert_eq!(done.status, CloudAgentStatus::Finished);
    assert_eq!(done.branch.as_deref(), Some("emulator/task"));

    // A newer run started by T3 Code itself is followed.
    let replied = provider
        .reply(
            &launched.id,
            &ReplyRequest { prompt: "More".to_owned(), images: Vec::new() },
            &cx(),
        )
        .await
        .expect("reply");
    let old = provider
        .get(&launched.id, launched.latest_run_id.as_deref(), &cx())
        .await
        .expect("old read");
    assert_eq!(old.status, CloudAgentStatus::Running);
    assert_eq!(old.latest_run_id, replied.latest_run_id);
}

#[tokio::test]
async fn held_queued_run_is_cancelled_and_failed() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let mut request = launch_req("Worktree task");
    request.repository = Some("https://github.com/example/demo".to_owned());
    let launched = provider.launch(&request, &cx()).await.expect("launch");
    fake.complete(&launched.id, "failed");
    // The follow-up waits held behind the failed setup.
    let queued = provider
        .reply(
            &launched.id,
            &ReplyRequest { prompt: "next".to_owned(), images: Vec::new() },
            &cx(),
        )
        .await
        .expect("reply queued");
    // A short wait is not a hold yet.
    let soon = provider
        .get(&launched.id, queued.latest_run_id.as_deref(), &cx())
        .await
        .expect("get soon");
    assert_eq!(soon.status, CloudAgentStatus::Running);
    // Age every run past the hold window, as the
    // TS test's clock advance does.
    fake.with(|state| {
        let thread = state.threads.get_mut(&launched.id).expect("thread");
        let past = (chrono::Utc::now() - chrono::Duration::seconds(120)).to_rfc3339();
        for run in thread.runs.iter_mut() {
            run.requested_at = past.clone();
            if run.completed_at.is_some() {
                run.completed_at = Some(past.clone());
            }
        }
    });
    let read = provider
        .get(&launched.id, queued.latest_run_id.as_deref(), &cx())
        .await
        .expect("get held");
    assert_eq!(read.status, CloudAgentStatus::Failed);
    assert!(
        fake.calls().iter().any(|(tool, args)| {
            tool == "t3_queue" && args.get("action").and_then(Value::as_str) == Some("cancel")
        }),
        "the held run was dropped from the queue"
    );
}

#[tokio::test]
async fn cancel_queued_uses_queue_cancel() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let launched = provider.launch(&launch_req("Task"), &cx()).await.expect("launch");
    let queued = provider
        .reply(
            &launched.id,
            &ReplyRequest { prompt: "later".to_owned(), images: Vec::new() },
            &cx(),
        )
        .await
        .expect("reply");
    let cancelled = provider
        .cancel(&launched.id, queued.latest_run_id.as_deref(), &cx())
        .await
        .expect("cancel");
    assert_eq!(cancelled.status, CloudAgentStatus::Cancelled);
    assert!(fake.calls().iter().any(|(tool, _)| tool == "t3_queue"));
    assert!(!fake.calls().iter().any(|(tool, _)| tool == "t3_thread_interrupt"));
}

#[tokio::test]
async fn token_rejection_hook_decides_expiry() {
    let fake = start_fake();
    // Wrong token: the wire answers 401 with a body
    // that must never surface.
    let provider = fake.provider(Some("revoked-token"));
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("401");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Expired));
    assert!(!error.to_string().contains("fake-secret"));

    let hooked = fake
        .provider(Some("revoked-token"))
        .with_token_rejected_hook(Arc::new(|| Box::pin(async { Ok(()) })));
    let error = hooked.launch(&launch_req("Task"), &cx()).await.expect_err("401 hooked");
    assert_eq!(
        error,
        CloudAgentError::retry_later(RetryReason::Credential, None)
    );
}

#[tokio::test]
async fn failure_codes_map_to_provider_errors() {
    let fake = start_fake();
    let provider = fake.provider(Some(TOKEN));
    let missing = provider.get("thread-gone", None, &cx()).await.expect_err("missing");
    assert_eq!(missing, CloudAgentError::rejected(RejectReason::NotFound));

    fake.with(|state| state.fail_next = Some((Some("t3_thread_launch".to_owned()), Fail::InvalidParams)));
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("invalid params");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Invalid));
    assert!(!error.to_string().contains("fake-secret"));

    fake.with(|state| state.fail_next = Some((Some("t3_thread_launch".to_owned()), Fail::Internal)));
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("internal");
    assert_eq!(error, CloudAgentError::Unclear);

    // A declared failure code the provider does not
    // name is unclear; a raw 429 reads rate limited.
    fake.with(|state| {
        state.fail_next = Some((
            Some("t3_thread_launch".to_owned()),
            Fail::Failure("something_new".to_owned(), None),
        ))
    });
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("unknown code");
    assert_eq!(error, CloudAgentError::Unclear);
    fake.with(|state| state.fail_next = Some((Some("t3_thread_launch".to_owned()), Fail::Status(429))));
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("429");
    assert_eq!(error, CloudAgentError::retry_later(RetryReason::RateLimited, Some(std::time::Duration::from_secs(30))));
}

#[tokio::test]
async fn tokenless_provider_expires_without_calls() {
    let fake = start_fake();
    let provider = fake.provider(None);
    let error = provider.launch(&launch_req("Task"), &cx()).await.expect_err("no token");
    assert_eq!(error, CloudAgentError::rejected(RejectReason::Expired));
    assert!(fake.calls().is_empty());
}
