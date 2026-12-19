//! A computer started from the published image
//! and reached over an exec transport
//! (TOOL-45, TS `ImageComputerSandbox` in
//! `computers/sandbox/image-computer-sandbox.ts`):
//! providers supply the machine lifecycle, the
//! transport and the screen address; commands,
//! files, workspace transfer and screens work
//! the same on all of them. [`ImageComputerSandbox`]
//! is that blanket over [`ImageComputer`]; a
//! provider struct keeps only provision,
//! is-running, stop and destroy.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;

use crate::computers::{
    CommandRequest, ComputerActionRequest, ComputerActionResult, ComputerFileEntry, ComputerInput,
    ComputerObservation, ComputerRef, ConfigureBrowserEgress, ControlLeaseRef, PageBrowserCommand,
    PageBrowserResult, PortableFile, ProcessEvent, SandboxCapabilities, SandboxError,
    SandboxProvider, ScreenRequest, SnapshotRef, TerminalRequest, TerminalSession,
};
use crate::types::{AdapterContext, AdapterDescriptor, BoxFuture};

use super::desktop_scripts::DesktopEnv;
use super::exec_computer::{COMPUTER_IMAGE_WORKSPACE as WORKSPACE, ExecComputer};
use super::linux_desktop::{
    DesktopHost, DesktopRun, LinuxDesktop, SecretText, observation_snapshot, on_bot_screen,
};
use super::{ByteStream, RawExec, RawStream};

/// The first display number image screens use
/// (TS `DISPLAY_START`).
pub const DISPLAY_START: i64 = 20;
/// The image's screen gateway port (TS `READY_PORT`).
pub const READY_PORT: i64 = 6080;
/// The first screen's ports (TS `DESKTOP_PORT_START`).
pub const DESKTOP_PORT_START: i64 = 6100;

/// What an image provider supplies (TS
/// `ImageComputerSandbox`'s abstract surface):
/// its kind and label, the exec transport, the
/// screen address and relay bind host, and the
/// hooks with defaults.
#[allow(async_fn_in_trait)]
pub trait ImageComputer: Send + Sync {
    fn kind(&self) -> &str;
    fn label(&self) -> &str;
    /// Run an argv in the computer as the image
    /// user (TS `execRaw`).
    fn exec_raw<'a>(
        &'a self,
        computer: &'a ComputerRef,
        argv: Vec<String>,
        stdin: Option<ByteStream>,
        timeout: Duration,
        pty: bool,
        signal: &'a crate::types::AbortSignal,
    ) -> BoxFuture<'a, Result<RawStream, SandboxError>>;
    /// Whether the transport carries stdin; the
    /// page browser exists only then.
    fn supports_input(&self) -> bool {
        false
    }
    /// The address the screen ports are reached on.
    fn screen_address<'a>(
        &'a self,
        computer: &'a ComputerRef,
        context: &'a AdapterContext,
    ) -> BoxFuture<'a, Result<String, SandboxError>>;
    /// The family the screen relay listens on.
    fn relay_bind_host<'a>(
        &'a self,
        _computer: &'a ComputerRef,
        _context: &'a AdapterContext,
    ) -> BoxFuture<'a, Result<String, SandboxError>> {
        Box::pin(async move { Ok("127.0.0.1".to_owned()) })
    }
    /// Whether the computer keeps its home in place across stops.
    fn persistent_home(&self) -> bool {
        false
    }
    /// Whether the browser runs in its own memory space.
    fn browser_vm_memory(&self) -> bool {
        false
    }
    /// Allocate or reconnect the computer (TS
    /// abstract `provision`): the provider's own.
    async fn provision(
        &self,
        _request: crate::computers::ProvisionRequest,
        _context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        Err(SandboxError::Other(
            "image computer provision is the provider's own".to_owned(),
        ))
    }
    /// Stop the computer, keeping its disk (TS
    /// abstract `stop`).
    async fn stop(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other(
            "image computer stop is the provider's own".to_owned(),
        ))
    }
    /// Destroy the computer and its disk (TS
    /// abstract `destroy`).
    async fn destroy(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        _discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        Err(SandboxError::Other(
            "image computer destroy is the provider's own".to_owned(),
        ))
    }
    /// Lets a provider report a computer that is
    /// gone when taking or giving back control fails.
    fn screen_control_failure(
        &self,
        _computer: &ComputerRef,
        _context: &AdapterContext,
        error: SandboxError,
    ) -> SandboxError {
        error
    }
}

