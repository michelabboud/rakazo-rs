//! Which provider a call goes to (TS `configured-sandbox.ts`):
//! a computer routes to its owner's saved connection when its
//! kind matches, else to the deployment's saved connection for
//! its kind, else to the server's own provider — and a computer
//! whose connection can no longer be resolved is "gone", never
//! silently moved. Settings are re-read at most once per window;
//! providers are cached per connection until their ciphertext or
//! credentials change.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use tokio::sync::OnceCell;

use rakazo_adapters::computer_providers::{CreatedProvider, descriptor};
use rakazo_adapters::computers::{
    CommandRequest, ComputerRef, PageBrowserResult, ProcessEvent, SandboxError, SandboxKind,
    SandboxProvider, WorkspaceDirectoryRequest,
};
use rakazo_adapters::sandbox::Clock;
use rakazo_adapters::types::{AdapterContext, BoxFuture};

use crate::host_aware::HostAwareSandbox;
use crate::provider_core::ProviderCore;
use crate::router_settings::{ComputerProviderSelection, StoredSettings, credential_digest};

/// How long a settings read serves before the next call re-reads.
const SETTINGS_RELOAD_MS: i64 = 5_000;
/// How long an owner's settings serve before the next call re-reads.
const OWN_SETTINGS_RELOAD_MS: i64 = 5_000;
const MAX_CACHED_PROVIDERS: usize = 1_000;
const MAX_CACHED_OWNERS: usize = 1_000;

pub type LoadSelectionFn = Arc<
    dyn Fn() -> BoxFuture<'static, Result<ComputerProviderSelection, SandboxError>> + Send + Sync,
>;
pub type LoadOwnFn = Arc<
    dyn Fn(String) -> BoxFuture<'static, Result<Option<StoredSettings>, SandboxError>>
        + Send
        + Sync,
>;
pub type CreatedOnOwnFn =
    Arc<dyn Fn(ComputerRef) -> BoxFuture<'static, Option<bool>> + Send + Sync>;
pub type CreateProviderFn = Arc<
    dyn Fn(StoredSettings) -> BoxFuture<'static, Result<Arc<ProviderCore>, SandboxError>>
        + Send
        + Sync,
>;

/// The seams a [`ConfiguredSandbox`] reads through (TS
/// `ConfiguredSandbox` options).
pub struct ConfiguredOptions {
    pub load_own: Option<LoadOwnFn>,
    pub created_on_own: Option<CreatedOnOwnFn>,
    pub create_provider: CreateProviderFn,
    pub clock: Arc<dyn Clock>,
}

/// Insertion-ordered map with oldest-first eviction (TS `Map`
/// order semantics for the caches).
#[derive(Default)]
struct LruMap<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K: Clone + Eq + std::hash::Hash, V> LruMap<K, V> {
    fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.map.get(key)
    }

    fn put(&mut self, key: K, value: V, cap: usize) {
        if let Some(position) = self.order.iter().position(|existing| existing == &key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
        self.map.insert(key, value);
        while self.map.len() > cap {
            let Some(front) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&front);
        }
    }

    fn remove(&mut self, key: &K) {
        self.map.remove(key);
        if let Some(position) = self.order.iter().position(|existing| existing == key) {
            self.order.remove(position);
        }
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
    }

    fn retain(&mut self, keep: impl Fn(&K, &V) -> bool) {
        let mut index = 0;
        while index < self.order.len() {
            let key = &self.order[index];
            let drop = match self.map.get(key) {
                Some(value) => !keep(key, value),
                None => true,
            };
            if drop {
                let removed = self.order.remove(index).expect("retained key");
                self.map.remove(&removed);
            } else {
                index += 1;
            }
        }
    }
}

impl Default for OwnerEntry {
    fn default() -> Self {
        Self {
            loaded_at_ms: 0,
            cell: Arc::new(tokio::sync::OnceCell::new()),
        }
    }
}

struct OwnerEntry {
    loaded_at_ms: i64,
    cell: Arc<OnceCell<Result<Option<StoredSettings>, SandboxError>>>,
}

