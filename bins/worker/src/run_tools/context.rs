//! The context one tool call runs under (TOOL-1): the run's
//! loaded scope, its source classification, the lease its
//! writes are checked against, and the transaction helpers
//! every area shares. All ids come from the loaded scope,
//! never from tool arguments.

use std::any::{Any, TypeId};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use rakazo_adapters::types::AbortSignal;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_core::secret_values::SecretValues;
use rakazo_db::queue::PgJobQueue;
use rakazo_db::tenant::{Tenant, TenantError};
use sqlx::{PgPool, Postgres, Transaction};

use super::reply::ToolError;

/// Long-lived things an area builds its own clients from,
/// once, in `register`.
#[derive(Clone)]
pub struct ToolDeps {
    pub pool: PgPool,
    pub ring: Option<Arc<ContentKeyRing>>,
    pub queue: Arc<PgJobQueue>,
    /// Shared artifact file store (PAG-19).
    pub files: rakazo_db::artifact_files::ArtifactFiles,
    pub env: EnvFn,
    /// Paired-computer gateway (ACC-24), when wired.
    pub computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    /// Hosted media provider (PAG-15); bad config reads as none.
    pub hosted_media: Option<Arc<dyn rakazo_adapters::media::MediaProvider>>,
    /// How connection media providers reach the network.
    pub media_transport: Arc<dyn rakazo_adapters::media::MediaTransport>,
    /// Render helper client (PAG-5); unconfigured is unavailable.
    pub render: Arc<dyn rakazo_page_kit::Render>,
    /// Cloud-agent connection (TOOL-24, from env).
    pub cloud_agent: Option<Arc<rakazo_adapters::cloud_agents::CloudAgentConnection>>,
    /// A person's own cloud-agent environments (TOOL-26).
    pub user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>,
    /// Phone-call service (MTG-16), when configured.
    pub phone_calls: Option<Arc<rakazo_db::phone_call_service::PhoneCallService>>,
    /// Computer lifecycle dependencies (TOOL-43), when wired.
    pub computer_lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    /// Concrete paired-computer gateway (ACC-24).
    pub paired_computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
    /// Purchase check before a screen press (TOOL-18).
    pub payment_gate: Arc<dyn super::screen::PaymentCheck>,
    /// Browser saved-value fills (TOOL-19), when registered.
    pub fill_values: Option<Arc<dyn super::browser::fill::FillValues>>,
    /// Platform sender for team-chat tools (MSG-17), from env.
    pub messaging_sender: Option<Arc<rakazo_adapters::messaging_send::PlatformSender>>,
    /// The bot-email delivery provider (MSG-19), from
    /// the environment; absent when unconfigured.
    pub email_provider: Option<rakazo_adapters::mailer::SharedMailer>,
}

/// Read one process environment variable (injected so tests
/// need no process-env mutation).
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

impl ToolDeps {
    pub fn from_pool(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Self {
        let media_env: HashMap<String, String> = std::env::vars().collect();
        let hosted_media =
            rakazo_adapters::media::factory::create_media_generation_provider(&media_env)
                .ok()
                .flatten();
        let render: Arc<dyn rakazo_page_kit::Render> = rakazo_page_kit::HelperClient::from_env();
        let cloud_agent =
            rakazo_adapters::cloud_agents::env::create_cloud_agent_connection(&media_env)
                .map(Arc::new);
        let platform_source: std::collections::BTreeMap<String, String> = media_env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let messaging_sender = rakazo_adapters::messaging_registry::MessagingRegistry::new(
            &platform_source,
            rakazo_adapters::messaging_rest::MessagingMountOptions::default(),
            Arc::new(
                rakazo_db::messaging_connections::PgMessagingConnections::new(
                    pool.clone(),
                    std::env::var("ENCRYPTION_KEY").unwrap_or_default(),
                ),
            ),
        )
        .ok()
        .map(|registry| {
            Arc::new(rakazo_adapters::messaging_send::PlatformSender::new(
                Arc::new(registry),
                Arc::new(rakazo_adapters::messaging_send::ReqwestPlatformHttp::new()),
            ))
        });
        let email_provider = std::env::var("BOT_EMAIL_SMTP_URL").ok().filter(|v| !v.trim().is_empty()).and_then(|url| rakazo_adapters::mailer::configured_bot_email_provider(Some(&url), rakazo_db::bot_mail_send::inbound_domain().as_deref()).ok().flatten());
        Self {
            queue: Arc::new(PgJobQueue::new(pool.clone())),
            pool: pool.clone(),
            files: rakazo_db::artifact_files::ArtifactFiles::from_env(),
            ring,
            env: Arc::new(|name| std::env::var(name).ok()),
            computers: None,
            hosted_media,
            media_transport: Arc::new(rakazo_adapters::media::SafeMediaTransport::new()),
            render,
            cloud_agent,
            user_cloud_agents: None,
            phone_calls: None,
            computer_lifecycle: None,
            paired_computers: None,
            payment_gate: Arc::new(super::pay_click::PayClickGate { pool }),
            fill_values: None,
            messaging_sender, email_provider,
        }
    }
}

impl ToolDeps {
    /// Attach a person's own cloud-agent environments
    /// (TOOL-26).
    pub fn with_user_cloud_agents(
        mut self,
        user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>,
    ) -> Self {
        self.user_cloud_agents = user_cloud_agents;
        self
    }

