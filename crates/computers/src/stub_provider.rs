//! A configurable stub provider for routing tests (feature
//! `test-support`): delegates to a fake sandbox and overrides
//! the seams the TS tests drive — describe id, provision
//! kind/reference, ownership, billing, recorded calls.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rakazo_adapters::computers::{
    BackgroundWorkState, CommandRequest, ComputerActionRequest, ComputerActionResult,
    ComputerFileEntry, ComputerInput, ComputerObservation, ComputerRef, ControlLeaseRef,
    NativeEnvironment, PageBrowserCommand, PageBrowserResult, PortableFile, ProcessEvent,
    ProvisionRequest, SandboxError, SandboxKind, SandboxProvider, ScreenRequest, ScreenSession,
    SnapshotRef, TerminalRequest, TerminalSession, UnreferencedMachine, WorkspaceDirectoryRequest,
    WorkspaceExportLimits,
};
use rakazo_adapters::fake_sandbox::FakeSandboxProvider;
use rakazo_adapters::types::{AbortSignal, AdapterContext};

/// Ownership override signature (TS `ownsReference`).
pub type OwnsFn = dyn Fn(&str, &str) -> Option<bool> + Send + Sync;

/// Billing override signature (TS `billsWhileRunning`).
pub type BillsFn = dyn Fn(&str) -> Option<bool> + Send + Sync;

/// One stubbed provider instance; share it behind `Arc` between
/// the routing closures and the assertions.
/// Scripted export results in consumption order.
pub type ExportScript = Arc<Mutex<VecDeque<Result<Vec<PortableFile>, SandboxError>>>>;

/// One scripted stopped-snapshot read result.
pub type StoppedRead = Result<Vec<u8>, SandboxError>;

pub struct StubProvider {
    inner: FakeSandboxProvider,
    /// The describe id (TS `describe: () => ({...descriptor, id})`).
    pub id: String,
    /// The described persistent-home capability.
    pub persistent_home: bool,
    /// The kind provision reports.
    pub provision_kind_value: String,
    /// When set, provision reports this provider reference.
    pub provision_ref: Option<String>,
    /// Ownership override (TS `ownsReference`).
    pub owns: Option<Arc<OwnsFn>>,
    /// Billing override (TS `billsWhileRunning`).
    pub bills: Option<Arc<BillsFn>>,
    /// `keeps_home` answer when set.
    pub keeps_home_value: Option<bool>,
    /// `provision_kind` answer when set.
    pub provision_kind_answer: Option<String>,
    /// `environment` answer when set.
    pub environment_value: Arc<Mutex<Option<NativeEnvironment>>>,
    /// `page_browser` answer when set.
    pub page_browser_value: Option<PageBrowserResult>,
    /// Scripted `page_browser` answers, consumed in
    /// order before `page_browser_value` (TOOL-19 tests).
    pub page_browser_script: Arc<Mutex<VecDeque<Result<PageBrowserResult, SandboxError>>>>,
    /// Every `page_browser` command received (TOOL-19 tests).
    pub page_browser_calls: Arc<Mutex<Vec<PageBrowserCommand>>>,
    /// Recorded delegating calls, in order.
    pub calls: Arc<Mutex<Vec<String>>>,
    /// Deleted machines, as `(provider, machine_id)`.
    pub delete_calls: Arc<Mutex<Vec<(String, String)>>>,
    /// Scripted provision results, consumed in order
    /// before delegating (TOOL-15 start tests).
    pub provision_script: Arc<Mutex<VecDeque<Result<ComputerRef, SandboxError>>>>,
    /// Scripted prepare results, consumed in order
    /// before delegating (TOOL-15 start tests).
    pub prepare_script: Arc<Mutex<VecDeque<Result<(), SandboxError>>>>,
    /// `is_running` answer when set.
    pub is_running_value: Option<Result<bool, SandboxError>>,
    /// Error `stop` answers when set.
    pub stop_error: Option<SandboxError>,
    /// Error `destroy` answers when set.
    pub destroy_error: Option<SandboxError>,
    /// Scripted export results, consumed in order
    /// before delegating (TOOL-27 save tests).
    pub export_script: ExportScript,
    /// Runs inside `provision` before delegating (TOOL-15
    /// mid-call row changes).
    pub provision_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Scripted stopped-snapshot listing when set
    /// (TOOL-16 file-tool tests).
    pub stopped_list: Arc<Mutex<Option<Vec<ComputerFileEntry>>>>,
    /// Scripted stopped-snapshot read when set.
    pub stopped_read: Arc<Mutex<Option<StoppedRead>>>,
    /// Computer actions handed to `act`, one batch per call (TOOL-18 tests).
    pub act_batches: Arc<Mutex<Vec<Vec<rakazo_adapters::computers::ComputerAction>>>>,
    /// How many times `observe` was called.
    pub observe_calls: Arc<Mutex<usize>>,
}

