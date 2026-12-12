//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/routes.ts
//! (the computer lifecycle the HTTP handlers drive)
//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/identity.ts
//! (managed-container identity checks)
//!
//! The computer operations behind one trait. The Docker
//! backend (docker.rs) talks to the daemon via bollard; the fake backend
//! keeps computers in memory and runs exec commands on the host, which is
//! the dev/test twin the assignment calls for (TS tests use a fake sandbox
//! provider the same way).
//!
//! Wave 7 completes the routes.ts control surface behind this trait:
//! browser, observe, actions, files, screen, screen-mode, terminal, input
//! and screen release. The fake backend implements all of them in memory
//! (files map, terminal sessions, screen slots with lease fences, a 1x1 PNG
//! placeholder observation). The Docker backend serves files through exec
//! (the TS python scripts) and drives the screen/browser paths through the
//! screens.ts desktop runtime port (ensure-screen shell commands, the
//! screen registry with lease fences, published screen/control URLs, and
//! the computer-control HTTP endpoint) in docker.rs. The
//! `BackendError::NotYetPorted` variant remains for routes.rs's 501
//! `{error, todo}` mapping, but no current backend path returns it.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::spec::{ComputerSpecConfig, MAX_DESKTOP_DISPLAY};

/// Boxed future for dyn trait-object methods.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Who a request acts for (TS `identityHeaders` in routes.ts).
#[derive(Clone, Debug, Default)]
pub struct ComputerIdentity {
    pub bot_id: Option<String>,
    pub space_id: Option<String>,
    pub screen_id: Option<String>,
    pub screen_lease_id: Option<String>,
}

/// TS `POST /computers` body plus resolved locale.
#[derive(Clone, Debug)]
pub struct CreateComputerRequest {
    pub bot_id: String,
    pub home_path: String,
    pub space_id: String,
    pub timezone: Option<String>,
    pub language: Option<String>,
}

/// One managed computer (TS Docker container labels + State.Running).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ComputerRecord {
    pub id: String,
    pub bot_id: String,
    pub space_id: String,
    pub image: String,
    pub running: bool,
}

/// TS `POST /computers` reply: `{id, image, resumed}` (+ `started` on resume).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateComputerOutcome {
    pub id: String,
    pub image: String,
    pub resumed: bool,
    pub started: Option<bool>,
}

/// One command to run on a computer (TS `POST /computers/:id/exec` body).
#[derive(Clone, Debug)]
pub struct ExecRequest {
    pub argv: Vec<String>,
    pub cwd: Option<String>,
    pub env: HashMap<String, String>,
    pub timeout_ms: Option<u64>,
}

/// Captured command result (TS `runContainerCommand`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecOutcome {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

/// One desktop action (TS `computerActionSchema` in supervisor-logic.ts).
/// Wire names are the TS JSON field names (`kind` tag plus camelCase fields).
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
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
        button: Option<PointerButton>,
        #[serde(rename = "type")]
        action_type: PointerActionType,
    },
    Clipboard {
        text: String,
    },
    Scroll {
        direction: ScrollDirection,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        amount: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        x: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        y: Option<f64>,
    },
    Wait {
        ms: f64,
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

/// TS pointer `button` enum (`left` | `right`).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PointerButton {
    Left,
    Right,
}

/// TS pointer `type` enum (`move` | `down` | `up` | `click`).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PointerActionType {
    Move,
    Down,
    Up,
    Click,
}

/// TS scroll `direction` enum (`up` | `down` | `left` | `right`).
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ScrollDirection {
    Up,
    Down,
    Left,
    Right,
}

impl ComputerAction {
    /// Stable kind name, for records and tests.
    pub fn kind_name(&self) -> &'static str {
        match self {
            ComputerAction::Key { .. } => "key",
            ComputerAction::Pointer { .. } => "pointer",
            ComputerAction::Clipboard { .. } => "clipboard",
            ComputerAction::Scroll { .. } => "scroll",
            ComputerAction::Wait { .. } => "wait",
            ComputerAction::Open { .. } => "open",
            ComputerAction::Launch { .. } => "launch",
            ComputerAction::Focus { .. } => "focus",
        }
    }
}

/// One validated page-browser command (TS `POST /computers/:id/browser`
/// discriminated union). Validation lives in routes.rs; the backend runs it
/// and answers with the helper's JSON reply value.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserRequest {
    /// `navigate` | `snapshot` | `purchase_check` | `act`.
    pub command: String,
    /// Navigate target URL.
    pub url: Option<String>,
    /// Computer-relative downloads folder (`downloads` field).
    pub downloads: Option<String>,
    /// Number of `act` / `purchase_check` steps supplied.
    pub action_count: usize,
    /// The full validated request body (TS `JSON.stringify(body)`), which
    /// the Docker backend forwards to the page-browser helper over exec
    /// stdin. `Value::Null` when a direct caller did not supply it; the
    /// Docker backend then synthesizes the command from the fields above.
    pub payload: serde_json::Value,
}

/// One screen capture (TS `parseObservation` in supervisor-logic.ts).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Observation {
    /// Base64-encoded PNG (TS `image` field).
    pub image: String,
    #[serde(rename = "mimeType")]
    pub mime_type: String,
    pub width: u64,
    pub height: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<CursorPosition>,
    #[serde(
        default,
        rename = "activeWindow",
        skip_serializing_if = "Option::is_none"
    )]
    pub active_window: Option<ActiveWindow>,
}

/// TS observation `cursor` (`{x, y}`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq)]
pub struct CursorPosition {
    pub x: i64,
    pub y: i64,
}

/// TS observation `activeWindow` (`{id, title?}`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ActiveWindow {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Result of applying desktop actions (TS `POST /computers/:id/actions`).
#[derive(Clone, Debug, PartialEq)]
pub struct ActionsOutcome {
    pub completed: usize,
    pub observation: Option<Observation>,
}

/// One workspace entry (TS `GET /computers/:id/files` list rows).
/// `executable` is present in JSON only when true, as in TS.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
pub struct FileEntry {
    pub path: String,
    /// `file` | `dir`.
    pub kind: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub executable: bool,
}