    /// Attach the deployment's phone-call service
    /// (MTG-16), shared with the recover job.
    pub fn with_phone_calls(
        mut self,
        phone_calls: Option<Arc<rakazo_db::phone_call_service::PhoneCallService>>,
    ) -> Self {
        self.phone_calls = phone_calls;
        self
    }

    /// Attach the shared computer lifecycle (TOOL-43).
    pub fn with_computer_lifecycle(
        mut self,
        lifecycle: Option<Arc<rakazo_computers::start::ComputerDeps>>,
    ) -> Self {
        self.computer_lifecycle = lifecycle;
        self
    }

    /// Attach the concrete paired-computer gateway.
    pub fn with_paired_computers(
        mut self,
        computers: Option<Arc<rakazo_adapters::paired_computer::PairedComputers>>,
    ) -> Self {
        self.paired_computers = computers;
        self
    }

    /// Attach the platform sender (MSG-17) for the
    /// team-chat tools.
    pub fn with_messaging_sender(
        mut self,
        sender: Option<Arc<rakazo_adapters::messaging_send::PlatformSender>>,
    ) -> Self {
        self.messaging_sender = sender;
        self
    }

    /// Attach the bot-email provider (MSG-19).
    pub fn with_email_provider(
        mut self,
        provider: Option<rakazo_adapters::mailer::SharedMailer>,
    ) -> Self {
        self.email_provider = provider;
        self
    }

    /// Attach the paired-computer gateway (ACC-24).
    pub fn with_computers(
        mut self,
        computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    ) -> Self {
        self.computers = computers;
        self
    }
}

/// The run's identity and scope, loaded once at turn start.
#[derive(Clone, Debug)]
pub struct RunScope {
    pub run_id: String,
    pub task_id: Option<String>,
    pub attempt_id: Option<String>,
    pub space_id: String,
    pub organization_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub bot_owner_id: String,
    pub user_id: String,
    pub thread_id: String,
    pub group_id: Option<String>,
    pub private_member_id: Option<String>,
    pub trigger: String,
    pub routine_id: Option<String>,
    pub source_message_id: Option<String>,
    pub client_nonce: Option<String>,
    pub timezone: Option<String>,
}

/// Where a run's trigger came from (TS `run-state.ts` source
/// classification, TOOL-39 facts).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunSource {
    /// A chat the run's person started, in a direct shared chat.
    OwnerStarted,
    /// An outside (messaging) conversation.
    Outside,
    /// A group chat.
    Group,
    /// The person's private bot chat.
    PrivateChat,
    /// A background helper's work.
    BackgroundHelper,
}

impl RunSource {
    /// Classify from loaded scope facts. `member_user_id` is
    /// the thread's private member, `external` marks an
    /// outside conversation, `helper` a delegated/helper run.
    pub fn classify(
        trigger: &str,
        group_id: Option<&str>,
        member_user_id: Option<&str>,
        external: bool,
        helper: bool,
    ) -> RunSource {
        if helper
            || matches!(
                trigger,
                rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER
                    | rakazo_core::runs::run_state::HELPER_RESULT_TRIGGER
            )
        {
            return RunSource::BackgroundHelper;
        }
        if group_id.is_some() {
            return RunSource::Group;
        }
        if member_user_id.is_some() {
            return RunSource::PrivateChat;
        }
        if external {
            return RunSource::Outside;
        }
        RunSource::OwnerStarted
    }

