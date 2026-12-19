//! Commands on the person's own machine, directly (TS
//! `DesktopSandboxProvider` in `desktop-sandbox.ts`): the
//! sandbox runs on the same host as the server, so the guard
//! is the workspace containment in `desktop_files` and the
//! owned process groups in `desktop_process` — a command can
//! still read the whole machine, so the factory refuses this
//! form outside development and tests. Screens are labels:
//! the real picture comes through the desktop app bridge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::computers::{ActiveWindow, SandboxCapabilities};
use crate::computers::{
    ComputerActionRequest, ComputerActionResult, ComputerFileEntry, ComputerInput,
    ComputerObservation, ComputerRef, ObservationMime, PortableFile, ProcessEvent, SandboxError,
    SandboxProvider, ScreenRequest, ScreenSession, SnapshotRef, WorkspaceDirectoryRequest,
};
use crate::types::{AdapterContext, AdapterDescriptor};

use super::desktop_files::{
    absolute_path, io_error, is_allowed_desktop_path, local_workspace_target,
    remove_owned_workspace_children, walk_desktop_workspace, write_workspace_file,
};
use super::desktop_process::{ProcessTree, run_local_command};
use super::remote_desktop::bounded_sandbox_command_timeout_ms;
use super::workspace_shell::{normalize_workspace_path, should_skip_portable_workspace_file};

/// At most this many tracked commands (TS `processTrees` cap).
const MAX_TRACKED_PROCESSES: usize = 256;
const SWEEP_INTERVAL: Duration = Duration::from_secs(1);
/// Removal of owned children stops after this long (TS helper
/// timeout).
const REMOVE_CHILDREN_TIMEOUT: Duration = Duration::from_secs(20);

const EMPTY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

/// Refuses to build the direct form outside development and
/// tests (TS `assertHostCommandsAllowed`): in the desktop app
/// the server is electron-hosted, which has no Rust analog;
/// `ELECTRON_RUN_AS_NODE` marks that launch.
pub fn assert_host_commands_allowed(env: &HashMap<String, String>) -> Result<(), SandboxError> {
    let node_env = env.get("NODE_ENV").map(String::as_str);
    if env.contains_key("ELECTRON_RUN_AS_NODE")
        || matches!(node_env, Some("development") | Some("test"))
    {
        return Ok(());
    }
    Err(SandboxError::Other(
        "SANDBOX_PROVIDER=desktop runs bot commands directly on this host and is limited to local development. Use docker or a remote provider, or local computer access in the desktop app."
            .to_owned(),
    ))
}

struct DesktopBox {
    reference: ComputerRef,
    home: PathBuf,
    screen: String,
}

struct ProcessRecord {
    tree: Arc<dyn ProcessTree>,
    home: PathBuf,
    run_id: Option<String>,
}

#[derive(Default)]
struct ProcessRegistry {
    records: HashMap<usize, ProcessRecord>,
    sweeping: bool,
}

/// The direct provider over this machine (TS
/// `DesktopSandboxProvider`).
pub struct DesktopSandboxProvider {
    root: Option<PathBuf>,
    host_roots: Vec<PathBuf>,
    boxes: Mutex<HashMap<String, DesktopBox>>,
    processes: Arc<Mutex<ProcessRegistry>>,
}

impl DesktopSandboxProvider {
    pub fn new(root: Option<PathBuf>, host_roots: Vec<PathBuf>) -> Self {
        Self {
            root,
            host_roots,
            boxes: Mutex::new(HashMap::new()),
            processes: Arc::new(Mutex::new(ProcessRegistry::default())),
        }
    }

    fn home_for(&self, bot_id: &str) -> PathBuf {
        let base = match &self.root {
            Some(root) => absolute_path(root),
            None => absolute_path(Path::new("data")),
        };
        base.join("desktop-computers").join(bot_id)
    }

    /// The box for a ref: held by id, then by bot or home, then
    /// a box the ref itself describes (created lazily, so a
    /// process that restarted still runs commands).
    fn box_for(&self, computer: &ComputerRef) -> Option<DesktopBox> {
        let boxes = self.boxes.lock().unwrap();
        if let Some(found) = boxes.get(&computer.id) {
            return Some(clone_box(found));
        }
        for found in boxes.values() {
            if found.reference.bot_id == computer.bot_id
                || found.home.as_path() == Path::new(&computer.provider_ref)
            {
                return Some(clone_box(found));
            }
        }
        drop(boxes);
        if computer.provider_ref.is_empty() {
            return None;
        }
        let created = DesktopBox {
            reference: computer.clone(),
            home: absolute_path(Path::new(&computer.provider_ref)),
            screen: "ready".to_owned(),
        };
        self.boxes
            .lock()
            .unwrap()
            .insert(computer.id.clone(), clone_box(&created));
        Some(created)
    }