impl<T: ImageComputer> RawExec for Arc<T> {
    fn exec<'a>(
        &'a self,
        computer: &'a ComputerRef,
        argv: Vec<String>,
        stdin: Option<ByteStream>,
        timeout: Duration,
        pty: bool,
        signal: &'a crate::types::AbortSignal,
    ) -> BoxFuture<'a, Result<RawStream, SandboxError>> {
        self.as_ref()
            .exec_raw(computer, argv, stdin, timeout, pty, signal)
    }
}

/// The desktop host an image provider runs on
/// (TS the `LinuxDesktop` host object): the
/// image environment, bash runs through the
/// exec computer, stdin runs straight through
/// the transport, and the embed page URL.
struct ImageDesktopHost<T: ImageComputer> {
    inner: Arc<T>,
    shell: Arc<ExecComputer<Arc<T>>>,
}

impl<T: ImageComputer> Clone for ImageDesktopHost<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            shell: self.shell.clone(),
        }
    }
}

#[async_trait::async_trait]
impl<T: ImageComputer> DesktopHost for ImageDesktopHost<T> {
    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<DesktopEnv, SandboxError> {
        Ok(DesktopEnv {
            home_dir: WORKSPACE.to_owned(),
            workspace_dir: WORKSPACE.to_owned(),
            browser_profiles_dir: format!("{WORKSPACE}/.browser-profiles"),
            display_start: DISPLAY_START,
            preserve_primary_display: false,
            port_start: Some(DESKTOP_PORT_START),
            bind_host: self.inner.relay_bind_host(computer, context).await?,
        })
    }

