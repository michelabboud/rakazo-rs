//! The base for hosted desktop machines (TOOL-49; TS
//! `RemoteDesktopSandboxProvider` in
//! `computers/sandbox/remote-desktop-sandbox.ts`): a machine a
//! provider starts from a template, pauses and resumes, driven
//! through its client ([`RemoteDesktopSdk`]). Screens, observe
//! and act come from [`LinuxDesktop`] over a host backed by this
//! module's handle cache; commands, files and the workspace
//! archive run here. The E2B, Novita, instabox and DigitalOcean
//! clients (TOOL-50+) only supply the two traits.
//!
//! Divergences from TS, by design: the API key lives in the SDK
//! client rather than being passed per call (the plan contract),
//! and an unsafe-stop error from a command pauses the machine
//! here before it is reported (the TS subclasses pause in their
//! own wrappers). The page-browser helper files are vendored
//! under `page_files/` because this tree has no `infra/` copy to
//! read at runtime.

use std::collections::HashMap;
use std::sync::Arc;

use crate::computers::{
    ComputerActionRequest, ComputerActionResult, ComputerFileEntry, ComputerInput,
    ComputerObservation, ComputerRef, ComputerSize, ConfigureBrowserEgress, ControlLeaseRef,
    PageBrowserCommand, PageBrowserResult, PortableFile, ProcessEvent, SandboxCapabilities,
    SandboxError, SandboxProvider, ScreenRequest, ScreenSession, SnapshotRef, TerminalRequest,
    TerminalSession, WorkspaceExportLimits,
};
use crate::types::{AbortSignal, AdapterContext, AdapterDescriptor};

use super::desktop_scripts::{DesktopEnv, PREPARE_LINUX_DESKTOP};
use super::linux_desktop::{
    DesktopHost, DesktopRun, LinuxDesktop, SecretText, observation_snapshot, on_bot_screen,
};
use super::remote_archive::read_remote_archive;
use super::remote_page::{install_page_browser, run_with_private_input};
use super::workspace_shell::{
    normalize_workspace_path, shell_quote, workspace_cwd, workspace_path, workspace_relative_path,
};

/// The display every hosted desktop starts at (TS `DISPLAY_START`).
const DISPLAY_START: i64 = 20;
/// Where a hosted computer keeps its workspace.
pub const REMOTE_WORKSPACE: &str = "/home/user/rakazo-home";
const REMOTE_BROWSER_PROFILES: &str = "/home/user/rakazo-home/.browser-profiles";
/// One finished command on a hosted machine (TS `CommandResult`).
#[derive(Clone, Debug, Default)]
pub struct CommandResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub error: Option<String>,
}

/// How one command runs (TS `CommandStartOpts`).
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub cwd: Option<String>,
    pub envs: HashMap<String, String>,
    pub timeout_ms: Option<u64>,
    pub signal: Option<AbortSignal>,
}

/// One entry of a remote folder listing (TS `EntryInfo`).
#[derive(Clone, Debug, Default)]
pub struct RemoteEntry {
    pub name: String,
    /// `file`, `dir`, or the provider's own word for other kinds.
    pub entry_type: Option<String>,
    pub size: u64,
    pub mode: u32,
}

/// How a new hosted machine is made (TS
/// `remoteDesktopCreateOptions`): pause on timeout at 1280x800,
/// labelled with the bot it belongs to. The API key is the SDK
/// client's own, so it is not part of these options.
#[derive(Clone, Debug)]
pub struct CreateOptions {
    pub bot_id: String,
    pub timeout_ms: u64,
    pub metadata: HashMap<String, String>,
    pub resolution: (u32, u32),
    pub on_timeout_pause: bool,
    pub auto_resume: bool,
}