    fn required_box(&self, computer: &ComputerRef) -> Result<DesktopBox, SandboxError> {
        self.box_for(computer)
            .ok_or_else(|| SandboxError::Other("computer not found".to_owned()))
    }

    fn allowed_roots(&self, home: &Path) -> Vec<PathBuf> {
        let mut roots = vec![home.to_path_buf()];
        roots.extend(self.host_roots.iter().cloned());
        roots
    }

    fn sweep_processes(&self) {
        let mut registry = self.processes.lock().unwrap();
        registry.records.retain(|_, record| {
            if record.tree.alive() {
                true
            } else {
                record.tree.close();
                false
            }
        });
        if registry.records.is_empty() {
            registry.sweeping = false;
        }
    }

    fn own_process(&self, home: &Path, run_id: Option<String>, tree: Arc<dyn ProcessTree>) {
        {
            let mut registry = self.processes.lock().unwrap();
            registry.records.retain(|_, record| record.tree.alive());
            let start_sweep = !registry.sweeping;
            let key = Arc::as_ptr(&tree) as *const () as usize;
            registry.records.insert(
                key,
                ProcessRecord {
                    tree,
                    home: home.to_path_buf(),
                    run_id,
                },
            );
            if start_sweep {
                registry.sweeping = true;
                let processes = self.processes.clone();
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(SWEEP_INTERVAL).await;
                        let mut registry = processes.lock().unwrap();
                        registry.records.retain(|_, record| {
                            if record.tree.alive() {
                                true
                            } else {
                                record.tree.close();
                                false
                            }
                        });
                        if registry.records.is_empty() {
                            registry.sweeping = false;
                            break;
                        }
                    }
                });
            }
        }
    }

    fn tracked_count(&self) -> usize {
        self.processes.lock().unwrap().records.len()
    }

    fn cancel_owned_processes(&self, home: &Path, run_id: Option<&str>) {
        {
            let mut registry = self.processes.lock().unwrap();
            registry.records.retain(|_, record| {
                let mine = record.home == home
                    && run_id
                        .map(|run| record.run_id.as_deref() == Some(run))
                        .unwrap_or(true);
                if mine {
                    record.tree.kill();
                    record.tree.close();
                    false
                } else {
                    true
                }
            });
            if registry.records.is_empty() {
                registry.sweeping = false;
            }
        }
        self.sweep_processes();
    }

    /// Kills every tracked command (tests and shutdown; TS
    /// `cancelAllCommands`).
    pub fn cancel_all_commands(&self) {
        let mut registry = self.processes.lock().unwrap();
        for record in registry.records.values() {
            record.tree.kill();
            record.tree.close();
        }
        registry.records.clear();
        registry.sweeping = false;
    }

    fn write_in_home(
        &self,
        home: &Path,
        relative: &str,
        content: &[u8],
        executable: bool,
    ) -> Result<(), SandboxError> {
        let target = local_workspace_target(home, relative, false)?;
        write_workspace_file(home, &target, content, executable)
    }
}

fn clone_box(box_: &DesktopBox) -> DesktopBox {
    DesktopBox {
        reference: box_.reference.clone(),
        home: box_.home.clone(),
        screen: box_.screen.clone(),
    }
}

/// Beside the home, not in it, so listings and restores never
/// carry it (TS `stoppedMarker`).
fn stopped_marker(home: &Path) -> PathBuf {
    let mut text = home.as_os_str().to_os_string();
    text.push(".stopped");
    PathBuf::from(text)
}

fn mark_stopped(home: &Path) -> Result<(), SandboxError> {
    match std::fs::write(stopped_marker(home), "") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(io_error(error)),
    }
}

fn resolve_execute_cwd(request_cwd: Option<&str>, home: &Path) -> PathBuf {
    match request_cwd {
        None | Some("") | Some("/home/rakazo") | Some("/home/user") => home.to_path_buf(),
        Some(cwd) => absolute_path(&home.join(cwd)),
    }
}

