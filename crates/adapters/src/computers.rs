//! TS source: ~/projects/rakazo/packages/adapter-kit/src/computers.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/interfaces.ts (SandboxProvider)
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/sandbox-errors.ts
//!
//! Rust twin of the computer/sandbox surface. TS async iterables (`execute`,
//! `exportWorkspace`, `importWorkspace`) become `Vec` results here; the fake
//! provider honors the same ordering. Optional TS methods are default trait
//! methods returning `None`/no-op, so providers opt in per method.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::types::{AbortSignal, AdapterContext, AdapterDescriptor, BoxFuture};

/// TS `ComputerSize` (contracts `ComputerSizeSchema`: standard | large | xlarge).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputerSize {
    #[default]
    Standard,
    Large,
    Xlarge,
}

impl ComputerSize {
    pub fn as_str(&self) -> &'static str {
        match self {
            ComputerSize::Standard => "standard",
            ComputerSize::Large => "large",
            ComputerSize::Xlarge => "xlarge",
        }
    }
}

/// TS `SandboxKind` is a non-empty string in contracts (`z.string().min(1)`).
pub type SandboxKind = String;

/// Provider machine errors (TS `SandboxFileTooLargeError` and friends).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SandboxError {
    #[error("computer file exceeds {max_bytes} bytes")]
    FileTooLarge { max_bytes: u64 },
    #[error("computer file not found")]
    FileNotFound,
    #[error("computer not found")]
    ComputerNotFound,
    #[error("Path escapes the computer workspace")]
    WorkspacePath,
    #[error("computer screen unavailable")]
    ScreenUnavailable,
    /// TS `BrowserStillRunningError`: the browser did not stop.
    #[error("browser still running")]
    BrowserStillRunning,
    /// TS `BrowserStoppedReleaseError`: the browser stopped
    /// but releasing its slot failed.
    #[error("browser stopped")]
    BrowserStoppedRelease,
    #[error("computer size unavailable: {0}")]
    SizeUnavailable(String),
    /// Supervisor refused provisioning at the space computer limit
    /// (HTTP 429 with the recognized limit detail, TS docker-sandbox).
    #[error("{0}")]
    ProvisionLimitReached(String),
    /// The computer is up but its system can no longer start programs
    /// (TS `SandboxDamagedError`): only Recover rebuilds it.
    #[error("This computer's system is damaged. Recover the computer to rebuild it.")]
    Damaged,
    /// The provider cannot confirm the computer stopped, so resuming
    /// it automatically is unsafe (TS `SandboxUnsafeStopError`).
    #[error("{0}")]
    UnsafeStop(String),
    #[error("{0}")]
    Other(String),
}

/// A file moved in or out of a computer (TS `PortableFile`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortableFile {
    pub path: String,
    pub content: Vec<u8>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

/// Bounds a workspace export may enforce up front, before copying anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceExportLimits {
    pub max_bytes: u64,
    pub max_files: u64,
}

/// A provider machine reference (TS `ComputerRef`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerRef {
    pub id: String,
    pub bot_id: String,
    pub kind: SandboxKind,
    pub provider_ref: String,
    /// True when the provider created an empty replacement rather than reconnecting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh: Option<bool>,
    /// True when this call started a stopped computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<bool>,
    /// Size the provider confirmed for this running machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<ComputerSize>,
    /// Size to start at when a call finds it stopped and wakes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_size: Option<ComputerSize>,
    /// True when the owning organization is on a free trial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<bool>,
    /// Runs on a provider account its owner connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_connection: Option<bool>,
}

/// TS `SandboxProvider.provision` request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ProvisionRequest {
    pub bot_id: String,
    pub home_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_kind: Option<SandboxKind>,
    /// When the saved workspace a replacement would restore was read from the computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saved_at: Option<String>,
    /// A size the provider cannot move to errors with `SizeUnavailable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<ComputerSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trial: Option<bool>,
    /// Owner's IANA time zone; values are not validated here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

/// Workspace directory operations for hosts without standard Unix tools.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub enum WorkspaceDirectoryRequest {
    Ensure { paths: Vec<String> },
    List,
    Remove { parent: String, names: Vec<String> },
}

/// One command to run on a computer (TS `CommandRequest`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CommandRequest {
    pub argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Run outside the workspace mount (mount/unmount maintenance).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outside_workspace: bool,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub env: std::collections::HashMap<String, String>,
    /// Remove these variables after all environment overlays.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unset_env: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pty: bool,
    /// Maximum wall-clock runtime before the command and descendants are terminated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// One piece of command output (TS `ProcessEvent`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProcessEvent {
    Stdout { data: String },
    Stderr { data: String },
    Exit { code: i32 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScreenView {
    Stream,
    Snapshot,
}

/// TS `ScreenRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRequest {
    pub view: ScreenView,
    /// Request a separately authorized control stream instead of the read-only viewer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub interactive: bool,
    /// Fences an interactive stream so an older lease cannot revoke its replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_token: Option<String>,
}

