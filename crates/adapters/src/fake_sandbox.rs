//! TS source: ~/projects/rakazo/packages/adapters/src/providers/computer/fake/fake-sandbox.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/computer/fake/fake-screen.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/computer/fake/fake-terminal.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/computers/screens/computer-support.ts
//! TS source: ~/projects/rakazo/packages/core/src/node/screen-lease.ts
//!
//! Rust twin of `FakeSandboxProvider` (the `SANDBOX_PROVIDER=fake` test stub):
//! in-memory boxes with files, echo/cat/printenv commands, placeholder screens
//! with lease fences, and the TS error texts. Screen/terminal URLs are stub
//! strings instead of the TS loopback HTTP servers (recorded stub deviation).

use std::collections::HashMap;
use std::sync::Mutex;

use sha2::{Digest, Sha256};

use crate::computers::{
    ActiveWindow, BackgroundWorkState, CommandRequest, ComputerAction, ComputerActionRequest,
    ComputerActionResult, ComputerFileEntry, ComputerInput, ComputerObservation, ComputerRef,
    ControlLeaseRef, ObservationMime, PortableFile, ProcessEvent, ProvisionRequest, SandboxError,
    SandboxProvider, ScreenRequest, ScreenSession, SnapshotRef, TerminalRequest, TerminalSession,
    WorkspaceExportLimits,
};
use crate::types::{AdapterContext, AdapterDescriptor};

/// One stored file in a fake box (TS `FakeBox.files` entry).
#[derive(Clone, Debug)]
pub struct StoredFile {
    pub content: Vec<u8>,
    pub executable: bool,
}

/// An in-memory fake computer (TS `FakeBox`).
#[derive(Clone, Debug)]
pub struct FakeBox {
    pub reference: ComputerRef,
    pub files: HashMap<String, StoredFile>,
    pub running: bool,
    pub screens: HashMap<String, String>,
    pub screen_leases: HashMap<String, String>,
}

/// The 1x1 transparent PNG the TS placeholder observation frames (EMPTY_PNG).
const EMPTY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// In-memory `SandboxProvider` for tests (`SANDBOX_PROVIDER=fake`).
#[derive(Default)]
pub struct FakeSandboxProvider {
    boxes: Mutex<HashMap<String, FakeBox>>,
}

impl FakeSandboxProvider {
    pub fn new() -> Self {
        Self::default()
    }

    /// Test visibility into stored boxes (TS `boxes` map).
    pub fn box_count(&self) -> usize {
        self.boxes.lock().expect("boxes lock poisoned").len()
    }

    fn required_box(&self, computer: &ComputerRef) -> Result<FakeBox, SandboxError> {
        self.boxes
            .lock()
            .expect("boxes lock poisoned")
            .get(&computer.id)
            .cloned()
            .ok_or(SandboxError::ComputerNotFound)
    }

    fn with_box<R>(
        &self,
        computer: &ComputerRef,
        f: impl FnOnce(&mut FakeBox) -> Result<R, SandboxError>,
    ) -> Result<R, SandboxError> {
        let mut boxes = self.boxes.lock().expect("boxes lock poisoned");
        let bot = boxes
            .get_mut(&computer.id)
            .ok_or(SandboxError::ComputerNotFound)?;
        f(bot)
    }

    /// Ensures the screen slot for `key`, applying the lease fence (TS `screenSlot`).
    fn screen_slot(
        box_: &mut FakeBox,
        key: &str,
        lease_id: Option<&str>,
    ) -> Result<(), SandboxError> {
        box_.screens
            .entry(key.to_string())
            .or_insert_with(|| format!("ready:{key}"));
        let current = box_.screen_leases.get(key).cloned();
        if let Some(lease) = lease_id {
            if current.is_some()
                && current.as_deref() != Some(lease)
                && !can_take_screen_lease(current.as_deref(), Some(lease))
            {
                return Err(SandboxError::ScreenUnavailable);
            }
            if can_take_screen_lease(current.as_deref(), Some(lease)) {
                box_.screen_leases
                    .insert(key.to_string(), lease.to_string());
            }
        }
        Ok(())
    }
}