    /// Classify from the run facts (TOOL-39 step B):
    /// the `RunSource` queried from facts.
    pub fn from_facts(facts: &super::facts::RunFacts) -> Self {
        Self::classify(
            &facts.trigger,
            facts.group_id.as_deref(),
            facts.member_user_id.as_deref(),
            facts.external,
            facts.helper_started,
        )
    }

    /// Whether the run's person started this chat (the
    /// `owner_started` gates of ACC-23 O1/P1 read this).
    pub fn owner_started(self) -> bool {
        matches!(self, RunSource::OwnerStarted | RunSource::PrivateChat)
    }

    pub fn is_outside(self) -> bool {
        matches!(self, RunSource::Outside)
    }
}

/// The canonical run lease this attempt holds: `fence` is
/// `runs."leaseFence"` (int4), `copy_fence` the mirror's
/// `rakazo_runs.fence` (int8) — never compare one with the
/// other's column.
#[derive(Clone, Debug)]
pub struct RunLease {
    pub owner: String,
    pub fence: i32,
    pub copy_fence: i64,
}

/// What the turn loader read for the tool registry: the
/// scope, its source, the lease (absent on a public task run
/// without a canonical row), and the bot's disabled tools.
#[derive(Clone, Debug)]
pub struct RunToolScope {
    pub run: RunScope,
    pub source: RunSource,
    pub lease: Option<RunLease>,
    pub disabled_tools: HashSet<String>,
    pub canonical: bool,
    /// Whose computer or phone this run may use (ACC-24
    /// D1), when it has one.
    pub user_computer_owner: Option<String>,
    /// Paired-computer state at turn start (F3).
    pub user_computer: super::facts::UserComputerState,
    /// Whether any paired computer was connected at
    /// turn start (F3).
    pub user_computer_connected: bool,
    /// Whether the phone app-usage tool is offered
    /// (ACC-16 fills this; false until then).
    pub phone_app_usage: bool,
    /// Whether this is an approved owner-computer
    /// routine run (D2).
    pub owner_computer_routine: bool,
    /// Whether any paired computer can run commands
    /// (F1).
    pub user_computer_shell: bool,
    /// Whether any paired computer can control its
    /// screen (F2).
    pub user_computer_screen: bool,
    /// Whether this run is offered `generate_image`
    /// (PAG-16 O1/O4): a source makes images within the
    /// deployment allowance. Computed at turn load.
    pub media_images_enabled: bool,
    /// Whether this run is offered `generate_video`.
    pub media_video_enabled: bool,
    /// Another bot the run may message exists (MSG-27 B2).
    pub has_teammates: bool,
    /// Agent-connection offer fact (MSG-28 G2).
    pub agent_connections_enabled: bool,
    /// Connected-wallet offer fact (BIL-17 B2).
    pub payment_wallet_connected: bool,
    /// The bot belongs to another threaded group (MSG-27 B2).
    pub has_groups: bool,
    /// The group send named nobody, so this member may
    /// skip replying (MSG-27 B2: handoff hidden).
    pub group_reply_optional: bool,
    /// A cloud-agent connection may start work (TOOL-24 T24-3).
    pub cloud_agent_configured: bool,
    /// No connection may start work, but the person
    /// still has agents: only status and cancel are
    /// offered (TOOL-24 T24-3).
    pub cloud_agent_cleanup: bool,
    /// Whether this run is offered `read_phone_call`
    /// (MTG-16 H4), computed at turn load.
    pub phone_read_enabled: bool,
    /// Whether this run is offered `place_call`
    /// (MTG-16 H5), computed at turn load.
    pub phone_place_enabled: bool,
    /// The bot's computer is off for this run (TOOL-39
    /// facts): the file tools are not offered then
    /// (TOOL-16 T16-1).
    pub computer_off: bool,
    /// Whether the run's model sees images (TOOL-16
    /// T16-6), resolved at turn load.
    pub model_sees_images: bool,
    /// Whether the screen tools are offered (TOOL-18
    /// T18-1): graphical kind, model sees images, the
    /// computer is not off or held for a takeover.
    pub graphical_tools_allowed: bool,
    /// Whether this turn runs in computer mode
    /// (TOOL-18 T18-1), which of the mode tools offers.
    pub in_computer_mode: bool,
    /// Whether the page browser tools are offered
    /// (TOOL-19 T19-1): a graphical computer with a
    /// page browser, not off. Computed at turn load.
    pub page_browser_allowed: bool,
    /// `broadcast_team_chat_reply` offered (MSG-17 C2).
    pub team_chat_broadcast: bool,
    /// `get_team_chat_message_link` offered (MSG-17 C2).
    pub team_chat_links: bool,
    /// `delete_team_chat_message` offered (MSG-17 C2).
    pub team_chat_delete: bool,
    /// Mailbox read and delete offered (MSG-19).
    pub email_inbox: bool,
    /// `send_email` offered (MSG-19).
    pub email_send: bool,
    /// `claim_email_address` offered (MSG-19).
    pub email_claim: bool,
}