/// TS `SandboxInput` (computer-spec.ts): the pointer/key/clipboard input the
/// `/input` route drives through xdotool.
#[derive(Clone, Debug, PartialEq)]
pub enum SandboxInput {
    Key {
        key: String,
        modifiers: Option<Vec<String>>,
    },
    Pointer {
        x: f64,
        y: f64,
        button: Option<PointerButton>,
        action_type: PointerActionType,
    },
    Clipboard {
        text: String,
    },
}

/// Backend failures the routes map to TS-shaped HTTP errors.
#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum BackendError {
    #[error("computer not found")]
    NotFound,
    #[error("computer identity mismatch")]
    IdentityMismatch,
    #[error("missing computer identity")]
    MissingIdentity,
    #[error("computer is not running")]
    NotRunning,
    /// Screen/browser path the backend cannot serve yet. Routes answer
    /// 501 {error, todo} with this text. No current backend returns it:
    /// the Docker screen/browser paths are ported (docker.rs), kept so a
    /// future partial backend maps to the same 501 shape.
    #[error("{0}")]
    NotYetPorted(String),
    /// Screen lease fence refused the caller (supervisor-logic.ts
    /// `nextScreenIndex` messages: newer execution owns the screen, or the
    /// screen is still being released).
    #[error("{0}")]
    LeaseConflict(String),
    /// Terminal requested without an active control lease (TS exit 75,
    /// `TerminalControlReleasedError`): routes answer 409.
    #[error("screen control is not active")]
    ControlReleased,
    /// File read past `maxBytes` (TS exit 42): routes answer 413.
    #[error("{0}")]
    TooLarge(String),
    /// Workspace file or directory does not exist: file routes answer 404.
    #[error("{0}")]
    FileNotFound(String),
    #[error("{0}")]
    Other(String),
}

impl BackendError {
    /// The `stderr` text the exec route returns (with code 1) for a failed
    /// managed-container lookup, mirroring routes.ts.
    pub fn message(&self) -> String {
        self.to_string()
    }
}

/// Parse a screen lease id (`${runId}:${fence}`) into owner and fence
/// (TS `parseScreenLeaseId` in @rakazo/core/node/screen-lease.ts).
/// Unparseable ids keep the whole string as owner with fence 0.
pub fn parse_screen_lease_id(lease_id: &str) -> (String, i64) {
    let Some(separator) = lease_id.rfind(':') else {
        return (lease_id.to_string(), 0);
    };
    if separator == 0 {
        return (lease_id.to_string(), 0);
    }
    let fence_raw = &lease_id[separator + 1..];
    let fence: i64 = match fence_raw.parse() {
        Ok(fence) if fence >= 0 => fence,
        _ => return (lease_id.to_string(), 0),
    };
    (lease_id[..separator].to_string(), fence)
}

/// TS `canTakeScreenLease`: a newer fence (higher counter) takes the screen.
pub fn can_take_screen_lease(existing: Option<&str>, incoming: Option<&str>) -> bool {
    let Some(incoming) = incoming else {
        return false;
    };
    let Some(existing) = existing else {
        return true;
    };
    if existing == incoming {
        return true;
    }
    parse_screen_lease_id(incoming).1 > parse_screen_lease_id(existing).1
}

/// TS `canReleaseScreenLease`: only the owning run at its fence or later
/// releases; a missing fence on either side releases.
pub fn can_release_screen_lease(existing: Option<&str>, incoming: Option<&str>) -> bool {
    let (Some(existing), Some(incoming)) = (existing, incoming) else {
        return true;
    };
    if existing == incoming {
        return true;
    }
    let (current_owner, current_fence) = parse_screen_lease_id(existing);
    let (next_owner, next_fence) = parse_screen_lease_id(incoming);
    next_owner == current_owner && next_fence >= current_fence
}

/// TS `normalizeWorkspaceRelative` (supervisor-logic.ts): backslashes become
/// slashes, leading slashes and `.` segments drop, and any `..` segment
/// escapes the workspace.
pub fn normalize_workspace_relative(value: &str) -> Result<String, BackendError> {
    let normalized = value.replace('\\', "/");
    let normalized = normalized.trim_start_matches('/');
    let segments: Vec<&str> = normalized
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.contains(&"..") {
        return Err(BackendError::Other(
            "path escapes the computer workspace".to_string(),
        ));
    }
    Ok(segments.join("/"))
}

/// TS `workspaceTarget`: the container path for a normalized relative path.
pub fn workspace_target(relative: &str) -> String {
    if relative.is_empty() {
        "/home/rakazo".to_string()
    } else {
        format!("/home/rakazo/{relative}")
    }
}

/// Fake screen base URL with the TS `screenUrlWithToken` shape
/// (`/embed.html?path=websockify?token=<token>`, URL-encoded parameter).
pub fn screen_url_with_token(token: &str) -> String {
    format!("http://127.0.0.1:6080/embed.html?path=websockify%3Ftoken%3D{token}")
}

/// The 1x1 transparent PNG the fake backend returns as its screenshot.
const PLACEHOLDER_PNG_BASE64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8Xw8AAwMCAO+ip1sAAAAASUVORK5CYII=";