impl Default for ProviderEntry {
    fn default() -> Self {
        Self {
            ciphertext: None,
            digest: String::new(),
            cell: Arc::new(tokio::sync::OnceCell::new()),
        }
    }
}

struct ProviderEntry {
    ciphertext: Option<String>,
    digest: String,
    cell: Arc<OnceCell<Result<Arc<ProviderCore>, SandboxError>>>,
}

#[derive(Default)]
pub(crate) struct RouterState {
    pub(crate) selection: Option<ComputerProviderSelection>,
    selection_loaded_at_ms: i64,
    pub(crate) selected: Option<Arc<ProviderCore>>,
    owners: LruMap<String, OwnerEntry>,
    created_on_own: LruMap<String, bool>,
    providers: LruMap<String, ProviderEntry>,
}

/// The refusal a computer without a live browser answers (TS
/// `pageBrowserRefusal`).
pub fn page_browser_refusal() -> Result<PageBrowserResult, SandboxError> {
    Ok(PageBrowserResult {
        payload: serde_json::json!({
            "ok": false,
            "uncertain": false,
            "fallback": "computer_act",
            "error": "Page browser is unavailable on this computer.",
        }),
    })
}

/// Whether a provider keeps a computer's disk when it stops: its
/// own answer, else its described capability (TS
/// `providerKeepsHome`).
pub async fn keeps_home_of<P: SandboxProvider + ?Sized>(
    provider: &P,
    computer: &ComputerRef,
) -> Option<bool> {
    match provider.keeps_home(computer).await {
        Some(keeps) => Some(keeps),
        None => Some(provider.describe().capabilities.persistent_home),
    }
}

const LIST_TEAM_BOT_ENTRIES: &str = "for dir in bots .browser-profiles; do\n  if [ ! -d \"$dir\" ] || [ -L \"$dir\" ]; then continue; fi\n  for entry in \"$dir\"/*; do\n    if [ -e \"$entry\" ] || [ -L \"$entry\" ]; then printf '%s\\n' \"$entry\"; fi\n  done\ndone";

const REMOVE_CONTAINED_DIRECTORIES: &str = "parent=\"$1\"\nshift\ncase \"$parent\" in\n  .browser-profiles) pattern='^chromium-bot-[0-9a-f]{32}$' ;;\n  bots) pattern='^[A-Za-z0-9_-]+$' ;;\n  *) echo \"folder escapes the team home\" >&2; exit 1 ;;\nesac\nif [ -L \"$parent\" ]; then echo \"folder escapes the team home\" >&2; exit 1; fi\nremove_one() {\n  name=\"$1\"\n  if [[ ! \"$name\" =~ $pattern ]]; then echo \"folder escapes the team home\" >&2; return 1; fi\n  target=\"$parent/$name\"\n  if [ ! -e \"$target\" ] && [ ! -L \"$target\" ]; then return 0; fi\n  if [ -L \"$target\" ]; then rm -- \"$target\"; return; fi\n  if [ ! -d \"$target\" ]; then echo \"folder escapes the team home\" >&2; return 1; fi\n  resolved_parent=$(cd -- \"$parent\" && pwd -P)\n  resolved_target=$(cd -- \"$target\" && pwd -P)\n  case \"$resolved_target\" in\n    \"$resolved_parent/$name\") ;;\n    *) echo \"folder escapes the team home\" >&2; return 1 ;;\n  esac\n  find \"$target\" -type d ! -perm -0200 -exec chmod u+w {} + 2>/dev/null || true\n  rm -rf -- \"$target\"\n}\nstatus=0\nfor name in \"$@\"; do remove_one \"$name\" || status=1; done\nexit \"$status\"";

fn collect_runs(events: &[ProcessEvent]) -> (i32, String, String) {
    let mut code = 1;
    let mut stdout = String::new();
    let mut stderr = String::new();
    for event in events {
        match event {
            ProcessEvent::Stdout { data } => stdout.push_str(data),
            ProcessEvent::Stderr { data } => stderr.push_str(data),
            ProcessEvent::Exit { code: exit_code } => code = *exit_code,
        }
    }
    (code, stdout, stderr)
}