impl Default for StubProvider {
    fn default() -> Self {
        Self::new("fake")
    }
}

impl StubProvider {
    pub fn new(id: &str) -> Self {
        Self {
            inner: FakeSandboxProvider::new(),
            id: id.to_owned(),
            persistent_home: true,
            provision_kind_value: id.to_owned(),
            provision_ref: None,
            owns: None,
            bills: None,
            keeps_home_value: None,
            provision_kind_answer: None,
            environment_value: Arc::new(Mutex::new(None)),
            page_browser_value: None,
            page_browser_script: Arc::new(Mutex::new(VecDeque::new())),
            page_browser_calls: Arc::new(Mutex::new(Vec::new())),
            calls: Arc::new(Mutex::new(Vec::new())),
            delete_calls: Arc::new(Mutex::new(Vec::new())),
            provision_script: Arc::new(Mutex::new(VecDeque::new())),
            prepare_script: Arc::new(Mutex::new(VecDeque::new())),
            is_running_value: None,
            stop_error: None,
            destroy_error: None,
            export_script: Arc::new(Mutex::new(VecDeque::new())),
            provision_hook: None,
            stopped_list: Arc::new(Mutex::new(None)),
            stopped_read: Arc::new(Mutex::new(None)),
            act_batches: Arc::new(Mutex::new(Vec::new())),
            observe_calls: Arc::new(Mutex::new(0)),
        }
    }

    /// The recorded calls as owned strings.
    pub fn recorded(&self) -> Vec<String> {
        self.calls.lock().expect("stub calls lock").clone()
    }

    /// Clears the recorded calls.
    pub fn clear_calls(&self) {
        self.calls.lock().expect("stub calls lock").clear();
    }
}

