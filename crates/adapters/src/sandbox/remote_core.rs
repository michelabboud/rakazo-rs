//! The connection state behind [`super::remote_desktop`]: one
//! open handle per machine, one shared in-flight connection,
//! timeout extensions while work runs, and the error readings
//! that tell a paused machine from a deleted one (TS
//! `RemoteDesktopSandboxProvider.box`/`connect`/`recover`/`run`
//! in `remote-desktop-sandbox.ts`). Kept apart from
//! `remote_desktop.rs` only to stay under the line cap.

use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::computers::{CommandRequest, ComputerRef, PortableFile, SandboxError};
use crate::types::{AbortSignal, AdapterContext, BoxFuture};

use super::OnUnsafeStop;
use super::remote_desktop::{
    CommandResult, REMOTE_WORKSPACE, RemoteDesktop, RemoteDesktopSdk, RemoteEntry, RunOptions,
};
use super::workspace_shell::{FIND_ENTRY_FORMAT, parse_find_entries, shell_quote, workspace_path};

/// How long a hosted machine stays up untouched (TS
/// `sandboxIdleMs`): `SANDBOX_IDLE_MS` when it is at least 30 s,
/// else the 10-minute default.
pub fn sandbox_idle_ms() -> u64 {
    match std::env::var("SANDBOX_IDLE_MS")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok())
    {
        Some(raw) if raw.is_finite() && raw >= 30_000.0 => raw as u64,
        _ => 600_000,
    }
}

/// A third of the idle window, so a handle returned fresh
/// outlives the first periodic extension (TS `extendEveryMs`).
fn extend_every_ms() -> u64 {
    (sandbox_idle_ms() / 3).min(60_000)
}

const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 300_000;
const MAX_COMMAND_TIMEOUT_MS: u64 = 3_600_000;

fn valid_command_timeout(value: Option<f64>) -> Option<u64> {
    match value {
        Some(raw)
            if raw.is_finite()
                && raw.fract() == 0.0
                && raw > 0.0
                && raw <= MAX_COMMAND_TIMEOUT_MS as f64 =>
        {
            Some(raw as u64)
        }
        _ => None,
    }
}

/// The deployment's command timeout (TS `sandboxCommandTimeoutMs`).
pub fn sandbox_command_timeout_ms() -> u64 {
    let configured = std::env::var("SANDBOX_COMMAND_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<f64>().ok());
    if let Some(raw) = configured
        && raw.is_finite()
        && raw > MAX_COMMAND_TIMEOUT_MS as f64
    {
        return MAX_COMMAND_TIMEOUT_MS;
    }
    valid_command_timeout(configured).unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS)
}

/// A requested command timeout inside the allowed range, else
/// the deployment default (TS `boundedSandboxCommandTimeoutMs`).
pub fn bounded_sandbox_command_timeout_ms(requested: Option<u64>) -> u64 {
    valid_command_timeout(requested.map(|value| value as f64))
        .unwrap_or_else(sandbox_command_timeout_ms)
}

// How the SDKs report a sandbox that is not running. Sandboxes
// pause on timeout, so this usually means paused rather than
// deleted; only a failed resume proves the sandbox is gone.
const NOT_RUNNING_NAMES: [&str; 3] = [
    "SandboxNotFoundError",
    "SandboxNotRunningError",
    "SandboxUnreachableError",
];
const NOT_RUNNING_PHRASES: [&str; 3] = [
    "likely due to sandbox timeout",
    "killed or reached its end of life",
    "probably not running anymore",
];

