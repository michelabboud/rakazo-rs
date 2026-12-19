//! The computer of a run (TOOL-43): started lazily by
//! the first tool that needs it, fed the turn's files,
//! saved at the end when dirty, and released when the
//! run settles. TS: `prepareRunComputer` in
//! `run-assembly-capabilities.ts`, `lazyRunComputer` in
//! `run-computer.ts`, and `createRunWorkspaceCheckpoint`
//! in `run-lifecycle.ts`.

pub mod files;
pub mod release;
pub mod save;
pub mod start;

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rakazo_adapters::computers::ComputerRef;
use rakazo_adapters::types::AbortSignal;
use rakazo_computers::leases::ExecutionLease;
use rakazo_computers::start::ComputerDeps;
use rakazo_contracts::threads_message_blocks::MessageBlock;
use rakazo_db::artifact_files::ArtifactFiles;
use rakazo_db::computer_rows::ComputerRow;
use tokio::sync::OnceCell;

use crate::run_tools::reply::ToolError;

pub use files::{EarlierFileQueue, MaterializedFile};

/// Which end-of-turn save this is: the turn's own, or a
/// resumed turn's (which additionally requires that
/// nobody holds the screen, T43-15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveReason {
    TurnEnd,
    ResumeTurnEnd,
}

/// How a computer row's scope is shared (TS
/// `parseComputerMode`: a member computer reads as
/// dedicated).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspaceScope {
    Team,
    Dedicated,
}

impl WorkspaceScope {
    pub fn parse(scope: &str) -> Option<Self> {
        match scope {
            "team" => Some(Self::Team),
            "dedicated" | "member" => Some(Self::Dedicated),
            _ => None,
        }
    }

    pub fn is_team(self) -> bool {
        matches!(self, Self::Team)
    }
}

/// A started computer with the row and lease behind it.
#[derive(Clone, Debug)]
pub struct ReadyComputer {
    pub reference: ComputerRef,
    pub row: ComputerRow,
    pub scope: WorkspaceScope,
    pub lease: Option<ExecutionLease>,
}

/// The browser-egress issuer's process pieces (T43-14):
/// the paired-computer gateway, the web origin the relay
/// derives from, and the ticket forward secret. Absent
/// when the deployment cannot issue routes.
pub struct BrowserEgressConfig {
    pub gateway: Arc<rakazo_adapters::paired_computer::PairedComputers>,
    pub web_origin: String,
    pub forward_secret: String,
}

/// Everything a run's computer needs that is not the
/// run itself.
pub struct RunComputerSpec {
    pub deps: Arc<ComputerDeps>,
    pub artifacts: ArtifactFiles,
    pub run_id: String,
    pub bot_id: String,
    pub user_id: String,
    pub space_id: String,
    pub thread_id: String,
    pub source_message_id: Option<String>,
    pub worker_id: String,
    pub fence: i32,
    pub trigger: String,
    /// The bot's owner (browser-route eligibility compares
    /// it with the run's person, T43-14).
    pub bot_owner_id: String,
    /// The run is in a chat the bot's owner does not own
    /// (browser-route eligibility, T43-14).
    pub non_owner_chat: bool,
    pub browser_egress: Option<BrowserEgressConfig>,
    pub signal: AbortSignal,
    /// Current-turn attachment blocks, copied before the
    /// first tool runs (T43-10).
    pub current_turn: Vec<MessageBlock>,
    /// Recent files listed without starting anything
    /// (T43-12), copied at the start (T43-11).
    pub recent: Vec<MaterializedFile>,
    /// The recent files' blocks, copied at the start.
    pub recent_blocks: Vec<files::FileBlockRef>,
    /// The lease cell the dispatch heartbeat renews from.
    pub lease_cell: Arc<Mutex<Option<ExecutionLease>>>,
    /// Pauses heartbeat renewal (a takeover hold, T43-7).
    pub lease_paused: Arc<AtomicBool>,
}