/// Per-attempt mutable tool state, shared by every call of
/// the run through the context's `Arc`.
#[derive(Default)]
pub struct RunToolState {
    tainted: AtomicBool,
    tainted_beyond_own_computer: AtomicBool,
    handed_off: AtomicBool,
    consumed_effects: Mutex<HashSet<String>>,
    search_result_urls: Mutex<BTreeSet<String>>,
}

impl RunToolState {
    pub fn is_tainted(&self) -> bool {
        self.tainted.load(Ordering::SeqCst)
    }

    pub fn taint(&self) {
        self.tainted.store(true, Ordering::SeqCst);
    }

    pub fn is_tainted_beyond_own_computer(&self) -> bool {
        self.tainted_beyond_own_computer.load(Ordering::SeqCst)
    }

    pub fn taint_beyond_own_computer(&self) {
        self.tainted_beyond_own_computer
            .store(true, Ordering::SeqCst);
    }

    pub fn is_handed_off(&self) -> bool {
        self.handed_off.load(Ordering::SeqCst)
    }

    pub fn hand_off(&self) {
        self.handed_off.store(true, Ordering::SeqCst);
    }

    pub fn mark_effect_consumed(&self, effect_id: &str) {
        if let Ok(mut consumed) = self.consumed_effects.lock() {
            consumed.insert(effect_id.to_owned());
        }
    }

    pub fn effect_consumed(&self, effect_id: &str) -> bool {
        self.consumed_effects
            .lock()
            .map(|consumed| consumed.contains(effect_id))
            .unwrap_or(false)
    }

    pub fn add_search_result_url(&self, url: &str) {
        if let Ok(mut urls) = self.search_result_urls.lock() {
            urls.insert(url.to_owned());
        }
    }

    pub fn search_result_urls(&self) -> BTreeSet<String> {
        self.search_result_urls
            .lock()
            .map(|urls| urls.clone())
            .unwrap_or_default()
    }
}

/// One lazily built value per type per attempt, for what an
/// area keeps during the run. Never stored.
#[derive(Default)]
pub struct AreaState {
    values: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
}

impl AreaState {
    pub fn get_or_init<T>(&self) -> Arc<T>
    where
        T: Default + Send + Sync + 'static,
    {
        let key = TypeId::of::<T>();
        {
            let guard = self.values.lock().expect("area state lock");
            if let Some(existing) = guard.get(&key) {
                return Arc::clone(existing)
                    .downcast::<T>()
                    .map_err(|_| ())
                    .expect("area state type");
            }
        }
        let mut guard = self.values.lock().expect("area state lock");
        let entry = guard
            .entry(key)
            .or_insert_with(|| Arc::new(T::default()) as Arc<dyn Any + Send + Sync>);
        Arc::clone(entry)
            .downcast::<T>()
            .map_err(|_| ())
            .expect("area state type")
    }
}