fn apply_placeholder_action(screen: &mut String, action: &crate::computers::ComputerAction) {
    use crate::computers::ComputerAction;
    match action {
        crate::computers::ComputerAction::Clipboard { text } => *screen = text.clone(),
        ComputerAction::Open { path } => *screen = format!("opened {path}"),
        ComputerAction::Launch { application, .. } => *screen = format!("launched {application}"),
        ComputerAction::Focus { application, .. } => *screen = format!("focused {application}"),
        other => *screen = action_kind_name(other).to_owned(),
    }
}

fn action_kind_name(action: &crate::computers::ComputerAction) -> &'static str {
    match action {
        crate::computers::ComputerAction::Key { .. } => "key",
        crate::computers::ComputerAction::Pointer { .. } => "pointer",
        crate::computers::ComputerAction::Clipboard { .. } => "clipboard",
        crate::computers::ComputerAction::Scroll { .. } => "scroll",
        crate::computers::ComputerAction::Wait { .. } => "wait",
        crate::computers::ComputerAction::Open { .. } => "open",
        crate::computers::ComputerAction::Launch { .. } => "launch",
        crate::computers::ComputerAction::Focus { .. } => "focus",
    }
}

fn apply_placeholder_input(screen: &mut String, input: &ComputerInput) {
    match input {
        ComputerInput::Clipboard { text } => *screen = text.clone(),
        other => *screen = other.kind_name().to_owned(),
    }
}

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
            id: "placeholder".to_owned(),
            title: Some(label.to_owned()),
        }),
    }
}

fn bounded_actions(
    actions: Vec<crate::computers::ComputerAction>,
) -> Result<Vec<crate::computers::ComputerAction>, SandboxError> {
    if actions.len() > 24 {
        return Err(SandboxError::Other(
            "computer action batch exceeds 24 actions".to_owned(),
        ));
    }
    Ok(actions)
}