fn placeholder_png_base64() -> String {
    match BASE64.decode(PLACEHOLDER_PNG_BASE64) {
        Ok(bytes) => BASE64.encode(bytes),
        Err(_) => PLACEHOLDER_PNG_BASE64.to_string(),
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Computer operations the supervisor HTTP surface needs. Every
/// reference parameter shares the returned future's lifetime `'a`.
pub trait ComputerBackend: Send + Sync {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>>;
    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>>;
    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>>;
    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize>;
    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>>;
    /// Run one page-browser command (TS `POST /computers/:id/browser`) and
    /// return the helper reply JSON. Invalid-request validation is the
    /// route's job; execution failures surface as `Err` for the fallback reply.
    fn browser<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: BrowserRequest,
    ) -> BoxFuture<'a, Result<serde_json::Value, BackendError>>;
    /// Capture the screen (TS `POST /computers/:id/observe`).
    fn observe<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<Observation, BackendError>>;
    /// Apply desktop actions, reporting completion and (unless the route
    /// asked to skip it) a fresh observation (TS `POST /computers/:id/actions`).
    fn actions<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        actions: Vec<ComputerAction>,
        observe: bool,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<ActionsOutcome, BackendError>>;
    /// List one workspace directory (TS `GET /computers/:id/files` list mode).
    /// `relative` is the raw query path; backends normalize it.
    fn list_files<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, BackendError>>;
    /// Read one workspace file (TS `GET /computers/:id/files?mode=read`).
    fn read_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, BackendError>>;
    /// Write one workspace file (TS `POST /computers/:id/files`).
    fn write_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        content: Vec<u8>,
        executable: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    /// Ensure the screen and return its redirect URL (TS
    /// `GET /computers/:id/screen`).
    fn get_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<String, BackendError>>;
    /// Switch interactive/control mode and return the screen URL
    /// (TS `POST /computers/:id/screen-mode`). `revoke_control` is the raw
    /// `revokeControl` field: `Some(false)` keeps an interactive grant when
    /// going non-interactive.
    fn set_screen_mode<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        interactive: bool,
        control_token: Option<String>,
        revoke_control: Option<bool>,
    ) -> BoxFuture<'a, Result<String, BackendError>>;
    /// Start a terminal session on the controlled screen and return its URL
    /// (TS `POST /computers/:id/terminal`). `cwd` is the raw request path.
    fn terminal<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        control_token: &'a str,
        cwd: &'a str,
    ) -> BoxFuture<'a, Result<String, BackendError>>;
    /// Send one input event (TS `POST /computers/:id/input`).
    fn input<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        input: SandboxInput,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
    /// Release the screen lease (TS `DELETE /computers/:id/screen`).
    /// `preserve_screen` is the warm-release header already combined with
    /// `!cancel_run_work` by the route.
    fn release_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        cancel_run_work: bool,
        preserve_screen: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>>;
}

/// Shared identity gate (TS `managedContainer` in identity.ts): the bot and
/// space headers must be present and match the computer's labels.
fn check_identity(
    record_bot: &str,
    record_space: &str,
    identity: &ComputerIdentity,
) -> Result<(), BackendError> {
    let (Some(bot_id), Some(space_id)) = (&identity.bot_id, &identity.space_id) else {
        return Err(BackendError::MissingIdentity);
    };
    if bot_id != record_bot || space_id != record_space {
        return Err(BackendError::IdentityMismatch);
    }
    Ok(())
}

/// One stored workspace file (fake backend files map).
#[derive(Clone, Debug)]
struct FakeFile {
    content: Vec<u8>,
    executable: bool,
}

/// One assigned screen slot (TS `ScreenAssignment` in supervisor-logic.ts).
/// `idle_at` is tracked for parity with the TS idle-close timers; the
/// background close itself is deferred with screens.ts.
#[allow(dead_code)]
#[derive(Clone, Debug)]
struct FakeScreen {
    index: usize,
    lease_id: Option<String>,
    view_token: Option<String>,
    releasing: bool,
    controlled: bool,
    control_token: Option<String>,
    idle_at: Option<u64>,
}

/// One started terminal session. `echo` is the working directory the fake
/// terminal "starts in" (its container target path), so tests can verify
/// the session recorded the request without a real PTY.
#[derive(Clone, Debug)]
struct FakeTerminalSession {
    #[allow(dead_code)]
    control_token: String,
    echo: String,
}

/// `clipboard` mirrors the last clipboard action like the real X clipboard;
/// nothing reads it back in the fake yet.
#[allow(dead_code)]
struct FakeComputer {
    record: ComputerRecord,
    files: HashMap<String, FakeFile>,
    screens: HashMap<String, FakeScreen>,
    terminals: HashMap<String, FakeTerminalSession>,
    cursor: (i64, i64),
    clipboard: String,
    current_url: Option<String>,
    applied_actions: Vec<&'static str>,
}

/// In-memory backend for tests and Docker-less development.
pub struct FakeBackend {
    computers: Mutex<HashMap<String, FakeComputer>>,
    next_id: AtomicU64,
    screen_limit: usize,
}

impl Default for FakeBackend {
    fn default() -> Self {
        Self {
            computers: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(0),
            screen_limit: MAX_DESKTOP_DISPLAY.max(0) as usize,
        }
    }
}

impl FakeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cap simultaneous screens per computer (TS `teamScreenLimit`).
    pub fn with_screen_limit(screen_limit: usize) -> Self {
        Self {
            screen_limit,
            ..Self::default()
        }
    }

    /// The echo recorded for one terminal session token, if it exists.
    pub fn terminal_echo(&self, terminal_token: &str) -> Option<String> {
        let map = self.computers.lock().unwrap();
        map.values()
            .find_map(|c| c.terminals.get(terminal_token).map(|s| s.echo.clone()))
    }

    /// Kind names of actions/input the fake applied to one computer.
    pub fn applied_action_kinds(&self, id: &str) -> Vec<&'static str> {
        let map = self.computers.lock().unwrap();
        map.get(id)
            .map(|c| c.applied_actions.clone())
            .unwrap_or_default()
    }

    fn find_by_bot(&self, bot_id: &str) -> Option<ComputerRecord> {
        self.computers
            .lock()
            .unwrap()
            .values()
            .find(|c| c.record.bot_id == bot_id)
            .map(|c| c.record.clone())
    }
}

/// TS screen key: the request's screen id, else the bot, else the computer.
pub(crate) fn screen_key(computer_id: &str, identity: &ComputerIdentity) -> String {
    identity
        .screen_id
        .clone()
        .or_else(|| identity.bot_id.clone())
        .unwrap_or_else(|| computer_id.to_string())
}