/// A start failure already mapped to the text the model
/// or the run reads (TS `computerRunError`).
#[derive(Clone, Debug)]
pub(crate) struct StartFailure(pub String);

impl From<StartFailure> for ToolError {
    fn from(failure: StartFailure) -> Self {
        ToolError::Failed(failure.0)
    }
}

/// Shared run-computer state: one start, one lease, the
/// file queues, and the dirty flag the end-of-turn save
/// reads.
pub(crate) struct Inner {
    pub spec: RunComputerSpec,
    pub started: OnceCell<Result<ReadyComputer, Arc<StartFailure>>>,
    pub dirty: AtomicBool,
    pub non_owner_chat: AtomicBool,
    pub held_for_takeover: AtomicBool,
    pub resume_checkpoint: AtomicBool,
    pub retain_for_takeover: AtomicBool,
    pub reason: Mutex<Option<(String, Option<String>)>>,
    pub pending_turn: Mutex<VecDeque<Vec<MessageBlock>>>,
    pub earlier: Mutex<EarlierFileQueue>,
    pub copies: tokio::sync::Mutex<()>,
    /// Turn and recent listings installed by dispatch
    /// after the turn loads (TOOL-16); the spec's own
    /// listings (tests) stand when these are unset.
    pub listed_current: Mutex<Option<Vec<MessageBlock>>>,
    pub listed_recent: Mutex<Option<Vec<MaterializedFile>>>,
}

/// The computer of one run (T43-8): the machine starts
/// only when a tool first asks, and every later ask
/// shares that one start. A failed start is kept and
/// rethrown to every later ask, aborting the turn.
pub struct RunComputer {
    pub(crate) inner: Arc<Inner>,
}

impl RunComputer {
    pub fn new(spec: RunComputerSpec) -> Self {
        let non_owner_chat = spec.non_owner_chat;
        let mut pending = VecDeque::new();
        if !spec.current_turn.is_empty() {
            pending.push_back(spec.current_turn.clone());
        }
        Self {
            inner: Arc::new(Inner {
                spec,
                started: OnceCell::new(),
                dirty: AtomicBool::new(false),
                non_owner_chat: AtomicBool::new(non_owner_chat),
                held_for_takeover: AtomicBool::new(false),
                resume_checkpoint: AtomicBool::new(false),
                retain_for_takeover: AtomicBool::new(false),
                reason: Mutex::new(None),
                pending_turn: Mutex::new(pending),
                earlier: Mutex::new(EarlierFileQueue::default()),
                copies: tokio::sync::Mutex::new(()),
                listed_current: Mutex::new(None),
                listed_recent: Mutex::new(None),
            }),
        }
    }