fn home_directory() -> String {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| "/".to_owned())
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for DesktopSandboxProvider {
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

    async fn provision(
        &self,
        request: crate::computers::ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        let home = self.home_for(&request.bot_id);
        let _ = std::fs::remove_file(stopped_marker(&home));
        let existed = home.exists();
        std::fs::create_dir_all(&home).map_err(io_error)?;
        let fresh = !existed;
        {
            let boxes = self.boxes.lock().unwrap();
            for found in boxes.values() {
                if found.reference.bot_id == request.bot_id || found.home == home {
                    let mut reference = found.reference.clone();
                    reference.fresh = Some(fresh);
                    return Ok(reference);
                }
            }
        }
        let id = format!("desktop-{}", request.bot_id);
        let reference = ComputerRef {
            id: id.clone(),
            bot_id: request.bot_id.clone(),
            kind: "desktop".to_owned(),
            provider_ref: home.to_string_lossy().into_owned(),
            fresh: Some(fresh),
            started: None,
            size: None,
            start_size: None,
            trial: None,
            own_connection: None,
        };
        self.boxes.lock().unwrap().insert(
            id,
            DesktopBox {
                reference: reference.clone(),
                home,
                screen: "ready".to_owned(),
            },
        );
        Ok(reference)
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        let home = self.home_for(&computer.bot_id);
        if computer.provider_ref.is_empty()
            || absolute_path(Path::new(&computer.provider_ref)) != home
        {
            return Some(Ok(false));
        }
        let is_dir = std::fs::metadata(&home)
            .map(|info| info.is_dir())
            .unwrap_or(false);
        let stopped = match std::fs::symlink_metadata(stopped_marker(&home)) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(error) => return Some(Err(io_error(error))),
        };
        Some(Ok(is_dir && !stopped))
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        let result = self
            .workspace_directories_inner(computer, &request, context)
            .await;
        Some(result)
    }

    async fn environment(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Option<Result<Option<crate::computers::NativeEnvironment>, SandboxError>> {
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            other => other,
        };
        let shell = if std::env::consts::OS == "windows" {
            "powershell.exe".to_owned()
        } else {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned())
        };
        Some(Ok(Some(crate::computers::NativeEnvironment {
            platform: platform.to_owned(),
            home: home_directory(),
            shell,
        })))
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
        request: crate::computers::CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let Some(found) = self.box_for(computer) else {
            return Ok(vec![
                ProcessEvent::Stderr {
                    data: "computer not found".to_owned(),
                },
                ProcessEvent::Exit { code: 1 },
            ]);
        };
        let cwd = resolve_execute_cwd(request.cwd.as_deref(), &found.home);
        if !is_allowed_desktop_path(&cwd, &self.allowed_roots(&found.home)) {
            return Ok(vec![
                ProcessEvent::Stderr {
                    data: "path is outside this computer's home".to_owned(),
                },
                ProcessEvent::Exit { code: 1 },
            ]);
        }
        std::fs::create_dir_all(&cwd).map_err(io_error)?;
        let argv = if request.argv.is_empty() {
            vec!["echo".to_owned(), "ready".to_owned()]
        } else {
            request.argv.clone()
        };
        self.sweep_processes();
        if self.tracked_count() >= MAX_TRACKED_PROCESSES {
            return Err(SandboxError::Other(
                "Too many local background commands".to_owned(),
            ));
        }
        let home = found.home.clone();
        let run_id = context.run_id.clone();
        let provider = self;
        let own = move |tree: Arc<dyn ProcessTree>| {
            provider.own_process(&home, run_id.clone(), tree);
        };
        let sweep = || provider.sweep_processes();
        let events = run_local_command(
            &argv,
            &cwd,
            bounded_sandbox_command_timeout_ms(request.timeout_ms),
            &context.signal,
            &request.env,
            &request.unset_env,
            &own,
            &sweep,
        )
        .await;
        Ok(events)
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        _request: ScreenRequest,
        _context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        Ok(ScreenSession::new(
            Some(format!("desktop://screen/{}", computer.id)),
            "text/plain",
        ))
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        _lease: &crate::computers::ControlLeaseRef,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        if let Some(found) = self.box_for(computer) {
            let mut boxes = self.boxes.lock().unwrap();
            if let Some(stored) = boxes.get_mut(&found.reference.id) {
                apply_placeholder_input(&mut stored.screen, &input);
            }
        }
        Ok(())
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        let found = self.required_box(computer)?;
        let label = {
            let boxes = self.boxes.lock().unwrap();
            boxes
                .get(&found.reference.id)
                .map(|stored| stored.screen.clone())
                .unwrap_or(found.screen)
        };
        Ok(placeholder_observation(&label))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        let found = self.required_box(computer)?;
        let actions = bounded_actions(request.actions)?;
        let completed = actions.len();
        {
            let mut boxes = self.boxes.lock().unwrap();
            if let Some(stored) = boxes.get_mut(&found.reference.id) {
                for action in &actions {
                    apply_placeholder_action(&mut stored.screen, action);
                }
            }
        }
        let observation = if request.observe == Some(false) {
            None
        } else {
            Some(self.observe(computer, _context).await?)
        };
        Ok(ComputerActionResult {
            completed,
            observation,
        })
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        directory: &str,
        _context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let found = self.required_box(computer)?;
        let relative = normalize_workspace_path(directory)?;
        let target = local_workspace_target(&found.home, &relative, true)?;
        let mut out = Vec::new();
        for entry in std::fs::read_dir(&target).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let joined = if relative.is_empty() {
                name.clone()
            } else {
                format!("{relative}/{name}")
            };
            let Ok(child) = local_workspace_target(&found.home, &joined, true) else {
                continue;
            };
            let info = std::fs::metadata(&child).map_err(io_error)?;
            #[cfg(unix)]
            let executable = {
                use std::os::unix::fs::MetadataExt;
                info.is_file() && info.mode() & 0o100 != 0
            };
            #[cfg(not(unix))]
            let executable = false;
            out.push(ComputerFileEntry {
                path: normalize_workspace_path(&joined)?,
                kind: if info.is_dir() { "dir" } else { "file" }.to_owned(),
                size: info.len(),
                executable,
            });
        }
        Ok(out)
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        _context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let found = self.required_box(computer)?;
        let target = local_workspace_target(&found.home, path, true)?;
        super::desktop_files::read_workspace_file(&target, max_bytes)
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let found = self.required_box(computer)?;
        self.write_in_home(&found.home, &file.path, &file.content, file.executable)
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        limits: Option<crate::computers::WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        let found = self.required_box(computer)?;
        walk_desktop_workspace(&found.home, ".", limits.map(|limits| limits.max_bytes))
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let found = self.required_box(computer)?;
        for file in files {
            if should_skip_portable_workspace_file(&file.path, false) {
                continue;
            }
            self.write_in_home(&found.home, &file.path, &file.content, file.executable)?;
        }
        Ok(())
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        Ok(SnapshotRef {
            id: format!("desktop-snap-{}", computer.id),
            created_at: chrono::Utc::now()
                .format("%Y-%m-%dT%H:%M:%S%.3fZ")
                .to_string(),
        })
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        _computer_id: &str,
        run_id: &str,
        _context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        if let Some(found) = self.box_for(computer) {
            self.cancel_owned_processes(&found.home, Some(run_id));
        }
        Ok(())
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        if let Some(found) = self.box_for(computer) {
            self.cancel_owned_processes(&found.home, None);
            mark_stopped(&found.home)?;
        }
        Ok(())
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let found = self.box_for(computer);
        if let Some(found) = &found {
            self.cancel_owned_processes(&found.home, None);
            self.boxes.lock().unwrap().remove(&found.reference.id);
        }
        self.boxes.lock().unwrap().remove(&computer.id);
        if let Some(found) = &found {
            if self.root.is_some() {
                mark_stopped(&found.home)?;
            } else {
                let _ = std::fs::remove_dir_all(&found.home);
            }
        }
        Ok(())
    }
}

