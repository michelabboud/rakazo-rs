//! The envd client both hosted providers speak (TOOL-50): the
//! daemon inside an E2B or Novita computer, reached over Connect
//! JSON (`useBinaryFormat: false` in both SDKs, so plain HTTP/1.1
//! carries it) plus its small REST file API. Processes stream
//! `StartResponse` events; files list/stat/mkdir go over unary
//! Connect calls and read/write over `GET`/`POST /files`.
//!
//! Error texts keep the SDK's names and wordings because the
//! shared base matches on them (`SandboxNotFoundError`,
//! `TimeoutError` with the `timeoutMs` phrase, the proxy's
//! "was not found" / "port is not open" readings). A rate limit
//! surfaces as the contracts' rate-limit text, the same message
//! TS `SandboxRateLimitError` carries; its `retryAfterMs` has no
//! carrier in [`SandboxError`] yet.

use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use rakazo_contracts::runs::COMPUTER_RATE_LIMIT_ERROR;

use crate::computers::SandboxError;

use super::remote_desktop::{CommandResult, RemoteEntry, RunOptions};

/// envd version that stopped needing the default-user auth header
/// (SDK `ENVD_DEFAULT_USER`).
const ENVD_DEFAULT_USER: &str = "0.4.0";
/// The SDK's default in-sandbox user for older envd.
const DEFAULT_USERNAME: &str = "user";
/// A command without an explicit timeout runs under this bound
/// (SDK `defaultProcessConnectionTimeout`); a desktop start passes
/// none at all.
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 60_000;

/// What one envd client needs to reach one computer.
#[derive(Clone)]
pub struct EnvdConfig {
    /// Base URL of envd (`https://sandbox.e2b.app` for E2B, the
    /// direct `{port}-{id}.{domain}` host for Novita).
    pub base_url: String,
    pub sandbox_id: String,
    /// envd's port in the sandbox (49983 for both providers).
    pub envd_port: i64,
    /// Sandbox-scoped envd token from create/connect, where the
    /// provider issued one.
    pub access_token: Option<String>,
    /// The computer's envd version, for the auth-header rule.
    pub version: String,
}

/// One process event off a started command's stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvdEvent {
    Stdout(String),
    Stderr(String),
    End {
        exit_code: i32,
        error: Option<String>,
    },
}

/// A started process whose stream is still open (TS
/// `CommandHandle`): events arrive through [`EnvdProcess::next`],
/// `stdout` keeps what arrived so far, and dropping the handle
/// disconnects.
pub struct EnvdProcess {
    client: EnvdClient,
    pid: u32,
    rx: mpsc::Receiver<Result<Value, SandboxError>>,
    pub stdout: String,
    stderr: String,
    exit: Option<(i32, Option<String>)>,
    trailer_error: Option<SandboxError>,
}