/// The create options for one bot's new computer.
pub fn remote_desktop_create_options(bot_id: &str) -> CreateOptions {
    CreateOptions {
        bot_id: bot_id.to_owned(),
        timeout_ms: sandbox_idle_ms(),
        metadata: HashMap::from([
            ("botId".to_owned(), bot_id.to_owned()),
            ("rakazo".to_owned(), "computer".to_owned()),
        ]),
        resolution: (1280, 800),
        on_timeout_pause: true,
        auto_resume: false,
    }
}

/// A hosted machine through its provider's client (TS
/// `RemoteDesktop`). Absolute end times: activity does not move
/// them, only [`RemoteDesktop::set_timeout`] does.
#[async_trait::async_trait]
pub trait RemoteDesktop: Send + Sync {
    fn id(&self) -> &str;
    /// The token a gateway asks for in a named header, where the
    /// provider's gateway requires one.
    fn traffic_access_token(&self) -> Option<&str> {
        None
    }
    /// The size this running machine has, where the provider can
    /// say.
    async fn read_size(&self) -> Option<ComputerSize> {
        None
    }
    /// Moves the machine's end time to `timeout_ms` from now.
    async fn set_timeout(&self, timeout_ms: u64) -> Result<(), SandboxError>;
    /// The provider's name for one of the machine's ports.
    fn host(&self, port: i64) -> String;
    /// For a provider that publishes no host: the proxy reaches
    /// each screen port through this instead.
    fn has_tunnel(&self) -> bool {
        false
    }
    fn tunnel_url(&self, _port: i64) -> Option<String> {
        None
    }
    fn tunnel_headers(&self) -> HashMap<String, String> {
        HashMap::new()
    }
    async fn run(&self, command: &str, options: &RunOptions)
    -> Result<CommandResult, SandboxError>;
    async fn make_dir(&self, path: &str) -> Result<bool, SandboxError>;
    async fn list(
        &self,
        path: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<RemoteEntry>, SandboxError>;
    async fn info(
        &self,
        path: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<RemoteEntry, SandboxError>;
    async fn read(&self, path: &str, signal: Option<&AbortSignal>)
    -> Result<Vec<u8>, SandboxError>;
    async fn write(
        &self,
        files: Vec<(String, Vec<u8>)>,
        signal: Option<&AbortSignal>,
    ) -> Result<(), SandboxError>;
}

/// Starts and stops hosted machines from a template (TS
/// `RemoteDesktopSdk`). Optional operations answer `None` where
/// the provider has no such call.
#[async_trait::async_trait]
pub trait RemoteDesktopSdk: Send + Sync {
    /// `size` is the plan's size for a new computer; an SDK
    /// without sizes ignores it.
    async fn create(
        &self,
        template: &str,
        options: &CreateOptions,
        size: Option<ComputerSize>,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError>;
    /// Moves a stopped or paused computer to `size` before it
    /// starts; a running one keeps its size. Errors with
    /// [`SandboxError::SizeUnavailable`] when the computer
    /// cannot start at that size.
    async fn resize(&self, _id: &str, _size: ComputerSize) -> Option<Result<(), SandboxError>> {
        None
    }
    /// Connects, resuming a paused machine.
    async fn connect(
        &self,
        id: &str,
        timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError>;
    /// Connects only a machine that is already running, where
    /// the provider can tell the difference.
    fn has_connect_running(&self) -> bool {
        false
    }
    async fn connect_running(
        &self,
        id: &str,
        timeout_ms: u64,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        self.connect(id, timeout_ms).await
    }
    /// Moves a machine's end time without resuming it.
    async fn keep_alive(&self, _id: &str, _timeout_ms: u64) -> Option<Result<(), SandboxError>> {
        None
    }
    /// Reads the machine's state without resuming it.
    async fn is_running(
        &self,
        _id: &str,
        _signal: &AbortSignal,
    ) -> Option<Result<bool, SandboxError>> {
        None
    }
    async fn pause(&self, id: &str) -> Result<(), SandboxError>;
    /// False means the machine was already gone.
    async fn kill(&self, id: &str) -> Result<bool, SandboxError>;
}

use super::remote_core::{
    RemoteCore, is_template_missing, keeping_awake, sandbox_command_argv, sandbox_id, url_port,
    write_remote_files,
};
/// The connection machinery this provider is built on.
pub use super::remote_core::{
    RemoteDesktopConfig, bounded_sandbox_command_timeout_ms, is_sandbox_gone_error,
    is_sandbox_not_running, list_remote_entries, remote_entry_info, sandbox_command_timeout_ms,
    sandbox_idle_ms,
};

/// The hosted provider (TS `RemoteDesktopSandboxProvider`): a
/// [`LinuxDesktop`] over the connection state, plus the
/// machine operations that run here.
pub struct RemoteDesktopSandbox {
    core: Arc<RemoteCore>,
    desktops: LinuxDesktop<RemoteDesktopHost>,
}

fn computer_ref(
    id: String,
    bot_id: String,
    kind: String,
    fresh: bool,
    size: Option<ComputerSize>,
) -> ComputerRef {
    ComputerRef {
        provider_ref: id.clone(),
        id,
        bot_id,
        kind,
        fresh: Some(fresh),
        started: None,
        size,
        start_size: None,
        trial: None,
        own_connection: None,
    }
}

impl RemoteDesktopSandbox {
    pub fn new(config: RemoteDesktopConfig, sdk: Arc<dyn RemoteDesktopSdk>) -> Self {
        let core = Arc::new(RemoteCore::new(config, sdk));
        let desktops = LinuxDesktop::new(RemoteDesktopHost { core: core.clone() });
        Self { core, desktops }
    }

    /// Prefer the right-sized template; an account that has not
    /// built it keeps the stock one.
    async fn create_desktop(
        &self,
        options: &CreateOptions,
        size: Option<ComputerSize>,
    ) -> Result<Arc<dyn RemoteDesktop>, SandboxError> {
        match self
            .core
            .sdk
            .create(&self.core.config.template, options, size)
            .await
        {
            Ok(desktop) => Ok(desktop),
            Err(error) => {
                let Some(fallback) = &self.core.config.fallback_template else {
                    return Err(error);
                };
                if !is_template_missing(&error) {
                    return Err(error);
                }
                tracing::warn!(
                    template = %self.core.config.template,
                    "{} computer template is not built; using the stock desktop template",
                    self.core.config.label
                );
                self.core.sdk.create(fallback, options, size).await
            }
        }
    }

    /// A screen session's tunnel and headers (TS
    /// `withTrafficAccess`): a tunnel wins, then the named
    /// traffic-token header; a missing token stays off.
    fn traffic_access(
        &self,
        computer: &ComputerRef,
        url: Option<&str>,
    ) -> (Option<String>, Option<HashMap<String, String>>) {
        let id = sandbox_id(computer);
        let Some(desktop) = self.core.boxes.lock().unwrap().get(&id).cloned() else {
            return (None, None);
        };
        if desktop.has_tunnel()
            && let Some(url) = url
        {
            let port = url_port(url);
            return (desktop.tunnel_url(port), Some(desktop.tunnel_headers()));
        }
        if let (Some(header), Some(token)) = (
            &self.core.config.traffic_access_header,
            desktop.traffic_access_token(),
        ) {
            let token = token.to_owned();
            return (None, Some(HashMap::from([(header.clone(), token)])));
        }
        (None, None)
    }
}

/// What the desktop needs from this provider (TS the
/// `LinuxDesktop` host object): the hosted machine's
/// environment, setup commands, private-input commands and its
/// protected screen URL.
#[derive(Clone)]
struct RemoteDesktopHost {
    core: Arc<RemoteCore>,
}

#[async_trait::async_trait]
impl DesktopHost for RemoteDesktopHost {
    async fn environment(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
    ) -> Result<DesktopEnv, SandboxError> {
        Ok(DesktopEnv {
            home_dir: "/home/user".to_owned(),
            workspace_dir: REMOTE_WORKSPACE.to_owned(),
            browser_profiles_dir: REMOTE_BROWSER_PROFILES.to_owned(),
            display_start: DISPLAY_START,
            preserve_primary_display: false,
            port_start: Some(6100),
            // The provider port proxy reaches the isolated
            // sandbox through its network interface.
            bind_host: "0.0.0.0".to_owned(),
        })
    }

    async fn run(
        &self,
        computer: &ComputerRef,
        command: &str,
        context: &AdapterContext,
    ) -> Result<DesktopRun, SandboxError> {
        let result = self
            .core
            .run_setup_command(
                computer,
                command,
                Some(context.signal.clone()),
                bounded_sandbox_command_timeout_ms(None),
            )
            .await?;
        Ok(DesktopRun {
            code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
        })
    }

    async fn screen_url(
        &self,
        computer: &ComputerRef,
        port: i64,
        _context: &AdapterContext,
    ) -> Result<Option<String>, SandboxError> {
        let desktop = self.core.box_for(computer, false).await?;
        // The host only names the screen inside the tunnel;
        // without one it reaches nothing.
        Ok(Some(if desktop.has_tunnel() {
            format!("http://screen.invalid:{port}/vnc.html")
        } else {
            format!("https://{}/vnc.html", desktop.host(port))
        }))
    }

    async fn run_with_input(
        &self,
        computer: &ComputerRef,
        command: &str,
        input: &SecretText,
        timeout_ms: u32,
        context: &AdapterContext,
    ) -> Option<Result<DesktopRun, SandboxError>> {
        let result = run_with_private_input(
            &self.core,
            computer,
            command,
            input.expose(),
            u64::from(timeout_ms),
            context,
        )
        .await;
        Some(result.map(|(code, stdout)| DesktopRun {
            code,
            stdout,
            stderr: String::new(),
        }))
    }

    fn supports_input(&self) -> bool {
        true
    }
}

impl SandboxProvider for RemoteDesktopSandbox {
    fn describe(&self) -> AdapterDescriptor<SandboxCapabilities> {
        AdapterDescriptor {
            id: self.core.config.id.clone(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: SandboxCapabilities {
                graphical: true,
                pty: true,
                snapshots: true,
                takeover: true,
                persistent_home: true,
                multi_screen: Some(true),
            },
        }
    }

    fn bills_while_running(&self, _kind: &str) -> Option<bool> {
        Some(true)
    }

    async fn provision(
        &self,
        request: crate::computers::ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        if let (Some(provider_ref), Some(provider_kind)) =
            (&request.provider_ref, &request.provider_kind)
            && *provider_kind == self.core.config.id
        {
            let attempt = async {
                if let Some(size) = request.size
                    && let Some(result) = self.core.sdk.resize(provider_ref, size).await
                {
                    result?;
                }
                let probe = computer_ref(
                    provider_ref.clone(),
                    request.bot_id.clone(),
                    self.core.config.id.clone(),
                    false,
                    None,
                );
                self.core.box_for(&probe, true).await
            }
            .await;
            match attempt {
                Ok(desktop) => {
                    let size = desktop.read_size().await;
                    return Ok(computer_ref(
                        desktop.id().to_owned(),
                        request.bot_id.clone(),
                        self.core.config.id.clone(),
                        false,
                        size,
                    ));
                }
                Err(error) => {
                    self.core.boxes.lock().unwrap().remove(provider_ref);
                    // A transport failure says nothing about
                    // the workspace still on the server.
                    if !is_sandbox_gone_error(&error) {
                        return Err(error);
                    }
                }
            }
        }
        let options = remote_desktop_create_options(&request.bot_id);
        let desktop = self.create_desktop(&options, request.size).await?;
        let id = desktop.id().to_owned();
        self.core
            .boxes
            .lock()
            .unwrap()
            .insert(id.clone(), desktop.clone());
        self.core.touch(&id);
        let size = desktop.read_size().await;
        Ok(computer_ref(
            id,
            request.bot_id.clone(),
            self.core.config.id.clone(),
            true,
            size,
        ))
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        if computer.kind != self.core.config.id {
            return Some(Ok(false));
        }
        match self
            .core
            .sdk
            .is_running(&sandbox_id(computer), &context.signal)
            .await
        {
            None => Some(Ok(false)),
            Some(Ok(running)) => Some(Ok(running)),
            Some(Err(error)) => Some(if is_sandbox_gone_error(&error) {
                Ok(false)
            } else {
                Err(error)
            }),
        }
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        if computer.fresh == Some(true) {
            self.core
                .use_desktop(computer, |desktop| async move {
                    desktop.make_dir(REMOTE_WORKSPACE).await.map(|_| ())
                })
                .await?;
        }
        let result = self
            .core
            .run_setup_command(
                computer,
                PREPARE_LINUX_DESKTOP.as_str(),
                Some(context.signal.clone()),
                bounded_sandbox_command_timeout_ms(None),
            )
            .await?;
        if result.exit_code != 0 {
            return Err(SandboxError::Other(if result.stderr.is_empty() {
                "could not prepare computer desktop tools".to_owned()
            } else {
                result.stderr
            }));
        }
        if self.core.config.page_browser {
            install_page_browser(&self.core, computer, context).await?;
        }
        Ok(())
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        requested: crate::computers::CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let request = on_bot_screen(requested, context, DISPLAY_START);
        let cwd = if request.outside_workspace {
            "/tmp".to_owned()
        } else {
            workspace_cwd(REMOTE_WORKSPACE, request.cwd.as_deref(), &["/home/user"])?
        };
        let command = sandbox_command_argv(&request)
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let result = self
            .core
            .run(
                computer,
                &command,
                &RunOptions {
                    cwd: Some(cwd),
                    envs: request.env.clone(),
                    timeout_ms: Some(bounded_sandbox_command_timeout_ms(request.timeout_ms)),
                    signal: Some(context.signal.clone()),
                },
            )
            .await?;
        let mut events = Vec::new();
        if !result.stdout.is_empty() {
            events.push(ProcessEvent::Stdout {
                data: result.stdout,
            });
        }
        if !result.stderr.is_empty() {
            events.push(ProcessEvent::Stderr {
                data: result.stderr,
            });
        }
        events.push(ProcessEvent::Exit {
            code: result.exit_code,
        });
        Ok(events)
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        let mut session = self
            .desktops
            .connect_screen(computer, &request, context)
            .await?;
        let (tunnel, headers) = self.traffic_access(computer, session.url.as_deref());
        if tunnel.is_some() {
            session.tunnel = tunnel;
        }
        if headers.is_some() {
            session.headers = headers;
        }
        Ok(session)
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        let result = async {
            let mut session = self
                .desktops
                .connect_terminal(computer, &request, context)
                .await?;
            let (tunnel, headers) = self.traffic_access(computer, Some(&session.url));
            if tunnel.is_some() {
                session.tunnel = tunnel;
            }
            if let Some(headers) = headers {
                session.headers = headers;
            }
            Ok::<TerminalSession, SandboxError>(session)
        }
        .await;
        Some(result)
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        self.desktops
            .set_screen_control(computer, interactive, context, control_token)
            .await
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        _lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.send_input(computer, &input, context).await
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        self.desktops.observe(computer, context).await
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.desktops.act(computer, &request, context).await
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        directory: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        let relative = workspace_relative_path(REMOTE_WORKSPACE, directory)?;
        let dir = workspace_path(REMOTE_WORKSPACE, &relative)?;
        let signal = context.signal.clone();
        let entries = self
            .core
            .use_desktop(computer, |desktop| {
                let dir = dir.clone();
                async move { desktop.list(&dir, Some(&signal)).await }
            })
            .await?;
        let mut out = Vec::new();
        for entry in entries {
            let Some(kind) = entry.entry_type.as_deref() else {
                continue;
            };
            if kind != "file" && kind != "dir" {
                continue;
            }
            let joined = if relative.is_empty() {
                entry.name.clone()
            } else {
                format!("{relative}/{}", entry.name)
            };
            out.push(ComputerFileEntry {
                path: normalize_workspace_path(&joined)?,
                kind: kind.to_owned(),
                size: entry.size,
                executable: kind == "file" && entry.mode & 0o100 != 0,
            });
        }
        Ok(out)
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        let target = workspace_path(REMOTE_WORKSPACE, path)?;
        let signal = context.signal.clone();
        self.core
            .use_desktop(computer, |desktop| async move {
                if let Some(max) = max_bytes {
                    let info = desktop.info(&target, Some(&signal)).await?;
                    if info.size > max {
                        return Err(SandboxError::FileTooLarge { max_bytes: max });
                    }
                }
                let content = desktop.read(&target, Some(&signal)).await?;
                // The file can grow between the size check and
                // the read.
                if let Some(max) = max_bytes
                    && content.len() as u64 > max
                {
                    return Err(SandboxError::FileTooLarge { max_bytes: max });
                }
                Ok(content)
            })
            .await
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        let signal = context.signal.clone();
        self.core
            .use_desktop(computer, |desktop| async move {
                write_remote_files(&desktop, &[file], Some(&signal)).await
            })
            .await
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        let desktop = self.core.box_for(computer, false).await?;
        self.desktops.stop_browsers(computer, context).await?;
        let result = keeping_awake(
            &desktop,
            read_remote_archive(&self.core, computer, &desktop, context, limits),
        )
        .await;
        match result {
            Ok(files) => Ok(files),
            Err(error) => Err(self.core.recover(computer, &desktop, error).await),
        }
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.stop_browsers(computer, context).await?;
        for batch in files.chunks(32) {
            let batch = batch.to_vec();
            let signal = context.signal.clone();
            self.core
                .use_desktop(computer, |desktop| async move {
                    write_remote_files(&desktop, &batch, Some(&signal)).await
                })
                .await?;
        }
        // Imported browser profiles remain dormant until their
        // owning bot needs a desktop.
        Ok(())
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        Ok(observation_snapshot(
            &self.desktops.observe(computer, context).await?,
        ))
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        match self
            .core
            .sdk
            .keep_alive(&sandbox_id(computer), sandbox_idle_ms())
            .await
        {
            Some(result) => result,
            None => {
                // Force the probe: extend the timeout, or
                // reconnect, which resumes the sandbox and throws
                // when it is gone.
                self.core
                    .last_touched_at
                    .lock()
                    .unwrap()
                    .remove(&sandbox_id(computer));
                self.core.box_for(computer, false).await.map(|_| ())
            }
        }
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.release_screen(computer, context).await
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        if !self.core.config.page_browser {
            return None;
        }
        Some(
            self.desktops
                .page_browser(computer, &request, context)
                .await,
        )
    }

    fn configure_browser_egress(&self) -> Option<ConfigureBrowserEgress> {
        let desktops = self.desktops.clone();
        Some(Arc::new(move |computer, route, context| {
            let desktops = desktops.clone();
            Box::pin(async move {
                desktops
                    .configure_browser_egress(&computer, &route, &context)
                    .await
                    .unwrap_or(false)
            })
        }))
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let id = sandbox_id(computer);
        self.core.forget(&id);
        // A failed pause leaves the sandbox running and billing,
        // so the caller must know.
        self.core.sdk.pause(&id).await
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        let id = sandbox_id(computer);
        self.core.forget(&id);
        // Killing by id never resumes a paused sandbox; false
        // means it was already gone.
        self.core.sdk.kill(&id).await.map(|_| ())
    }
}
