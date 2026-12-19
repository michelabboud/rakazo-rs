//! The host-aware sandbox (TS `host-aware-sandbox.ts`): desktop
//! computers (kind `desktop`) go to the host provider, everything
//! else to the isolated provider. A desktop computer whose host
//! has been switched off is refused, never silently run in the
//! backend; the kind a new computer gets follows the switch.

use std::sync::Arc;

use rakazo_adapters::computer_providers::CreatedProvider;
use rakazo_adapters::computers::{
    BackgroundWorkState, CommandRequest, ComputerActionRequest, ComputerActionResult,
    ComputerFileEntry, ComputerInput, ComputerObservation, ComputerRef, ControlLeaseRef,
    PageBrowserCommand, PageBrowserResult, PortableFile, ProcessEvent, ProvisionRequest,
    SandboxError, SandboxKind, SandboxProvider, ScreenRequest, ScreenSession, SnapshotRef,
    TerminalRequest, TerminalSession, UnreferencedMachine, WorkspaceDirectoryRequest,
    WorkspaceExportLimits,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext, BoxFuture};

use crate::router::{
    RoutedProvider, keeps_home_of, manage_workspace_directories, page_browser_refusal,
};

/// Decides whether the deployment's host computer is on (TS
/// `hostEnabled`).
pub type HostEnabledFn = dyn Fn() -> BoxFuture<'static, bool> + Send + Sync;

/// One sandbox, two homes (TS `HostAwareSandbox`).
pub struct HostAwareSandbox<I = CreatedProvider, H = CreatedProvider> {
    isolated: Arc<I>,
    host: Arc<H>,
    host_enabled: Arc<HostEnabledFn>,
}

impl<I, H> HostAwareSandbox<I, H> {
    pub fn new(isolated: Arc<I>, host: Arc<H>, host_enabled: Arc<HostEnabledFn>) -> Self {
        Self {
            isolated,
            host,
            host_enabled,
        }
    }
}

macro_rules! route_call {
    ($self:ident, $computer:expr, $method:ident($($arg:expr),*)) => {
        if $computer.kind == "desktop" {
            $self.host.$method($($arg),*).await
        } else {
            $self.isolated.$method($($arg),*).await
        }
    };
}

impl HostAwareSandbox<CreatedProvider, CreatedProvider> {
    /// The docker supervisor client of the isolated side, when it is docker.
    pub fn docker_supervisor(
        &self,
    ) -> Option<&rakazo_adapters::computer_providers::DockerSupervisorHttp> {
        match &*self.isolated {
            CreatedProvider::DockerSupervisor(http) => Some(http),
            _ => None,
        }
    }
}

impl HostAwareSandbox<crate::remote_disk_sandbox::RemoteDiskSandbox, CreatedProvider> {
    /// The docker supervisor client of the isolated side, when it is docker.
    pub fn docker_supervisor(
        &self,
    ) -> Option<&rakazo_adapters::computer_providers::DockerSupervisorHttp> {
        match &**self.isolated.inner() {
            CreatedProvider::DockerSupervisor(http) => Some(http),
            _ => None,
        }
    }
}

#[allow(async_fn_in_trait)]
impl<I: SandboxProvider, H: SandboxProvider> SandboxProvider for HostAwareSandbox<I, H> {
    fn describe(
        &self,
    ) -> rakazo_adapters::types::AdapterDescriptor<rakazo_adapters::computers::SandboxCapabilities>
    {
        self.isolated.describe()
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        if kind == "desktop" {
            Some(
                self.host
                    .owns_reference(kind, provider_ref)
                    .unwrap_or(false),
            )
        } else {
            self.isolated.owns_reference(kind, provider_ref)
        }
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        if kind == "desktop" {
            self.host.bills_while_running(kind)
        } else {
            self.isolated.bills_while_running(kind)
        }
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        if computer.kind == "desktop" {
            keeps_home_of(self.host.as_ref(), computer).await
        } else {
            keeps_home_of(self.isolated.as_ref(), computer).await
        }
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        Some(if computer.kind == "desktop" {
            manage_workspace_directories(self.host.as_ref(), computer, request, context).await
        } else {
            manage_workspace_directories(self.isolated.as_ref(), computer, request, context).await
        })
    }