impl EnvdProcess {
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The next event, or `None` once the end event (or a trailer
    /// error) was delivered.
    pub async fn next(&mut self) -> Option<Result<EnvdEvent, SandboxError>> {
        loop {
            if let Some((code, error)) = self.exit.take() {
                return Some(Ok(EnvdEvent::End {
                    exit_code: code,
                    error,
                }));
            }
            if let Some(error) = self.trailer_error.take() {
                return Some(Err(error));
            }
            let frame = self.rx.recv().await?;
            let frame = match frame {
                Ok(value) => value,
                Err(error) => {
                    self.trailer_error = Some(error);
                    continue;
                }
            };
            let event = frame.get("event").cloned().unwrap_or(Value::Null);
            if let Some(start) = event.get("start") {
                self.pid = start.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                continue;
            }
            if let Some(data) = event.get("data") {
                if let Some(bytes) = data.get("stdout").and_then(decode_bytes) {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    self.stdout.push_str(&text);
                    return Some(Ok(EnvdEvent::Stdout(text)));
                }
                if let Some(bytes) = data.get("stderr").and_then(decode_bytes) {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    self.stderr.push_str(&text);
                    return Some(Ok(EnvdEvent::Stderr(text)));
                }
                continue;
            }
            if let Some(end) = event.get("end") {
                self.exit = Some((
                    end.get("exitCode")
                        .or_else(|| end.get("exit_code"))
                        .and_then(Value::as_i64)
                        .unwrap_or(0) as i32,
                    end.get("error").and_then(Value::as_str).map(str::to_owned),
                ));
                continue;
            }
            // Keepalive and anything unnamed: keep reading.
        }
    }

    /// Drains the stream to its end event and answers the result a
    /// finished command produces (TS `CommandHandle.wait` with
    /// the non-zero exit unwrapped by the base, as the Rust base
    /// expects a result, not an error, for any exit code).
    pub async fn wait(&mut self) -> Result<CommandResult, SandboxError> {
        loop {
            match self.next().await {
                Some(Ok(EnvdEvent::End { exit_code, error })) => {
                    return Ok(CommandResult {
                        exit_code,
                        stdout: std::mem::take(&mut self.stdout),
                        stderr: std::mem::take(&mut self.stderr),
                        error,
                    });
                }
                Some(Ok(_)) => {}
                Some(Err(error)) => return Err(error),
                None => {
                    return Err(SandboxError::Other(
                        "process stream ended before the command finished".to_owned(),
                    ));
                }
            }
        }
    }

    /// Sends SIGKILL to the process (TS `CommandHandle.kill` via
    /// `Commands.kill`): `false` when it is already gone.
    pub async fn kill(&self) -> Result<bool, SandboxError> {
        self.client.send_signal(self.pid, "SIGNAL_SIGKILL").await
    }
}

/// The envd HTTP client for one computer.
#[derive(Clone)]
pub struct EnvdClient {
    http: reqwest::Client,
    cfg: Arc<EnvdConfig>,
}

impl EnvdClient {
    pub fn new(http: reqwest::Client, cfg: EnvdConfig) -> Self {
        Self {
            http,
            cfg: Arc::new(cfg),
        }
    }

    pub fn sandbox_id(&self) -> &str {
        &self.cfg.sandbox_id
    }

    fn needs_default_user(&self) -> bool {
        compare_versions(&self.cfg.version, ENVD_DEFAULT_USER) < 0
    }

