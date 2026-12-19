//! Process services for providers built from saved settings (TS
//! `createBaseRunSandbox`'s options in `host-aware-sandbox.ts`):
//! who still uses a machine, what an unsafe stop quarantines,
//! where machines without an owner are recorded, and how the
//! primary provider is built.

use std::sync::Arc;

use sqlx::{PgPool, Row};

use rakazo_adapters::computer_providers::{
    CreatedProvider, SandboxProviderOptions, create, descriptor,
};
use rakazo_adapters::computers::{
    BackgroundWorkState, CommandRequest, ComputerActionRequest, ComputerActionResult,
    ComputerFileEntry, ComputerInput, ComputerObservation, ComputerRef, ConfigureBrowserEgress,
    ControlLeaseRef, NativeEnvironment, PageBrowserCommand, PageBrowserResult, PortableFile,
    ProcessEvent, ProvisionRequest, SandboxError, SandboxKind, SandboxProvider, ScreenRequest,
    ScreenSession, SnapshotRef, TerminalRequest, TerminalSession, UnreferencedMachine,
    WorkspaceDirectoryRequest, WorkspaceExportLimits,
};
use rakazo_adapters::types::{AbortSignal, AdapterContext};
use rakazo_db::secrets::SecretStore;

use crate::provider_core::ProviderCore;
use crate::router::{
    ConfiguredOptions, ConfiguredSandbox, CreateProviderFn, CreatedOnOwnFn, LoadOwnFn,
    LoadSelectionFn, keeps_home_of, manage_workspace_directories, page_browser_refusal,
};
use crate::router_settings::{
    StoredSettings, created_on_own_connection, load_owner_settings, load_provider_selection,
    options_from_values,
};
use rakazo_adapters::sandbox::{
    AbandonedMachines, OnUnsafeStop, ProviderServices, ReferenceInUse, SystemClock,
};
use rakazo_db::queue::{Job, PgJobQueue};

use crate::host_aware::HostAwareSandbox;
use crate::router::RoutedProvider;

/// What one process needs to build its run sandbox (TS
/// `createRunSandbox` options, the parts TOOL-46 consumes).
pub struct SandboxEnv {
    /// The server's own provider kind (already resolved by
    /// `resolve_sandbox_provider` at the caller, or the raw kind:
    /// `create` decides empties and unknowns).
    pub kind: String,
    /// The server's provider settings from the environment.
    pub options: SandboxProviderOptions,
    /// The desktop host provider (TOOL-59); until it exists, host
    /// kinds keep their isolated provider only.
    pub host_provider: Option<Arc<CreatedProvider>>,
    /// The deployment's remote-disk home store (TOOL-42), when
    /// `REMOTE_DISK_PROVIDER` configures one: primary providers
    /// for mount-capable kinds are wrapped with it.
    pub remote_disk_home: Option<Arc<crate::home::RemoteDiskHomeStore>>,
}

impl SandboxEnv {
    pub fn new(kind: String, options: SandboxProviderOptions) -> Self {
        Self {
            kind,
            options,
            host_provider: None,
            remote_disk_home: None,
        }
    }

    pub fn with_remote_disk_home(mut self, home: Arc<crate::home::RemoteDiskHomeStore>) -> Self {
        self.remote_disk_home = Some(home);
        self
    }

    /// Attaches the deployment's remote-disk home store when
    /// `REMOTE_DISK_PROVIDER` configures one (TOOL-42). A
    /// misconfigured provider is this process's startup error
    /// at the home-store build; secondary lazy builders keep
    /// going without mounts instead of failing their job.
    pub fn with_remote_disk_home_from_env(
        mut self,
        root: std::path::PathBuf,
        pool: PgPool,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
        env: &rakazo_adapters::object_storage::EnvMap,
    ) -> Self {
        match crate::home::create_home_store_with_remote(root, pool, ring, env) {
            Ok((_, Some(remote))) => self.remote_disk_home = Some(remote),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(error = %error, "remote disk home unavailable; continuing without mounts");
            }
        }
        self
    }
}

