//! The provider wrapper that mounts a remote-disk home
//! (TOOL-42; TS `RemoteDiskSandbox`): mounts the home's disk
//! in-guest for `in-guest` kinds, flushes and unmounts
//! cleanly on stop/destroy, revokes per-session tokens, and
//! serves stopped-computer file reads from the disk. Every
//! other operation delegates to the wrapped provider.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::computer_providers::{
    RemoteDiskMount as CapabilityRemoteDiskMount, sandbox_kind_capabilities,
};
use rakazo_adapters::computers::*;
use rakazo_adapters::sandbox::remote_desktop::is_sandbox_gone_error;
use rakazo_adapters::types::{AbortSignal, AdapterContext, AdapterDescriptor};

use crate::home::RemoteDiskHomeStore;
use crate::remote_disk_scripts::{
    CHECK_WORKSPACE_HAS_FILES, FIND_FUSE_WORKSPACE_PATH, RESOLVE_WORKSPACE_PATH,
    RUN_FROM_ROOT_FOR_WORKSPACE, RUN_OUTSIDE_FOR_WORKSPACE, quiesce_and_unmount_script,
};

const MOUNT_TIMEOUT_MS: u64 = 120_000;
const PROBE_TIMEOUT_MS: u64 = 15_000;
const UNMOUNT_TIMEOUT_MS: u64 = 90_000;
const CLEANUP_TIMEOUT_MS: u64 = 30_000;

fn can_mount_in_guest(kind: &SandboxKind) -> bool {
    sandbox_kind_capabilities(kind.as_str()).remote_disk_mount
        == Some(CapabilityRemoteDiskMount::InGuest)
}

fn timeout_context(context: &AdapterContext, timeout_ms: u64) -> AdapterContext {
    let mut next = context.clone();
    let signal = AbortSignal::new();
    let aborter = signal.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        aborter.abort();
    });
    next.signal = signal;
    next
}

fn home_error(error: crate::home::HomeError) -> SandboxError {
    SandboxError::Other(error.to_string())
}

struct ScriptResult {
    exit_code: i32,
    stdout: String,
    stderr: String,
}

/// Wraps a provider with remote-disk home mounting (TS
/// `RemoteDiskSandbox`).
pub struct RemoteDiskSandbox<I = rakazo_adapters::computer_providers::CreatedProvider> {
    inner: Arc<I>,
    home: Arc<RemoteDiskHomeStore>,
}

impl<I: SandboxProvider> RemoteDiskSandbox<I> {
    pub fn new(inner: Arc<I>, home: Arc<RemoteDiskHomeStore>) -> Self {
        Self { inner, home }
    }