/// Workspace directory intents (TS `manageComputerWorkspaceDirectories`):
/// the provider's own handling, else the Unix fallback scripts.
pub async fn manage_workspace_directories<P: SandboxProvider + ?Sized>(
    provider: &P,
    computer: &ComputerRef,
    request: WorkspaceDirectoryRequest,
    context: &AdapterContext,
) -> Result<Vec<String>, SandboxError> {
    if let Some(result) = provider
        .workspace_directories(computer, request.clone(), context)
        .await
    {
        return result;
    }
    match request {
        WorkspaceDirectoryRequest::List => {
            let events = provider
                .execute(
                    computer,
                    CommandRequest {
                        argv: vec![
                            "bash".to_owned(),
                            "-eu".to_owned(),
                            "-c".to_owned(),
                            LIST_TEAM_BOT_ENTRIES.to_owned(),
                        ],
                        cwd: Some(".".to_owned()),
                        ..CommandRequest::default()
                    },
                    context,
                )
                .await?;
            let (code, stdout, stderr) = collect_runs(&events);
            if code != 0 {
                let message = stderr.trim().to_owned();
                return Err(SandboxError::Other(if message.is_empty() {
                    "workspace folder listing failed".to_owned()
                } else {
                    message
                }));
            }
            Ok(stdout
                .lines()
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect())
        }
        WorkspaceDirectoryRequest::Remove { parent, names } => {
            let mut argv = vec![
                "bash".to_owned(),
                "-eu".to_owned(),
                "-c".to_owned(),
                REMOVE_CONTAINED_DIRECTORIES.to_owned(),
                "bash".to_owned(),
                parent,
            ];
            argv.extend(names);
            let events = provider
                .execute(
                    computer,
                    CommandRequest {
                        argv,
                        cwd: Some(".".to_owned()),
                        ..CommandRequest::default()
                    },
                    context,
                )
                .await?;
            let (code, _, stderr) = collect_runs(&events);
            if code != 0 {
                let message = stderr.trim().to_owned();
                return Err(SandboxError::Other(if message.is_empty() {
                    "workspace folder cleanup failed".to_owned()
                } else {
                    message
                }));
            }
            Ok(Vec::new())
        }
        WorkspaceDirectoryRequest::Ensure { paths } => {
            let mut argv = vec!["mkdir".to_owned(), "-p".to_owned()];
            argv.extend(paths);
            let events = provider
                .execute(
                    computer,
                    CommandRequest {
                        argv,
                        ..CommandRequest::default()
                    },
                    context,
                )
                .await?;
            let (code, _, stderr) = collect_runs(&events);
            if code != 0 {
                let trimmed = stderr.trim();
                return Err(SandboxError::Other(format!(
                    "Could not prepare Team Computer folders{}",
                    if trimmed.is_empty() {
                        String::new()
                    } else {
                        format!(": {trimmed}")
                    }
                )));
            }
            Ok(Vec::new())
        }
    }
}

fn settings_digest(settings: &StoredSettings) -> (Option<String>, String) {
    let ciphertext = match (&settings.grant, &settings.secret_id) {
        (Some(_), Some(secret_id)) => Some(format!("sign-in:{secret_id}")),
        _ => settings.ciphertext.clone().or_else(|| {
            let serialized = serde_json::json!({
                "provider": settings.provider,
                "values": settings.values,
                "connections": settings.connections,
                "grant": settings.grant,
            });
            Some(credential_digest(&serialized.to_string()))
        }),
    };
    let values_json = serde_json::to_string(&settings.values).unwrap_or_default();
    (ciphertext, credential_digest(&values_json))
}

/// The provider every call goes through, by the computer it is
/// for (TS `ConfiguredSandbox`).
pub struct ConfiguredSandbox {
    pub(crate) primary: Arc<ProviderCore>,
    load: LoadSelectionFn,
    load_own: Option<LoadOwnFn>,
    created_on_own_fn: Option<CreatedOnOwnFn>,
    create_provider: CreateProviderFn,
    clock: Arc<dyn Clock>,
    pub(crate) state: Mutex<RouterState>,
}

