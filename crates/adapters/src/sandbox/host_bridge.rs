//! The desktop app bridge client (TS `HostComputerSandbox` +
//! `host-computer-protocol.ts`): authenticated newline-JSON
//! frames over one HTTP endpoint. Host answers are the
//! person's machine, so the client authenticates every
//! request, requests are never retried after a lost response
//! (a command may have run), and screen control answers
//! unavailable — the picture routes elsewhere.

use std::future::Future;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD};
use futures_util::StreamExt;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::computers::SandboxCapabilities;
use crate::computers::{
    ComputerActionRequest, ComputerActionResult, ComputerFileEntry, ComputerInput,
    ComputerObservation, ComputerRef, PortableFile, ProcessEvent, SandboxError, SandboxProvider,
    ScreenRequest, ScreenSession, SnapshotRef, WorkspaceDirectoryRequest,
};
use crate::types::{AbortSignal, AdapterContext, AdapterDescriptor};

use super::Utf8StreamDecoder;
use super::remote_desktop::bounded_sandbox_command_timeout_ms;
use super::workspace_shell::should_skip_portable_workspace_file;

/// The size cap of one frame (TS `HOST_COMPUTER_MAX_BYTES`).
pub const HOST_COMPUTER_MAX_BYTES: usize = 12 * 1024 * 1024;
/// The per-file cap (TS `HOST_COMPUTER_MAX_FILE_BYTES`).
pub const HOST_COMPUTER_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;

const UNAVAILABLE: &str =
    "Local computer unavailable. Open the desktop app and enable local computer access.";
const DISCONNECTED: &str = "Local computer disconnected. Check the result before retrying.";
const TOO_LARGE_REQUEST: &str = "Local computer request is too large";
const TOO_LARGE_RESPONSE: &str = "Local computer response is too large";

/// The pool a request runs in (TS `hostComputerRequestPool`):
/// browser-egress routes keep their own, everything else
/// shares the command pool.
pub fn host_computer_request_pool(method: &str) -> &str {
    match method {
        "browserEgress" | "browserEgressStatus" => method,
        _ => "command",
    }
}

/// Leave time for the command timeout event and final
/// response to cross the bridge (TS `hostComputerDeadlineMs`).
pub fn host_computer_deadline_ms(method: &str, command_timeout_ms: Option<u64>) -> u64 {
    if method == "execute" {
        bounded_sandbox_command_timeout_ms(command_timeout_ms) + 30_000
    } else if method.starts_with("screen") {
        2 * 60_000
    } else {
        10 * 60_000
    }
}

/// The limit a too-large refusal carries (TS
/// `hostComputerFileTooLargeLimit`).
pub fn host_computer_file_too_large_limit(message: &str) -> Option<u64> {
    let rest = message.strip_prefix("computer file exceeds ")?;
    let digits = rest.strip_suffix(" bytes")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn deadline_ms_for(input: &Map<String, Value>) -> u64 {
    let method = input
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let timeout = input
        .get("command")
        .and_then(|command| command.get("timeoutMs"))
        .and_then(Value::as_u64);
    host_computer_deadline_ms(method, timeout)
}

enum RaceError {
    Aborted,
    TimedOut,
}

/// Race a future against the caller's signal and the request
/// deadline, polling both (the bridge has no abort handle of
/// its own; dropping the future cancels the request).
async fn race_deadline<T, F>(
    future: F,
    deadline_ms: u64,
    signal: &AbortSignal,
) -> Result<T, RaceError>
where
    F: Future<Output = T>,
{
    tokio::pin!(future);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(deadline_ms);
    loop {
        tokio::select! {
            result = &mut future => return Ok(result),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                if signal.is_aborted() {
                    return Err(RaceError::Aborted);
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(RaceError::TimedOut);
                }
            }
        }
    }
}

/// The bridge provider (TS `HostComputerSandbox`).
pub struct HostBridgeSandbox {
    url: String,
    token: String,
    client: reqwest::Client,
}