    /// The wrapped provider (for the docker-supervisor probe).
    pub fn inner(&self) -> &Arc<I> {
        &self.inner
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_script(
        &self,
        computer: &ComputerRef,
        script: &str,
        args: &[&str],
        env: Option<HashMap<String, String>>,
        timeout_ms: u64,
        context: &AdapterContext,
        outside_workspace: bool,
    ) -> Result<ScriptResult, SandboxError> {
        let mut argv: Vec<String> = vec![
            "bash".to_owned(),
            "-eu".to_owned(),
            "-c".to_owned(),
            script.to_owned(),
            "bash".to_owned(),
        ];
        argv.extend(args.iter().map(|a| a.to_string()));
        let request = CommandRequest {
            argv,
            cwd: if outside_workspace {
                None
            } else {
                Some(".".to_owned())
            },
            outside_workspace,
            env: env.unwrap_or_default(),
            timeout_ms: Some(timeout_ms),
            ..Default::default()
        };
        let events = self.inner.execute(computer, request, context).await?;
        let (mut exit_code, mut stdout, mut stderr) = (1, String::new(), String::new());
        for event in events {
            match event {
                ProcessEvent::Stdout { data } => stdout.push_str(&data),
                ProcessEvent::Stderr { data } => stderr.push_str(&data),
                ProcessEvent::Exit { code } => exit_code = code,
            }
        }
        Ok(ScriptResult {
            exit_code,
            stdout,
            stderr,
        })
    }

    async fn find_fuse_workspace_path(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<String> {
        let result = self
            .run_script(
                computer,
                FIND_FUSE_WORKSPACE_PATH,
                &[],
                None,
                PROBE_TIMEOUT_MS,
                context,
                true,
            )
            .await
            .ok()?;
        let found = result.stdout.trim();
        (result.exit_code == 0 && found.starts_with('/')).then(|| found.to_owned())
    }

    async fn is_mounted(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<bool, SandboxError> {
        let provider = self.home.disk_provider();
        let script = provider.check_mounted_script();
        let primary: Option<SandboxError> = match self
            .run_script(
                computer,
                RUN_FROM_ROOT_FOR_WORKSPACE,
                &[script],
                None,
                PROBE_TIMEOUT_MS,
                context,
                false,
            )
            .await
        {
            Ok(result) => {
                if result.exit_code == 0 {
                    return Ok(true);
                }
                if result.exit_code == 1 {
                    return Ok(false);
                }
                Some(SandboxError::Other(if result.stderr.trim().is_empty() {
                    format!("remote disk mount probe failed (exit {})", result.exit_code)
                } else {
                    result.stderr.trim().to_owned()
                }))
            }
            Err(error) => {
                if is_sandbox_gone_error(&error) {
                    return Err(error);
                }
                Some(error)
            }
        };
        let Some(fallback_path) = self.find_fuse_workspace_path(computer, context).await else {
            return Err(primary.unwrap_or_else(|| {
                SandboxError::Other("remote disk mount probe failed".to_owned())
            }));
        };
        let result = self
            .run_script(
                computer,
                RUN_OUTSIDE_FOR_WORKSPACE,
                &[script, &fallback_path],
                None,
                PROBE_TIMEOUT_MS,
                context,
                true,
            )
            .await?;
        if result.exit_code == 0 {
            return Ok(true);
        }
        if result.exit_code == 1 {
            return Ok(false);
        }
        Err(SandboxError::Other(if result.stderr.trim().is_empty() {
            format!("remote disk mount probe failed (exit {})", result.exit_code)
        } else {
            result.stderr.trim().to_owned()
        }))
    }

    async fn is_mounted_for_teardown(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<bool, SandboxError> {
        match self.is_mounted(computer, context).await {
            Ok(mounted) => Ok(mounted),
            Err(error) if is_sandbox_gone_error(&error) => Ok(false),
            Err(error) => Err(error),
        }
    }

    async fn resolve_workspace_path(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<String, SandboxError> {
        let primary: Option<SandboxError> = match self
            .run_script(
                computer,
                RESOLVE_WORKSPACE_PATH,
                &[],
                None,
                PROBE_TIMEOUT_MS,
                context,
                false,
            )
            .await
        {
            Ok(result) => {
                let resolved = result.stdout.trim();
                if result.exit_code == 0 && resolved.starts_with('/') {
                    return Ok(resolved.to_owned());
                }
                Some(SandboxError::Other(if result.stderr.trim().is_empty() {
                    format!(
                        "failed to resolve workspace path (exit {})",
                        result.exit_code
                    )
                } else {
                    result.stderr.trim().to_owned()
                }))
            }
            Err(error) => {
                if is_sandbox_gone_error(&error) {
                    return Err(error);
                }
                Some(error)
            }
        };
        if let Some(path) = self.find_fuse_workspace_path(computer, context).await {
            return Ok(path);
        }
        Err(primary
            .unwrap_or_else(|| SandboxError::Other("failed to resolve workspace path".to_owned())))
    }

    async fn workspace_has_files(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<bool, SandboxError> {
        let result = self
            .run_script(
                computer,
                CHECK_WORKSPACE_HAS_FILES,
                &[],
                None,
                PROBE_TIMEOUT_MS,
                context,
                false,
            )
            .await?;
        match result.exit_code {
            0 => Ok(true),
            1 => Ok(false),
            code => Err(SandboxError::Other(if result.stderr.trim().is_empty() {
                format!("remote disk workspace probe failed (exit {code})")
            } else {
                result.stderr.trim().to_owned()
            })),
        }
    }

    async fn unmount_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        ignore_errors: bool,
    ) -> Result<(), SandboxError> {
        let unmount = self.home.disk_provider().unmount_script().to_owned();
        let outcome: Result<(), SandboxError> = async {
            let workspace_path = self.resolve_workspace_path(computer, context).await?;
            let result = self
                .run_script(
                    computer,
                    &quiesce_and_unmount_script(),
                    &[&unmount, &workspace_path],
                    None,
                    UNMOUNT_TIMEOUT_MS,
                    context,
                    true,
                )
                .await?;
            if result.exit_code != 0 && !ignore_errors {
                return Err(SandboxError::Other(if result.stderr.trim().is_empty() {
                    format!("remote disk unmount failed (exit {})", result.exit_code)
                } else {
                    result.stderr.trim().to_owned()
                }));
            }
            Ok(())
        }
        .await;
        match outcome {
            Ok(()) => Ok(()),
            Err(error) => {
                if ignore_errors || is_sandbox_gone_error(&error) {
                    Ok(())
                } else {
                    Err(error)
                }
            }
        }
    }

    /// Mounts the disk when the preflight passes; `false`
    /// means the caller falls back to the archive path.
    async fn mount_disk(
        &self,
        computer: &ComputerRef,
        known_disk_id: Option<&str>,
        context: &AdapterContext,
        allow_fallback: bool,
    ) -> Result<bool, SandboxError> {
        let preflight = self.home.disk_provider().preflight_script().to_owned();
        let result = self
            .run_script(
                computer,
                RUN_FROM_ROOT_FOR_WORKSPACE,
                &[&preflight],
                None,
                PROBE_TIMEOUT_MS,
                context,
                false,
            )
            .await?;
        if result.exit_code != 0 {
            if allow_fallback {
                tracing::warn!(
                    provider = %self.home.disk_provider().provider_id(),
                    reason = %if result.stderr.trim().is_empty() { format!("exit {}", result.exit_code) } else { result.stderr.trim().to_owned() },
                    "remote disk not available in guest; falling back"
                );
                return Ok(false);
            }
            return Err(SandboxError::Other(if result.stderr.trim().is_empty() {
                format!("remote disk preflight failed (exit {})", result.exit_code)
            } else {
                result.stderr.trim().to_owned()
            }));
        }
        let workspace_path = self.resolve_workspace_path(computer, context).await?;
        let disk_id = match known_disk_id {
            Some(id) => id.to_owned(),
            None => self
                .home
                .ensure_disk(&computer.bot_id)
                .await
                .map_err(home_error)?,
        };
        let session_id = format!(
            "{}-{}",
            computer.kind.as_str(),
            if computer.provider_ref.is_empty() {
                crate::home::random_hex(4)
            } else {
                computer.provider_ref.clone()
            }
        );
        let mount = self
            .home
            .issue_mount(&computer.bot_id, &disk_id, &session_id, &context.signal)
            .await?;
        let mut env = HashMap::new();
        env.insert("ARCHIL_MOUNT_TOKEN".to_owned(), mount.env_token.clone());
        let outcome = self
            .run_script(
                computer,
                RUN_OUTSIDE_FOR_WORKSPACE,
                &[&mount.mount_script, &workspace_path],
                Some(env),
                MOUNT_TIMEOUT_MS,
                context,
                true,
            )
            .await;
        match outcome {
            Ok(result) if result.exit_code == 0 => Ok(true),
            Ok(result) => {
                self.revoke_best_effort(&computer.bot_id, context, &mount.token_id)
                    .await;
                Err(SandboxError::Other(if result.stderr.trim().is_empty() {
                    format!("remote disk mount failed (exit {})", result.exit_code)
                } else {
                    result.stderr.trim().to_owned()
                }))
            }
            Err(error) => {
                self.revoke_best_effort(&computer.bot_id, context, &mount.token_id)
                    .await;
                Err(error)
            }
        }
    }

    async fn revoke_best_effort(&self, home_key: &str, context: &AdapterContext, token_id: &str) {
        let cleanup = timeout_context(context, CLEANUP_TIMEOUT_MS);
        if let Err(error) = self
            .home
            .revoke_active_mount_token(home_key, &cleanup.signal, Some(token_id))
            .await
        {
            tracing::warn!(error = %error, "remote disk token revoke failed");
        }
    }

    async fn is_sandbox_awake(&self, computer: &ComputerRef, context: &AdapterContext) -> bool {
        if let Some(Ok(true)) = self.inner.is_stopped(computer, context).await {
            return false;
        }
        if let Some(result) = self.inner.is_running(computer, context).await {
            return matches!(result, Ok(true));
        }
        true
    }
}

#[allow(async_fn_in_trait)]
impl<I: SandboxProvider> SandboxProvider for RemoteDiskSandbox<I> {
    fn describe(&self) -> AdapterDescriptor<SandboxCapabilities> {
        self.inner.describe()
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        self.inner.owns_reference(kind, provider_ref)
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        self.inner.bills_while_running(kind)
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        self.inner.keeps_home(computer).await
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        self.inner
            .workspace_directories(computer, request, context)
            .await
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<NativeEnvironment>, SandboxError>> {
        self.inner.environment(computer, context).await
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        self.inner.provision(request, context).await
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        self.inner.provision_kind(home_key).await
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        self.inner.own_connection(home_key).await
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.inner.is_running(computer, context).await
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.inner.is_stopped(computer, context).await
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        if can_mount_in_guest(&computer.kind) {
            let record = self.home.load_disk(&computer.bot_id).await.ok().flatten();
            let mounted = match record {
                Some(record) if record.mount_token_id.is_some() => {
                    self.is_mounted(computer, context).await.unwrap_or(false)
                }
                _ => false,
            };
            return Some(Ok(mounted));
        }
        self.inner.has_mounted_home(computer, context).await
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner.prepare(computer, context).await?;
        if !can_mount_in_guest(&computer.kind) {
            return Ok(());
        }
        let existing = self
            .home
            .load_disk(&computer.bot_id)
            .await
            .map_err(home_error)?;
        let already_mounted = self.is_mounted(computer, context).await?;
        if existing
            .as_ref()
            .is_some_and(|r| r.mount_token_id.is_some())
            && already_mounted
        {
            return Ok(());
        }
        let fresh = computer.fresh == Some(true);
        if !fresh && !already_mounted && self.workspace_has_files(computer, context).await? {
            return Ok(());
        }
        if already_mounted {
            self.unmount_workspace(computer, context, false).await?;
        }
        let allow_fallback = fresh || existing.is_none();
        let mounted = self
            .mount_disk(
                computer,
                existing.as_ref().map(|r| r.disk_id.as_str()),
                context,
                allow_fallback,
            )
            .await?;
        if mounted {
            self.inner.prepare(computer, context).await?;
        }
        Ok(())
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        self.inner.execute(computer, request, context).await
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner
            .cancel_run_work(computer, computer_id, run_id, context)
            .await
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        self.inner
            .inspect_background_work(computer, marker_id, context)
            .await
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        self.inner.connect_screen(computer, request, context).await
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        self.inner
            .connect_terminal(computer, request, context)
            .await
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        self.inner
            .set_screen_control(computer, interactive, context, control_token)
            .await
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner.send_input(computer, input, lease, context).await
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        self.inner.observe(computer, context).await
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.inner.act(computer, request, context).await
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.inner.list_files(computer, path, context).await
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        if let Some(record) = self.home.load_disk(&computer.bot_id).await.ok().flatten() {
            let _ = record;
            return Some(
                self.home
                    .list_stopped_files(&computer.bot_id, path)
                    .await
                    .map(|maybe| {
                        maybe.map(|entries| {
                            entries
                                .into_iter()
                                .map(|e| ComputerFileEntry {
                                    path: e.path,
                                    kind: match e.kind {
                                        rakazo_contracts::computers::ComputerFileKind::Dir => {
                                            "dir".to_owned()
                                        }
                                        rakazo_contracts::computers::ComputerFileKind::File => {
                                            "file".to_owned()
                                        }
                                    },
                                    size: e.size as u64,
                                    executable: false,
                                })
                                .collect()
                        })
                    })
                    .map_err(home_error),
            );
        }
        self.inner
            .list_stopped_files(computer, path, context, saved_at)
            .await
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.inner
            .read_file(computer, path, context, max_bytes)
            .await
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        if let Some(record) = self.home.load_disk(&computer.bot_id).await.ok().flatten() {
            let _ = record;
            return Some(
                self.home
                    .read_stopped_file(&computer.bot_id, path, max_bytes)
                    .await
                    .map_err(home_error),
            );
        }
        self.inner
            .read_stopped_file(computer, path, context, max_bytes, saved_at)
            .await
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner.write_file(computer, file, context).await
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        self.inner.export_workspace(computer, context, limits).await
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner.import_workspace(computer, files, context).await
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        self.inner.snapshot(computer, context).await
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        self.inner.keep_alive(computer).await
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.inner.release_screen(computer, context).await
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        self.inner.page_browser(computer, request, context).await
    }

    fn configure_browser_egress(&self) -> Option<ConfigureBrowserEgress> {
        self.inner.configure_browser_egress()
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let in_guest = can_mount_in_guest(&computer.kind);
        let record = if in_guest {
            self.home.load_disk(&computer.bot_id).await.ok().flatten()
        } else {
            None
        };
        let token_to_revoke = record.as_ref().and_then(|r| r.mount_token_id.clone());
        let mut unmounted = false;
        if in_guest
            && token_to_revoke.is_some()
            && !discard_unsaved
            && self.is_sandbox_awake(computer, context).await
            && self.is_mounted_for_teardown(computer, context).await?
        {
            self.unmount_workspace(computer, context, false).await?;
            unmounted = true;
        }
        match self.inner.stop(computer, context, discard_unsaved).await {
            Ok(()) => {}
            Err(error) => {
                if in_guest
                    && let Some(token) = &token_to_revoke
                    && is_sandbox_gone_error(&error)
                {
                    self.revoke_best_effort(&computer.bot_id, context, token)
                        .await;
                    return Err(error);
                }
                if unmounted && let Some(record) = &record {
                    let remount_ctx = timeout_context(context, MOUNT_TIMEOUT_MS);
                    let _ = self
                        .mount_disk(computer, Some(&record.disk_id), &remount_ctx, false)
                        .await;
                }
                return Err(error);
            }
        }
        if in_guest && let Some(token) = &token_to_revoke {
            self.revoke_best_effort(&computer.bot_id, context, token)
                .await;
        }
        Ok(())
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let in_guest = can_mount_in_guest(&computer.kind);
        let record = if in_guest {
            self.home.load_disk(&computer.bot_id).await.ok().flatten()
        } else {
            None
        };
        let token_to_revoke = record.as_ref().and_then(|r| r.mount_token_id.clone());
        let mut unmounted = false;
        if in_guest && token_to_revoke.is_some() && self.is_sandbox_awake(computer, context).await {
            if discard_unsaved {
                let probe_ctx = timeout_context(context, PROBE_TIMEOUT_MS);
                let cleanup_ctx = timeout_context(context, CLEANUP_TIMEOUT_MS);
                let mounted = self
                    .is_mounted_for_teardown(computer, &probe_ctx)
                    .await
                    .unwrap_or(false);
                if mounted {
                    match self.unmount_workspace(computer, &cleanup_ctx, false).await {
                        Ok(()) => unmounted = true,
                        Err(error) => {
                            tracing::warn!(error = %error, "remote disk unmount before forced destroy failed");
                        }
                    }
                }
            } else if self.is_mounted_for_teardown(computer, context).await? {
                self.unmount_workspace(computer, context, false).await?;
                unmounted = true;
            }
        }
        match self.inner.destroy(computer, context, discard_unsaved).await {
            Ok(()) => {}
            Err(error) => {
                if in_guest
                    && let Some(token) = &token_to_revoke
                    && is_sandbox_gone_error(&error)
                {
                    self.revoke_best_effort(&computer.bot_id, context, token)
                        .await;
                    return Err(error);
                }
                if unmounted
                    && !is_sandbox_gone_error(&error)
                    && let Some(record) = &record
                {
                    let remount_ctx = timeout_context(context, MOUNT_TIMEOUT_MS);
                    let _ = self
                        .mount_disk(computer, Some(&record.disk_id), &remount_ctx, false)
                        .await;
                }
                return Err(error);
            }
        }
        if in_guest && let Some(token) = &token_to_revoke {
            self.revoke_best_effort(&computer.bot_id, context, token)
                .await;
        }
        Ok(())
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        self.inner.delete_machine(machine, signal).await
    }
}