impl DesktopSandboxProvider {
    async fn workspace_directories_inner(
        &self,
        computer: &ComputerRef,
        request: &WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Result<Vec<String>, SandboxError> {
        let found = self.required_box(computer)?;
        let home = found.home.clone();
        match request {
            WorkspaceDirectoryRequest::Ensure { paths } => {
                for directory in paths {
                    if context.signal.is_aborted() {
                        return Err(SandboxError::Other("aborted".to_owned()));
                    }
                    let normalized = normalize_workspace_path(directory)?;
                    let joined = format!("{normalized}/.directory");
                    local_workspace_target(&home, &joined, false)?;
                }
                Ok(Vec::new())
            }
            WorkspaceDirectoryRequest::List | WorkspaceDirectoryRequest::Remove { .. } => {
                let parents: Vec<String> = match request {
                    WorkspaceDirectoryRequest::List => {
                        vec!["bots".to_owned(), ".browser-profiles".to_owned()]
                    }
                    WorkspaceDirectoryRequest::Remove { parent, .. } => vec![parent.clone()],
                    WorkspaceDirectoryRequest::Ensure { .. } => unreachable!(),
                };
                let mut entries = Vec::new();
                let mut refused = false;
                for parent in &parents {
                    if parent != "bots" && parent != ".browser-profiles" {
                        return Err(SandboxError::WorkspacePath);
                    }
                    let pattern_ok = |name: &str| -> bool {
                        if parent == "bots" {
                            !name.is_empty()
                                && name
                                    .chars()
                                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
                        } else {
                            name.len() == 47
                                && name.starts_with("chromium-bot-")
                                && name[13..]
                                    .chars()
                                    .all(|ch| ch.is_ascii_hexdigit() && (!ch.is_ascii_uppercase()))
                        }
                    };
                    let names: Vec<String> = match request {
                        WorkspaceDirectoryRequest::Remove { names, .. } => names
                            .iter()
                            .filter(|name| {
                                if pattern_ok(name) {
                                    true
                                } else {
                                    refused = true;
                                    false
                                }
                            })
                            .cloned()
                            .collect(),
                        _ => Vec::new(),
                    };
                    let parent_path = home.join(parent);
                    let info = match std::fs::symlink_metadata(&parent_path) {
                        Ok(info) => info,
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(error) => return Err(io_error(error)),
                    };
                    if info.file_type().is_symlink() || !info.is_dir() {
                        match request {
                            WorkspaceDirectoryRequest::List => continue,
                            _ => return Err(SandboxError::WorkspacePath),
                        }
                    }
                    let target = local_workspace_target(&home, parent, true)?;
                    match request {
                        WorkspaceDirectoryRequest::List => {
                            for entry in std::fs::read_dir(&target).map_err(io_error)? {
                                let entry = entry.map_err(io_error)?;
                                entries.push(format!(
                                    "{parent}/{}",
                                    entry.file_name().to_string_lossy()
                                ));
                            }
                        }
                        WorkspaceDirectoryRequest::Remove { .. } => {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::MetadataExt;
                                let identity = (info.dev(), info.ino());
                                let deadline = std::time::Instant::now() + REMOVE_CHILDREN_TIMEOUT;
                                remove_owned_workspace_children(
                                    &target,
                                    &names,
                                    identity,
                                    &context.signal,
                                    deadline,
                                )?;
                            }
                            #[cfg(not(unix))]
                            {
                                return Err(SandboxError::WorkspacePath);
                            }
                        }
                        WorkspaceDirectoryRequest::Ensure { .. } => unreachable!(),
                    }
                }
                if refused {
                    return Err(SandboxError::WorkspacePath);
                }
                Ok(entries)
            }
        }
    }
}