impl FakeComputer {
    /// Port of `nextScreenIndex` (supervisor-logic.ts): reuse the slot when
    /// present (fencing older leases, adopting newer ones), else allocate
    /// the lowest free index under the limit.
    fn ensure_screen(
        &mut self,
        key: &str,
        lease_id: Option<&str>,
        screen_limit: usize,
    ) -> Result<usize, BackendError> {
        if let Some(slot) = self.screens.get_mut(key) {
            if slot.releasing {
                return Err(BackendError::LeaseConflict(
                    "This Team Computer screen is still being released.".to_string(),
                ));
            }
            if let Some(lease) = lease_id.filter(|lease| !lease.is_empty()) {
                if !can_take_screen_lease(slot.lease_id.as_deref(), Some(lease)) {
                    return Err(BackendError::LeaseConflict(
                        "This Team Computer screen is owned by a newer execution.".to_string(),
                    ));
                }
                if slot.lease_id.as_deref() != Some(lease) {
                    slot.lease_id = Some(lease.to_string());
                    slot.idle_at = None;
                }
            }
            if slot.view_token.is_none() {
                slot.view_token = Some(Uuid::new_v4().to_string());
            }
            return Ok(slot.index);
        }
        let used: Vec<usize> = self.screens.values().map(|slot| slot.index).collect();
        let index = (0..screen_limit)
            .find(|candidate| !used.contains(candidate))
            .ok_or_else(|| {
                BackendError::Other(format!(
                    "This Team Computer cannot allocate another screen (limit {screen_limit})."
                ))
            })?;
        self.screens.insert(
            key.to_string(),
            FakeScreen {
                index,
                lease_id: lease_id
                    .filter(|lease| !lease.is_empty())
                    .map(str::to_string),
                view_token: Some(Uuid::new_v4().to_string()),
                releasing: false,
                controlled: false,
                control_token: None,
                idle_at: (lease_id.is_none() || lease_id == Some("")).then(now_ms),
            },
        );
        Ok(index)
    }

    fn observation(&self) -> Observation {
        Observation {
            image: placeholder_png_base64(),
            mime_type: "image/png".to_string(),
            width: 1280,
            height: 800,
            cursor: Some(CursorPosition {
                x: self.cursor.0,
                y: self.cursor.1,
            }),
            active_window: None,
        }
    }

    fn apply_action(&mut self, action: &ComputerAction) -> Result<(), BackendError> {
        self.applied_actions.push(action.kind_name());
        match action {
            ComputerAction::Pointer {
                x, y, action_type, ..
            } => {
                if *action_type != PointerActionType::Up {
                    self.cursor = (x.round() as i64, y.round() as i64);
                }
            }
            ComputerAction::Clipboard { text } => {
                self.clipboard = text.clone();
            }
            ComputerAction::Scroll {
                x: Some(x),
                y: Some(y),
                ..
            } => {
                self.cursor = (x.round() as i64, y.round() as i64);
            }
            // TS converts non-URL paths through workspaceTarget; keep the
            // same escape validation, record nothing else in memory.
            ComputerAction::Open { path } if !path.contains("://") => {
                normalize_workspace_relative(path)?;
            }
            ComputerAction::Open { .. } => {}
            _ => {}
        }
        Ok(())
    }

    fn list_entries(&self, relative: &str) -> Result<Vec<FileEntry>, BackendError> {
        let mut entries: BTreeMap<String, FileEntry> = BTreeMap::new();
        for (key, file) in &self.files {
            let rest = if relative.is_empty() {
                key.as_str()
            } else {
                let Some(rest) = key
                    .strip_prefix(relative)
                    .and_then(|rest| rest.strip_prefix('/'))
                else {
                    continue;
                };
                rest
            };
            let Some((head, _tail)) = rest.split_once('/') else {
                let path = if relative.is_empty() {
                    key.clone()
                } else {
                    format!("{relative}/{rest}")
                };
                entries.insert(
                    path.clone(),
                    FileEntry {
                        path,
                        kind: "file".to_string(),
                        size: file.content.len() as u64,
                        executable: file.executable,
                    },
                );
                continue;
            };
            let path = if relative.is_empty() {
                head.to_string()
            } else {
                format!("{relative}/{head}")
            };
            entries.insert(
                path.clone(),
                FileEntry {
                    path,
                    kind: "dir".to_string(),
                    // TS reports the OS directory size; the fake has no
                    // directory inode, so it reports 0 (documented divergence).
                    size: 0,
                    executable: false,
                },
            );
        }
        if !relative.is_empty() && entries.is_empty() {
            return Err(BackendError::FileNotFound(
                "directory not found".to_string(),
            ));
        }
        Ok(entries.into_values().collect())
    }
}