impl ConfiguredSandbox {
    pub fn new(
        primary: Arc<ProviderCore>,
        load: LoadSelectionFn,
        options: ConfiguredOptions,
    ) -> Self {
        Self {
            primary,
            load,
            load_own: options.load_own,
            created_on_own_fn: options.created_on_own,
            create_provider: options.create_provider,
            clock: options.clock,
            state: Mutex::new(RouterState::default()),
        }
    }

    /// Re-reads the deployment settings now and drops every
    /// owner's cached settings (TS `refresh`).
    pub async fn refresh(&self) -> Result<(), SandboxError> {
        self.reload().await?;
        self.state.lock().unwrap().owners.clear();
        Ok(())
    }

    async fn reload(&self) -> Result<(), SandboxError> {
        let selection = (self.load)().await?;
        // A connection kept after going back to the default is
        // built only when a computer needs it (TS `reload`).
        let selected = match (&selection.provider, &selection.settings) {
            (provider, Some(settings)) if provider != "default" => {
                Some(self.provider_for(settings, "deployment").await?)
            }
            _ => None,
        };
        let forget_deployment = selection.settings.is_none();
        let mut state = self.state.lock().unwrap();
        state.selection_loaded_at_ms = self.clock.now_ms();
        state.selection = Some(selection);
        state.selected = selected;
        if forget_deployment {
            let prefix = "deployment:";
            state.providers.retain(|key, _| !key.starts_with(prefix));
        }
        Ok(())
    }

    pub(crate) async fn current(&self) -> Result<(), SandboxError> {
        let fresh = {
            let state = self.state.lock().unwrap();
            state.selection.is_some()
                && self.clock.now_ms() - state.selection_loaded_at_ms < SETTINGS_RELOAD_MS
        };
        if !fresh {
            self.reload().await?;
        }
        Ok(())
    }

    pub(crate) async fn own_settings(
        &self,
        bot_id: &str,
        fresh: bool,
    ) -> Result<Option<StoredSettings>, SandboxError> {
        let Some(load_own) = &self.load_own else {
            return Ok(None);
        };
        let cell = {
            let mut state = self.state.lock().unwrap();
            let now = self.clock.now_ms();
            match state.owners.get(bot_id) {
                Some(entry) if !fresh && now - entry.loaded_at_ms < OWN_SETTINGS_RELOAD_MS => {
                    entry.cell.clone()
                }
                _ => {
                    let cell = Arc::new(OnceCell::new());
                    state.owners.put(
                        bot_id.to_owned(),
                        OwnerEntry {
                            loaded_at_ms: now,
                            cell: cell.clone(),
                        },
                        MAX_CACHED_OWNERS,
                    );
                    cell
                }
            }
        };
        match cell.get_or_init(|| load_own(bot_id.to_owned())).await {
            Ok(settings) => Ok(settings.clone()),
            Err(error) => Err(error.clone()),
        }
    }

    pub(crate) async fn on_own_connection(
        &self,
        computer: &ComputerRef,
    ) -> Result<Option<bool>, SandboxError> {
        let key = format!(
            "{}:{}:{}",
            computer.kind, computer.bot_id, computer.provider_ref
        );
        if let Some(cached) = self.state.lock().unwrap().created_on_own.get(&key) {
            return Ok(Some(*cached));
        }
        let Some(loaded_fn) = &self.created_on_own_fn else {
            return Ok(None);
        };
        let loaded = loaded_fn(computer.clone()).await;
        if let Some(value) = loaded {
            self.state
                .lock()
                .unwrap()
                .created_on_own
                .put(key, value, MAX_CACHED_PROVIDERS);
        }
        Ok(loaded)
    }

    pub(crate) fn remember_own(&self, computer: &ComputerRef, own_connection: bool) {
        let key = format!(
            "{}:{}:{}",
            computer.kind, computer.bot_id, computer.provider_ref
        );
        self.state
            .lock()
            .unwrap()
            .created_on_own
            .put(key, own_connection, MAX_CACHED_PROVIDERS);
    }