    /// The shared lifecycle dependencies from the
    /// environment, built once by the worker's main and
    /// handed to every run (mirrors the API's wiring).
    pub async fn lifecycle_deps(
        pool: &sqlx::PgPool,
        queue: Arc<rakazo_db::queue::PgJobQueue>,
        ring: Option<Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Result<Arc<ComputerDeps>, String> {
        let env_map: std::collections::HashMap<String, String> = std::env::vars().collect();
        let data_dir = std::env::var("DATA_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "./data".to_owned());
        let (home, remote_home) = rakazo_computers::home::create_home_store_with_remote(
            data_dir.into(),
            pool.clone(),
            ring.clone(),
            &env_map,
        )
        .map_err(|error| error.to_string())?;
        let mut sandbox_env = rakazo_computers::SandboxEnv::new(
            rakazo_adapters::sandbox::provider_env::resolve_sandbox_provider(&env_map),
            rakazo_adapters::sandbox::provider_env::sandbox_provider_options_from_env(&env_map)
                .map_err(|error| error.to_string())?,
        );
        if let Some(remote_home) = remote_home {
            sandbox_env = sandbox_env.with_remote_disk_home(remote_home);
        }
        let secrets = rakazo_db::secrets::SecretStore::from_process_env()
            .ok()
            .map(Arc::new);
        let sandbox =
            rakazo_computers::create_run_sandbox(Some(pool.clone()), secrets, &sandbox_env)
                .await
                .map_err(|error| error.to_string())?;
        Ok(Arc::new(ComputerDeps {
            pool: pool.clone(),
            sandbox: Arc::new(sandbox),
            home,
            limits: Arc::new(rakazo_computers::start::AllowAllLimits),
            jobs: queue,
            ring,
        }))
    }

    /// Start the computer (once) and copy the turn's
    /// files onto it before the tool runs (T43-8 to
    /// T43-13). `reason`/`tool` name the first ask.
    pub async fn get(&self, reason: &str, tool: &str) -> Result<ReadyComputer, ToolError> {
        {
            let mut slot = self.inner.reason.lock().expect("reason lock");
            if slot.is_none() {
                *slot = Some((
                    reason.to_owned(),
                    (!tool.is_empty()).then(|| tool.to_owned()),
                ));
            }
        }
        let ready = self
            .inner
            .started
            .get_or_init(|| async {
                match start::start_inner(&self.inner).await {
                    Ok(ready) => {
                        // A new machine has none of the earlier copies.
                        self.inner
                            .earlier
                            .lock()
                            .expect("earlier lock")
                            .computer_started();
                        Ok(ready)
                    }
                    Err(failure) => {
                        self.inner.spec.signal.abort();
                        Err(failure)
                    }
                }
            })
            .await;
        let ready = ready
            .clone()
            .map_err(|failure| ToolError::from((*failure).clone()))?;
        self.copy_pending(&ready).await?;
        Ok(ready)
    }

    /// Copy queued turn batches and listed earlier files
    /// onto the started computer, serialized so batches
    /// land in order even while a boot is in flight.
    async fn copy_pending(&self, ready: &ReadyComputer) -> Result<(), ToolError> {
        let _guard = self.inner.copies.lock().await;
        loop {
            let batch = {
                let mut pending = self.inner.pending_turn.lock().expect("pending lock");
                pending.pop_front()
            };
            let Some(batch) = batch else { break };
            files::materialize_current(
                &self.inner.spec,
                &self.inner.deps(),
                ready,
                &batch,
                &self.inner.dirty,
            )
            .await?;
        }
        let taken = self.inner.earlier.lock().expect("earlier lock").take();
        if !taken.is_empty() {
            let copied_files = files::materialize_earlier(
                &self.inner.spec,
                &self.inner.deps(),
                ready,
                &taken,
                usize::MAX,
                &self.inner.dirty,
            )
            .await?;
            self.inner
                .earlier
                .lock()
                .expect("earlier lock")
                .copied_to(&taken, &copied_files);
        }
        Ok(())
    }

    /// The computer, if a tool already started it.
    pub fn started(&self) -> Option<ReadyComputer> {
        self.inner
            .started
            .get()
            .and_then(|result| result.clone().ok())
    }

    /// Whether the files changed since the last save.
    pub fn mark_dirty(&self) {
        self.inner.dirty.store(true, Ordering::SeqCst);
    }

    /// Queue files a history tool listed for the next
    /// computer tool (T43-13).
    pub fn queue_files(&self, files: Vec<MessageBlock>) {
        let refs = files::attachment_blocks(&files);
        self.inner.earlier.lock().expect("earlier lock").add(&refs);
    }

    /// Queue one more current-turn batch (attachments
    /// received while the turn runs).
    pub fn queue_turn_files(&self, blocks: Vec<MessageBlock>) {
        if !blocks.is_empty() {
            self.inner
                .pending_turn
                .lock()
                .expect("pending lock")
                .push_back(blocks);
        }
    }

    /// Copy queued earlier files now, when the computer
    /// already started (T43-13).
    pub async fn sync_files(&self) -> Result<(), ToolError> {
        match self.started() {
            Some(ready) => self.copy_pending(&ready).await,
            None => Ok(()),
        }
    }

    /// The provider every computer tool file call uses.
    pub fn sandbox(&self) -> Arc<rakazo_computers::router::RoutedProvider> {
        Arc::clone(&self.inner.spec.deps.sandbox)
    }

    /// The adapter context a provider file call runs
    /// under for this started computer.
    pub fn adapter_ctx(&self, ready: &ReadyComputer) -> rakazo_adapters::types::AdapterContext {
        files::adapter_for(&self.inner.spec, ready)
    }

    /// Install the turn's listings after the turn
    /// loads (TOOL-16): the current turn's files copy
    /// onto the computer at its first use, and both
    /// listings feed the prompt note.
    pub fn set_listings(&self, current: Vec<MessageBlock>, recent: Vec<MaterializedFile>) {
        if !current.is_empty() {
            self.queue_turn_files(current.clone());
        }
        *self.inner.listed_current.lock().expect("listed lock") = Some(current);
        *self.inner.listed_recent.lock().expect("listed lock") = Some(recent);
    }

    /// The expected file paths from the listings alone,
    /// for the turn prompt (T43-12).
    pub fn prompt_note(&self) -> Option<String> {
        let current_blocks = self
            .inner
            .listed_current
            .lock()
            .expect("listed lock")
            .clone();
        let current_listing = match &current_blocks {
            Some(blocks) => files::listing_of(blocks),
            None => self.inner.spec.current_listing(),
        };
        let current = files::current_turn_instruction(&current_listing);
        let recent_files = self
            .inner
            .listed_recent
            .lock()
            .expect("listed lock")
            .clone();
        let recent_listing = recent_files.unwrap_or_else(|| self.inner.spec.recent.clone());
        let recent = files::recent_instruction(&recent_listing);
        let joined = [current, recent]
            .into_iter()
            .filter(|note| !note.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        (!joined.is_empty()).then_some(joined)
    }

    /// Save at the end of a turn when dirty (T43-15 to
    /// T43-17); a failed save logs and goes on unless the
    /// turn itself is being cancelled.
    pub async fn save(&self, why: SaveReason) -> Result<(), save::SaveError> {
        save::flush(&self.inner, why).await?;
        Ok(())
    }

    /// Let the computer lease go after the run settles
    /// (T43-7), unless a takeover hold retains it.
    pub async fn release(&self) {
        release::release(&self.inner).await;
    }

    /// The lease this run holds, for the heartbeat.
    pub fn lease_cell(&self) -> Arc<Mutex<Option<ExecutionLease>>> {
        Arc::clone(&self.inner.spec.lease_cell)
    }

    pub fn set_non_owner_chat(&self, non_owner: bool) {
        self.inner.non_owner_chat.store(non_owner, Ordering::SeqCst);
    }

    pub fn set_held_for_takeover(&self, held: bool) {
        self.inner.held_for_takeover.store(held, Ordering::SeqCst);
    }

    pub fn held_for_takeover(&self) -> bool {
        self.inner.held_for_takeover.load(Ordering::SeqCst)
    }

    /// Hold the execution lease a day for a takeover
    /// pause (TS `holdComputerExecutionLeaseForTakeover`).
    pub async fn pause_for_takeover(&self) -> Result<bool, rakazo_db::error::DbError> {
        release::pause_for_takeover(&self.inner).await
    }

    pub fn set_resume_checkpoint(&self, resume: bool) {
        self.inner.resume_checkpoint.store(resume, Ordering::SeqCst);
    }
}

impl Inner {
    pub(crate) fn deps(&self) -> Arc<ComputerDeps> {
        Arc::clone(&self.spec.deps)
    }
}

impl RunComputerSpec {
    /// The current turn's files as listed (the metadata
    /// the prompt note reads, T43-12).
    pub(crate) fn current_listing(&self) -> Vec<MaterializedFile> {
        files::listing_of(&self.current_turn)
    }
}