impl HostBridgeSandbox {
    pub fn new(url: impl Into<String>, token: impl Into<String>) -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            url: url.into(),
            token: token.into(),
            client,
        }
    }

    fn endpoint(&self) -> Result<reqwest::Url, SandboxError> {
        let mut url = reqwest::Url::parse(&self.url)
            .map_err(|error| SandboxError::Other(error.to_string()))?;
        url.set_path("/computer");
        url.set_query(None);
        url.set_fragment(None);
        Ok(url)
    }

    /// One authenticated request, its values in arrival order.
    /// `run_id` rides along so the app can cancel this run's
    /// commands.
    pub async fn request_values(
        &self,
        input: Value,
        run_id: Option<&str>,
        signal: &AbortSignal,
    ) -> Result<Vec<Value>, SandboxError> {
        if self.url.is_empty() || self.token.is_empty() {
            return Err(SandboxError::Other(
                "Local computer access requires the desktop app. Enable it in the app menu."
                    .to_owned(),
            ));
        }
        let mut body = match input {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("value".to_owned(), other);
                map
            }
        };
        if let Some(run_id) = run_id {
            body.insert("runId".to_owned(), Value::String(run_id.to_owned()));
        }
        let body_text = Value::Object(body.clone()).to_string();
        if body_text.len() > HOST_COMPUTER_MAX_BYTES {
            return Err(SandboxError::Other(TOO_LARGE_REQUEST.to_owned()));
        }
        let deadline = deadline_ms_for(&body);
        let endpoint = self.endpoint()?;
        let authorization = format!("Bearer {}", self.token);
        let send = self
            .client
            .post(endpoint)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body_text)
            .send();
        let response = match race_deadline(send, deadline, signal).await {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(SandboxError::Other(error.to_string())),
            Err(RaceError::Aborted) => return Err(SandboxError::Other("aborted".to_owned())),
            Err(RaceError::TimedOut) => {
                return Err(SandboxError::Other(UNAVAILABLE.to_owned()));
            }
        };
        if !response.status().is_success() {
            return Err(SandboxError::Other(UNAVAILABLE.to_owned()));
        }
        let collect = collect_frames(response);
        match race_deadline(collect, deadline, signal).await {
            Ok(result) => result,
            Err(RaceError::Aborted) => Err(SandboxError::Other("aborted".to_owned())),
            Err(RaceError::TimedOut) => Err(SandboxError::Other(UNAVAILABLE.to_owned())),
        }
    }

    async fn one<T>(&self, input: Value, context: &AdapterContext) -> Result<T, SandboxError>
    where
        T: DeserializeOwned,
    {
        let values = self
            .request_values(input, context.run_id.as_deref(), &context.signal)
            .await?;
        let last = values
            .into_iter()
            .last()
            .ok_or_else(|| SandboxError::Other(DISCONNECTED.to_owned()))?;
        serde_json::from_value(last).map_err(|error| SandboxError::Other(error.to_string()))
    }

    async fn one_unit(&self, input: Value, context: &AdapterContext) -> Result<(), SandboxError> {
        self.request_values(input, context.run_id.as_deref(), &context.signal)
            .await
            .map(|_| ())
    }

    /// One request outside a computer's lifecycle, such as
    /// screen control (TS `stream`).
    pub async fn stream_values(
        &self,
        input: Value,
        signal: &AbortSignal,
    ) -> Result<Vec<Value>, SandboxError> {
        let run_id = match &input {
            Value::Object(map) => map.get("runId").and_then(Value::as_str).map(str::to_owned),
            _ => None,
        };
        self.request_values(input, run_id.as_deref(), signal).await
    }

    /// A screen observation over the bridge (protocol Q).
    pub async fn screen_observe(
        &self,
        input: Value,
        signal: &AbortSignal,
    ) -> Result<Value, SandboxError> {
        self.stream_values(input, signal)
            .await
            .and_then(|mut values| {
                values
                    .pop()
                    .ok_or_else(|| SandboxError::Other(DISCONNECTED.to_owned()))
            })
    }

    /// Screen actions over the bridge (protocol Q).
    pub async fn screen_act(
        &self,
        input: Value,
        signal: &AbortSignal,
    ) -> Result<Value, SandboxError> {
        self.stream_values(input, signal)
            .await
            .and_then(|mut values| {
                values
                    .pop()
                    .ok_or_else(|| SandboxError::Other(DISCONNECTED.to_owned()))
            })
    }
}