/// Everything one call of one run may touch. Valid only for
/// the run's own user, bot, thread and space.
pub struct RunToolContext {
    pub deps: ToolDeps,
    pub run: RunScope,
    pub source: RunSource,
    pub lease: Option<RunLease>,
    pub signal: AbortSignal,
    pub state: RunToolState,
    /// Tool names offered to the model this run; filled by
    /// the registry build, which itself reads the context.
    offered: Mutex<BTreeSet<String>>,
    /// Built-in tools the bot's owner disabled (T1-5).
    pub disabled_tools: HashSet<String>,
    pub areas: AreaState,
    secrets: Mutex<SecretValues>,
    trust: Arc<super::gate::trust::RunTrust>,
    /// Approved effects awaiting replay (TOOL-5 step
    /// 6): loaded at executor build, drained FIFO by
    /// the calls that replay them.
    approved_replays: Mutex<super::replay::ApprovedReplays>,
    /// Start-of-run facts (TOOL-39 step B), installed
    /// by dispatch after the turn loads.
    facts: Mutex<Option<super::facts::RunFacts>>,
    /// Whose computer or phone this run may use
    /// (ACC-24 D1), from the turn scope.
    pub user_computer_owner: Option<String>,
    /// Paired-computer state at turn start (F3).
    pub user_computer: super::facts::UserComputerState,
    /// Whether any paired computer was connected at
    /// turn start (F3).
    pub user_computer_connected: bool,
    /// Whether the phone app-usage tool is offered
    /// (ACC-16 fills this).
    pub phone_app_usage: bool,
    /// Whether this is an approved owner-computer
    /// routine run (D2).
    owner_computer_routine: bool,
    /// Whether any paired computer can run commands
    /// (F1).
    pub user_computer_shell: bool,
    /// Whether any paired computer can control its
    /// screen (F2).
    pub user_computer_screen: bool,
    /// Whether this run is offered `generate_image` (PAG-16).
    pub media_images_enabled: bool,
    /// Whether this run is offered `generate_video`.
    pub media_video_enabled: bool,
    /// Another bot the run may message exists (MSG-27 B2).
    pub has_teammates: bool,
    /// Agent-connection offer fact (MSG-28 G2).
    pub agent_connections_enabled: bool,
    /// Connected-wallet offer fact (BIL-17 B2).
    pub payment_wallet_connected: bool,
    /// The bot belongs to another threaded group (MSG-27 B2).
    pub has_groups: bool,
    /// The group send named nobody (MSG-27 B2).
    pub group_reply_optional: bool,
    /// A cloud-agent connection may start work
    /// (TOOL-24 T24-3), from the turn scope.
    pub cloud_agent_configured: bool,
    /// Only status and cancel are offered (TOOL-24).
    pub cloud_agent_cleanup: bool,
    /// Whether `read_phone_call` is offered (MTG-16 H4).
    pub phone_read_enabled: bool,
    /// Whether `place_call` is offered (MTG-16 H5).
    pub phone_place_enabled: bool,
    /// The bot's computer is off for this run (TOOL-16
    /// T16-1), from the turn scope.
    pub computer_off: bool,
    /// Whether the run's model sees images (TOOL-16
    /// T16-6), from the turn scope.
    pub model_sees_images: bool,
    /// Whether the screen tools are offered
    /// (TOOL-18 T18-1), from the turn scope.
    pub graphical_tools_allowed: bool,
    /// Whether this turn runs in computer mode
    /// (TOOL-18 T18-1), from the turn scope.
    pub in_computer_mode: bool,
    /// Whether the page browser tools are offered
    /// (TOOL-19 T19-1), from the turn scope.
    pub page_browser_allowed: bool,
    /// `broadcast_team_chat_reply` offered (MSG-17 C2).
    pub team_chat_broadcast: bool,
    /// `get_team_chat_message_link` offered (MSG-17 C2).
    pub team_chat_links: bool,
    /// `delete_team_chat_message` offered (MSG-17 C2).
    pub team_chat_delete: bool,
    /// Mailbox read and delete offered (MSG-19).
    pub email_inbox: bool,
    /// `send_email` offered (MSG-19).
    pub email_send: bool,
    /// `claim_email_address` offered (MSG-19).
    pub email_claim: bool,
    /// Screen state between this run's screen calls
    /// (TOOL-18): control fence, owed look, last
    /// frame, unchanged streak.
    pub screen: std::sync::Mutex<super::screen::ScreenState>,
    /// The run's computer (TOOL-43), started lazily by
    /// the first computer tool; canonical runs with a
    /// lifecycle wired only.
    pub computer: Option<Arc<crate::run_computer::RunComputer>>,
    /// The lease cell and renewal pause shared with the
    /// dispatch heartbeat (TOOL-43).
    pub computer_lease_cell:
        Arc<std::sync::Mutex<Option<rakazo_computers::leases::ExecutionLease>>>,
    pub computer_lease_paused: Arc<std::sync::atomic::AtomicBool>,
}