    pub(crate) async fn provider_for(
        &self,
        settings: &StoredSettings,
        owner: &str,
    ) -> Result<Arc<ProviderCore>, SandboxError> {
        let (ciphertext, digest) = settings_digest(settings);
        let cache_key = format!("{owner}:{}", settings.provider);
        let cell = {
            let mut state = self.state.lock().unwrap();
            match state.providers.get(&cache_key) {
                Some(entry) if entry.ciphertext == ciphertext && entry.digest == digest => {
                    entry.cell.clone()
                }
                _ => {
                    let cell = Arc::new(OnceCell::new());
                    state.providers.put(
                        cache_key.clone(),
                        ProviderEntry {
                            ciphertext,
                            digest,
                            cell: cell.clone(),
                        },
                        MAX_CACHED_PROVIDERS,
                    );
                    cell
                }
            }
        };
        let settings = settings.clone();
        let create_provider = self.create_provider.clone();
        let created = cell.get_or_init(|| create_provider(settings)).await;
        match created {
            Ok(provider) => Ok(provider.clone()),
            Err(error) => {
                // A failed build is not cached; the next call retries.
                let mut state = self.state.lock().unwrap();
                let stale = state
                    .providers
                    .get(&cache_key)
                    .is_some_and(|entry| Arc::ptr_eq(&entry.cell, &cell));
                if stale {
                    state.providers.remove(&cache_key);
                }
                Err(error.clone())
            }
        }
    }

    /// The cached built provider describing `kind`, when one is
    /// resolved (TS `billsWhileRunning` scans built providers).
    pub(crate) fn resolved_provider(&self, kind: &str) -> Option<Arc<ProviderCore>> {
        let state = self.state.lock().unwrap();
        for entry in state.providers.map.values() {
            if let Some(Ok(provider)) = entry.cell.get()
                && provider.describe().id == kind
            {
                return Some(provider.clone());
            }
        }
        None
    }

    async fn primary_kind(&self, computer: &ComputerRef) -> Result<SandboxKind, SandboxError> {
        match self.primary.provision_kind(Some(&computer.bot_id)).await {
            Some(Ok(kind)) => Ok(kind),
            Some(Err(error)) => Err(error),
            None => Ok(self.primary.describe().id),
        }
    }

    /// Whether this provider owns the reference itself, or the
    /// start is recorded on its owner's connection (TS
    /// `onOwnLike`).
    pub(crate) async fn on_own_like(
        &self,
        provider: &ProviderCore,
        computer: &ComputerRef,
    ) -> Result<bool, SandboxError> {
        match provider.owns_reference(&computer.kind, &computer.provider_ref) {
            Some(owns) => Ok(owns),
            None => Ok(self.on_own_connection(computer).await?.unwrap_or(true)),
        }
    }

    pub(crate) async fn routed(
        &self,
        computer: &ComputerRef,
        fresh: bool,
    ) -> Result<Arc<ProviderCore>, SandboxError> {
        let definition = descriptor(&computer.kind);
        let per_account = definition
            .as_ref()
            .and_then(|definition| definition.settings.as_ref().map(|s| s.per_account))
            .unwrap_or(false);
        if definition.is_none() {
            let owned_by_primary = self
                .primary
                .owns_reference(&computer.kind, &computer.provider_ref)
                .unwrap_or(true);
            if owned_by_primary {
                return Ok(self.primary.clone());
            }
        }
        let mut unreadable: Option<SandboxError> = None;
        let own = if per_account {
            match self.own_settings(&computer.bot_id, fresh).await {
                Ok(settings) => settings,
                Err(error) => {
                    unreadable = Some(error);
                    None
                }
            }
        } else {
            None
        };
        if let Some(own) = &own
            && own.provider == computer.kind
        {
            let provider = self.provider_for(own, &computer.bot_id).await?;
            if self.on_own_like(&provider, computer).await? {
                return Ok(provider);
            }
        }
        match if fresh {
            self.reload().await
        } else {
            self.current().await
        } {
            Ok(()) => {}
            Err(error) => unreadable = Some(error),
        }
        let selection = self.state.lock().unwrap().selection.clone();
        if let Some(saved) = selection
            .as_ref()
            .and_then(|selection| selection.settings.as_ref())
            .and_then(|settings| settings.settings_for_provider(&computer.kind))
        {
            let provider = self.provider_for(&saved, "deployment").await?;
            let owns = match provider.owns_reference(&computer.kind, &computer.provider_ref) {
                Some(owns) => owns,
                None => !(per_account && self.on_own_connection(computer).await? == Some(true)),
            };
            if owns {
                return Ok(provider);
            }
        }
        if computer.kind == self.primary_kind(computer).await? {
            let owns = match self
                .primary
                .owns_reference(&computer.kind, &computer.provider_ref)
            {
                Some(owns) => owns,
                None => !(per_account && self.on_own_connection(computer).await? == Some(true)),
            };
            if owns {
                return Ok(self.primary.clone());
            }
        }
        if let Some(error) = unreadable {
            return Err(error);
        }
        if !fresh {
            return Box::pin(self.routed(computer, true)).await;
        }
        Err(SandboxError::Other(
            "The computer's provider connection is no longer configured".to_owned(),
        ))
    }