/// The replace key of a machine-cleanup job (TS
/// `machineCleanupJobKey`).
pub fn machine_cleanup_job_key(provider: &str, machine_id: &str) -> String {
    format!(
        "computer.machine-cleanup:{}",
        serde_json::to_string(&vec![provider, machine_id]).expect("json strings")
    )
}

/// Records machines without an owner as keyed cleanup jobs (TOOL-31's
/// job), due at their delete time (TS `machineCleanupRecords`).
pub struct DbAbandonedMachines {
    queue: PgJobQueue,
}

impl DbAbandonedMachines {
    pub fn new(pool: PgPool) -> Self {
        Self {
            queue: PgJobQueue::new(pool),
        }
    }
}

#[async_trait::async_trait]
impl AbandonedMachines for DbAbandonedMachines {
    async fn record(
        &self,
        machine: &rakazo_adapters::computers::UnreferencedMachine,
        delete_at_ms: i64,
    ) -> Result<(), SandboxError> {
        let available_at = chrono::DateTime::from_timestamp_millis(delete_at_ms);
        self.queue
            .enqueue(&Job {
                name: "computer.machine-cleanup".to_owned(),
                payload: serde_json::to_value(machine)
                    .map_err(|error| SandboxError::Other(error.to_string()))?,
                queue_name: None,
                available_at,
                max_attempts: Some(20),
                replace_key: Some(machine_cleanup_job_key(
                    &machine.provider,
                    &machine.machine_id,
                )),
            })
            .await
            .map_err(|error| SandboxError::Other(error.to_string()))
    }

    async fn forget(&self, machine: &rakazo_adapters::computers::UnreferencedMachine) {
        let _ = self
            .queue
            .cancel(&machine_cleanup_job_key(
                &machine.provider,
                &machine.machine_id,
            ))
            .await;
    }
}

/// Whether a stored computer still points at this machine (TS
/// `referenceInUse`).
pub struct DbReferenceInUse {
    pool: PgPool,
}

#[async_trait::async_trait]
impl ReferenceInUse for DbReferenceInUse {
    async fn reference_in_use(&self, computer: &rakazo_adapters::computers::ComputerRef) -> bool {
        let count: i64 = sqlx::query_scalar(
            r#"SELECT count(*) FROM computers WHERE kind = $1 AND "providerRef" = $2"#,
        )
        .bind(&computer.kind)
        .bind(&computer.provider_ref)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(0);
        count > 0
    }
}

/// Quarantines every stored computer on an unsafe-stopped machine
/// and releases its screen control, drafting the recordings made
/// under those leases (TS `onUnsafeStop`).
pub struct DbOnUnsafeStop {
    pool: PgPool,
}

#[async_trait::async_trait]
impl OnUnsafeStop for DbOnUnsafeStop {
    async fn on_unsafe_stop(&self, provider_ref: &str) {
        if let Err(error) = on_unsafe_stop(&self.pool, provider_ref).await {
            tracing::warn!("quarantine an unsafe-stopped machine failed: {error}");
        }
    }
}

/// The unsafe-stop quarantine for one provider reference across
/// every kind row that uses it (the machine's own kind first).
pub async fn on_unsafe_stop(pool: &PgPool, provider_ref: &str) -> Result<(), SandboxError> {
    let leases: Vec<Option<String>> = sqlx::query(
        r#"SELECT "controlLeaseId" FROM computers
           WHERE "providerRef" = $1 AND "controlLeaseId" IS NOT NULL"#,
    )
    .bind(provider_ref)
    .fetch_all(pool)
    .await
    .map_err(|error| SandboxError::Other(error.to_string()))?
    .iter()
    .map(|row| row.try_get("controlLeaseId").unwrap_or_default())
    .collect();
    let updated = sqlx::query(
        r#"UPDATE computers
           SET state = 'quarantined', "screenUrl" = NULL,
               "screenGeneration" = "screenGeneration" + 1,
               "controlFence" = "controlFence" + 1,
               "controlHolder" = 'none', "controlLeaseId" = NULL,
               "controlUserId" = NULL, "controlLeaseExpiresAt" = NULL,
               "controlBotId" = NULL
           WHERE "providerRef" = $1"#,
    )
    .bind(provider_ref)
    .execute(pool)
    .await
    .map_err(|error| SandboxError::Other(error.to_string()))?
    .rows_affected();
    if updated == 0 {
        return Err(SandboxError::Other(
            "No stored computer uses this provider machine".to_owned(),
        ));
    }
    for lease in leases.into_iter().flatten() {
        sqlx::query(
            r#"UPDATE taught_skills SET status = 'draft'
               WHERE status = 'recording' AND recording->>'controlLeaseId' = $1"#,
        )
        .bind(&lease)
        .execute(pool)
        .await
        .map_err(|error| SandboxError::Other(error.to_string()))?;
    }
    Ok(())
}