impl RunToolContext {
    pub fn new(
        deps: ToolDeps,
        scope: RunToolScope,
        signal: AbortSignal,
        offered: BTreeSet<String>,
    ) -> Self {
        Self::new_with_computer_cells(
            deps,
            scope,
            signal,
            offered,
            Arc::new(std::sync::Mutex::new(None)),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
    }

    pub fn new_with_computer_cells(
        deps: ToolDeps,
        scope: RunToolScope,
        signal: AbortSignal,
        offered: BTreeSet<String>,
        computer_lease_cell: Arc<
            std::sync::Mutex<Option<rakazo_computers::leases::ExecutionLease>>,
        >,
        computer_lease_paused: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        let trust = Arc::new(super::gate::trust::RunTrust::new(
            deps.pool.clone(),
            deps.ring.clone(),
            &scope.run,
            scope.source,
        ));
        let computer = run_computer_for(
            &deps,
            &scope,
            &signal,
            &computer_lease_cell,
            &computer_lease_paused,
        );
        Self {
            deps,
            run: scope.run,
            source: scope.source,
            lease: scope.lease,
            signal,
            state: RunToolState::default(),
            offered: Mutex::new(offered),
            disabled_tools: scope.disabled_tools,
            areas: AreaState::default(),
            secrets: Mutex::new(SecretValues::new()),
            trust,
            approved_replays: Mutex::new(super::replay::ApprovedReplays::default()),
            facts: Mutex::new(None),
            user_computer_owner: scope.user_computer_owner,
            user_computer: scope.user_computer,
            user_computer_connected: scope.user_computer_connected,
            phone_app_usage: scope.phone_app_usage,
            owner_computer_routine: scope.owner_computer_routine,
            user_computer_shell: scope.user_computer_shell,
            user_computer_screen: scope.user_computer_screen,
            media_images_enabled: scope.media_images_enabled,
            media_video_enabled: scope.media_video_enabled,
            has_teammates: scope.has_teammates,
            agent_connections_enabled: scope.agent_connections_enabled,
            payment_wallet_connected: scope.payment_wallet_connected,
            has_groups: scope.has_groups,
            group_reply_optional: scope.group_reply_optional,
            cloud_agent_configured: scope.cloud_agent_configured,
            cloud_agent_cleanup: scope.cloud_agent_cleanup,
            phone_read_enabled: scope.phone_read_enabled,
            phone_place_enabled: scope.phone_place_enabled,
            computer_off: scope.computer_off,
            model_sees_images: scope.model_sees_images,
            graphical_tools_allowed: scope.graphical_tools_allowed,
            in_computer_mode: scope.in_computer_mode,
            page_browser_allowed: scope.page_browser_allowed,
            team_chat_broadcast: scope.team_chat_broadcast,
            team_chat_links: scope.team_chat_links,
            team_chat_delete: scope.team_chat_delete, email_inbox: scope.email_inbox, email_send: scope.email_send, email_claim: scope.email_claim,
            screen: std::sync::Mutex::new(super::screen::ScreenState::default()),
            computer,
            computer_lease_cell,
            computer_lease_paused,
        }
    }

    /// Install the run facts (TOOL-39 step B) and seed
    /// the trigger-based initial taints (TS
    /// `initiallyTainted` minus the saved-turn/history
    /// parts, which `seed_turn_taint` adds at wiring).
    pub fn set_facts(&self, facts: super::facts::RunFacts) {
        if facts.external
            && let Some(computer) = &self.computer
        {
            computer.set_non_owner_chat(true);
        }
        if facts.tainted_at_start(false, false, false) {
            self.state.taint();
            self.state.taint_beyond_own_computer();
        }
        if let Ok(mut slot) = self.facts.lock() {
            *slot = Some(facts);
        }
    }

    /// The installed run facts, if any.
    pub fn facts(&self) -> Option<super::facts::RunFacts> {
        self.facts.lock().ok().and_then(|slot| slot.clone())
    }

    /// Seed the saved-turn/history initial taints
    /// (TOOL-39 step B) at turn wiring, when the saved
    /// checkpoint load and the replayed history are
    /// known. A load failure aborts wiring before this
    /// point in Rust (TS only taints and continues).
    pub fn seed_turn_taint(
        &self,
        saved_turn_present: bool,
        saved_turn_unreadable: bool,
        history_outside: bool,
    ) {
        if saved_turn_present || saved_turn_unreadable || history_outside {
            self.state.taint();
            self.state.taint_beyond_own_computer();
        }
    }

    /// Install the run's approved-effect replay queue
    /// (loaded at executor build, TOOL-5 step 6).
    pub fn set_approved_replays(&self, replays: super::replay::ApprovedReplays) {
        if let Ok(mut queue) = self.approved_replays.lock() {
            *queue = replays;
        }
    }

    /// The head approved replay, if any (kind, stored
    /// request, idempotency key).
    pub fn next_approved_replay(&self) -> Option<super::replay::ApprovedReplay> {
        self.approved_replays
            .lock()
            .ok()
            .and_then(|queue| queue.next().cloned())
    }

    /// Remove the head approved replay (the caller
    /// matched it against the live call).
    pub fn take_approved_replay(&self) {
        if let Ok(mut queue) = self.approved_replays.lock() {
            queue.remove_head();
        }
    }

    /// Snapshot of the pending approved replays, for
    /// the continuation text.
    pub fn approved_replays_snapshot(&self) -> Vec<super::replay::ApprovedReplay> {
        self.approved_replays
            .lock()
            .map(|queue| queue.snapshot())
            .unwrap_or_default()
    }

    /// TS `approvedReplays.assertDrained()`: the turn
    /// may not finish while an approved request was
    /// never replayed.
    pub fn assert_approved_drained(&self) -> Result<(), String> {
        match self.approved_replays.lock() {
            Ok(queue) => queue.assert_drained(),
            Err(_) => Err(super::replay::APPROVED_ACTION_NOT_RUN_ERROR.to_owned()),
        }
    }

    /// The run's trust loaders (TOOL-5).
    pub fn trust(&self) -> &Arc<super::gate::trust::RunTrust> {
        &self.trust
    }

    /// Whether outside content has entered this run
    /// (TS `isRunTainted`): tainted state, more than one
    /// attempt, or a claimed outside message.
    pub async fn is_run_tainted(&self) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if self.state.is_tainted_beyond_own_computer() {
            return Ok(true);
        }
        if self.trust.earlier_attempt().await? || self.trust.received_outside_message().await? {
            self.state.taint();
            self.state.taint_beyond_own_computer();
        }
        Ok(self.state.is_tainted())
    }