impl ComputerBackend for FakeBackend {
    fn create<'a>(
        &'a self,
        spec: &'a ComputerSpecConfig,
        request: CreateComputerRequest,
    ) -> BoxFuture<'a, Result<CreateComputerOutcome, BackendError>> {
        Box::pin(async move {
            if let Some(existing) = self.find_by_bot(&request.bot_id) {
                // Resume semantics (routes.ts): same bot + space reuses the
                // computer and starts it when stopped.
                let mut map = self.computers.lock().unwrap();
                let entry = map.get_mut(&existing.id).expect("found above");
                let started = !entry.record.running;
                entry.record.running = true;
                return Ok(CreateComputerOutcome {
                    id: existing.id.clone(),
                    image: spec.image.clone(),
                    resumed: true,
                    started: Some(started),
                });
            }
            let n = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
            let id = format!("fake-{n:04}");
            let record = ComputerRecord {
                id: id.clone(),
                bot_id: request.bot_id,
                space_id: request.space_id,
                image: spec.image.clone(),
                running: true,
            };
            self.computers.lock().unwrap().insert(
                id.clone(),
                FakeComputer {
                    record,
                    files: HashMap::new(),
                    screens: HashMap::new(),
                    terminals: HashMap::new(),
                    cursor: (0, 0),
                    clipboard: String::new(),
                    current_url: None,
                    applied_actions: Vec::new(),
                },
            );
            Ok(CreateComputerOutcome {
                id,
                image: spec.image.clone(),
                resumed: false,
                started: None,
            })
        })
    }

    fn get<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<ComputerRecord, BackendError>> {
        Box::pin(async move {
            let map = self.computers.lock().unwrap();
            let entry = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            Ok(entry.record.clone())
        })
    }

    fn list<'a>(&'a self, identity: &'a ComputerIdentity) -> BoxFuture<'a, Vec<ComputerRecord>> {
        Box::pin(async move {
            let map = self.computers.lock().unwrap();
            let mut records: Vec<ComputerRecord> = map
                .values()
                .filter(|c| {
                    identity
                        .bot_id
                        .as_ref()
                        .is_none_or(|b| *b == c.record.bot_id)
                        && identity
                            .space_id
                            .as_ref()
                            .is_none_or(|s| *s == c.record.space_id)
                })
                .map(|c| c.record.clone())
                .collect();
            records.sort_by(|a, b| a.id.cmp(&b.id));
            records
        })
    }

    fn count_for_space<'a>(&'a self, space_id: &'a str) -> BoxFuture<'a, usize> {
        Box::pin(async move {
            self.computers
                .lock()
                .unwrap()
                .values()
                .filter(|c| c.record.space_id == space_id)
                .count()
        })
    }

    fn stop<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let mut map = self.computers.lock().unwrap();
            let entry = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            entry.record.running = false;
            Ok(())
        })
    }

    fn delete<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let mut map = self.computers.lock().unwrap();
            let entry = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
            map.remove(id);
            Ok(())
        })
    }

    fn exec<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: ExecRequest,
    ) -> BoxFuture<'a, Result<ExecOutcome, BackendError>> {
        Box::pin(async move {
            {
                let map = self.computers.lock().unwrap();
                let entry = map.get(id).ok_or(BackendError::NotFound)?;
                check_identity(&entry.record.bot_id, &entry.record.space_id, identity)?;
                if !entry.record.running {
                    return Err(BackendError::NotRunning);
                }
            }
            // The fake runs the command on the supervisor host so local dev
            // and tests exercise real argv/cwd/env/timeout handling.
            let argv = if request.argv.is_empty() {
                vec!["/bin/echo".to_string(), "ready".to_string()]
            } else {
                request.argv.clone()
            };
            let (program, args) = argv.split_first().expect("non-empty argv");
            let mut command = tokio::process::Command::new(program);
            command.args(args);
            if let Some(cwd) = &request.cwd {
                command.current_dir(cwd);
            }
            for (key, value) in &request.env {
                command.env(key, value);
            }
            command.stdin(std::process::Stdio::null());
            let timeout = Duration::from_millis(request.timeout_ms.unwrap_or(300_000));
            match tokio::time::timeout(timeout, command.output()).await {
                Ok(Ok(output)) => Ok(ExecOutcome {
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                    code: output.status.code().unwrap_or(1),
                }),
                Ok(Err(e)) => Ok(ExecOutcome {
                    stdout: String::new(),
                    stderr: e.to_string(),
                    code: 1,
                }),
                Err(_) => Ok(ExecOutcome {
                    stdout: String::new(),
                    stderr: "command timed out".to_string(),
                    code: 1,
                }),
            }
        })
    }

    fn browser<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        request: BrowserRequest,
    ) -> BoxFuture<'a, Result<serde_json::Value, BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            // Fake page-browser replies: minimal documented stand-ins for the
            // rakazo-page-browser helper JSON (ok + command facts).
            Ok(match request.command.as_str() {
                "navigate" => {
                    let url = request.url.clone().unwrap_or_default();
                    computer.current_url = Some(url.clone());
                    serde_json::json!({ "ok": true, "url": url })
                }
                "snapshot" => serde_json::json!({
                    "ok": true,
                    "url": computer.current_url.as_deref().unwrap_or("about:blank"),
                    "text": "",
                }),
                "purchase_check" => serde_json::json!({ "ok": true, "requiresApproval": false }),
                "act" => serde_json::json!({ "ok": true, "completed": request.action_count }),
                other => {
                    return Err(BackendError::Other(format!(
                        "Page browser unavailable or interrupted: unknown command {other}"
                    )));
                }
            })
        })
    }

    fn observe<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<Observation, BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            Ok(computer.observation())
        })
    }

    fn actions<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        actions: Vec<ComputerAction>,
        observe: bool,
        settle_ms: u64,
    ) -> BoxFuture<'a, Result<ActionsOutcome, BackendError>> {
        Box::pin(async move {
            // The fake applies steps in memory; waits/settle are recorded,
            // not slept (TS fallback sleeps waitMs capped at 5s).
            let _ = settle_ms;
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            for action in &actions {
                computer.apply_action(action)?;
            }
            Ok(ActionsOutcome {
                completed: actions.len(),
                observation: observe.then(|| computer.observation()),
            })
        })
    }

    fn list_files<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
    ) -> BoxFuture<'a, Result<Vec<FileEntry>, BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let map = self.computers.lock().unwrap();
            let computer = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.list_entries(&relative)
        })
    }

    fn read_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        max_bytes: Option<u64>,
    ) -> BoxFuture<'a, Result<Vec<u8>, BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let map = self.computers.lock().unwrap();
            let computer = map.get(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            let file = computer
                .files
                .get(&relative)
                .ok_or_else(|| BackendError::FileNotFound("file not found".to_string()))?;
            if let Some(max) = max_bytes.filter(|max| file.content.len() as u64 > *max) {
                return Err(BackendError::TooLarge(format!(
                    "computer file exceeds {max} bytes"
                )));
            }
            Ok(file.content.clone())
        })
    }

    fn write_file<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        relative: &'a str,
        content: Vec<u8>,
        executable: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let relative = normalize_workspace_relative(relative)?;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            if relative.is_empty() {
                return Err(BackendError::Other(
                    "cannot write the workspace root as a file".to_string(),
                ));
            }
            // Mirror the container filesystem: a file cannot be a directory
            // prefix, nor live under another file.
            let as_dir_prefix = format!("{relative}/");
            if computer
                .files
                .keys()
                .any(|key| key.starts_with(&as_dir_prefix))
            {
                return Err(BackendError::Other(format!(
                    "path is a directory: {relative}"
                )));
            }
            let mut segments = relative.split('/').peekable();
            let mut prefix = String::new();
            while let Some(segment) = segments.next() {
                if segments.peek().is_none() {
                    break;
                }
                prefix = if prefix.is_empty() {
                    segment.to_string()
                } else {
                    format!("{prefix}/{segment}")
                };
                if computer.files.contains_key(&prefix) {
                    return Err(BackendError::Other(format!(
                        "path parent is a file: {prefix}"
                    )));
                }
            }
            computer.files.insert(
                relative,
                FakeFile {
                    content,
                    executable,
                },
            );
            Ok(())
        })
    }

    fn get_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            let slot = computer.screens.get(&key).expect("ensured above");
            let token = slot.view_token.clone().unwrap_or_default();
            Ok(screen_url_with_token(&token))
        })
    }

    fn set_screen_mode<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        interactive: bool,
        control_token: Option<String>,
        revoke_control: Option<bool>,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            // TS calls setInteractiveScreen when interactive or revoke !== false.
            if interactive || revoke_control != Some(false) {
                let slot = computer.screens.get_mut(&key).expect("ensured above");
                if interactive {
                    slot.controlled = true;
                    slot.control_token = control_token.clone();
                } else {
                    slot.controlled = false;
                    slot.control_token = None;
                    slot.idle_at = Some(now_ms());
                }
            }
            let slot = computer.screens.get(&key).expect("ensured above");
            let token = if interactive {
                control_token.unwrap_or_default()
            } else {
                slot.view_token.clone().unwrap_or_default()
            };
            Ok(screen_url_with_token(&token))
        })
    }

    fn terminal<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        control_token: &'a str,
        cwd: &'a str,
    ) -> BoxFuture<'a, Result<String, BackendError>> {
        Box::pin(async move {
            let target = workspace_target(&normalize_workspace_relative(cwd)?);
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            let active = {
                let slot = computer.screens.get(&key).expect("ensured above");
                slot.controlled && slot.control_token.as_deref() == Some(control_token)
            };
            if !active {
                return Err(BackendError::ControlReleased);
            }
            let terminal_token = Uuid::new_v4().to_string();
            computer.terminals.insert(
                terminal_token.clone(),
                FakeTerminalSession {
                    control_token: control_token.to_string(),
                    echo: target,
                },
            );
            Ok(screen_url_with_token(&terminal_token))
        })
    }

    fn input<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        input: SandboxInput,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let limit = self.screen_limit;
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            computer.ensure_screen(&key, lease.as_deref(), limit)?;
            let action = match input {
                SandboxInput::Key { key, modifiers } => ComputerAction::Key { key, modifiers },
                SandboxInput::Pointer {
                    x,
                    y,
                    button,
                    action_type,
                } => ComputerAction::Pointer {
                    x,
                    y,
                    button,
                    action_type,
                },
                SandboxInput::Clipboard { text } => ComputerAction::Clipboard { text },
            };
            computer.apply_action(&action)
        })
    }

    fn release_screen<'a>(
        &'a self,
        id: &'a str,
        identity: &'a ComputerIdentity,
        cancel_run_work: bool,
        preserve_screen: bool,
    ) -> BoxFuture<'a, Result<(), BackendError>> {
        Box::pin(async move {
            let key = screen_key(id, identity);
            let lease = identity.screen_lease_id.clone();
            let mut map = self.computers.lock().unwrap();
            let computer = map.get_mut(id).ok_or(BackendError::NotFound)?;
            check_identity(&computer.record.bot_id, &computer.record.space_id, identity)?;
            // TS `releaseAssignedScreen`: a lease that cannot release leaves
            // the slot untouched (the newer fence owns the screen) and the
            // route still answers ok.
            let releasable = match computer.screens.get(&key) {
                None => false,
                Some(slot) => can_release_screen_lease(slot.lease_id.as_deref(), lease.as_deref()),
            };
            if !releasable {
                return Ok(());
            }
            if preserve_screen && !cancel_run_work {
                // Warm release: keep the slot and its view token, drop control.
                if let Some(slot) = computer.screens.get_mut(&key) {
                    slot.releasing = false;
                    slot.controlled = false;
                    slot.control_token = None;
                    slot.idle_at = Some(now_ms());
                }
            } else if cancel_run_work {
                computer.screens.remove(&key);
            } else if let Some(slot) = computer.screens.get_mut(&key) {
                // Ordinary release stops the transports and retains the
                // browser slot warm, but the next ensure mints a new view
                // token (TS teardownReleasedScreen retainBrowser).
                slot.releasing = false;
                slot.controlled = false;
                slot.control_token = None;
                slot.view_token = None;
                slot.idle_at = Some(now_ms());
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(bot: &str, space: &str) -> ComputerIdentity {
        ComputerIdentity {
            bot_id: Some(bot.to_string()),
            space_id: Some(space.to_string()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn fake_lifecycle_and_identity() {
        let backend = FakeBackend::new();
        let spec = ComputerSpecConfig::from_env(&|_| None, &[]).unwrap();
        let created = backend
            .create(
                &spec,
                CreateComputerRequest {
                    bot_id: "bot-1".into(),
                    home_path: "/data/homes/bot-1".into(),
                    space_id: "space-1".into(),
                    timezone: None,
                    language: None,
                },
            )
            .await
            .unwrap();
        assert!(!created.resumed);
        let id = created.id.clone();

        // Second create for the same bot resumes.
        let resumed = backend
            .create(
                &spec,
                CreateComputerRequest {
                    bot_id: "bot-1".into(),
                    home_path: "/data/homes/bot-1".into(),
                    space_id: "space-1".into(),
                    timezone: None,
                    language: None,
                },
            )
            .await
            .unwrap();
        assert!(resumed.resumed);
        assert_eq!(resumed.id, id);

        // Wrong space is an identity mismatch.
        assert_eq!(
            backend.get(&id, &identity("bot-1", "other")).await,
            Err(BackendError::IdentityMismatch)
        );
        // Missing headers are a missing identity.
        assert_eq!(
            backend.get(&id, &ComputerIdentity::default()).await,
            Err(BackendError::MissingIdentity)
        );

        backend
            .stop(&id, &identity("bot-1", "space-1"))
            .await
            .unwrap();
        assert!(
            !backend
                .get(&id, &identity("bot-1", "space-1"))
                .await
                .unwrap()
                .running
        );

        backend
            .delete(&id, &identity("bot-1", "space-1"))
            .await
            .unwrap();
        assert_eq!(
            backend.get(&id, &identity("bot-1", "space-1")).await,
            Err(BackendError::NotFound)
        );
    }

    fn leased_identity(bot: &str, space: &str, lease: &str) -> ComputerIdentity {
        ComputerIdentity {
            bot_id: Some(bot.to_string()),
            space_id: Some(space.to_string()),
            screen_lease_id: Some(lease.to_string()),
            ..Default::default()
        }
    }

    async fn created_fake() -> (FakeBackend, String) {
        let backend = FakeBackend::new();
        let spec = ComputerSpecConfig::from_env(&|_| None, &[]).unwrap();
        let created = backend
            .create(
                &spec,
                CreateComputerRequest {
                    bot_id: "bot-1".into(),
                    home_path: "/data/homes/bot-1".into(),
                    space_id: "space-1".into(),
                    timezone: None,
                    language: None,
                },
            )
            .await
            .unwrap();
        (backend, created.id)
    }

    #[test]
    fn lease_fence_helpers_match_ts() {
        assert_eq!(parse_screen_lease_id("run-1:7"), ("run-1".into(), 7));
        assert_eq!(parse_screen_lease_id("run-1"), ("run-1".into(), 0));
        assert_eq!(parse_screen_lease_id("run-1:x"), ("run-1:x".into(), 0));
        assert_eq!(parse_screen_lease_id(":3"), (":3".into(), 0));
        // canTake: newer fence wins, equal loses no ground, older refused.
        assert!(can_take_screen_lease(Some("run:1"), Some("run:2")));
        assert!(can_take_screen_lease(Some("run:1"), Some("run:1")));
        assert!(!can_take_screen_lease(Some("run:2"), Some("run:1")));
        assert!(!can_take_screen_lease(Some("run:1"), None));
        assert!(can_take_screen_lease(None, Some("run:1")));
        // canRelease: same owner at >= fence; other owners refused.
        assert!(can_release_screen_lease(Some("run:2"), Some("run:2")));
        assert!(can_release_screen_lease(Some("run:2"), Some("run:3")));
        assert!(!can_release_screen_lease(Some("run:2"), Some("run:1")));
        assert!(!can_release_screen_lease(Some("run:2"), Some("other:9")));
        assert!(can_release_screen_lease(Some("run:2"), None));
        assert!(can_release_screen_lease(None, Some("run:1")));
    }

    #[tokio::test]
    async fn fake_files_round_trip_and_limits() {
        let (backend, id) = created_fake().await;
        let who = identity("bot-1", "space-1");
        backend
            .write_file(&id, &who, "notes/hello.txt", b"hello".to_vec(), false)
            .await
            .unwrap();
        backend
            .write_file(&id, &who, "run.sh", b"#!/bin/sh\n".to_vec(), true)
            .await
            .unwrap();
        assert_eq!(
            backend
                .read_file(&id, &who, "notes/hello.txt", None)
                .await
                .unwrap(),
            b"hello"
        );
        assert_eq!(
            backend
                .read_file(&id, &who, "notes/hello.txt", Some(2))
                .await,
            Err(BackendError::TooLarge(
                "computer file exceeds 2 bytes".to_string()
            ))
        );
        assert_eq!(
            backend.read_file(&id, &who, "missing.txt", None).await,
            Err(BackendError::FileNotFound("file not found".to_string()))
        );
        let root = backend.list_files(&id, &who, "").await.unwrap();
        assert_eq!(
            root,
            vec![
                FileEntry {
                    path: "notes".into(),
                    kind: "dir".into(),
                    size: 0,
                    executable: false,
                },
                FileEntry {
                    path: "run.sh".into(),
                    kind: "file".into(),
                    size: 10,
                    executable: true,
                },
            ]
        );
        let notes = backend.list_files(&id, &who, "notes").await.unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].path, "notes/hello.txt");
        assert_eq!(
            backend.list_files(&id, &who, "nope").await,
            Err(BackendError::FileNotFound(
                "directory not found".to_string()
            ))
        );
        assert_eq!(
            backend
                .write_file(&id, &who, "../escape", b"x".to_vec(), false)
                .await,
            Err(BackendError::Other(
                "path escapes the computer workspace".to_string()
            ))
        );
        // Normalization: ./ and leading slashes and backslashes collapse.
        backend
            .write_file(&id, &who, "/notes\\second.txt", b"2".to_vec(), false)
            .await
            .unwrap();
        assert_eq!(
            backend
                .read_file(&id, &who, "./notes/second.txt", None)
                .await
                .unwrap(),
            b"2"
        );
    }

    #[tokio::test]
    async fn fake_terminal_echo_and_control_gate() {
        let (backend, id) = created_fake().await;
        let who = identity("bot-1", "space-1");
        // No interactive grant yet: control is not active.
        assert_eq!(
            backend.terminal(&id, &who, "tok-1", "").await,
            Err(BackendError::ControlReleased)
        );
        let url = backend
            .set_screen_mode(&id, &who, true, Some("tok-1".into()), None)
            .await
            .unwrap();
        assert!(url.contains("token%3Dtok-1"), "{url}");
        // Wrong control token is still refused.
        assert_eq!(
            backend.terminal(&id, &who, "wrong", "").await,
            Err(BackendError::ControlReleased)
        );
        let terminal_url = backend.terminal(&id, &who, "tok-1", "notes").await.unwrap();
        let token = terminal_url
            .rsplit("token%3D")
            .next()
            .expect("token in terminal url");
        assert_eq!(
            backend.terminal_echo(token),
            Some("/home/rakazo/notes".to_string())
        );
        // Revoking control closes the gate again.
        backend
            .set_screen_mode(&id, &who, false, None, None)
            .await
            .unwrap();
        assert_eq!(
            backend.terminal(&id, &who, "tok-1", "").await,
            Err(BackendError::ControlReleased)
        );
    }

    #[tokio::test]
    async fn fake_screen_lease_fences() {
        let (backend, id) = created_fake().await;
        let holder = leased_identity("bot-1", "space-1", "run-1:2");
        let older = leased_identity("bot-1", "space-1", "run-1:1");
        let newer = leased_identity("bot-1", "space-1", "run-1:3");

        backend.observe(&id, &holder).await.unwrap();
        // An older fence cannot drive the screen.
        assert_eq!(
            backend.observe(&id, &older).await,
            Err(BackendError::LeaseConflict(
                "This Team Computer screen is owned by a newer execution.".to_string()
            ))
        );
        // A stale release is a silent no-op: the holder still owns it.
        backend
            .release_screen(&id, &older, false, false)
            .await
            .unwrap();
        assert_eq!(
            backend.observe(&id, &older).await,
            Err(BackendError::LeaseConflict(
                "This Team Computer screen is owned by a newer execution.".to_string()
            ))
        );
        backend.observe(&id, &holder).await.unwrap();
        // A newer fence takes over.
        backend.observe(&id, &newer).await.unwrap();
        assert_eq!(
            backend.observe(&id, &holder).await,
            Err(BackendError::LeaseConflict(
                "This Team Computer screen is owned by a newer execution.".to_string()
            ))
        );
        // Cancelling release removes the slot, so a later lease-free
        // observe ensures a fresh screen.
        backend
            .release_screen(&id, &newer, true, false)
            .await
            .unwrap();
        backend
            .observe(&id, &identity("bot-1", "space-1"))
            .await
            .unwrap();
    }

    /// E6 (qa-comparison): replaying one recorded computer session
    /// against two fresh fake backends yields identical outcomes.
    /// Mirrors the TS computer-replay fixture shape (navigate ->
    /// snapshot -> act -> exported CSV read back, contacts CSV bytes
    /// from packages/testkit/src/computers/computer-replay-fixture.ts);
    /// the live Docker/OpenRouter replay stays operator-gated.
    #[tokio::test]
    async fn fake_backend_replays_recorded_session_deterministically() {
        const CONTACTS_CSV: &[u8] =
            b"name,email\nAlex Example,alex@example.test\nSam Example,sam@example.test\n";
        const EXPORT_FIXTURE_URL: &str = "http://127.0.0.1:8765/";

        async fn run_recorded_session(
            backend: &FakeBackend,
        ) -> (String, Vec<u8>, Vec<&'static str>, usize, String) {
            let spec = ComputerSpecConfig::from_env(&|_| None, &[]).unwrap();
            let created = backend
                .create(
                    &spec,
                    CreateComputerRequest {
                        bot_id: "bot-1".into(),
                        home_path: "/data/homes/bot-1".into(),
                        space_id: "space-1".into(),
                        timezone: None,
                        language: None,
                    },
                )
                .await
                .unwrap();
            let id = created.id;
            let who = identity("bot-1", "space-1");
            let navigated = backend
                .browser(
                    &id,
                    &who,
                    BrowserRequest {
                        command: "navigate".into(),
                        url: Some(EXPORT_FIXTURE_URL.to_string()),
                        downloads: None,
                        action_count: 0,
                        payload: serde_json::Value::Null,
                    },
                )
                .await
                .unwrap();
            assert_eq!(navigated["url"], EXPORT_FIXTURE_URL);
            let snapshot = backend
                .browser(
                    &id,
                    &who,
                    BrowserRequest {
                        command: "snapshot".into(),
                        url: None,
                        downloads: None,
                        action_count: 0,
                        payload: serde_json::Value::Null,
                    },
                )
                .await
                .unwrap();
            let snapshot_url = snapshot["url"].as_str().unwrap().to_owned();
            let acted = backend
                .browser(
                    &id,
                    &who,
                    BrowserRequest {
                        command: "act".into(),
                        url: None,
                        downloads: None,
                        action_count: 1,
                        payload: serde_json::Value::Null,
                    },
                )
                .await
                .unwrap();
            assert_eq!(acted["completed"], 1);
            // The fixture's Download CSV effect, replayed as the file
            // write the recorded session produced.
            backend
                .write_file(
                    &id,
                    &who,
                    "Downloads/contacts.csv",
                    CONTACTS_CSV.to_vec(),
                    false,
                )
                .await
                .unwrap();
            let outcome = backend
                .actions(
                    &id,
                    &who,
                    vec![
                        ComputerAction::Pointer {
                            x: 10.0,
                            y: 20.0,
                            button: Some(PointerButton::Left),
                            action_type: PointerActionType::Click,
                        },
                        ComputerAction::Key {
                            key: "Return".into(),
                            modifiers: None,
                        },
                        ComputerAction::Clipboard {
                            text: "exported".into(),
                        },
                        ComputerAction::Wait { ms: 10.0 },
                    ],
                    true,
                    0,
                )
                .await
                .unwrap();
            let csv = backend
                .read_file(&id, &who, "Downloads/contacts.csv", None)
                .await
                .unwrap();
            (
                snapshot_url,
                csv,
                backend.applied_action_kinds(&id),
                outcome.completed,
                outcome.observation.expect("observe=true").image,
            )
        }

        let first = run_recorded_session(&FakeBackend::new()).await;
        let second = run_recorded_session(&FakeBackend::new()).await;
        assert_eq!(first, second, "replay must be deterministic");
        assert_eq!(first.0, EXPORT_FIXTURE_URL);
        assert_eq!(first.1, CONTACTS_CSV);
        assert_eq!(first.2, vec!["pointer", "key", "clipboard", "wait"]);
        assert_eq!(first.3, 4);
        assert!(
            !first.4.is_empty(),
            "observation carries the placeholder PNG"
        );
    }
}