pub fn provider_services(pool: PgPool, access_token: Option<String>) -> ProviderServices {
    ProviderServices {
        reference_in_use: Arc::new(DbReferenceInUse { pool: pool.clone() }),
        on_unsafe_stop: Arc::new(DbOnUnsafeStop { pool: pool.clone() }),
        abandoned: Arc::new(DbAbandonedMachines::new(pool.clone())),
        clock: Arc::new(SystemClock::new()),
        access_token,
    }
}

/// Whether the deployment selected this Mac as its host (TS
/// `hostEnabled`).
pub async fn host_enabled(pool: &PgPool) -> bool {
    let host: Option<Option<String>> =
        sqlx::query(r#"SELECT "computerHost" FROM deployment_settings WHERE id = 'default'"#)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .map(|row| row.try_get("computerHost").unwrap_or_default());
    host.flatten().as_deref() == Some("this-mac")
}

/// TS `assertHostCommandsAllowed`: the desktop provider runs bot
/// commands on this host itself, which only the desktop app's own
/// backend may do; on a production host it refuses.
pub fn assert_host_commands_allowed() -> Result<(), SandboxError> {
    if std::env::var("NODE_ENV").ok().as_deref() == Some("production") {
        return Err(SandboxError::Other(
            "SANDBOX_PROVIDER=desktop runs bot commands directly on this host. \
             Use the Docker provider, or run the desktop app backend on this host."
                .to_owned(),
        ));
    }
    Ok(())
}

/// Builds one provider from settings (the `createProvider`
/// closure's production form): the exec kinds go through
/// `sandbox::make` with process services, the rest through the
/// registry `create`.
pub fn create_provider_from_settings(
    kind: &str,
    options: &SandboxProviderOptions,
    pool: Option<&PgPool>,
    access_token: Option<String>,
) -> Result<CreatedProvider, SandboxError> {
    if let Some(pool) = pool {
        let services = provider_services(pool.clone(), access_token);
        if let Some(made) = rakazo_adapters::sandbox::make(kind, options, &services) {
            return made;
        }
    }
    create(kind, options).map_err(|error| SandboxError::Other(error.to_string()))
}

/// The primary provider for a kind, host-aware when the kind
/// offers the host computer and a pool can say whether it is on
/// (TS `createBaseRunSandbox`), with the remote-disk wrap for
/// mount-capable kinds inside that pair (TOOL-42).
pub fn build_base_provider(
    kind: &str,
    options: &SandboxProviderOptions,
    pool: Option<&PgPool>,
    env: &SandboxEnv,
    access_token: Option<String>,
) -> Result<ProviderCore, SandboxError> {
    if kind == "desktop" {
        assert_host_commands_allowed()?;
        let provider = create_provider_from_settings(kind, options, pool, None)?;
        return Ok(ProviderCore::Created(Arc::new(provider)));
    }
    let created = Arc::new(create_provider_from_settings(
        kind,
        options,
        pool,
        access_token,
    )?);
    // The remote-disk wrap sits inside the host-aware pair
    // (TS `createSandboxProvider`'s order).
    let offers_host = descriptor(kind)
        .map(|definition| definition.capabilities.offers_host_computer == Some(true))
        .unwrap_or(false);
    if offers_host && let (Some(pool), Some(host)) = (pool, &env.host_provider) {
        let pool = pool.clone();
        let enabled: Arc<crate::host_aware::HostEnabledFn> = Arc::new(move || {
            let pool = pool.clone();
            Box::pin(async move { host_enabled(&pool).await })
        });
        return Ok(match &env.remote_disk_home {
            Some(home) => ProviderCore::HostAwareRemoteDisk(Arc::new(HostAwareSandbox::new(
                Arc::new(crate::remote_disk_sandbox::RemoteDiskSandbox::new(
                    created,
                    home.clone(),
                )),
                host.clone(),
                enabled,
            ))),
            None => ProviderCore::HostAware(Arc::new(HostAwareSandbox::new(
                created,
                host.clone(),
                enabled,
            ))),
        });
    }
    match &env.remote_disk_home {
        Some(home) => Ok(ProviderCore::RemoteDisk(Arc::new(
            crate::remote_disk_sandbox::RemoteDiskSandbox::new(created, home.clone()),
        ))),
        None => Ok(ProviderCore::Created(created)),
    }
}

#[allow(async_fn_in_trait)]
impl SandboxProvider for ConfiguredSandbox {
    fn describe(
        &self,
    ) -> rakazo_adapters::types::AdapterDescriptor<rakazo_adapters::computers::SandboxCapabilities>
    {
        let state = self.state.lock().unwrap();
        match (&state.selection, &state.selected) {
            (Some(selection), Some(provider)) if selection.provider != "default" => {
                provider.describe()
            }
            _ => self.primary.describe(),
        }
    }

    fn owns_reference(&self, kind: &str, provider_ref: &str) -> Option<bool> {
        self.primary.owns_reference(kind, provider_ref)
    }

    fn bills_while_running(&self, kind: &str) -> Option<bool> {
        // The primary bills its own kinds; a kind only a cached
        // connection runs bills that connection's way; anything
        // else must not disable idle shutdown (TS).
        if kind == self.primary.describe().id
            || rakazo_adapters::computer_providers::descriptor(kind).is_none()
        {
            return Some(self.primary.bills_while_running(kind).unwrap_or(false));
        }
        match self.resolved_provider(kind) {
            Some(provider) => Some(provider.bills_while_running(kind).unwrap_or(false)),
            None => Some(true),
        }
    }

    async fn keeps_home(&self, computer: &ComputerRef) -> Option<bool> {
        match self.routed(computer, false).await {
            Ok(provider) => keeps_home_of(provider.as_ref(), computer).await,
            Err(_) => None,
        }
    }

    async fn workspace_directories(
        &self,
        computer: &ComputerRef,
        request: WorkspaceDirectoryRequest,
        context: &AdapterContext,
    ) -> Option<Result<Vec<String>, SandboxError>> {
        match self.via_route(computer).await {
            Ok(provider) => Some(
                manage_workspace_directories(provider.as_ref(), computer, request, context).await,
            ),
            Err(error) => Some(Err(error)),
        }
    }

    async fn environment(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<Option<NativeEnvironment>, SandboxError>> {
        // Asked before a new or moving computer starts, so
        // describe where it will start (TS `environment`).
        match self.routed(computer, false).await {
            Ok(provider) => provider.environment(computer, context).await,
            Err(error) => match self.target(Some(&computer.bot_id)).await {
                Ok(target) if target.describe().id == computer.kind => {
                    target.environment(computer, context).await
                }
                _ => Some(Err(error)),
            },
        }
    }

    async fn provision_kind(
        &self,
        home_key: Option<&str>,
    ) -> Option<Result<SandboxKind, SandboxError>> {
        match self.target(home_key).await {
            Ok(target) => {
                if Arc::ptr_eq(&target, &self.primary) {
                    match target.provision_kind(home_key).await {
                        Some(result) => Some(result),
                        None => Some(Ok(target.describe().id)),
                    }
                } else {
                    Some(Ok(target.describe().id))
                }
            }
            Err(error) => Some(Err(error)),
        }
    }

    async fn own_connection(&self, home_key: &str) -> Option<Result<bool, SandboxError>> {
        match self.own_settings(home_key, false).await {
            Ok(settings) => Some(Ok(settings.is_some())),
            Err(error) => Some(Err(error)),
        }
    }

    async fn provision(
        &self,
        request: ProvisionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerRef, SandboxError> {
        let own = self.own_settings(&request.bot_id, false).await?;
        let target = match &own {
            Some(own) => self.provider_for(own, &request.bot_id).await?,
            None => self.target(None).await?,
        };
        let expected_kind = match target.provision_kind(Some(&request.bot_id)).await {
            Some(Ok(kind)) => kind,
            Some(Err(error)) => return Err(error),
            None => target.describe().id,
        };
        let mut created_on_own: Option<bool> = None;
        if request.provider_kind.as_deref() == Some(expected_kind.as_str())
            && request.provider_ref.is_some()
            && target
                .owns_reference(
                    &expected_kind,
                    request.provider_ref.as_deref().unwrap_or_default(),
                )
                .is_none()
        {
            let probe = ComputerRef {
                id: String::new(),
                bot_id: request.bot_id.clone(),
                kind: expected_kind.clone(),
                provider_ref: request.provider_ref.clone().unwrap_or_default(),
                fresh: None,
                started: None,
                size: None,
                start_size: None,
                trial: None,
                own_connection: None,
            };
            created_on_own = self.on_own_connection(&probe).await?;
        }
        let reuse_ref = if request.provider_kind.as_deref() == Some(expected_kind.as_str())
            && created_on_own.unwrap_or_else(|| own.is_some()) == own.is_some()
        {
            request.provider_ref.clone()
        } else {
            None
        };
        let mut provision_request = request.clone();
        provision_request.provider_ref = reuse_ref;
        let mut created = target.provision(provision_request, context).await?;
        self.remember_own(&created, own.is_some());
        if own.is_some() {
            created.own_connection = Some(true);
        }
        Ok(created)
    }

    async fn is_running(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.primary.is_running(computer, context).await.as_ref()?;
        match self.via_route(computer).await {
            Ok(provider) => provider.is_running(computer, context).await,
            Err(error) => Some(Err(error)),
        }
    }

    async fn is_stopped(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.primary.is_stopped(computer, context).await.as_ref()?;
        match self.via_route(computer).await {
            Ok(provider) => provider.is_stopped(computer, context).await,
            Err(error) => Some(Err(error)),
        }
    }

    async fn has_mounted_home(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Option<Result<bool, SandboxError>> {
        self.primary
            .has_mounted_home(computer, context)
            .await
            .as_ref()?;
        match self.via_route(computer).await {
            Ok(provider) => provider.has_mounted_home(computer, context).await,
            Err(error) => Some(Err(error)),
        }
    }

    async fn prepare(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .prepare(computer, context)
            .await
    }

    async fn execute(
        &self,
        computer: &ComputerRef,
        request: CommandRequest,
        context: &AdapterContext,
    ) -> Result<Vec<ProcessEvent>, SandboxError> {
        self.via_route(computer)
            .await?
            .execute(computer, request, context)
            .await
    }

    async fn cancel_run_work(
        &self,
        computer: &ComputerRef,
        computer_id: &str,
        run_id: &str,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .cancel_run_work(computer, computer_id, run_id, context)
            .await
    }

    async fn inspect_background_work(
        &self,
        computer: &ComputerRef,
        marker_id: &str,
        context: &AdapterContext,
    ) -> BackgroundWorkState {
        match self.via_route(computer).await {
            Ok(provider) => {
                provider
                    .inspect_background_work(computer, marker_id, context)
                    .await
            }
            Err(_) => BackgroundWorkState::Unknown,
        }
    }

    async fn connect_screen(
        &self,
        computer: &ComputerRef,
        request: ScreenRequest,
        context: &AdapterContext,
    ) -> Result<ScreenSession, SandboxError> {
        self.via_route(computer)
            .await?
            .connect_screen(computer, request, context)
            .await
    }

    async fn connect_terminal(
        &self,
        computer: &ComputerRef,
        request: TerminalRequest,
        context: &AdapterContext,
    ) -> Option<Result<TerminalSession, SandboxError>> {
        match self.via_route(computer).await {
            Ok(provider) => provider.connect_terminal(computer, request, context).await,
            Err(error) => Some(Err(error)),
        }
    }

    async fn set_screen_control(
        &self,
        computer: &ComputerRef,
        interactive: bool,
        context: &AdapterContext,
        control_token: Option<&str>,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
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
        self.via_route(computer)
            .await?
            .send_input(computer, input, lease, context)
            .await
    }

    async fn observe(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<ComputerObservation, SandboxError> {
        self.via_route(computer)
            .await?
            .observe(computer, context)
            .await
    }

    async fn act(
        &self,
        computer: &ComputerRef,
        request: ComputerActionRequest,
        context: &AdapterContext,
    ) -> Result<ComputerActionResult, SandboxError> {
        self.via_route(computer)
            .await?
            .act(computer, request, context)
            .await
    }

    async fn list_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
    ) -> Result<Vec<ComputerFileEntry>, SandboxError> {
        self.via_route(computer)
            .await?
            .list_files(computer, path, context)
            .await
    }

    async fn list_stopped_files(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        saved_at: Option<&str>,
    ) -> Option<Result<Option<Vec<ComputerFileEntry>>, SandboxError>> {
        self.primary
            .list_stopped_files(computer, path, context, saved_at)
            .await
            .as_ref()?;
        match self.via_route(computer).await {
            Ok(provider) => {
                provider
                    .list_stopped_files(computer, path, context, saved_at)
                    .await
            }
            Err(error) => Some(Err(error)),
        }
    }

    async fn read_file(
        &self,
        computer: &ComputerRef,
        path: &str,
        context: &AdapterContext,
        max_bytes: Option<u64>,
    ) -> Result<Vec<u8>, SandboxError> {
        self.via_route(computer)
            .await?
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
        self.primary
            .read_stopped_file(computer, path, context, max_bytes, saved_at)
            .await
            .as_ref()?;
        match self.via_route(computer).await {
            Ok(provider) => {
                provider
                    .read_stopped_file(computer, path, context, max_bytes, saved_at)
                    .await
            }
            Err(error) => Some(Err(error)),
        }
    }

    async fn write_file(
        &self,
        computer: &ComputerRef,
        file: PortableFile,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .write_file(computer, file, context)
            .await
    }

    async fn export_workspace(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        limits: Option<WorkspaceExportLimits>,
    ) -> Result<Vec<PortableFile>, SandboxError> {
        self.via_route(computer)
            .await?
            .export_workspace(computer, context, limits)
            .await
    }

    async fn import_workspace(
        &self,
        computer: &ComputerRef,
        files: Vec<PortableFile>,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .import_workspace(computer, files, context)
            .await
    }

    async fn snapshot(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<SnapshotRef, SandboxError> {
        self.via_route(computer)
            .await?
            .snapshot(computer, context)
            .await
    }

    async fn keep_alive(&self, computer: &ComputerRef) -> Result<(), SandboxError> {
        self.via_route(computer).await?.keep_alive(computer).await
    }

    async fn release_screen(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .release_screen(computer, context)
            .await
    }

    async fn page_browser(
        &self,
        computer: &ComputerRef,
        request: PageBrowserCommand,
        context: &AdapterContext,
    ) -> Option<Result<PageBrowserResult, SandboxError>> {
        // The browser rides the routed provider (the primary check
        // TS makes by property presence cannot be made without
        // running the command; a provider without one answers
        // None and the refusal is served).
        Some(match self.routed(computer, false).await {
            Ok(provider) => match provider.page_browser(computer, request, context).await {
                Some(result) => result,
                None => page_browser_refusal(),
            },
            Err(error) => Err(error),
        })
    }

    fn configure_browser_egress(&self) -> Option<ConfigureBrowserEgress> {
        self.primary.configure_browser_egress()
    }

    async fn stop(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .stop(computer, context, discard_unsaved)
            .await
    }

    async fn destroy(
        &self,
        computer: &ComputerRef,
        context: &AdapterContext,
        discard_unsaved: bool,
    ) -> Result<(), SandboxError> {
        self.via_route(computer)
            .await?
            .destroy(computer, context, discard_unsaved)
            .await
    }

    async fn delete_machine(
        &self,
        machine: UnreferencedMachine,
        signal: AbortSignal,
    ) -> Option<Result<(), SandboxError>> {
        let selection = match self.current().await {
            Ok(()) => self.state.lock().unwrap().selection.clone(),
            Err(_) => None,
        };
        let settings = selection
            .as_ref()
            .and_then(|selection| selection.settings.as_ref())
            .and_then(|settings| settings.settings_for_provider(&machine.provider));
        let Some(settings) = settings else {
            return Some(Err(SandboxError::Other(format!(
                "No configured computer provider for {}",
                machine.provider
            ))));
        };
        let provider_kind = machine.provider.clone();
        match self.provider_for(&settings, "").await {
            Ok(provider) => match provider.delete_machine(machine, signal).await {
                Some(result) => Some(result),
                None => Some(Err(SandboxError::Other(format!(
                    "{provider_kind} does not delete machines"
                )))),
            },
            Err(error) => Some(Err(error)),
        }
    }
}

/// Builds the run sandbox for one process (TS `createRunSandbox`):
/// the primary provider, wrapped by the configured router when
/// saved settings can route (a pool and the secret store are
/// present), after a first settings read intended to fail nothing
/// at startup.
pub async fn create_run_sandbox(
    pool: Option<PgPool>,
    secrets: Option<Arc<SecretStore>>,
    env: &SandboxEnv,
) -> Result<RoutedProvider, SandboxError> {
    let base = build_base_provider(&env.kind, &env.options, pool.as_ref(), env, None)?;
    let (Some(pool), Some(secrets)) = (pool, secrets) else {
        return Ok(RoutedProvider::from(base));
    };
    if env.kind == "desktop" || env.kind == "fake" {
        return Ok(RoutedProvider::from(base));
    }
    let load_pool = pool.clone();
    let load_secrets = secrets.clone();
    let load: LoadSelectionFn = Arc::new(move || {
        let pool = load_pool.clone();
        let secrets = load_secrets.clone();
        Box::pin(async move { load_provider_selection(&pool, &secrets, true).await })
    });
    let own_pool = pool.clone();
    let own_secrets = secrets.clone();
    let load_own: LoadOwnFn = Arc::new(move |bot_id: String| {
        let pool = own_pool.clone();
        let secrets = own_secrets.clone();
        Box::pin(async move { load_owner_settings(&pool, &secrets, &bot_id, true).await })
    });
    let created_pool = pool.clone();
    let created_on_own: CreatedOnOwnFn = Arc::new(move |computer: ComputerRef| {
        let pool = created_pool.clone();
        Box::pin(async move {
            created_on_own_connection(&pool, &computer.provider_ref)
                .await
                .ok()
                .flatten()
        })
    });
    let provider_pool = pool.clone();
    let host_provider = env.host_provider.clone();
    let remote_disk_home = env.remote_disk_home.clone();
    let create_provider: CreateProviderFn = Arc::new(move |settings: StoredSettings| {
        let pool = provider_pool.clone();
        let host_provider = host_provider.clone();
        let remote_disk_home = remote_disk_home.clone();
        Box::pin(async move {
            let options = options_from_values(&settings.provider, &settings.values)?;
            // A signed-in grant's access token stands in for its
            // credential until the sign-in token provider (TOOL-59)
            // rotates it.
            let token = settings
                .grant
                .as_ref()
                .map(|grant| grant.access_token.clone());
            let built = build_base_provider(
                &settings.provider,
                &options,
                Some(&pool),
                &SandboxEnv {
                    kind: settings.provider.clone(),
                    options: options.clone(),
                    host_provider: host_provider.clone(),
                    remote_disk_home: remote_disk_home.clone(),
                },
                token,
            )?;
            Ok(Arc::new(built))
        })
    });
    let configured = Arc::new(ConfiguredSandbox::new(
        Arc::new(base),
        load,
        ConfiguredOptions {
            load_own: Some(load_own),
            created_on_own: Some(created_on_own),
            create_provider,
            clock: Arc::new(SystemClock::new()),
        },
    ));
    if let Err(error) = configured.refresh().await {
        tracing::warn!("computer_provider.load_failed: {error}");
    }
    Ok(RoutedProvider::Configured(configured))
}