    async fn provision_kind(
        &self,
        _home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        if (self.host_enabled)().await {
            return Some(Ok("desktop".to_owned()));
        }
        match self.isolated.provision_kind(None).await {
            Some(result) => Some(result),
            None => Some(Ok(self.isolated.describe().id)),
        }
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        if (self.host_enabled)().await {
            self.host.own_connection(home_key).await
        } else {
            self.isolated.own_connection(home_key).await
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        if (self.host_enabled)().await {
            self.host.provision(request, context).await
        } else {
            self.isolated.provision(request, context).await
        }
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        route_call!(self, computer, is_running(computer, context))
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        route_call!(self, computer, is_stopped(computer, context))
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        route_call!(self, computer, has_mounted_home(computer, context))
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, prepare(computer, context))
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        if computer.kind == "desktop" && !(self.host_enabled)().await {
            return Err(SandboxError::Other("Host computer is disabled".to_owned()));
        }
        route_call!(self, computer, execute(computer, request, context))
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(
            self,
            computer,
            cancel_run_work(computer, computer_id, run_id, context)
        )
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        route_call!(
            self,
            computer,
            inspect_background_work(computer, marker_id, context)
        )
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        route_call!(self, computer, connect_screen(computer, request, context))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        route_call!(self, computer, connect_terminal(computer, request, context))
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        route_call!(
            self,
            computer,
            set_screen_control(computer, interactive, context, control_token)
        )
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, send_input(computer, input, lease, context))
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        route_call!(self, computer, observe(computer, context))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        route_call!(self, computer, act(computer, request, context))
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        route_call!(self, computer, list_files(computer, path, context))
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        route_call!(
            self,
            computer,
            list_stopped_files(computer, path, context, saved_at)
        )
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        route_call!(
            self,
            computer,
            read_file(computer, path, context, max_bytes)
        )
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        route_call!(
            self,
            computer,
            read_stopped_file(computer, path, context, max_bytes, saved_at)
        )
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, write_file(computer, file, context))
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        route_call!(self, computer, export_workspace(computer, context, limits))
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, import_workspace(computer, files, context))
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        route_call!(self, computer, snapshot(computer, context))
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        route_call!(self, computer, keep_alive(computer))
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, release_screen(computer, context))
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        Some(
            match route_call!(self, computer, page_browser(computer, request, context)) {
                Some(result) => result,
                None => page_browser_refusal(),
            },
        )
    }

    fn configure_browser_egress(
        &self,
    ) -> Option<rakazo_adapters::computers::ConfigureBrowserEgress> {
        self.isolated.configure_browser_egress()
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, stop(computer, context, discard_unsaved))
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        route_call!(self, computer, destroy(computer, context, discard_unsaved))
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        // The host machine belongs to the desktop authority; the
        // account's saved connections route deletes in the outer
        // configured sandbox (TS: deleteMachine forwards to the
        // routed provider the same way).
        if machine.provider == "desktop" {
            self.host.delete_machine(machine, signal).await
        } else {
            self.isolated.delete_machine(machine, signal).await
        }
    }
}