/// TS `TerminalRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalRequest {
    /// The active screen control token; a terminal exists only while held.
    pub control_token: String,
    /// Workspace-relative starting directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// An opened terminal (TS `connectTerminal` result).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSession {
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<String>,
    pub url: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SingleUseSignIn {
    pub screen: String,
}

/// An opened screen (TS `ScreenSession`). `close` flips the closed flag; the
/// real providers tear down their proxy connection there.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScreenSession {
    /// Provider credentials for the server proxy only; never return to clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<std::collections::HashMap<String, String>>,
    /// A `wss:` URL carrying one raw TCP connection to the screen's port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<String>,
    pub url: Option<String>,
    /// Set when the URL signs in with a code that works once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_use_sign_in: Option<SingleUseSignIn>,
    pub mime_type: String,
    #[serde(skip)]
    closed: Arc<AtomicBool>,
}

impl Default for ScreenSession {
    fn default() -> Self {
        Self {
            headers: None,
            tunnel: None,
            url: None,
            single_use_sign_in: None,
            mime_type: String::new(),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl ScreenSession {
    pub fn new(url: Option<String>, mime_type: impl Into<String>) -> Self {
        Self {
            url,
            mime_type: mime_type.into(),
            ..Self::default()
        }
    }

    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

/// One input sent to a computer screen (TS `ComputerInput`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ComputerInput {
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modifiers: Option<Vec<String>>,
    },
    Pointer {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
        #[serde(rename = "type")]
        pointer_type: String,
    },
    Clipboard {
        text: String,
    },
}

impl ComputerInput {
    /// The `kind` string the fake provider records (TS `action.kind`).
    pub fn kind_name(&self) -> &'static str {
        match self {
            ComputerInput::Key { .. } => "key",
            ComputerInput::Pointer { .. } => "pointer",
            ComputerInput::Clipboard { .. } => "clipboard",
        }
    }
}

/// One computer action: an input, or a named gesture (TS `ComputerAction`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ComputerAction {
    Key {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modifiers: Option<Vec<String>>,
    },
    Pointer {
        x: f64,
        y: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        button: Option<String>,
        #[serde(rename = "type")]
        pointer_type: String,
    },
    Clipboard {
        text: String,
    },
    Scroll {
        direction: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
    },
    Wait {
        ms: u64,
    },
    Open {
        path: String,
    },
    Launch {
        application: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
    Focus {
        application: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
    },
}

impl From<ComputerInput> for ComputerAction {
    fn from(input: ComputerInput) -> Self {
        match input {
            ComputerInput::Key { key, modifiers } => ComputerAction::Key { key, modifiers },
            ComputerInput::Pointer {
                x,
                y,
                button,
                pointer_type,
            } => ComputerAction::Pointer {
                x,
                y,
                button,
                pointer_type,
            },
            ComputerInput::Clipboard { text } => ComputerAction::Clipboard { text },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ObservationMime {
    Png,
    Jpeg,
}

impl ObservationMime {
    pub fn as_str(&self) -> &'static str {
        match self {
            ObservationMime::Png => "image/png",
            ObservationMime::Jpeg => "image/jpeg",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CursorPosition {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveWindow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// A captured frame of the computer screen (TS `ComputerObservation`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerObservation {
    pub frame_id: String,
    pub captured_at: String,
    pub mime_type: ObservationMime,
    pub image: Vec<u8>,
    pub width: u32,
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<CursorPosition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_window: Option<ActiveWindow>,
}

/// TS `ComputerActionRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerActionRequest {
    pub actions: Vec<ComputerAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settle_ms: Option<u64>,
}

/// TS `ComputerActionResult`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ComputerActionResult {
    pub completed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<ComputerObservation>,
}

/// One entry of a directory listing (TS `ComputerFileEntry`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComputerFileEntry {
    pub path: String,
    /// `file` | `dir`
    pub kind: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

/// Who currently controls the screen (TS `ControlLeaseRef`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlLeaseRef {
    pub lease_id: String,
    /// `user` | `bot`
    pub holder: String,
    pub fence: i64,
}

/// A saved machine image (TS `SnapshotRef`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRef {
    pub id: String,
    pub created_at: String,
}

/// What every computer of one kind can do (TS `SandboxCapabilities`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxCapabilities {
    pub graphical: bool,
    pub pty: bool,
    pub snapshots: bool,
    pub takeover: bool,
    pub persistent_home: bool,
    /// Distinct graphical screens for concurrent Team bots on one computer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_screen: Option<bool>,
}

/// A provider machine no stored computer points at (TS `UnreferencedMachine`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreferencedMachine {
    pub provider: String,
    pub machine_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub home_key: Option<String>,
}

/// A browser-only egress route installed on supporting images.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserEgressRoute {
    pub relay: String,
    pub ticket: String,
    pub hosts: Vec<String>,
}

/// Installs the run's browser-only route on an image that supports it.
pub type ConfigureBrowserEgress = Arc<
    dyn Fn(ComputerRef, BrowserEgressRoute, AdapterContext) -> BoxFuture<'static, bool>
        + Send
        + Sync,
>;

/// Native command environment of a computer without Unix tools (TS `environment`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeEnvironment {
    pub platform: String,
    pub home: String,
    pub shell: String,
}