fn contains_ci(haystack: &str, needle: &str) -> bool {
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

/// Whether the error means the machine is not running right now
/// (paused counts), worth one resume and a retry by the caller.
pub fn is_sandbox_not_running(error: &SandboxError) -> bool {
    match error {
        SandboxError::ComputerNotFound => true,
        SandboxError::UnsafeStop(_) => false,
        _ => {
            let message = error.to_string();
            NOT_RUNNING_NAMES.iter().any(|name| message.contains(name))
                || NOT_RUNNING_PHRASES
                    .iter()
                    .any(|phrase| contains_ci(&message, phrase))
        }
    }
}

/// Whether the error proves the machine no longer exists, so the
/// caller may replace it (TS `isSandboxGoneError` in
/// `sandbox-errors.ts`, mapped onto [`SandboxError`]).
pub fn is_sandbox_gone_error(error: &SandboxError) -> bool {
    if matches!(error, SandboxError::UnsafeStop(_)) {
        return false;
    }
    if matches!(error, SandboxError::ComputerNotFound) {
        return true;
    }
    let message = error.to_string();
    let lower = message.to_lowercase();
    // The same words from a live sandbox: a missing binary or a
    // missing file inside it.
    if lower.contains("command not found")
        || lower.contains("no such file")
        || lower
            .lines()
            .any(|line| line.starts_with("path ") && line.contains(" not found"))
    {
        return false;
    }
    if message.contains("SandboxNotFoundError") || message.contains("is being deleted") {
        return true;
    }
    // /sandbox [^:]{0,60}not found|sandbox [^:]{0,60}does not exist/i
    let mut from = 0;
    while let Some(at) = lower[from..].find("sandbox ") {
        let start = from + at + "sandbox ".len();
        let window: String = lower[start..]
            .chars()
            .take_while(|ch| *ch != ':')
            .take(60)
            .collect();
        if window.contains("not found") || window.contains("does not exist") {
            return true;
        }
        from = start;
    }
    false
}

pub(crate) fn is_template_missing(error: &SandboxError) -> bool {
    error.to_string().starts_with("404:")
}

fn is_being_killed(error: &SandboxError) -> bool {
    let message = error.to_string();
    message.contains("409") && contains_ci(&message, "kill")
}

/// The SDK's wording for a command that outlived its own
/// timeout (gRPC DeadlineExceeded).
fn command_deadline(error: &SandboxError) -> bool {
    let message = error.to_string();
    message.starts_with("deadline_exceeded") || message.contains("exceeding 'timeoutMs'")
}

/// An error that lets callers replace the sandbox (TS
/// `sandboxGoneError`).
fn sandbox_gone_error(label: &str, id: &str) -> SandboxError {
    SandboxError::Other(format!("{label} sandbox {id} is being deleted"))
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn random_uuid() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let mut hasher = Sha256::new();
        hasher.update(nanos.to_le_bytes());
        hasher.update(count.to_le_bytes());
        hasher.update(bytes);
        bytes.copy_from_slice(&hasher.finalize()[..16]);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = |slice: &[u8]| {
        slice
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    format!(
        "{}-{}-{}-{}-{}",
        hex(&bytes[0..4]),
        hex(&bytes[4..6]),
        hex(&bytes[6..8]),
        hex(&bytes[8..10]),
        hex(&bytes[10..16])
    )
}

pub(crate) fn check_aborted(context: &AdapterContext) -> Result<(), SandboxError> {
    if context.signal.is_aborted() {
        return Err(SandboxError::Other("aborted".to_owned()));
    }
    Ok(())
}

pub(crate) fn sandbox_id(computer: &ComputerRef) -> String {
    if computer.provider_ref.is_empty() {
        computer.id.clone()
    } else {
        computer.provider_ref.clone()
    }
}

/// One hosted provider's settings (TS the provider constructor's
/// config). The SDK client carries its own credentials.
pub struct RemoteDesktopConfig {
    pub id: String,
    pub label: String,
    pub template: String,
    pub fallback_template: Option<String>,
    /// Header carrying the sandbox's traffic token, where the
    /// provider's gateway requires one.
    pub traffic_access_header: Option<String>,
    /// Installs and serves the page tools; set only where they
    /// were verified on its computers.
    pub page_browser: bool,
    /// Recognizes this provider's command-timeout errors.
    pub is_timeout_error: Arc<dyn Fn(&SandboxError) -> bool + Send + Sync>,
    /// Told first when a command ends unconfirmed, before the
    /// machine is paused.
    pub on_unsafe_stop: Option<Arc<dyn OnUnsafeStop>>,
}

impl RemoteDesktopConfig {
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        template: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            template: template.into(),
            fallback_template: None,
            traffic_access_header: None,
            page_browser: false,
            is_timeout_error: Arc::new(|error| contains_ci(&error.to_string(), "timeout")),
            on_unsafe_stop: None,
        }
    }
}