    /// Like `is_run_tainted`, but the owner's own
    /// computer output does not count.
    pub async fn is_run_tainted_beyond_own_computer(
        &self,
    ) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        self.is_run_tainted().await?;
        Ok(self.state.is_tainted_beyond_own_computer())
    }

    pub fn set_offered(&self, offered: BTreeSet<String>) {
        if let Ok(mut slot) = self.offered.lock() {
            *slot = offered;
        }
    }

    pub fn is_offered(&self, name: &str) -> bool {
        self.offered
            .lock()
            .map(|offered| offered.contains(name))
            .unwrap_or(false)
    }

    /// Whether this is an approved owner-computer
    /// routine run (ACC-24 D2), from the turn scope.
    pub fn is_owner_computer_routine(&self) -> bool {
        self.owner_computer_routine
    }

    /// Whether this call runs in a subagent (TS
    /// `isSubagentToolExecution`): the pi execution id
    /// is `["pi-tool", agent, callId]` with an agent
    /// other than `main`.
    pub fn is_subagent_execution(&self, execution_id: &str) -> bool {
        let Some(parts) = serde_json::from_str::<Vec<String>>(execution_id).ok() else {
            return false;
        };
        parts.len() == 3
            && parts[0] == "pi-tool"
            && !parts[1].is_empty()
            && parts[1] != "main"
            && !parts[2].is_empty()
    }

    pub fn add_secrets(&self, values: impl IntoIterator<Item = String>) {
        if let Ok(mut secrets) = self.secrets.lock() {
            secrets.add(values);
        }
    }

    pub fn secret_values(&self) -> Vec<String> {
        self.secrets
            .lock()
            .map(|secrets| secrets.list().to_vec())
            .unwrap_or_default()
    }

    pub fn redact(&self, text: &str) -> String {
        match self.secrets.lock() {
            Ok(secrets) => secrets.redact(text),
            Err(_) => text.to_owned(),
        }
    }

    fn tenant(&self) -> Tenant<'_> {
        Tenant {
            space_id: &self.run.space_id,
            user_id: &self.run.user_id,
        }
    }

    /// Space and membership locked (share), then this run's
    /// row FOR SHARE with the lease checked. A former member,
    /// paused or deleting space, or a moved lease answers
    /// `RunLost` and nothing is written.
    pub async fn begin_write(&self) -> Result<Transaction<'_, Postgres>, ToolError> {
        self.begin_write_inner(None).await
    }

    /// The same, but the named thread row is locked FOR
    /// UPDATE before the run row (lock order: space and
    /// membership, thread, run — never a thread after the run).
    pub async fn begin_thread_write(
        &self,
        thread_id: &str,
    ) -> Result<Transaction<'_, Postgres>, ToolError> {
        self.begin_write_inner(Some(thread_id)).await
    }

    /// Space and membership checked; no run lock. For reads.
    pub async fn begin_read(&self) -> Result<Transaction<'_, Postgres>, ToolError> {
        let (tx, _membership) = self
            .tenant()
            .begin(
                &self.deps.pool,
                rakazo_db::system_tx::Isolation::ReadCommitted,
            )
            .await
            .map_err(|error| match error {
                TenantError::Database(error) => {
                    tracing::warn!(error = %error, "tool read transaction failed");
                    ToolError::Storage
                }
                TenantError::NoMembership | TenantError::Paused | TenantError::Deleting => {
                    ToolError::RunLost
                }
            })?;
        Ok(tx)
    }

    async fn begin_write_inner(
        &self,
        thread_id: Option<&str>,
    ) -> Result<Transaction<'_, Postgres>, ToolError> {
        let lease = self.lease.clone().ok_or(ToolError::RunLost)?;
        let (mut tx, _membership) = self
            .tenant()
            .begin(
                &self.deps.pool,
                rakazo_db::system_tx::Isolation::ReadCommitted,
            )
            .await
            .map_err(|error| match error {
                TenantError::Database(error) => {
                    tracing::warn!(error = %error, "tool write transaction failed");
                    ToolError::Storage
                }
                TenantError::NoMembership | TenantError::Paused | TenantError::Deleting => {
                    ToolError::RunLost
                }
            })?;
        if let Some(thread_id) = thread_id {
            let locked: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM threads WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
            )
            .bind(thread_id)
            .bind(&self.run.space_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "tool thread lock failed");
                ToolError::Storage
            })?;
            if locked.is_none() {
                return Err(ToolError::RunLost);
            }
        }
        let held: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM runs WHERE id = $1 AND "spaceId" = $2 AND status = 'running'
               AND "leaseFence" = $3 AND "leaseOwner" = $4 FOR SHARE"#,
        )
        .bind(&self.run.run_id)
        .bind(&self.run.space_id)
        .bind(lease.fence)
        .bind(&lease.owner)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| {
            tracing::warn!(error = %error, "tool run lease check failed");
            ToolError::Storage
        })?;
        if held.is_none() {
            return Err(ToolError::RunLost);
        }
        Ok(tx)
    }
}