/// State of background work on a computer (TS `inspectBackgroundWork`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackgroundWorkState {
    Active,
    #[default]
    Unknown,
    Idle,
}

/// Minimal page-browser command surface (TS `PageBrowserCommand` in web.ts;
/// full page-browser port is a Wave 6 follow-up).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageBrowserCommand {
    pub action: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PageBrowserResult {
    #[serde(default)]
    pub payload: Value,
}

/// TS `SandboxProvider` (interfaces.ts). Required methods are the TS-required
/// ones; optional TS methods are default methods returning `None`/no-op.
#[allow(async_fn_in_trait)]
pub trait SandboxProvider: Send + Sync {
    fn describe(&self) -> AdapterDescriptor<SandboxCapabilities>;

    /// Providers tied to one external desktop reject references belonging to another connection.
    fn owns_reference(&self, _kind: &str, _provider_ref: &str) -> Option<bool> {
        None
    }

    /// True when every running minute is billed, so the active-lifetime cap applies.
    fn bills_while_running(&self, _kind: &str) -> Option<bool> {
        None
    }

    /// Whether the provider keeps the computer's disk when it stops.
    async fn keeps_home(&self, _computer: &ComputerRef) -> Option<bool> {
        None
    }

    /// Workspace directory operations for hosts without the standard Unix tools.
    async fn workspace_directories(
        &self,
        _computer: &ComputerRef,
        _request: WorkspaceDirectoryRequest,
        _context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        None
    }

    /// Native command environment; `None` for providers with a fixed container environment.
    async fn environment(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<Option<NativeEnvironment>, SandboxError>> {
        None
    }

    /// Allocate or reconnect the computer, returning its reference before fallible setup.
    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError>;

    /// The kind provision() would return now, without starting anything.
    async fn provision_kind(
        &self,
        _home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        None
    }

    /// Whether provision() would start this home on a provider account its owner connected.
    async fn own_connection(&self, _home_key: &str) -> Option<Result<bool, SandboxError>> {
        None
    }

    /// Read-only probe: true only when the provider reports this exact reference running.
    async fn is_running(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        None
    }

    /// Read-only probe: true only when held stopped with its disk kept.
    async fn is_stopped(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        None
    }

    /// True only when this computer currently mounts the server's home directory.
    async fn has_mounted_home(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        None
    }

    /// Perform idempotent provider setup after the lifecycle captured the reference.
    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError>;

    /// Runs a command; events arrive in order, ending with `exit`.
    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError>;

    /// Cancel only this run's native commands.
    async fn cancel_run_work(
        &self,
        _computer: &ComputerRef,
        _computer_id: &str,
        _run_id: &str,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn inspect_background_work(
        &self,
        _computer: &ComputerRef,
        _marker_id: &str,
        _context: &AdapterContext,
    ) -> BackgroundWorkState {
        BackgroundWorkState::Unknown
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError>;

    /// Open a user shell bound to the current control lease.
    async fn connect_terminal(
        &self,
        _computer: &ComputerRef,
        _request: TerminalRequest,
        _context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        None
    }

    async fn set_screen_control(
        &self,
        _computer: &ComputerRef,
        _interactive: bool,
        _context: &AdapterContext,
        _control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError>;

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError>;

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError>;

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError>;

    /// Lists direct children of a stopped computer's folder without starting it.
    async fn list_stopped_files(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        None
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError>;

    async fn read_stopped_file(
        &self,
        _computer: &ComputerRef,
        _path: &str,
        _context: &AdapterContext,
        _max_bytes: u64,
        _saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        None
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError>;

    /// Exports the workspace files in path order.
    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError>;

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError>;

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError>;

    async fn keep_alive(&self, _computer: &ComputerRef) -> Result<(), SandboxError> {
        Ok(())
    }

    /// Drop a single-screen graphical claim for this bot.
    async fn release_screen(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Ok(())
    }

    /// Optional live browser on the same leased screen as observe/act.
    async fn page_browser(
        &self,
        _computer: &ComputerRef,
        _request: PageBrowserCommand,
        _context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        None
    }

    fn configure_browser_egress(&self) -> Option<ConfigureBrowserEgress> {
        None
    }

    /// Stops the computer, keeping its disk where the provider can.
    /// `discard_unsaved` says nothing on it can be read anymore.
    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError>;

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError>;

    /// Deletes a machine no stored computer points at, from its id alone.
    async fn delete_machine(
        &self,
        _machine: UnreferencedMachine,
        _signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computer_size_ordering_matches_contract_enum() {
        assert!(ComputerSize::Standard < ComputerSize::Large);
        assert!(ComputerSize::Large < ComputerSize::Xlarge);
        assert_eq!(
            serde_json::to_value(ComputerSize::Xlarge).unwrap(),
            serde_json::json!("xlarge")
        );
    }

    #[test]
    fn file_too_large_message_matches_ts() {
        assert_eq!(
            SandboxError::FileTooLarge { max_bytes: 10 }.to_string(),
            "computer file exceeds 10 bytes"
        );
    }
}