/// The shared connection state: one open handle per machine,
/// one in-flight connection shared by concurrent callers (TS
/// the provider's `boxes`, `connections`, `lastTouchedAt`).
pub(crate) struct RemoteCore {
    pub(crate) config: RemoteDesktopConfig,
    pub(crate) sdk: Arc<dyn RemoteDesktopSdk>,
    pub(crate) boxes: std::sync::Mutex<HashMap<String, Arc<dyn RemoteDesktop>>>,
    pub(crate) connections: std::sync::Mutex<HashMap<String, ConnectionCell>>,
    pub(crate) last_touched_at: std::sync::Mutex<HashMap<String, u64>>,
}

type ConnectionCell = Arc<tokio::sync::OnceCell<Result<Arc<dyn RemoteDesktop>, SandboxError>>>;

impl RemoteCore {
    pub(crate) fn new(config: RemoteDesktopConfig, sdk: Arc<dyn RemoteDesktopSdk>) -> Self {
        Self {
            config,
            sdk,
            boxes: std::sync::Mutex::new(HashMap::new()),
            connections: std::sync::Mutex::new(HashMap::new()),
            last_touched_at: std::sync::Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn touch(&self, id: &str) {
        self.last_touched_at
            .lock()
            .unwrap()
            .insert(id.to_owned(), now_ms());
    }

    pub(crate) fn forget(&self, id: &str) {
        self.boxes.lock().unwrap().remove(id);
        self.connections.lock().unwrap().remove(id);
        self.last_touched_at.lock().unwrap().remove(id);
    }

    /// Drop a failed handle unless a reconnect has already
    /// replaced it.
    pub(crate) fn drop_handle(&self, id: &str, desktop: &Arc<dyn RemoteDesktop>) {
        let mut boxes = self.boxes.lock().unwrap();
        let replaced = boxes
            .get(id)
            .map(|current| !Arc::ptr_eq(current, desktop))
            .unwrap_or(false);
        if replaced {
            return;
        }
        boxes.remove(id);
        drop(boxes);
        self.last_touched_at.lock().unwrap().remove(id);
    }

    /// The open handle for a machine, extending its end time
    /// when it is due; reconnecting resumes it, or proves it
    /// gone.
    pub(crate) async fn box_for(
        &self,
        computer: &ComputerRef,
        resume: bool,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        let id = sandbox_id(computer);
        let existing = self.boxes.lock().unwrap().get(&id).cloned();
        if let Some(existing) = existing {
            let last_touched = self
                .last_touched_at
                .lock()
                .unwrap()
                .get(&id)
                .copied()
                .unwrap_or(0);
            // Fresh enough that the command keepalive's first
            // extension lands before the timeout.
            if !(resume && self.sdk.has_connect_running())
                && now_ms().saturating_sub(last_touched) < extend_every_ms()
            {
                return Ok(existing);
            }
            match existing.set_timeout(sandbox_idle_ms()).await {
                Ok(()) => {
                    self.touch(&id);
                    return Ok(existing);
                }
                Err(_) => {
                    // Paused, killed, mid-pause or past the plan's
                    // lifetime: the handle is unusable either way.
                    self.drop_handle(&id, &existing);
                }
            }
        }
        self.connect(&id, resume).await
    }

    /// One shared connection per machine: concurrent callers
    /// await the same attempt, and a stop during it fails every
    /// waiter.
    pub(crate) async fn connect(
        &self,
        id: &str,
        resume: bool,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        if let Some(cached) = self.boxes.lock().unwrap().get(id).cloned() {
            return Ok(cached);
        }
        let (cell, mine) = {
            let mut connections = self.connections.lock().unwrap();
            match connections.get(id) {
                Some(pending) => (pending.clone(), false),
                None => {
                    let cell: ConnectionCell = Arc::new(tokio::sync::OnceCell::new());
                    connections.insert(id.to_owned(), cell.clone());
                    (cell, true)
                }
            }
        };
        if !mine {
            while !cell.initialized() {
                tokio::task::yield_now().await;
            }
            return match cell.get() {
                Some(Ok(desktop)) => Ok(desktop.clone()),
                Some(Err(error)) => Err(error.clone()),
                None => Err(SandboxError::Other(
                    "computer connection stopped during teardown".to_owned(),
                )),
            };
        }
        let connected = if resume {
            self.sdk.connect(id, sandbox_idle_ms()).await
        } else if self.sdk.has_connect_running() {
            self.sdk.connect_running(id, sandbox_idle_ms()).await
        } else {
            self.sdk.connect(id, sandbox_idle_ms()).await
        };
        let connected = match connected {
            Ok(desktop) => desktop,
            Err(error) => {
                let error = if is_being_killed(&error) {
                    sandbox_gone_error(&self.config.label, id)
                } else {
                    error
                };
                let _ = cell.set(Err(error.clone()));
                self.remove_connection(id, &cell);
                return Err(error);
            }
        };
        let still_pending = self
            .connections
            .lock()
            .unwrap()
            .get(id)
            .map(|pending| Arc::ptr_eq(pending, &cell))
            .unwrap_or(false);
        if !still_pending {
            let error =
                SandboxError::Other("computer connection stopped during teardown".to_owned());
            let _ = cell.set(Err(error.clone()));
            return Err(error);
        }
        let registered_id = connected.id().to_owned();
        self.boxes
            .lock()
            .unwrap()
            .insert(registered_id.clone(), connected.clone());
        self.touch(&registered_id);
        let _ = cell.set(Ok(connected.clone()));
        self.remove_connection(id, &cell);
        Ok(connected)
    }

    fn remove_connection(&self, id: &str, cell: &ConnectionCell) {
        let mut connections = self.connections.lock().unwrap();
        let mine = connections
            .get(id)
            .map(|pending| Arc::ptr_eq(pending, cell))
            .unwrap_or(false);
        if mine {
            connections.remove(id);
        }
    }

    /// The provider answers for a paused sandbox the way it does
    /// for a deleted one. Resume it so callers keep the sandbox;
    /// the resume itself throws if the sandbox is really gone.
    /// The work is not repeated: it may have run.
    pub(crate) async fn recover(
        &self,
        computer: &ComputerRef,
        desktop: &Arc<dyn RemoteDesktop>,
        error: SandboxError,
    ) -> SandboxError {
        if !is_sandbox_not_running(&error) {
            return error;
        }
        let id = sandbox_id(computer);
        let (same_handle, has_box, has_connection) = {
            let boxes = self.boxes.lock().unwrap();
            let same = boxes
                .get(&id)
                .map(|current| Arc::ptr_eq(current, desktop))
                .unwrap_or(false);
            let has_box = boxes.contains_key(&id);
            drop(boxes);
            let has_connection = self.connections.lock().unwrap().contains_key(&id);
            (same, has_box, has_connection)
        };
        // stop() or destroy() forgot this handle on purpose;
        // resuming it would undo them.
        if !same_handle && !has_box && !has_connection {
            return SandboxError::Other("computer stopped during the request".to_owned());
        }
        self.drop_handle(&id, desktop);
        match self.connect(&id, false).await {
            Ok(_) => SandboxError::Other(
                "computer was not running and has been resumed; try again".to_owned(),
            ),
            Err(error) => error,
        }
    }

    /// Run work on the machine's handle, resuming it once when
    /// the work finds it not running.
    pub(crate) async fn use_desktop<T, F, Fut>(
        &self,
        computer: &ComputerRef,
        work: F,
    ) -> Result<T, SandboxError>
    where
        F: FnOnce(Arc<dyn RemoteDesktop>) -> Fut,
        Fut: Future<Output = Result<T, SandboxError>>,
    {
        let desktop = self.box_for(computer, false).await?;
        match work(desktop.clone()).await {
            Ok(value) => Ok(value),
            Err(error) => Err(self.recover(computer, &desktop, error).await),
        }
    }

    /// Pause first, then report, when a command's end is
    /// unconfirmed (TS `pauseAfterUnsafeCommand`).
    async fn pause_after_unsafe(
        &self,
        computer: &ComputerRef,
        cause: SandboxError,
    ) -> SandboxError {
        let id = sandbox_id(computer);
        if let Some(hook) = &self.config.on_unsafe_stop {
            hook.on_unsafe_stop(&id).await;
        }
        match self.sdk.pause(&id).await {
            Ok(()) => SandboxError::UnsafeStop(format!(
                "{} computer was paused after command termination failed; the command may remain suspended",
                self.config.label
            )),
            Err(_) => {
                let _ = cause;
                SandboxError::UnsafeStop(format!(
                    "{} command termination failed and the safety stop could not be completed; the computer may still be running",
                    self.config.label
                ))
            }
        }
    }

    /// Run a command, holding the sandbox awake throughout. A
    /// non-zero exit or the command's own deadline is a result,
    /// not an error.
    pub(crate) async fn run(
        &self,
        computer: &ComputerRef,
        command: &str,
        options: &RunOptions,
    ) -> Result<CommandResult, SandboxError> {
        let desktop = self.box_for(computer, false).await?;
        let timeout_ms = options.timeout_ms.unwrap_or(0);
        let result = while_awake(&desktop, desktop.run(command, options)).await;
        let result = match result {
            Ok(result) => Ok(result),
            Err(error) if (self.config.is_timeout_error)(&error) && command_deadline(&error) => {
                let message = format!("command timed out after {timeout_ms} ms\n");
                Ok(CommandResult {
                    exit_code: 124,
                    stdout: String::new(),
                    stderr: message.clone(),
                    error: Some(message),
                })
            }
            Err(error) if matches!(error, SandboxError::UnsafeStop(_)) => {
                Err(self.pause_after_unsafe(computer, error).await)
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(result) => Ok(result),
            Err(error) => Err(self.recover(computer, &desktop, error).await),
        }
    }

    /// Run a setup command under `bash -c` (the SDK's outer login
    /// shell can fail its logout hook under `set -e`, even after
    /// `exit 0`).
    pub(crate) async fn run_setup_command(
        &self,
        computer: &ComputerRef,
        command: &str,
        signal: Option<AbortSignal>,
        timeout_ms: u64,
    ) -> Result<CommandResult, SandboxError> {
        self.run(
            computer,
            &format!("bash -c {}", shell_quote(command)),
            &RunOptions {
                signal,
                timeout_ms: Some(timeout_ms),
                ..Default::default()
            },
        )
        .await
    }
}

/// A periodic timeout extension, stopped by dropping it. A
/// failed extension surfaces through the work itself once the
/// provider pauses the sandbox.
struct Extender {
    handle: Option<tokio::task::AbortHandle>,
}

impl Extender {
    fn stop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

impl Drop for Extender {
    fn drop(&mut self) {
        self.stop();
    }
}

fn extend_periodically(desktop: Arc<dyn RemoteDesktop>) -> Extender {
    let idle_ms = sandbox_idle_ms();
    let every = Duration::from_millis(extend_every_ms());
    let handle = tokio::spawn(async move {
        loop {
            tokio::time::sleep(every).await;
            let _ = desktop.set_timeout(idle_ms).await;
        }
    });
    Extender {
        handle: Some(handle.abort_handle()),
    }
}

/// The provider timeout is an absolute deadline that command
/// activity does not move.
async fn while_awake<T, F>(desktop: &Arc<dyn RemoteDesktop>, work: F) -> Result<T, SandboxError>
where
    F: Future<Output = Result<T, SandboxError>>,
{
    let mut extender = extend_periodically(desktop.clone());
    let result = work.await;
    extender.stop();
    result
}

/// Write files, then mode 700 for the executables (TS
/// `writeRemoteFiles`).
pub(crate) async fn write_remote_files(
    desktop: &Arc<dyn RemoteDesktop>,
    files: &[PortableFile],
    signal: Option<&AbortSignal>,
) -> Result<(), SandboxError> {
    if files.is_empty() {
        return Ok(());
    }
    let mut targets = Vec::with_capacity(files.len());
    for file in files {
        targets.push((
            workspace_path(REMOTE_WORKSPACE, &file.path)?,
            file.content.clone(),
        ));
    }
    desktop.write(targets, signal).await?;
    let executable: Vec<String> = files
        .iter()
        .filter(|file| file.executable)
        .map(|file| workspace_path(REMOTE_WORKSPACE, &file.path).map(|path| shell_quote(&path)))
        .collect::<Result<_, _>>()?;
    if !executable.is_empty() {
        desktop
            .run(
                &format!("chmod 700 -- {}", executable.join(" ")),
                &RunOptions {
                    signal: signal.cloned(),
                    ..Default::default()
                },
            )
            .await?;
    }
    Ok(())
}

/// Reading a large workspace can outlast the idle window, and
/// the provider pauses the sandbox mid-read when it does.
/// Extend the timeout until the reader finishes (TS
/// `keepingAwake`).
pub(crate) async fn keeping_awake<T, F>(
    desktop: &Arc<dyn RemoteDesktop>,
    work: F,
) -> Result<T, SandboxError>
where
    F: Future<Output = Result<T, SandboxError>>,
{
    let _ = desktop.set_timeout(sandbox_idle_ms()).await;
    while_awake(desktop, work).await
}

/// The argv a command runs as, with its unset variables removed
/// first (TS `sandboxCommandArgv`).
pub(crate) fn sandbox_command_argv(request: &CommandRequest) -> Vec<String> {
    if request.unset_env.is_empty() {
        return request.argv.clone();
    }
    let mut argv = vec!["env".to_owned()];
    for name in &request.unset_env {
        argv.push("-u".to_owned());
        argv.push(name.clone());
    }
    argv.push("--".to_owned());
    argv.extend(request.argv.iter().cloned());
    argv
}

/// Lists a folder with `find` for a provider whose API has no
/// file listing (TS `listRemoteEntries`).
pub async fn list_remote_entries<F>(run: &F, path: &str) -> Result<Vec<RemoteEntry>, SandboxError>
where
    F: Fn(String) -> BoxFuture<'static, Result<CommandResult, SandboxError>> + Send + Sync,
{
    let result = run(format!(
        "find {} -mindepth 1 -maxdepth 1 -printf '{}'",
        shell_quote(path),
        FIND_ENTRY_FORMAT
    ))
    .await?;
    if result.exit_code != 0 {
        let detail = result.stderr.trim();
        return Err(SandboxError::Other(if detail.is_empty() {
            format!("cannot list {path}")
        } else {
            detail.to_owned()
        }));
    }
    Ok(parse_find_entries(&result.stdout)?
        .into_iter()
        .map(|entry| RemoteEntry {
            name: entry.path,
            entry_type: Some(
                match entry.kind {
                    'f' => "file",
                    'd' => "dir",
                    _ => "other",
                }
                .to_owned(),
            ),
            size: entry.size,
            mode: entry.mode,
        })
        .collect())
}

/// A file's size and mode from `stat`, for a provider whose API
/// has no file info (TS `remoteEntryInfo`).
pub async fn remote_entry_info<F>(run: &F, path: &str) -> Result<RemoteEntry, SandboxError>
where
    F: Fn(String) -> BoxFuture<'static, Result<CommandResult, SandboxError>> + Send + Sync,
{
    let result = run(format!("stat -L -c '%s %a' -- {}", shell_quote(path))).await?;
    if result.exit_code != 0 {
        let detail = result.stderr.trim();
        return Err(SandboxError::Other(if detail.is_empty() {
            format!("no such file: {path}")
        } else {
            detail.to_owned()
        }));
    }
    let mut fields = result.stdout.split_whitespace();
    let size: u64 = fields
        .next()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0);
    let mode = fields
        .next()
        .and_then(|text| u32::from_str_radix(text, 8).ok())
        .unwrap_or(0);
    Ok(RemoteEntry {
        name: path.rsplit('/').next().unwrap_or(path).to_owned(),
        entry_type: Some("file".to_owned()),
        size,
        mode,
    })
}

/// The port a session URL names, or 0 where it names none (TS
/// `new URL(url).port` read as a number).
pub(crate) fn url_port(url: &str) -> i64 {
    let authority = url
        .split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if authority.starts_with('[') {
        return 0;
    }
    authority
        .rsplit(':')
        .next()
        .and_then(|port| port.parse().ok())
        .unwrap_or(0)
}