macro_rules! dispatch {
    ($self:ident.$method:ident($($arg:expr),*)) => {
        match $self {
            RoutedProvider::Created(p) => p.$method($($arg),*).await,
            RoutedProvider::Configured(p) => p.$method($($arg),*).await,
            RoutedProvider::HostAware(p) => p.$method($($arg),*).await,
            RoutedProvider::RemoteDisk(p) => p.$method($($arg),*).await,
            RoutedProvider::HostAwareRemoteDisk(p) => p.$method($($arg),*).await,
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(p) => p.$method($($arg),*).await,
        }
    };
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for RoutedProvider {
    fn describe(
        &self,
    ) -> rakazo_adapters::types::AdapterDescriptor<rakazo_adapters::computers::SandboxCapabilities>
    {
        match self {
            RoutedProvider::Created(p) => p.describe(),
            RoutedProvider::Configured(p) => p.describe(),
            RoutedProvider::HostAware(p) => p.describe(),
            RoutedProvider::RemoteDisk(p) => p.describe(),
            RoutedProvider::HostAwareRemoteDisk(p) => p.describe(),
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(p) => p.describe(),
        }
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        match self {
            RoutedProvider::Created(p) => p.owns_reference(kind, provider_ref),
            RoutedProvider::Configured(p) => p.owns_reference(kind, provider_ref),
            RoutedProvider::HostAware(p) => p.owns_reference(kind, provider_ref),
            RoutedProvider::RemoteDisk(p) => p.owns_reference(kind, provider_ref),
            RoutedProvider::HostAwareRemoteDisk(p) => p.owns_reference(kind, provider_ref),
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(p) => p.owns_reference(kind, provider_ref),
        }
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        match self {
            RoutedProvider::Created(p) => p.bills_while_running(kind),
            RoutedProvider::Configured(p) => p.bills_while_running(kind),
            RoutedProvider::HostAware(p) => p.bills_while_running(kind),
            RoutedProvider::RemoteDisk(p) => p.bills_while_running(kind),
            RoutedProvider::HostAwareRemoteDisk(p) => p.bills_while_running(kind),
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(p) => p.bills_while_running(kind),
        }
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        dispatch!(self.keeps_home(computer))
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        dispatch!(self.workspace_directories(computer, request, context))
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<rakazo_adapters::computers::NativeEnvironment>, SandboxError>> {
        dispatch!(self.environment(computer, context))
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        dispatch!(self.provision(request, context))
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        dispatch!(self.provision_kind(home_key))
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        dispatch!(self.own_connection(home_key))
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch!(self.is_running(computer, context))
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch!(self.is_stopped(computer, context))
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch!(self.has_mounted_home(computer, context))
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.prepare(computer, context))
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        dispatch!(self.execute(computer, request, context))
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.cancel_run_work(computer, computer_id, run_id, context))
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        dispatch!(self.inspect_background_work(computer, marker_id, context))
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        dispatch!(self.connect_screen(computer, request, context))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        dispatch!(self.connect_terminal(computer, request, context))
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        dispatch!(self.set_screen_control(computer, interactive, context, control_token))
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.send_input(computer, input, lease, context))
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        dispatch!(self.observe(computer, context))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        dispatch!(self.act(computer, request, context))
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        dispatch!(self.list_files(computer, path, context))
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        dispatch!(self.list_stopped_files(computer, path, context, saved_at))
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        dispatch!(self.read_file(computer, path, context, max_bytes))
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        dispatch!(self.read_stopped_file(computer, path, context, max_bytes, saved_at))
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.write_file(computer, file, context))
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        dispatch!(self.export_workspace(computer, context, limits))
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.import_workspace(computer, files, context))
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        dispatch!(self.snapshot(computer, context))
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        dispatch!(self.keep_alive(computer))
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch!(self.release_screen(computer, context))
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        dispatch!(self.page_browser(computer, request, context))
    }

    fn configure_browser_egress(
        &self,
    ) -> Option<rakazo_adapters::computers::ConfigureBrowserEgress> {
        match self {
            RoutedProvider::Created(p) => p.configure_browser_egress(),
            RoutedProvider::Configured(p) => p.configure_browser_egress(),
            RoutedProvider::HostAware(p) => p.configure_browser_egress(),
            RoutedProvider::RemoteDisk(p) => p.configure_browser_egress(),
            RoutedProvider::HostAwareRemoteDisk(p) => p.configure_browser_egress(),
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(p) => p.configure_browser_egress(),
        }
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        dispatch!(self.stop(computer, context, discard_unsaved))
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        dispatch!(self.destroy(computer, context, discard_unsaved))
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        dispatch!(self.delete_machine(machine, signal))
    }
}