macro_rules! delegate {
    ($self:ident.$method:ident($($arg:expr),*)) => {
        $self.inner.$method($($arg),*).await
    };
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for StubProvider {
    fn describe(
        &self,
    ) -> rakazo_adapters::types::AdapterDescriptor<rakazo_adapters::computers::SandboxCapabilities>
    {
        let mut described = self.inner.describe();
        described.id = self.id.clone();
        described.capabilities.persistent_home = self.persistent_home;
        described
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        match &self.owns {
            Some(owns) => owns(kind, provider_ref),
            None => self.inner.owns_reference(kind, provider_ref),
        }
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        match &self.bills {
            Some(bills) => bills(kind),
            None => self.inner.bills_while_running(kind),
        }
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        match self.keeps_home_value {
            Some(keeps) => Some(keeps),
            None => delegate!(self.keeps_home(computer)),
        }
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        delegate!(self.workspace_directories(computer, request, context))
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<rakazo_adapters::computers::NativeEnvironment>, SandboxError>> {
        let configured = self
            .environment_value
            .lock()
            .expect("stub environment lock")
            .clone();
        match configured {
            Some(environment) => Some(Ok(Some(environment))),
            None => delegate!(self.environment(computer, context)),
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        if let Some(hook) = &self.provision_hook {
            hook();
        }
        if let Some(scripted) = self
            .provision_script
            .lock()
            .expect("stub provision script lock")
            .pop_front()
        {
            return scripted;
        }
        let mut created = delegate!(self.provision(request, context))?;
        created.kind = self.provision_kind_value.clone();
        if let Some(provider_ref) = &self.provision_ref {
            created.provider_ref = provider_ref.clone();
        }
        Ok(created)
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        match &self.provision_kind_answer {
            Some(kind) => Some(Ok(kind.clone())),
            None => delegate!(self.provision_kind(home_key)),
        }
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        delegate!(self.own_connection(home_key))
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        match &self.is_running_value {
            Some(value) => Some(value.clone()),
            None => delegate!(self.is_running(computer, context)),
        }
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        delegate!(self.is_stopped(computer, context))
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        delegate!(self.has_mounted_home(computer, context))
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        if let Some(scripted) = self
            .prepare_script
            .lock()
            .expect("stub prepare script lock")
            .pop_front()
        {
            return scripted;
        }
        delegate!(self.prepare(computer, context))
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        delegate!(self.execute(computer, request, context))
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        delegate!(self.cancel_run_work(computer, computer_id, run_id, context))
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        delegate!(self.inspect_background_work(computer, marker_id, context))
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        delegate!(self.connect_screen(computer, request, context))
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        delegate!(self.connect_terminal(computer, request, context))
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        delegate!(self.set_screen_control(computer, interactive, context, control_token))
    }

    async fn send_input(
        &self,
        computer: &ComputerRef,
        input: ComputerInput,
        lease: &ControlLeaseRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        delegate!(self.send_input(computer, input, lease, context))
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        *self.observe_calls.lock().expect("observe lock") += 1;
        delegate!(self.observe(computer, context))
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.act_batches
            .lock()
            .expect("act lock")
            .push(request.actions.clone());
        delegate!(self.act(computer, request, context))
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.calls
            .lock()
            .expect("stub calls lock")
            .push("listFiles".to_owned());
        delegate!(self.list_files(computer, path, context))
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        self.calls
            .lock()
            .expect("stub calls lock")
            .push("listStoppedFiles".to_owned());
        if let Some(entries) = self.stopped_list.lock().expect("stopped lock").clone() {
            return Some(Ok(Some(entries)));
        }
        delegate!(self.list_stopped_files(computer, path, context, saved_at))
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        delegate!(self.read_file(computer, path, context, max_bytes))
    }

    async fn read_stopped_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: u64,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<u8>>, SandboxError>> {
        self.calls
            .lock()
            .expect("stub calls lock")
            .push("readStoppedFile".to_owned());
        if let Some(result) = self.stopped_read.lock().expect("stopped lock").clone() {
            return Some(result.map(Some));
        }
        delegate!(self.read_stopped_file(computer, path, context, max_bytes, saved_at))
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        delegate!(self.write_file(computer, file, context))
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        if let Some(scripted) = self
            .export_script
            .lock()
            .expect("stub export script lock")
            .pop_front()
        {
            return scripted;
        }
        delegate!(self.export_workspace(computer, context, limits))
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.calls.lock().expect("stub calls lock").push(format!(
            "import:{}:{}",
            computer.provider_ref,
            files.len()
        ));
        delegate!(self.import_workspace(computer, files, context))
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        delegate!(self.snapshot(computer, context))
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        delegate!(self.keep_alive(computer))
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.calls
            .lock()
            .expect("stub calls lock")
            .push(format!("release_screen:{}", computer.provider_ref));
        delegate!(self.release_screen(computer, context))
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        self.page_browser_calls
            .lock()
            .expect("page browser calls lock")
            .push(request.clone());
        if let Some(scripted) = self
            .page_browser_script
            .lock()
            .expect("page browser script lock")
            .pop_front()
        {
            return Some(scripted);
        }
        match &self.page_browser_value {
            Some(result) => Some(Ok(result.clone())),
            None => delegate!(self.page_browser(computer, request, context)),
        }
    }

    fn configure_browser_egress(
        &self,
    ) -> Option<rakazo_adapters::computers::ConfigureBrowserEgress> {
        self.inner.configure_browser_egress()
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.calls.lock().expect("stub calls lock").push(format!(
            "stop:{}:{}",
            computer.provider_ref, discard_unsaved
        ));
        match &self.stop_error {
            Some(error) => Err(error.clone()),
            None => delegate!(self.stop(computer, context, discard_unsaved)),
        }
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.calls.lock().expect("stub calls lock").push(format!(
            "destroy:{}:{}",
            computer.provider_ref, discard_unsaved
        ));
        match &self.destroy_error {
            Some(error) => Err(error.clone()),
            None => delegate!(self.destroy(computer, context, discard_unsaved)),
        }
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        self.delete_calls
            .lock()
            .expect("stub delete calls lock")
            .push((machine.provider.clone(), machine.machine_id.clone()));
        let _ = signal;
        Some(Ok(()))
    }
}