    fn base_headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![
            ("E2b-Sandbox-Id".to_owned(), self.cfg.sandbox_id.clone()),
            (
                "E2b-Sandbox-Port".to_owned(),
                self.cfg.envd_port.to_string(),
            ),
        ];
        if let Some(token) = &self.cfg.access_token {
            headers.push(("X-Access-Token".to_owned(), token.clone()));
        }
        if self.needs_default_user() {
            let encoded =
                base64::engine::general_purpose::STANDARD.encode(format!("{DEFAULT_USERNAME}:"));
            headers.push(("Authorization".to_owned(), format!("Basic {encoded}")));
        }
        headers
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.base_url.trim_end_matches('/'))
    }

    fn apply(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        for (name, value) in self.base_headers() {
            req = req.header(name, value);
        }
        req
    }

    /// One unary Connect JSON call (TS `rpc.<method>`).
    pub async fn unary(&self, service_method: &str, body: Value) -> Result<Value, SandboxError> {
        let req = self
            .apply(
                self.http
                    .post(self.url(&format!("/{service_method}")))
                    .header("Content-Type", "application/connect+json")
                    .header("Connect-Protocol-Version", "1"),
            )
            .json(&body);
        let resp = req
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        if status == 502 {
            return Err(proxy_unavailable_error(&text));
        }
        let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if status != 200 {
            return Err(response_error(status, &value, &text));
        }
        if let Some(code) = value.get("code").and_then(Value::as_str) {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            return Err(map_connect_error(code, message));
        }
        Ok(value)
    }

    /// Starts a process and returns once its start event named
    /// the pid (TS `Commands.start` through `handleProcessStartEvent`).
    pub async fn start_process(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<EnvdProcess, SandboxError> {
        if options.signal.as_ref().is_some_and(|s| s.is_aborted()) {
            return Err(aborted_error());
        }
        let timeout_ms = options.timeout_ms.unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS);
        let mut process = json!({
            "cmd": "/bin/bash",
            "args": ["-l", "-c", command],
            "envs": options.envs,
        });
        if let Some(cwd) = &options.cwd {
            process["cwd"] = json!(cwd);
        }
        let mut body: Vec<u8> = Vec::new();
        push_frame(&mut body, &json!({ "process": process, "stdin": false }));
        let mut req = self.apply(
            self.http
                .post(self.url("/process.Process/Start"))
                .header("Content-Type", "application/connect+json")
                .header("Connect-Protocol-Version", "1")
                .header("Keepalive-Ping-Interval", "50"),
        );
        if timeout_ms > 0 {
            req = req.header("Connect-Timeout-Ms", timeout_ms.to_string());
        }
        let resp = req
            .body(body)
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        if status == 502 {
            let text = resp
                .text()
                .await
                .map_err(|e| SandboxError::Other(e.to_string()))?;
            return Err(proxy_unavailable_error(&text));
        }
        if status != 200 {
            let text = resp
                .text()
                .await
                .map_err(|e| SandboxError::Other(e.to_string()))?;
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(response_error(status, &value, &text));
        }
        let (tx, rx) = mpsc::channel::<Result<Value, SandboxError>>(64);
        let mut stream = resp.bytes_stream();
        tokio::spawn(async move {
            let mut buf: Vec<u8> = Vec::new();
            let mut done = false;
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(bytes) => {
                        buf.extend_from_slice(&bytes);
                        loop {
                            match pop_frame(&mut buf) {
                                Some(Ok((trailer, payload))) => {
                                    if trailer {
                                        done = true;
                                        if tx.send(trailer_frame(&payload)).await.is_err() {
                                            return;
                                        }
                                        break;
                                    }
                                    if tx.send(Ok(payload)).await.is_err() {
                                        return;
                                    }
                                }
                                Some(Err(error)) => {
                                    let _ = tx.send(Err(error)).await;
                                    return;
                                }
                                None => break,
                            }
                        }
                        if done {
                            return;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Err(SandboxError::Other(error.to_string()))).await;
                        return;
                    }
                }
            }
        });
        let mut proc_handle = EnvdProcess {
            client: self.clone(),
            pid: 0,
            rx,
            stdout: String::new(),
            stderr: String::new(),
            exit: None,
            trailer_error: None,
        };
        // The first event names the pid; anything else before it is
        // the SDK's "Expected start event".
        match proc_handle.rx.recv().await {
            Some(Ok(value)) => {
                let event = value.get("event").cloned().unwrap_or(Value::Null);
                match event.get("start") {
                    Some(start) => {
                        proc_handle.pid =
                            start.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
                    }
                    None => {
                        return Err(SandboxError::Other("Expected start event".to_owned()));
                    }
                }
            }
            Some(Err(error)) => return Err(error),
            None => {
                return Err(SandboxError::Other(
                    "process stream ended before the start event".to_owned(),
                ));
            }
        }
        Ok(proc_handle)
    }

    /// Runs one command to completion (TS `Commands.run` without
    /// `background`): any exit code is a result.
    pub async fn run(
        &self,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        let mut proc_handle = self.start_process(command, options).await?;
        if let Some(signal) = &options.signal {
            loop {
                tokio::select! {
                    event = proc_handle.next() => {
                        match event {
                            Some(Ok(EnvdEvent::End { exit_code, error })) => {
                                return Ok(CommandResult {
                                    exit_code,
                                    stdout: std::mem::take(&mut proc_handle.stdout),
                                    stderr: std::mem::take(&mut proc_handle.stderr),
                                    error,
                                });
                            }
                            Some(Ok(_)) => {}
                            Some(Err(error)) => return Err(error),
                            None => {
                                return Err(SandboxError::Other(
                                    "process stream ended before the command finished".to_owned(),
                                ));
                            }
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {
                        if signal.is_aborted() {
                            return Err(aborted_error());
                        }
                    }
                }
            }
        }
        proc_handle.wait().await
    }

    /// Sends a signal to a process (TS `Commands.kill`'s call):
    /// `false` when the process is not found.
    pub async fn send_signal(&self, pid: u32, signal: &str) -> Result<bool, SandboxError> {
        let body = json!({ "process": { "pid": pid }, "signal": signal });
        match self.unary("process.Process/SendSignal", body).await {
            Ok(_) => Ok(true),
            Err(error) if is_connect_code(&error, "not_found") => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Lists one directory (TS `Filesystem.list`, depth 1, unknown
    /// types skipped).
    pub async fn list(&self, path: &str) -> Result<Vec<RemoteEntry>, SandboxError> {
        let value = self
            .unary(
                "filesystem.Filesystem/ListDir",
                json!({ "path": path, "depth": 1 }),
            )
            .await?;
        let mut entries = Vec::new();
        if let Some(list) = value.get("entries").and_then(Value::as_array) {
            for entry in list {
                if let Some(mapped) = map_entry(entry) {
                    entries.push(mapped);
                }
            }
        }
        Ok(entries)
    }

    /// Stats one path (TS `Filesystem.getInfo`).
    pub async fn info(&self, path: &str) -> Result<RemoteEntry, SandboxError> {
        let value = self
            .unary("filesystem.Filesystem/Stat", json!({ "path": path }))
            .await?;
        let entry = value.get("entry").ok_or_else(|| {
            SandboxError::Other(
                "Expected to receive information about the file or directory".to_owned(),
            )
        })?;
        map_entry(entry).ok_or_else(|| {
            SandboxError::Other(
                "Expected to receive information about the file or directory".to_owned(),
            )
        })
    }

    /// Creates a directory and its parents (TS `Filesystem.makeDir`).
    pub async fn make_dir(&self, path: &str) -> Result<bool, SandboxError> {
        match self
            .unary("filesystem.Filesystem/MakeDir", json!({ "path": path }))
            .await
        {
            Ok(_) => Ok(true),
            Err(error) if is_connect_code(&error, "already_exists") => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Reads one file's bytes (TS `Filesystem.read` bytes format).
    pub async fn read(&self, path: &str) -> Result<Vec<u8>, SandboxError> {
        let mut url = format!("{}?path={}", self.url("/files"), percent_encode(path));
        if self.needs_default_user() {
            url.push_str(&format!("&username={DEFAULT_USERNAME}"));
        }
        let resp = self
            .apply(self.http.get(url))
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        if status == 404 {
            return Err(SandboxError::FileNotFound);
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        if status != 200 {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(response_error(status, &value, &text));
        }
        Ok(bytes.to_vec())
    }

    /// Writes files in one multipart upload (TS `Filesystem.write`
    /// on its default multipart path: each part's filename is the
    /// target path).
    pub async fn write(&self, files: &[(String, Vec<u8>)]) -> Result<(), SandboxError> {
        if files.is_empty() {
            return Ok(());
        }
        let boundary = multipart_boundary();
        let mut body: Vec<u8> = Vec::new();
        for (path, data) in files {
            body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
            body.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\n",
                    escape_quoted(path)
                )
                .as_bytes(),
            );
            body.extend_from_slice(b"Content-Type: application/octet-stream\r\n\r\n");
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        }
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let mut url = self.url("/files");
        if self.needs_default_user() {
            url.push_str(&format!("?username={DEFAULT_USERNAME}"));
        }
        let resp = self
            .apply(self.http.post(url).header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            ))
            .body(body)
            .send()
            .await
            .map_err(|e| SandboxError::Other(e.to_string()))?;
        let status = resp.status().as_u16();
        if status != 200 {
            let text = resp
                .text()
                .await
                .map_err(|e| SandboxError::Other(e.to_string()))?;
            let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            return Err(response_error(status, &value, &text));
        }
        Ok(())
    }
}

/// The error an aborted command reports (TS the abort reason the
/// SDK's wait rejects with).
pub fn aborted_error() -> SandboxError {
    SandboxError::Other("command aborted".to_owned())
}

fn is_connect_code(error: &SandboxError, code: &str) -> bool {
    // The mapped texts keep the Connect code word at their head.
    matches!(code, "not_found") && error.to_string().starts_with("NotFoundError:")
        || matches!(code, "already_exists") && error.to_string().starts_with("AlreadyExistsError:")
}

fn decode_bytes(value: &Value) -> Option<Vec<u8>> {
    if let Some(text) = value.as_str() {
        return base64::engine::general_purpose::STANDARD.decode(text).ok();
    }
    if let Some(list) = value.as_array() {
        let mut bytes = Vec::with_capacity(list.len());
        for item in list {
            bytes.push(u8::try_from(item.as_i64()?).ok()?);
        }
        return Some(bytes);
    }
    None
}

fn map_entry(entry: &Value) -> Option<RemoteEntry> {
    let entry_type = if entry.get("isSymlink").and_then(Value::as_bool) == Some(true)
        || entry.get("is_symlink").and_then(Value::as_bool) == Some(true)
    {
        Some("symlink".to_owned())
    } else {
        match entry.get("type").and_then(Value::as_i64) {
            Some(1) => Some("file".to_owned()),
            Some(2) => Some("dir".to_owned()),
            Some(3) => Some("symlink".to_owned()),
            _ => None,
        }
    }?;
    Some(RemoteEntry {
        name: entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        entry_type: Some(entry_type),
        size: entry.get("size").and_then(Value::as_u64).unwrap_or(0),
        mode: entry.get("mode").and_then(Value::as_u64).unwrap_or(0) as u32,
    })
}

fn push_frame(out: &mut Vec<u8>, payload: &Value) {
    let bytes = payload.to_string().into_bytes();
    out.push(0);
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(&bytes);
}

/// Pops one Connect envelope frame: `Ok((is_trailer, json))`.
fn pop_frame(buf: &mut Vec<u8>) -> Option<Result<(bool, Value), SandboxError>> {
    if buf.len() < 5 {
        return None;
    }
    let flags = buf[0];
    let len = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]) as usize;
    if buf.len() < 5 + len {
        return None;
    }
    let payload: Vec<u8> = buf.drain(..5 + len).skip(5).collect();
    if flags & 0x01 != 0 {
        return Some(Err(SandboxError::Other(
            "compressed envd frames are not supported".to_owned(),
        )));
    }
    let text = String::from_utf8_lossy(&payload).into_owned();
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    Some(Ok((flags & 0x02 != 0, value)))
}

fn trailer_frame(payload: &Value) -> Result<Value, SandboxError> {
    match payload.get("error") {
        Some(error) => {
            let code = error
                .get("code")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Err(map_connect_error(code, message))
        }
        None => Ok(payload.clone()),
    }
}

/// The SDK error map for Connect codes (`handleRpcError`).
pub fn map_connect_error(code: &str, message: &str) -> SandboxError {
    match code {
        "resource_exhausted" => SandboxError::Other(COMPUTER_RATE_LIMIT_ERROR.to_owned()),
        "not_found" => SandboxError::Other(format!("NotFoundError: {message}")),
        "already_exists" => SandboxError::Other(format!("AlreadyExistsError: {message}")),
        "invalid_argument" => SandboxError::Other(format!("InvalidArgumentError: {message}")),
        "unauthenticated" => SandboxError::Other(format!("AuthenticationError: {message}")),
        "deadline_exceeded" => SandboxError::Other(format!(
            "TimeoutError: deadline_exceeded: {message}: This error is likely due to \
             exceeding 'timeoutMs' — the total time a long running request (like command \
             execution or directory watch) can be active. It can be modified by passing \
             'timeoutMs' when making the request. Use '0' to disable the timeout."
        )),
        "canceled" => SandboxError::Other(format!(
            "TimeoutError: canceled: {message}: This error is likely due to exceeding \
             'requestTimeoutMs'. You can pass the request timeout value as an option when \
             making the request."
        )),
        "unavailable" => unavailable_error(message),
        _ => SandboxError::Other(format!("{code}: {message}")),
    }
}

/// The proxy's 502 readings (SDK `formatSandboxUnavailableError`).
pub fn unavailable_error(message: &str) -> SandboxError {
    if message.contains("was not found") {
        SandboxError::Other(format!(
            "SandboxNotRunningError: {message}: The sandbox was killed or reached its \
             timeout. You can modify the sandbox timeout by passing 'timeoutMs' when \
             starting the sandbox or calling '.setTimeout' on the sandbox with the \
             desired timeout."
        ))
    } else if message.contains("port is not open") {
        SandboxError::Other(format!(
            "SandboxUnreachableError: {message}: The sandbox is running but envd inside \
             it could not be reached (e.g. its network is down). Check the sandbox state \
             with 'Sandbox.getInfo()'."
        ))
    } else {
        SandboxError::Other(format!(
            "SandboxUnreachableError: {message}: The sandbox could not be reached and \
             its state is unknown — it may have been killed or reached its timeout, or \
             the connection to it was lost. Check the sandbox state with 'Sandbox.getInfo()'."
        ))
    }
}

/// A 502 answered in front of envd: a Connect-encoded body keeps
/// its code, anything else is the proxy's plain message.
fn proxy_unavailable_error(text: &str) -> SandboxError {
    let value: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    if let Some(code) = value.get("code").and_then(Value::as_str) {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return map_connect_error(code, message);
    }
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or(text)
        .trim();
    unavailable_error(message)
}

/// The control-plane error map (`handleApiError` by status).
pub fn map_http_error(status: u16, message: &str) -> SandboxError {
    match status {
        429 => SandboxError::Other(COMPUTER_RATE_LIMIT_ERROR.to_owned()),
        502 => unavailable_error(message),
        400 => SandboxError::Other(format!("{status}: {message}")),
        401 => SandboxError::Other(format!("{status}: {message}")),
        404 => SandboxError::Other(format!("{status}: {message}")),
        507 => SandboxError::Other(format!("{status}: {message}")),
        _ => SandboxError::Other(format!("{status}: {message}")),
    }
}

/// Reads a non-200 JSON-or-text body into the mapped error.
pub fn response_error(status: u16, value: &Value, text: &str) -> SandboxError {
    if let Some(code) = value.get("code").and_then(Value::as_str) {
        if status == 429 {
            return SandboxError::Other(COMPUTER_RATE_LIMIT_ERROR.to_owned());
        }
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let _ = code;
        return map_http_error(status, message);
    }
    let message = value
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_else(|| text.trim());
    map_http_error(status, message)
}

/// The not-found error the control calls throw (TS
/// `SandboxNotFoundError`): the name rides in the text because the
/// Rust base matches on it.
pub fn sandbox_not_found(message: &str) -> SandboxError {
    SandboxError::Other(format!("SandboxNotFoundError: {message}"))
}

/// Rate-limit text equality, for the wrappers that translate a
/// named rate-limit error (TS `translateRateLimit`).
pub fn is_rate_limited(error: &SandboxError) -> bool {
    error.to_string() == COMPUTER_RATE_LIMIT_ERROR
}

fn compare_versions(a: &str, b: &str) -> i32 {
    let parse = |s: &str| -> Vec<u64> {
        s.split(['.', '-'])
            .map(|part| part.parse::<u64>().unwrap_or(0))
            .collect()
    };
    let (pa, pb) = (parse(a), parse(b));
    for i in 0..pa.len().max(pb.len()) {
        let (x, y) = (
            pa.get(i).copied().unwrap_or(0),
            pb.get(i).copied().unwrap_or(0),
        );
        if x != y {
            return if x < y { -1 } else { 1 };
        }
    }
    0
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn escape_quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn multipart_boundary() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let count = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|e| e.as_nanos())
        .unwrap_or(0);
    format!("rakazo{nanos:x}{count:x}")
}