async fn collect_frames(response: reqwest::Response) -> Result<Vec<Value>, SandboxError> {
    let mut stream = response.bytes_stream();
    let mut decoder = Utf8StreamDecoder::default();
    let mut pending = String::new();
    let mut values = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| SandboxError::Other(error.to_string()))?;
        pending.push_str(&decoder.push(&chunk, false));
        while let Some(newline) = pending.find('\n') {
            if newline > HOST_COMPUTER_MAX_BYTES {
                return Err(SandboxError::Other(TOO_LARGE_RESPONSE.to_owned()));
            }
            let line: String = pending.drain(..=newline).collect();
            let frame: Value = serde_json::from_str(line.trim_end_matches('\n'))
                .map_err(|error| SandboxError::Other(error.to_string()))?;
            let Some(frame) = frame.as_object() else {
                continue;
            };
            if let Some(error) = frame.get("error").and_then(Value::as_str) {
                return Err(match host_computer_file_too_large_limit(error) {
                    Some(limit) => SandboxError::FileTooLarge { max_bytes: limit },
                    None => SandboxError::Other(error.to_owned()),
                });
            }
            if frame.contains_key("heartbeat") {
                continue;
            }
            if frame.contains_key("done") {
                return Ok(values);
            }
            values.push(frame.get("value").cloned().unwrap_or(Value::Null));
        }
        if pending.len() > HOST_COMPUTER_MAX_BYTES {
            return Err(SandboxError::Other(TOO_LARGE_RESPONSE.to_owned()));
        }
    }
    Err(SandboxError::Other(DISCONNECTED.to_owned()))
}

fn request(method: &str, bot_id: &str) -> Value {
    serde_json::json!({ "method": method, "botId": bot_id })
}