    pub(crate) async fn target(
        &self,
        bot_id: Option<&str>,
    ) -> Result<Arc<ProviderCore>, SandboxError> {
        if let Some(bot_id) = bot_id
            && let Some(own) = self.own_settings(bot_id, false).await?
        {
            return self.provider_for(&own, bot_id).await;
        }
        // An unreadable store must not stop every computer from
        // starting: use the last settings read (TS `target`).
        if let Err(error) = self.current().await
            && self.state.lock().unwrap().selection.is_none()
        {
            return Err(error);
        }
        let selected = self.state.lock().unwrap().selected.clone();
        Ok(selected.unwrap_or_else(|| self.primary.clone()))
    }

    /// The `fun!` fallback: routed provider, else the primary when
    /// the computer's kind is the primary's own.
    pub(crate) async fn via_route(
        &self,
        computer: &ComputerRef,
    ) -> Result<Arc<ProviderCore>, SandboxError> {
        match self.routed(computer, false).await {
            Ok(provider) => Ok(provider),
            Err(error) => {
                if computer.kind == self.primary_kind(computer).await.unwrap_or_default() {
                    Ok(self.primary.clone())
                } else {
                    Err(error)
                }
            }
        }
    }
}

/// A provider built for one process: a directly created provider,
/// the configured-sandbox router around one, or the host-aware
/// pair (TS returns `SandboxProvider` objects; the Rust trait is
/// not dyn-compatible, so the enum is the object).
pub enum RoutedProvider {
    Created(Arc<CreatedProvider>),
    Configured(Arc<ConfiguredSandbox>),
    HostAware(Arc<HostAwareSandbox>),
    /// The created provider wrapped for remote-disk homes.
    RemoteDisk(Arc<crate::remote_disk_sandbox::RemoteDiskSandbox>),
    /// Both wraps: host-aware outside, remote-disk inside.
    HostAwareRemoteDisk(
        Arc<HostAwareSandbox<crate::remote_disk_sandbox::RemoteDiskSandbox, CreatedProvider>>,
    ),
    /// A test stub (feature `test-support`): stands in for
    /// a routed provider in start tests.
    #[cfg(feature = "test-support")]
    Stub(Arc<crate::stub_provider::StubProvider>),
}

impl RoutedProvider {
    /// The kind this provider describes now.
    pub fn kind(&self) -> String {
        self.describe().id
    }

    /// The docker supervisor client inside, when this provider
    /// (or the one it routes through) is the docker one.
    pub fn docker_supervisor(
        &self,
    ) -> Option<&rakazo_adapters::computer_providers::DockerSupervisorHttp> {
        match self {
            RoutedProvider::Created(created) => match &**created {
                CreatedProvider::DockerSupervisor(http) => Some(http),
                _ => None,
            },
            RoutedProvider::Configured(configured) => configured.primary.docker_supervisor(),
            RoutedProvider::HostAware(host_aware) => host_aware.docker_supervisor(),
            RoutedProvider::RemoteDisk(remote) => match &**remote.inner() {
                CreatedProvider::DockerSupervisor(http) => Some(http),
                _ => None,
            },
            RoutedProvider::HostAwareRemoteDisk(pair) => pair.docker_supervisor(),
            #[cfg(feature = "test-support")]
            RoutedProvider::Stub(_) => None,
        }
    }
}