    async fn run(
        &self,
        computer: &ComputerRef,
        command: &str,
        context: &AdapterContext,
    ) -> Result<DesktopRun, SandboxError> {
        let out = self
            .shell
            .run(
                computer,
                vec!["bash".to_owned(), "-c".to_owned(), command.to_owned()],
                &context.signal,
                None,
            )
            .await?;
        Ok(DesktopRun {
            code: out.code,
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    async fn run_with_input(
        &self,
        computer: &ComputerRef,
        command: &str,
        input: &SecretText,
        timeout_ms: u32,
        context: &AdapterContext,
    ) -> Option<Result<DesktopRun, SandboxError>> {
        if !self.inner.supports_input() {
            return None;
        }
        let secret_bytes = bytes::Bytes::copy_from_slice(input.expose().as_bytes());
        let stdin: ByteStream =
            Box::pin(futures_util::stream::once(async move { Ok(secret_bytes) }));
        let started = Instant::now();
        let timeout = Duration::from_millis(timeout_ms as u64);
        let collected = self
            .shell
            .collect(
                computer,
                vec!["bash".to_owned(), "-c".to_owned(), command.to_owned()],
                &context.signal,
                8 * 1024 * 1024,
                Some(stdin),
                Some(timeout),
            )
            .await;
        Some(match collected {
            Ok(out) => {
                // The caller's deadline ended the wait, and the
                // caller did not cancel: the timeout the caller
                // expects (TS runWithInput).
                let code = if started.elapsed() >= timeout && !context.signal.is_aborted() {
                    124
                } else {
                    out.code
                };
                Ok(DesktopRun {
                    code,
                    stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                })
            }
            Err(error) => Err(error),
        })
    }

    async fn screen_url(
        &self,
        computer: &ComputerRef,
        port: i64,
        context: &AdapterContext,
    ) -> Result<Option<String>, SandboxError> {
        let address = self.inner.screen_address(computer, context).await?;
        let host = if address.contains(':') {
            format!("[{address}]")
        } else {
            address
        };
        Ok(Some(format!("http://{host}:{port}/embed.html")))
    }

    fn browser_vm_memory(&self) -> bool {
        self.inner.browser_vm_memory()
    }

    fn supports_input(&self) -> bool {
        self.inner.supports_input()
    }
}

/// A sandbox whose screens are a
/// [`LinuxDesktop`]: its screen methods hand
/// straight to it (TS `ImageComputerSandbox`
/// over `LinuxDesktopSandbox`). Provision,
/// is-running, stop and destroy stay on the
/// provider struct, which wraps this blanket.
pub struct ImageComputerSandbox<T: ImageComputer> {
    inner: Arc<T>,
    shell: ExecComputer<Arc<T>>,
    desktops: LinuxDesktop<ImageDesktopHost<T>>,
}

impl<T: ImageComputer> ImageComputerSandbox<T> {
    pub fn new(inner: Arc<T>) -> Self {
        let label = inner.label().to_owned();
        let shell = ExecComputer::new(inner.clone(), &label);
        let host = ImageDesktopHost {
            inner: inner.clone(),
            shell: Arc::new(ExecComputer::new(inner.clone(), &label)),
        };
        Self {
            inner,
            shell,
            desktops: LinuxDesktop::new(host),
        }
    }

    /// True once the image's screen gateway
    /// answers inside the computer (TS
    /// `screenGatewayUp`).
    pub async fn screen_gateway_up(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> bool {
        let probe = self
            .shell
            .run(
                computer,
                vec![
                    "bash".to_owned(),
                    "-c".to_owned(),
                    format!(": </dev/tcp/127.0.0.1/{READY_PORT}"),
                ],
                &context.signal,
                Some(Duration::from_millis(10_000)),
            )
            .await;
        matches!(probe, Ok(out) if out.code == 0)
    }
}

impl<T: ImageComputer + 'static> SandboxProvider for ImageComputerSandbox<T> {
    fn describe(&self) -> AdapterDescriptor<SandboxCapabilities> {
        AdapterDescriptor {
            id: self.inner.kind().to_owned(),
            contract_version: "1".to_owned(),
            adapter_version: "0.1.0".to_owned(),
            capabilities: SandboxCapabilities {
                graphical: true,
                pty: true,
                snapshots: true,
                takeover: true,
                persistent_home: self.inner.persistent_home(),
                multi_screen: Some(true),
            },
        }
    }

    async fn provision(
        &self,
        request: crate::computers::ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        self.inner.provision(request, context).await
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.inner.stop(computer, context, discard_unsaved).await
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.inner.destroy(computer, context, discard_unsaved).await
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.shell.prepare(computer, &context.signal).await
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        let request = on_bot_screen(request, context, DISPLAY_START);
        let mut events = Vec::new();
        let mut stream = self
            .shell
            .execute_stream(computer, &request, &context.signal);
        while let Some(event) = stream.next().await {
            events.push(event?);
        }
        Ok(events)
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        // The API already holds the human control
        // token; the terminal ignores the fence.
        let mut context = context.clone();
        context.screen_lease_id = None;
        Some(
            self.desktops
                .connect_terminal(computer, &request, &context)
                .await,
        )
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        token: Option<&str>,
    ) -> Result<(), SandboxError> {
        self.desktops
            .set_screen_control(computer, interactive, context, token)
            .await
            .map_err(|error| self.inner.screen_control_failure(computer, context, error))
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        directory: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.shell
            .list_files(computer, directory, &context.signal)
            .await
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.shell
            .read_file(computer, path, &context.signal, max_bytes)
            .await
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.shell
            .write_file(computer, &file, &context.signal)
            .await
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        _limits: Option<crate::computers::WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        self.desktops.stop_browsers(computer, context).await?;
        let mut files = Vec::new();
        let mut stream = self.shell.export_stream(computer, &context.signal);
        while let Some(file) = stream.next().await {
            files.push(file?);
        }
        Ok(files)
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.stop_browsers(computer, context).await?;
        self.shell
            .import_stream(
                computer,
                futures_util::stream::iter(files.into_iter().map(Ok)),
                &context.signal,
            )
            .await
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<crate::computers::ScreenSession, SandboxError> {
        self.desktops
            .connect_screen(computer, &request, context)
            .await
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

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        _lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.send_input(computer, &input, context).await
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.desktops.release_screen(computer, context).await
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

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        if !self.desktops.host().supports_input() {
            return None;
        }
        Some(
            self.desktops
                .page_browser(computer, &request, context)
                .await,
        )
    }
}