/// Build the run's computer when the lifecycle is wired
/// and the run carries a canonical lease (TOOL-43).
/// Turn listings arrive empty here; dispatch installs
/// them with `set_listings` once the turn loads
/// (TOOL-16).
fn run_computer_for(
    deps: &ToolDeps,
    scope: &RunToolScope,
    signal: &AbortSignal,
    cell: &Arc<std::sync::Mutex<Option<rakazo_computers::leases::ExecutionLease>>>,
    paused: &Arc<std::sync::atomic::AtomicBool>,
) -> Option<Arc<crate::run_computer::RunComputer>> {
    let lifecycle = deps.computer_lifecycle.as_ref()?;
    let lease = scope.lease.as_ref()?;
    if !scope.canonical {
        return None;
    }
    let browser_egress = deps.paired_computers.as_ref().map(|gateway| {
        let web_origin = (deps.env)("WEB_ORIGIN")
            .filter(|value| !value.trim().is_empty())
            .or_else(|| (deps.env)("RAKAZO_WEB_ORIGIN"))
            .unwrap_or_default();
        crate::run_computer::BrowserEgressConfig {
            gateway: Arc::clone(gateway),
            web_origin,
            forward_secret: rakazo_adapters::paired_computer::forward::forward_secret(
                &(deps.env)("ENCRYPTION_KEY").unwrap_or_default(),
            ),
        }
    });
    Some(Arc::new(crate::run_computer::RunComputer::new(
        crate::run_computer::RunComputerSpec {
            deps: Arc::clone(lifecycle),
            artifacts: deps.files.clone(),
            run_id: scope.run.run_id.clone(),
            bot_id: scope.run.bot_id.clone(),
            user_id: scope.run.user_id.clone(),
            space_id: scope.run.space_id.clone(),
            thread_id: scope.run.thread_id.clone(),
            source_message_id: scope.run.source_message_id.clone(),
            worker_id: lease.owner.clone(),
            fence: lease.fence,
            trigger: scope.run.trigger.clone(),
            bot_owner_id: scope.run.bot_owner_id.clone(),
            non_owner_chat: matches!(scope.source, RunSource::Outside),
            browser_egress,
            signal: signal.clone(),
            current_turn: Vec::new(),
            recent: Vec::new(),
            recent_blocks: Vec::new(),
            lease_cell: Arc::clone(cell),
            lease_paused: Arc::clone(paused),
        },
    )))
}
