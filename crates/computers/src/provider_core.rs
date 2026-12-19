//! The concrete provider core (extracted from `host_aware` for
//! the file-size ratchet): a created provider, the host-aware
//! pair, or a test stub. `ConfiguredSandbox` routes over this
//! core so its dispatch futures stay finite.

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
use rakazo_adapters::types::{AbortSignal, AdapterContext};

use crate::host_aware::HostAwareSandbox;
use crate::remote_disk_sandbox::RemoteDiskSandbox;
use crate::router::RoutedProvider;

/// The concrete core a `ConfiguredSandbox` routes over: a created
/// provider, or the host-aware pair. Kept separate from
/// `RoutedProvider` so routing futures stay finite (a configured
/// sandbox inside its own dispatch would recurse).
#[derive(Clone)]
pub enum ProviderCore {
    Created(Arc<CreatedProvider>),
    HostAware(Arc<HostAwareSandbox>),
    /// The created provider wrapped for remote-disk homes
    /// (TOOL-42), inside the host-aware pair when there is one.
    RemoteDisk(Arc<RemoteDiskSandbox>),
    /// Both wraps: host-aware outside, remote-disk inside.
    HostAwareRemoteDisk(Arc<HostAwareSandbox<RemoteDiskSandbox, CreatedProvider>>),
    /// A test stub (feature `test-support`): stands in for a
    /// saved-connection provider in routing tests.
    #[cfg(feature = "test-support")]
    Stub(Arc<crate::stub_provider::StubProvider>),
}

impl ProviderCore {
    /// The docker supervisor client inside, when it is docker.
    pub fn docker_supervisor(
        &self,
    ) -> Option<&rakazo_adapters::computer_providers::DockerSupervisorHttp> {
        match self {
            ProviderCore::Created(created) => match &**created {
                CreatedProvider::DockerSupervisor(http) => Some(http),
                _ => None,
            },
            ProviderCore::HostAware(host_aware) => host_aware.docker_supervisor(),
            ProviderCore::RemoteDisk(remote) => match &**remote.inner() {
                CreatedProvider::DockerSupervisor(http) => Some(http),
                _ => None,
            },
            ProviderCore::HostAwareRemoteDisk(pair) => pair.docker_supervisor(),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(_) => None,
        }
    }
}

impl From<ProviderCore> for RoutedProvider {
    fn from(core: ProviderCore) -> Self {
        match core {
            ProviderCore::Created(created) => RoutedProvider::Created(created),
            ProviderCore::HostAware(host_aware) => RoutedProvider::HostAware(host_aware),
            ProviderCore::RemoteDisk(remote) => RoutedProvider::RemoteDisk(remote),
            ProviderCore::HostAwareRemoteDisk(pair) => RoutedProvider::HostAwareRemoteDisk(pair),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(stub) => RoutedProvider::Stub(stub),
        }
    }
}

macro_rules! dispatch_core {
    ($self:ident.$method:ident($($arg:expr),*)) => {
        match $self {
            ProviderCore::Created(p) => p.$method($($arg),*).await,
            ProviderCore::HostAware(p) => p.$method($($arg),*).await,
            ProviderCore::RemoteDisk(p) => p.$method($($arg),*).await,
            ProviderCore::HostAwareRemoteDisk(p) => p.$method($($arg),*).await,
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(p) => p.$method($($arg),*).await,
        }
    };
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for ProviderCore {
    fn describe(
        &self,
    ) -> rakazo_adapters::types::AdapterDescriptor<rakazo_adapters::computers::SandboxCapabilities>
    {
        match self {
            ProviderCore::Created(p) => p.describe(),
            ProviderCore::HostAware(p) => p.describe(),
            ProviderCore::RemoteDisk(p) => p.describe(),
            ProviderCore::HostAwareRemoteDisk(p) => p.describe(),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(p) => p.describe(),
        }
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        match self {
            ProviderCore::Created(p) => p.owns_reference(kind, provider_ref),
            ProviderCore::HostAware(p) => p.owns_reference(kind, provider_ref),
            ProviderCore::RemoteDisk(p) => p.owns_reference(kind, provider_ref),
            ProviderCore::HostAwareRemoteDisk(p) => p.owns_reference(kind, provider_ref),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(p) => p.owns_reference(kind, provider_ref),
        }
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        match self {
            ProviderCore::Created(p) => p.bills_while_running(kind),
            ProviderCore::HostAware(p) => p.bills_while_running(kind),
            ProviderCore::RemoteDisk(p) => p.bills_while_running(kind),
            ProviderCore::HostAwareRemoteDisk(p) => p.bills_while_running(kind),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(p) => p.bills_while_running(kind),
        }
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        dispatch_core!(self.keeps_home(computer))
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        dispatch_core!(self.workspace_directories(computer, request, context))
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<rakazo_adapters::computers::NativeEnvironment>, SandboxError>> {
        dispatch_core!(self.environment(computer, context))
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        dispatch_core!(self.provision(request, context))
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        dispatch_core!(self.provision_kind(home_key))
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        dispatch_core!(self.own_connection(home_key))
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch_core!(self.is_running(computer, context))
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch_core!(self.is_stopped(computer, context))
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        dispatch_core!(self.has_mounted_home(computer, context))
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.prepare(computer, context))
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        dispatch_core!(self.execute(computer, request, context))
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.cancel_run_work(computer, computer_id, run_id, context))
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        dispatch_core!(self.inspect_background_work(computer, marker_id, context))
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        dispatch_core!(self.connect_screen(computer, request, context))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        dispatch_core!(self.connect_terminal(computer, request, context))
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.set_screen_control(computer, interactive, context, control_token))
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.send_input(computer, input, lease, context))
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        dispatch_core!(self.observe(computer, context))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        dispatch_core!(self.act(computer, request, context))
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        dispatch_core!(self.list_files(computer, path, context))
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        dispatch_core!(self.list_stopped_files(computer, path, context, saved_at))
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        dispatch_core!(self.read_file(computer, path, context, max_bytes))
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        dispatch_core!(self.read_stopped_file(computer, path, context, max_bytes, saved_at))
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.write_file(computer, file, context))
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        dispatch_core!(self.export_workspace(computer, context, limits))
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.import_workspace(computer, files, context))
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        dispatch_core!(self.snapshot(computer, context))
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        dispatch_core!(self.keep_alive(computer))
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.release_screen(computer, context))
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        dispatch_core!(self.page_browser(computer, request, context))
    }

    fn configure_browser_egress(
        &self,
    ) -> Option<rakazo_adapters::computers::ConfigureBrowserEgress> {
        match self {
            ProviderCore::Created(p) => p.configure_browser_egress(),
            ProviderCore::HostAware(p) => p.configure_browser_egress(),
            ProviderCore::RemoteDisk(p) => p.configure_browser_egress(),
            ProviderCore::HostAwareRemoteDisk(p) => p.configure_browser_egress(),
            #[cfg(feature = "test-support")]
            ProviderCore::Stub(p) => p.configure_browser_egress(),
        }
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.stop(computer, context, discard_unsaved))
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        dispatch_core!(self.destroy(computer, context, discard_unsaved))
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        dispatch_core!(self.delete_machine(machine, signal))
    }
}