fn computer_ref_from(value: &Value) -> ComputerRef {
    let text = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    ComputerRef {
        id: text("id"),
        bot_id: text("botId"),
        kind: text("kind"),
        provider_ref: text("providerRef"),
        fresh: value.get("fresh").and_then(Value::as_bool),
        started: None,
        size: None,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for HostBridgeSandbox {
    fn describe(&self) -> AdapterDescriptor<SandboxCapabilities> {
        AdapterDescriptor {
            id: "desktop".to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: SandboxCapabilities {
                graphical: false,
                pty: true,
                snapshots: true,
                takeover: false,
                persistent_home: true,
                multi_screen: Some(false),
            },
        }
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<crate::computers::NativeEnvironment>, SandboxError>> {
        let result = self
            .one::<crate::computers::NativeEnvironment>(
                request("environment", &computer.bot_id),
                context,
            )
            .await;
        Some(result.map(Some))
    }

    async fn provision(
        &self,
        input: crate::computers::ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        let value = self
            .one::<Value>(request("provision", &input.bot_id), context)
            .await?;
        Ok(computer_ref_from(&value))
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.one_unit(request("prepare", &computer.bot_id), context)
            .await
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        let result = self
            .one::<bool>(request("isRunning", &computer.bot_id), context)
            .await;
        Some(result)
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        command: crate::computers::CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let mut command_value = serde_json::json!({
            "argv": command.argv,
            "timeoutMs": bounded_sandbox_command_timeout_ms(command.timeout_ms),
        });
        let command_obj = command_value.as_object_mut().expect("object");
        if let Some(cwd) = &command.cwd {
            command_obj.insert("cwd".to_owned(), Value::String(cwd.clone()));
        }
        if !command.env.is_empty() {
            command_obj.insert(
                "env".to_owned(),
                serde_json::to_value(&command.env).unwrap_or(Value::Null),
            );
        }
        if !command.unset_env.is_empty() {
            command_obj.insert(
                "unsetEnv".to_owned(),
                serde_json::to_value(&command.unset_env).unwrap_or(Value::Null),
            );
        }
        let mut input = request("execute", &computer.bot_id);
        input
            .as_object_mut()
            .expect("object")
            .insert("command".to_owned(), command_value);
        let values = self
            .request_values(input, context.run_id.as_deref(), &context.signal)
            .await?;
        let mut events = Vec::new();
        for value in values {
            match serde_json::from_value::<ProcessEvent>(value) {
                Ok(event) => events.push(event),
                Err(error) => return Err(SandboxError::Other(error.to_string())),
            }
        }
        Ok(events)
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        directories: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        let mut input = request("workspaceDirectories", &computer.bot_id);
        input.as_object_mut().expect("object").insert(
            "directories".to_owned(),
            serde_json::to_value(&directories).unwrap_or(Value::Null),
        );
        Some(self.one::<Vec<String>>(input, context).await)
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        _computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let mut input = request("cancelRunWork", &computer.bot_id);
        input
            .as_object_mut()
            .expect("object")
            .insert("targetRunId".to_owned(), Value::String(run_id.to_owned()));
        self.one_unit(input, context).await
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let mut input = request("listFiles", &computer.bot_id);
        input
            .as_object_mut()
            .expect("object")
            .insert("path".to_owned(), Value::String(path.to_owned()));
        self.one::<Vec<ComputerFileEntry>>(input, context).await
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let max = max_bytes
            .unwrap_or(HOST_COMPUTER_MAX_FILE_BYTES)
            .min(HOST_COMPUTER_MAX_FILE_BYTES);
        let mut input = request("readFile", &computer.bot_id);
        let obj = input.as_object_mut().expect("object");
        obj.insert("path".to_owned(), Value::String(path.to_owned()));
        obj.insert("maxBytes".to_owned(), Value::from(max));
        let encoded = self.one::<String>(input, context).await?;
        STANDARD
            .decode(&encoded)
            .map_err(|error| SandboxError::Other(error.to_string()))
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let mut input = request("writeFile", &computer.bot_id);
        input.as_object_mut().expect("object").insert(
            "file".to_owned(),
            serde_json::json!({
                "path": file.path,
                "content": STANDARD.encode(&file.content),
                "executable": file.executable,
            }),
        );
        self.one_unit(input, context).await
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        _limits: Option<crate::computers::WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        let values = self
            .request_values(
                request("exportWorkspace", &computer.bot_id),
                context.run_id.as_deref(),
                &context.signal,
            )
            .await?;
        let mut out = Vec::new();
        for value in values {
            let path = value
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if should_skip_portable_workspace_file(&path, false) {
                continue;
            }
            let encoded = value
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content = STANDARD
                .decode(encoded)
                .map_err(|error| SandboxError::Other(error.to_string()))?;
            out.push(PortableFile {
                path,
                content,
                executable: value
                    .get("executable")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        Ok(out)
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        for file in files {
            if should_skip_portable_workspace_file(&file.path, false) {
                continue;
            }
            self.write_file(computer, file, context).await?;
        }
        Ok(())
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        let value = self
            .one::<Value>(request("snapshot", &computer.bot_id), context)
            .await?;
        Ok(SnapshotRef {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            created_at: value
                .get("createdAt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
        })
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.one_unit(request("stop", &computer.bot_id), context)
            .await
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.one_unit(request("destroy", &computer.bot_id), context)
            .await
    }

    async fn connect_screen(
        &self,
        _computer: &ComputerRef,
        _request: ScreenRequest,
        _context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        Err(SandboxError::Other(
            "Local screen control is unavailable. Use commands to work with files and apps."
                .to_owned(),
        ))
    }

    async fn send_input(
        &self,
        _computer: &ComputerRef,
        _input: ComputerInput,
        _lease: &crate::computers::ControlLeaseRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other(
            "Local screen control is unavailable".to_owned(),
        ))
    }

    async fn observe(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        Err(SandboxError::Other(
            "Local screen control is unavailable".to_owned(),
        ))
    }

    async fn act(
        &self,
        _computer: &ComputerRef,
        _request: ComputerActionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        Err(SandboxError::Other(
            "Local screen control is unavailable".to_owned(),
        ))
    }
}