/// TS `screenSessionKey`: the bot's id, or "default" outside a bot context.
pub fn screen_session_key(context: &AdapterContext) -> String {
    context
        .bot_id
        .clone()
        .unwrap_or_else(|| "default".to_string())
}

/// TS `normalizeWorkspacePath` (computer-support.ts).
pub fn normalize_workspace_path(value: &str) -> Result<String, SandboxError> {
    let normalized = value.replace('\\', "/");
    let trimmed = normalized.trim_start_matches('/');
    let segments: Vec<&str> = trimmed
        .split('/')
        .filter(|segment| !segment.is_empty() && *segment != ".")
        .collect();
    if segments.contains(&"..") {
        return Err(SandboxError::WorkspacePath);
    }
    Ok(segments.join("/"))
}

/// TS `parseScreenLeaseId`: `<owner>:<fence>` split at the last colon.
pub fn parse_screen_lease_id(lease_id: &str) -> (String, i64) {
    let Some(separator) = lease_id.rfind(':') else {
        return (lease_id.to_string(), 0);
    };
    match lease_id[separator + 1..].parse::<i64>() {
        Ok(fence) if lease_id[..separator].chars().next().is_some() => {
            (lease_id[..separator].to_string(), fence)
        }
        _ => (lease_id.to_string(), 0),
    }
}

/// TS `canTakeScreenLease`.
pub fn can_take_screen_lease(existing: Option<&str>, incoming: Option<&str>) -> bool {
    let Some(incoming) = incoming else {
        return false;
    };
    match existing {
        None => true,
        Some(existing) if existing == incoming => true,
        Some(existing) => parse_screen_lease_id(incoming).1 > parse_screen_lease_id(existing).1,
    }
}

/// TS `canReleaseScreenLease`.
pub fn can_release_screen_lease(existing: Option<&str>, incoming: Option<&str>) -> bool {
    let (Some(existing), Some(incoming)) = (existing, incoming) else {
        return true;
    };
    if existing == incoming {
        return true;
    }
    let current = parse_screen_lease_id(existing);
    let next = parse_screen_lease_id(incoming);
    next.0 == current.0 && next.1 >= current.1
}

/// TS `applyPlaceholderAction`: records the action's effect on the screen label.
fn apply_placeholder_action(screen: &mut String, action: &ComputerAction) {
    match action {
        ComputerAction::Clipboard { text } => *screen = text.clone(),
        ComputerAction::Open { path } => *screen = format!("opened {path}"),
        ComputerAction::Launch { application, .. } => *screen = format!("launched {application}"),
        ComputerAction::Focus { application, .. } => *screen = format!("focused {application}"),
        other => *screen = other.kind_name().to_string(),
    }
}

impl ComputerAction {
    fn kind_name(&self) -> &'static str {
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

/// TS `placeholderObservation` + `computerObservation`: sha256 frame id.
fn placeholder_observation(label: &str) -> ComputerObservation {
    let frame_id = Sha256::digest(EMPTY_PNG)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    ComputerObservation {
        frame_id,
        captured_at: chrono::Utc::now().to_rfc3339(),
        mime_type: ObservationMime::Png,
        image: EMPTY_PNG.to_vec(),
        width: 1,
        height: 1,
        cursor: None,
        active_window: Some(ActiveWindow {
            id: "placeholder".to_string(),
            title: Some(label.to_string()),
        }),
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for FakeSandboxProvider {
    fn describe(&self) -> AdapterDescriptor<crate::computers::SandboxCapabilities> {
        AdapterDescriptor {
            id: "fake".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: crate::computers::SandboxCapabilities {
                graphical: true,
                pty: true,
                snapshots: true,
                takeover: true,
                persistent_home: true,
                multi_screen: Some(true),
            },
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        let id = format!("fake-{}", request.bot_id);
        let mut boxes = self.boxes.lock().expect("boxes lock poisoned");
        if let Some(existing) = boxes.get_mut(&id) {
            existing.running = true;
            let mut reference = existing.reference.clone();
            reference.fresh = Some(false);
            return Ok(reference);
        }
        let reference = ComputerRef {
            id: id.clone(),
            bot_id: request.bot_id.clone(),
            kind: "fake".to_string(),
            provider_ref: id.clone(),
            fresh: Some(true),
            started: None,
            size: request.size,
            start_size: None,
            trial: request.trial,
            own_connection: None,
        };
        let mut screens = HashMap::new();
        screens.insert("default".to_string(), "ready".to_string());
        boxes.insert(
            id,
            FakeBox {
                reference: reference.clone(),
                files: HashMap::new(),
                running: true,
                screens,
                screen_leases: HashMap::new(),
            },
        );
        Ok(reference)
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        Some(Ok(self
            .boxes
            .lock()
            .expect("boxes lock poisoned")
            .get(&computer.id)
            .is_some_and(|bot| bot.running)))
    }

    async fn prepare(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        Ok(())
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        _context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let Some(box_) = self
            .boxes
            .lock()
            .expect("boxes lock poisoned")
            .get(&computer.id)
            .cloned()
        else {
            return Ok(vec![
                ProcessEvent::Stderr {
                    data: "computer not found".to_string(),
                },
                ProcessEvent::Exit { code: 1 },
            ]);
        };
        if request.argv.first().map(String::as_str) == Some("printenv") {
            let name = request.argv.get(1).map(String::as_str).unwrap_or("");
            let value = request.env.get(name);
            let mut events = Vec::new();
            if let Some(value) = value {
                events.push(ProcessEvent::Stdout {
                    data: format!("{value}\n"),
                });
            }
            events.push(ProcessEvent::Exit {
                code: if value.is_some() { 0 } else { 1 },
            });
            return Ok(events);
        }
        // The shell tool wraps the model's command in a background-work
        // launcher; answer the command inside it.
        let wrapped = if request.argv.get(3).map(String::as_str) == Some("rakazo-background-launch")
        {
            request.argv.last().cloned()
        } else {
            None
        };
        let cmd = wrapped.clone().unwrap_or_else(|| request.argv.join(" "));
        let stdout = if let Some(wrapped) = &wrapped {
            if let Some(echoed) = wrapped.strip_prefix("echo ") {
                format!("{echoed}\n")
            } else {
                format!("ran {cmd}\n")
            }
        } else if request.argv.first().map(String::as_str) == Some("echo") {
            format!("{}\n", request.argv[1..].join(" "))
        } else if cmd.starts_with("cat ") {
            let file =
                normalize_workspace_path(request.argv.get(1).map(String::as_str).unwrap_or(""))?;
            match box_.files.get(&file) {
                Some(stored) => String::from_utf8_lossy(&stored.content).into_owned(),
                None => String::new(),
            }
        } else {
            format!("ran {cmd}\n")
        };
        Ok(vec![
            ProcessEvent::Stdout { data: stdout },
            ProcessEvent::Exit { code: 0 },
        ])
    }

    async fn inspect_background_work(
        &self,
        _computer: &ComputerRef,
        _marker_id: &str,
        _context: &AdapterContext,
    ) -> BackgroundWorkState {
        BackgroundWorkState::Idle
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        _request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        let key = screen_session_key(context);
        self.with_box(computer, |box_| {
            Self::screen_slot(box_, &key, context.screen_lease_id.as_deref())
        })?;
        Ok(ScreenSession::new(
            Some(format!("fake-screen://{}/{}", computer.id, key)),
            "text/html",
        ))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        _context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        let _ = self.required_box(computer);
        if request.control_token.is_empty() {
            return Some(Err(SandboxError::Other(
                "terminal requires screen control".to_string(),
            )));
        }
        Some(Ok(TerminalSession {
            url: format!("fake-terminal://{}", computer.id),
            ..TerminalSession::default()
        }))
    }

    async fn set_screen_control(
        &self,
        _computer: &ComputerRef,
        _interactive: bool,
        _context: &AdapterContext,
        _control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        // Releasing control ends that lease's terminal; the stub holds none.
        Ok(())
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        _lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let key = screen_session_key(context);
        let lease = context.screen_lease_id.clone();
        if let Ok(()) = self.with_box(computer, |box_| {
            Self::screen_slot(box_, &key, lease.as_deref())?;
            let action = ComputerAction::from(input.clone());
            let slot = box_
                .screens
                .entry(key.clone())
                .or_insert_with(|| format!("ready:{key}"));
            apply_placeholder_action(slot, &action);
            Ok(())
        }) {
            return Ok(());
        }
        Ok(())
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        let key = screen_session_key(context);
        let lease = context.screen_lease_id.clone();
        let label = self.with_box(computer, |box_| {
            Self::screen_slot(box_, &key, lease.as_deref())?;
            Ok(box_
                .screens
                .get(&key)
                .cloned()
                .unwrap_or_else(|| format!("ready:{key}")))
        })?;
        Ok(placeholder_observation(&label))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        if request.actions.len() > 24 {
            return Err(SandboxError::Other(
                "computer action batch exceeds 24 actions".to_string(),
            ));
        }
        let key = screen_session_key(context);
        let lease = context.screen_lease_id.clone();
        let completed = request.actions.len();
        self.with_box(computer, |box_| {
            Self::screen_slot(box_, &key, lease.as_deref())?;
            for action in &request.actions {
                let slot = box_
                    .screens
                    .entry(key.clone())
                    .or_insert_with(|| format!("ready:{key}"));
                apply_placeholder_action(slot, action);
            }
            Ok(())
        })?;
        let observation = if request.observe == Some(false) {
            None
        } else {
            Some(self.observe(computer, context).await?)
        };
        Ok(ComputerActionResult {
            completed,
            observation,
        })
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        _context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let box_ = self.required_box(computer)?;
        let normalized = normalize_workspace_path(path)?;
        let prefix = if normalized.is_empty() {
            String::new()
        } else {
            format!("{normalized}/")
        };
        let mut entries: HashMap<String, ComputerFileEntry> = HashMap::new();
        for (file_path, file) in &box_.files {
            if !file_path.starts_with(&prefix) {
                continue;
            }
            let remainder = &file_path[prefix.len()..];
            let mut parts = remainder.splitn(2, '/');
            let Some(name) = parts.next().filter(|name| !name.is_empty()) else {
                continue;
            };
            let is_dir = parts.next().is_some();
            let listed_path = format!("{prefix}{name}");
            insert_entry(
                &mut entries,
                ComputerFileEntry {
                    path: listed_path,
                    kind: if is_dir {
                        "dir".to_string()
                    } else {
                        "file".to_string()
                    },
                    size: if is_dir { 0 } else { file.content.len() as u64 },
                    executable: !is_dir && file.executable,
                },
            );
        }
        let mut listed: Vec<ComputerFileEntry> = entries.into_values().collect();
        listed.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(listed)
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        _context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let box_ = self.required_box(computer)?;
        let normalized = normalize_workspace_path(path)?;
        let Some(file) = box_.files.get(&normalized) else {
            return Err(SandboxError::FileNotFound);
        };
        if let Some(max_bytes) = max_bytes
            && (file.content.len() as u64) > max_bytes
        {
            return Err(SandboxError::FileTooLarge { max_bytes });
        }
        Ok(file.content.clone())
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let normalized = normalize_workspace_path(&file.path)?;
        self.with_box(computer, |box_| {
            box_.files.insert(
                normalized,
                StoredFile {
                    content: file.content.clone(),
                    executable: file.executable,
                },
            );
            Ok(())
        })
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        let box_ = self.required_box(computer)?;
        let mut paths: Vec<&String> = box_.files.keys().collect();
        paths.sort();
        Ok(paths
            .into_iter()
            .map(|path| {
                let file = &box_.files[path];
                PortableFile {
                    path: path.clone(),
                    content: file.content.clone(),
                    executable: file.executable,
                }
            })
            .collect())
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let mut prepared = Vec::new();
        for file in files {
            prepared.push((
                normalize_workspace_path(&file.path)?,
                StoredFile {
                    content: file.content,
                    executable: file.executable,
                },
            ));
        }
        self.with_box(computer, |box_| {
            for (path, stored) in prepared {
                box_.files.insert(path, stored);
            }
            Ok(())
        })
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        Ok(SnapshotRef {
            id: format!("snap-{}", computer.id),
            created_at: chrono::Utc::now().to_rfc3339(),
        })
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let key = screen_session_key(context);
        let lease = context.screen_lease_id.clone();
        let _ = self.with_box(computer, |box_| {
            let current = box_.screen_leases.get(&key).cloned();
            if lease.is_some() && !can_release_screen_lease(current.as_deref(), lease.as_deref()) {
                return Ok(());
            }
            box_.screens.remove(&key);
            box_.screen_leases.remove(&key);
            Ok(())
        });
        Ok(())
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let _ = self.with_box(computer, |box_| {
            box_.running = false;
            Ok(())
        });
        Ok(())
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.boxes
            .lock()
            .expect("boxes lock poisoned")
            .remove(&computer.id);
        Ok(())
    }
}

fn insert_entry(entries: &mut HashMap<String, ComputerFileEntry>, entry: ComputerFileEntry) {
    entries.insert(entry.path.clone(), entry);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::computers::{ComputerAction, ComputerSize};

    fn context() -> AdapterContext {
        let mut context = AdapterContext::new("op-1", "space-1", "user-1");
        context.bot_id = Some("bot-1".to_string());
        context
    }

    fn provision_request() -> ProvisionRequest {
        ProvisionRequest {
            bot_id: "bot-1".to_string(),
            home_path: "/home/rakazo".to_string(),
            ..ProvisionRequest::default()
        }
    }

    #[tokio::test]
    async fn provision_fresh_then_reconnect_not_fresh() {
        let fake = FakeSandboxProvider::new();
        let first = fake
            .provision(provision_request(), &context())
            .await
            .unwrap();
        assert_eq!(first.id, "fake-bot-1");
        assert_eq!(first.fresh, Some(true));
        let second = fake
            .provision(provision_request(), &context())
            .await
            .unwrap();
        assert_eq!(second.fresh, Some(false));
        assert_eq!(fake.box_count(), 1);
    }

    #[tokio::test]
    async fn write_read_list_and_execute_echo() {
        let fake = FakeSandboxProvider::new();
        let computer = fake
            .provision(provision_request(), &context())
            .await
            .unwrap();
        fake.write_file(
            &computer,
            PortableFile {
                path: "notes/a.txt".to_string(),
                content: b"hello".to_vec(),
                executable: false,
            },
            &context(),
        )
        .await
        .unwrap();
        let read = fake
            .read_file(&computer, "notes/a.txt", &context(), None)
            .await
            .unwrap();
        assert_eq!(read, b"hello");

        let root = fake.list_files(&computer, "", &context()).await.unwrap();
        assert_eq!(root.len(), 1);
        assert_eq!(root[0].kind, "dir");
        let notes = fake
            .list_files(&computer, "notes", &context())
            .await
            .unwrap();
        assert_eq!(notes[0].path, "notes/a.txt");
        assert_eq!(notes[0].size, 5);

        let events = fake
            .execute(
                &computer,
                CommandRequest {
                    argv: vec!["echo".to_string(), "hi".to_string()],
                    ..CommandRequest::default()
                },
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                ProcessEvent::Stdout {
                    data: "hi\n".to_string()
                },
                ProcessEvent::Exit { code: 0 },
            ]
        );
    }

    #[tokio::test]
    async fn read_too_large_and_missing_errors() {
        let fake = FakeSandboxProvider::new();
        let computer = fake
            .provision(provision_request(), &context())
            .await
            .unwrap();
        fake.write_file(
            &computer,
            PortableFile {
                path: "big.bin".to_string(),
                content: vec![0u8; 10],
                executable: false,
            },
            &context(),
        )
        .await
        .unwrap();
        let too_large = fake
            .read_file(&computer, "big.bin", &context(), Some(3))
            .await
            .unwrap_err();
        assert_eq!(too_large, SandboxError::FileTooLarge { max_bytes: 3 });
        assert_eq!(
            fake.read_file(&computer, "nope", &context(), None)
                .await
                .unwrap_err(),
            SandboxError::FileNotFound
        );
        assert_eq!(
            normalize_workspace_path("../escape"),
            Err(SandboxError::WorkspacePath)
        );
    }

    #[tokio::test]
    async fn observe_act_and_stop_destroy() {
        let fake = FakeSandboxProvider::new();
        let computer = fake
            .provision(provision_request(), &context())
            .await
            .unwrap();
        assert_eq!(fake.is_running(&computer, &context()).await, Some(Ok(true)));
        let result = fake
            .act(
                &computer,
                ComputerActionRequest {
                    actions: vec![ComputerAction::Clipboard {
                        text: "copied".to_string(),
                    }],
                    observe: Some(true),
                    settle_ms: None,
                },
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(result.completed, 1);
        let observation = result.observation.expect("observed");
        assert_eq!(
            observation.active_window.unwrap().title.as_deref(),
            Some("copied")
        );
        assert_eq!(observation.width, 1);

        fake.stop(&computer, &context(), false).await.unwrap();
        assert_eq!(
            fake.is_running(&computer, &context()).await,
            Some(Ok(false))
        );
        fake.destroy(&computer, &context(), false).await.unwrap();
        assert_eq!(fake.box_count(), 0);
    }

    #[tokio::test]
    async fn execute_unknown_computer_reports_stderr() {
        let fake = FakeSandboxProvider::new();
        let ghost = ComputerRef {
            id: "fake-ghost".to_string(),
            bot_id: "bot-1".to_string(),
            kind: "fake".to_string(),
            provider_ref: "fake-ghost".to_string(),
            fresh: None,
            started: None,
            size: Some(ComputerSize::Standard),
            start_size: None,
            trial: None,
            own_connection: None,
        };
        let events = fake
            .execute(
                &ghost,
                CommandRequest {
                    argv: vec!["echo".to_string()],
                    ..CommandRequest::default()
                },
                &context(),
            )
            .await
            .unwrap();
        assert_eq!(
            events,
            vec![
                ProcessEvent::Stderr {
                    data: "computer not found".to_string()
                },
                ProcessEvent::Exit { code: 1 },
            ]
        );
    }

    #[test]
    fn screen_lease_rules_match_ts() {
        assert!(can_take_screen_lease(None, Some("run:1")));
        assert!(!can_take_screen_lease(Some("run:2"), Some("run:1")));
        assert!(can_take_screen_lease(Some("run:1"), Some("run:2")));
        assert!(can_release_screen_lease(Some("run:1"), Some("run:1")));
        assert!(!can_release_screen_lease(Some("run:2"), Some("other:1")));
        assert_eq!(parse_screen_lease_id("run:7"), ("run".to_string(), 7));
    }

    #[test]
    fn describe_matches_ts() {
        let described = FakeSandboxProvider::new().describe();
        assert_eq!(described.id, "fake");
        assert!(described.capabilities.graphical);
        assert_eq!(described.capabilities.multi_screen, Some(true));
    }
}
