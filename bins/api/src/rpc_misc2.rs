//! Wave 9 batch 2 — remaining misc procedures: `capabilities.*` (8),
//! `devices.*` (3), `externalConversations.*` (3), `scratchpad.*` (4),
//! `botAvatars.*` (2), `botSections.*` (3 still-missing), `links/favicon`,
//! `marketplace.*` (3), `search/query`, `spacePolicy.*` (2),
//! `spaceSettings.*` (2), `trustedLinkSites.*` (3). `export.*` and
//! `runs/list` flipped to Implemented in batch 1 (`rpc_account` /
//! `rpc_rrsm`) and are not duplicated here.
//! TS sources: routes/capabilities.ts (marketplace admin gates +
//! capabilities list/presets/deviceFlow/catalog/install/remove/
//! pluginParts), routes/devices.ts + adapters paired-phones /
//! device-invocations (phone claim/result), routes/threads.ts +
//! db spaces/external-conversations.ts (updatePolicy/botChoices/
//! answer), routes/memory.ts (scratchpad), routes/bot-avatars.ts,
//! db bots/bot-repository.ts (botSections), routes/content.ts +
//! content/search.ts + adapters web/favicon.ts (search/favicon),
//! routes/spaces.ts + spaces/space-policy.ts (spacePolicy/
//! spaceSettings), routes/account.ts + core egress urlSite
//! (trustedLinkSites), against packages/contracts.
//!
//! Wire shapes are `rakazo-contracts` structs in the oRPC
//! `{"json": ...}` envelope; errors reuse `rpc::RpcError`. All
//! procedures are `signedIn` in TS: mount with [`router_with_guard`]
//! or the plain [`router`] whose handlers fall back to the fixture
//! actor (legacy mount, as in sibling modules).
//!
//! Store: module-scoped seeded in-memory [`Misc2Store`]; the
//! example area (`scratchpad.*`, `trustedLinkSites.*`) has Postgres
//! twins behind a wired pool (T6), the rest stays seeded. Offline
//! seams: device-flow begin/poll mint and poll local sessions (no
//! upstream OAuth device grant; `seed_device_flow_authorized`
//! connects one); plugin install checks digest format only (no repo
//! fetch); catalog search returns the seeded catalog only when the
//! public catalog is requested and no configured URL exists offline;
//! favicon serves one seeded icon and null misses (no fetching);
//! message search scans the BTS store through the wired provider (no fixture hits); device
//! pairing matches (user, token) ignoring the session binding TS
//! enforces; admin/owner gates read seeded sets.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Extension, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    bots::{BOT_SECTION_NAME_MAX_LENGTH, Bot, BotSection},
    bots_memory::{CreateScratchpadItemInput, ScratchpadItem, ScratchpadItemStatus},
    bots_rpc::{
        CreateBotSectionInput, RemoveBotSectionInput, RemoveBotSectionOutput, ScratchpadListInput,
        ScratchpadRemoveInput, ScratchpadUpdateInput, UpdateBotSectionInput,
    },
    devices::{
        AppUsageTodayResult, DeviceActionId, DeviceClaimOutput, DevicePhone, DeviceResultInput,
        DeviceResultOutput, DeviceTokenInput, DeviceWork,
    },
    ids::{Actor, ComputerMode, ConversationMode, Id, ReplyMode},
    integrations::{
        CapabilityInstall, CapabilityInstallKind, CapabilityInstallRpcInput,
        CapabilityInstallRpcKind, CatalogSearchInput, CatalogSearchOutput, DeviceFlowBeginInput,
        DeviceFlowBeginOutput, DeviceFlowPollInput, DeviceFlowPollOutput, IntegrationCatalogResult,
        McpSourcePreset, PluginPart, PluginPartsInput, PluginSubmission, PluginSubmissionCounts,
        PluginSubmissionReview, PluginSubmissionStatus, SubmissionsInput,
    },
    spaces::{SpacePolicy, SpacePolicyView, SpaceSetting, SpaceToolEntry, SpaceToolKind},
    threads_external::{ExternalConversationPolicy, validate_automated_sender_policies},
    threads_search::{SEARCH_QUERY_MAX_LENGTH, SearchHit, SearchHitKind, SearchQueryOutput},
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::{
    auth_guard::{ActorContext, SignedInGuard, signed_in_guard},
    rpc::RpcError,
};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";
const FIXTURE_USER: &str = "user_fixture";
const FIXTURE_SPACE: &str = "space_fixture";
const FIXTURE_DEVICE_TOKEN: &str = "device_token_fixture";
const CATALOG_QUERY_MAX: usize = 253;
const FAVICON_ORIGIN_MAX: usize = 8 + 253 + 6;
const DEVICE_FLOW_EXPIRES_IN: i64 = 600;
const DEVICE_FLOW_INTERVAL: i64 = 5;

fn now_iso() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_else(|| SEED_TIME.to_string())
}

fn id_of(value: &str) -> Id {
    Id::new(value.to_owned()).expect("fixture id is non-empty without NUL")
}

/// The actor the unguarded mount falls back to (see module doc).
pub fn fixture_actor() -> Actor {
    Actor {
        user_id: id_of(FIXTURE_USER),
        space_id: id_of(FIXTURE_SPACE),
        email: "fixture@example.com".into(),
        is_deployment_owner: false,
    }
}

pub(crate) fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: 409,
    }
}

fn forbidden() -> RpcError {
    RpcError {
        code: "FORBIDDEN",
        message: "Forbidden".into(),
        status: 403,
    }
}

/// TS `IsolationError`: another scope's record answers as not found.
pub(crate) fn isolation_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Resource not found".into(),
        status: 404,
    }
}

pub(crate) fn parse<T: DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

pub(crate) fn require(cond: bool, message: &str) -> Result<(), RpcError> {
    if cond {
        Ok(())
    } else {
        Err(RpcError::bad_request(message.to_string()))
    }
}

fn char_len(value: &str) -> usize {
    value.chars().count()
}

/// TS `urlSite` (core egress, TOOL-36): the matcher lives
/// in `rakazo_core::sites` with the public suffix list.
fn url_site(input: &str) -> Option<String> {
    rakazo_core::sites::url_site(input)
}

/// TS favicon origin check: http(s) origin with a host; port if present
/// must be numeric. The resolver itself only fetches roots, offline.
fn parse_origin(origin: &str) -> Option<String> {
    let (scheme, rest) = origin.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let hostport = rest.split(['/', '?', '#']).next().unwrap_or("");
    if hostport.is_empty() || hostport.contains('@') {
        return None;
    }
    if let Some((_, port)) = hostport.rsplit_once(':')
        && !port.is_empty()
        && !port.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let host = if hostport.starts_with('[') {
        hostport.split(']').next()?
    } else {
        hostport.split(':').next()?
    };
    if host.trim().is_empty() {
        return None;
    }
    Some(host.trim().to_lowercase())
}

fn pool_bot(
    bot_id: &str,
    space_id: &str,
    owner: Option<String>,
    name: &str,
    thread_id: &str,
) -> Bot {
    Bot {
        meetings_enabled: None,
        id: bot_id.into(),
        space_id: space_id.into(),
        owner_id: owner,
        name: name.into(),
        title: String::new(),
        description: String::new(),
        instructions: String::new(),
        instruction_history: None,
        color: "#2563eb".into(),
        avatar_set: None,
        avatar_set_pinned: None,
        default_avatar_set: None,
        notify_on_finish: true,
        pinned: false,
        section_id: None,
        archived_at: None,
        unread: false,
        snoozed_until: None,
        parent_bot_id: None,
        memory_scope: None,
        thread_id: thread_id.into(),
        preview: String::new(),
        status: "idle".into(),
        thread_status: None,
        run_error_id: None,
        computer_mode: ComputerMode::Team,
        updated_at: SEED_TIME.into(),
        created_at: SEED_TIME.into(),
        voice_id: None,
        auto_speak: false,
        model_provider: None,
        model_id: None,
        model_credential_id: None,
        thinking_level: None,
        team_chat_ambient_enabled: false,
        team_chat_rules: String::new(),
        cross_space_communication: None,
        daily_check_ins: None,
        fleet_management: true,
        reply_mode: ReplyMode::default(),
        conversation_mode: ConversationMode::default(),
        can_change_conversation_mode: Some(false),
        disabled_builtin_tools: Vec::new(),
        webhook_configured: false,
        spawn_key: None,
        incoming_call: None,
    }
}

#[derive(Debug, Clone)]
struct BotRecord {
    bot: Bot,
    creator: String,
    private: bool,
    archived: bool,
}

#[derive(Debug, Clone)]
struct GroupRecord {
    space_id: String,
    // Kept for the Postgres swap (group row parity); reads use ids only.
    #[allow(dead_code)]
    name: String,
    archived: bool,
    section_id: Option<String>,
}

#[derive(Debug, Clone)]
struct SectionRecord {
    space_id: String,
    section: BotSection,
}

#[derive(Debug, Clone)]
struct ScratchRecord {
    item: ScratchpadItem,
    space_id: String,
    user_id: String,
    member_user_id: Option<String>,
}

#[derive(Debug, Clone)]
struct InstallRecord {
    space_id: String,
    user_id: String,
    organization: bool,
    install: CapabilityInstall,
}

#[derive(Debug)]
struct FlowRecord {
    preset_id: String,
    user_id: String,
    space_id: String,
    expires_at_ms: i64,
    last_poll_ms: i64,
    authorized: bool,
}

#[derive(Debug, Clone)]
struct WorkRecord {
    work: DeviceWork,
    phase: &'static str,
}

#[derive(Debug)]
struct PhoneRecord {
    // Kept for the Postgres swap (device row parity); reads use grants/work.
    #[allow(dead_code)]
    device_id: String,
    user_id: String,
    #[allow(dead_code)]
    platform: String,
    grants: Vec<DeviceActionId>,
    work: Vec<WorkRecord>,
}

#[derive(Debug, Clone)]
struct ExtRecord {
    id: String,
    space_id: String,
    user_id: String,
    bot_id: String,
    // Kept for the Postgres swap (conversation row parity).
    #[allow(dead_code)]
    provider: String,
    #[allow(dead_code)]
    workspace_id: String,
    external_key: String,
    #[allow(dead_code)]
    thread_id: String,
    policy: ExternalConversationPolicy,
    answers: Vec<Value>,
}

#[derive(Debug)]
struct Inner {
    bots: HashMap<String, BotRecord>,
    groups: HashMap<String, GroupRecord>,
    sections: Vec<SectionRecord>,
    scratchpad: Vec<ScratchRecord>,
    installs: Vec<InstallRecord>,
    flows: HashMap<String, FlowRecord>,
    phones: HashMap<String, PhoneRecord>,
    submissions: Vec<PluginSubmission>,
    ext_conversations: Vec<ExtRecord>,
    owners: HashMap<String, HashSet<String>>,
    overrides: HashMap<(String, String), Vec<SpaceSetting>>,
    trusted: HashMap<String, BTreeSet<String>>,
    admins: HashSet<String>,
    image_generation: bool,
    next_install: u64,
    next_flow: u64,
    next_scratch: u64,
    next_bot: u64,
    next_section: u64,
}

/// Thread-history search provider (H1): the served router wires the
/// BTS store's real message scan; absent means no message hits.
pub type ThreadSearchProvider =
    Arc<dyn Fn(&Actor, &str) -> Vec<SearchHit> + Send + Sync>;

/// Seeded in-memory store for the misc groups (see module doc).
pub struct Misc2Store {
    inner: Mutex<Inner>,
    space_policy_store: Arc<crate::store::InMemoryStore>,
    thread_search: Option<ThreadSearchProvider>,
    pg_thread_search: Option<Arc<crate::store_pg::PgStore>>,
    /// Postgres pool for the `scratchpad.*` and `trustedLinkSites.*`
    /// PG paths (T6); absent in memory mode, where the seeded store
    /// answers.
    pg_pool: Option<sqlx::PgPool>,
    /// Content ring for sealed blocks on the Postgres external
    /// conversation paths (MSG-26).
    pg_ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
}

fn seed_presets() -> Vec<McpSourcePreset> {
    vec![
        McpSourcePreset {
            id: "github".into(),
            name: "GitHub".into(),
            description: Some("Connect GitHub as an MCP server".into()),
            logo: None,
            site: Some("https://github.com".into()),
            url: Some("https://api.github.com/mcp".into()),
            default_url: None,
            url_placeholder: None,
            sign_in: Some(true),
            no_auth: None,
            featured: Some(true),
            credential_help_url: None,
            device_flow: Some(rakazo_contracts::integrations::McpDeviceFlow {
                authorization_endpoint: "https://github.com/login/device/code".into(),
                token_endpoint: "https://github.com/login/oauth/access_token".into(),
                client_id: "fixture-client".into(),
                scope: Some("repo".into()),
            }),
        },
        McpSourcePreset {
            id: "plain-api".into(),
            name: "Plain API".into(),
            description: None,
            logo: None,
            site: None,
            url: Some("https://api.example.com/mcp".into()),
            default_url: None,
            url_placeholder: None,
            sign_in: None,
            no_auth: Some(true),
            featured: None,
            credential_help_url: None,
            device_flow: None,
        },
    ]
}

fn seed_catalog() -> Vec<IntegrationCatalogResult> {
    vec![
        IntegrationCatalogResult {
            domain: "slack.com".into(),
            name: "Slack".into(),
            description: "Team messaging".into(),
            page_url: Some("https://slack.com/integrations".into()),
            surfaces: Vec::new(),
        },
        IntegrationCatalogResult {
            domain: "github.com".into(),
            name: "GitHub".into(),
            description: "Code hosting".into(),
            page_url: None,
            surfaces: Vec::new(),
        },
    ]
}

fn seed_submission(
    id: &str,
    name: &str,
    status: PluginSubmissionStatus,
    reason: Option<&str>,
    reviewed_at: Option<&str>,
) -> PluginSubmission {
    PluginSubmission {
        id: id.into(),
        email: "author@example.com".into(),
        name: name.into(),
        website: None,
        logo: None,
        source: Some(format!("https://example.com/{name}")),
        testing: None,
        description: format!("{name} plugin"),
        claim: None,
        related_claim: None,
        related_plugins: None,
        status,
        reason: reason.map(str::to_string),
        created_at: SEED_TIME.into(),
        reviewed_at: reviewed_at.map(str::to_string),
    }
}

impl Misc2Store {
    /// Fresh seeded store (see module doc seams).
    pub fn new_seeded() -> Self {
        let mut bots: HashMap<String, BotRecord> = HashMap::new();
        for (id, name, creator, private, thread) in [
            (
                "bot_fixture_chief",
                "Chief",
                FIXTURE_USER,
                false,
                "thread_fixture_chief",
            ),
            (
                "bot_fixture_helper",
                "Helper",
                FIXTURE_USER,
                false,
                "thread_fixture_helper",
            ),
            (
                "bot_fixture_other",
                "Other",
                "user_other",
                false,
                "thread_fixture_other",
            ),
            (
                "bot_fixture_private",
                "Private",
                "user_other",
                true,
                "thread_fixture_private",
            ),
        ] {
            bots.insert(
                id.into(),
                BotRecord {
                    bot: pool_bot(id, FIXTURE_SPACE, Some(creator.into()), name, thread),
                    creator: creator.into(),
                    private,
                    archived: false,
                },
            );
        }
        let mut groups: HashMap<String, GroupRecord> = HashMap::new();
        groups.insert(
            "group_fixture_1".into(),
            GroupRecord {
                space_id: FIXTURE_SPACE.into(),
                name: "Group One".into(),
                archived: false,
                section_id: None,
            },
        );
        let deadline = iso_ms(now_ms() + 3_600_000);
        let mut phones: HashMap<String, PhoneRecord> = HashMap::new();
        phones.insert(
            FIXTURE_DEVICE_TOKEN.into(),
            PhoneRecord {
                device_id: "device_fixture_phone".into(),
                user_id: FIXTURE_USER.into(),
                platform: "android".into(),
                grants: vec![DeviceActionId::AppUsageToday],
                work: vec![WorkRecord {
                    work: DeviceWork {
                        invocation_id: "invocation_fixture_1".into(),
                        action: DeviceActionId::AppUsageToday,
                        action_version: 1,
                        input: json!({ "app": "com.example.mail" }),
                        deadline,
                    },
                    phase: "queued",
                }],
            },
        );
        let mut owners: HashMap<String, HashSet<String>> = HashMap::new();
        owners
            .entry(FIXTURE_SPACE.into())
            .or_default()
            .insert(FIXTURE_USER.into());
        let mut admins: HashSet<String> = HashSet::new();
        admins.insert(FIXTURE_USER.into());
        let inner = Inner {
            bots,
            groups,
            sections: vec![SectionRecord {
                space_id: FIXTURE_SPACE.into(),
                section: BotSection {
                    id: "section_fixture_1".into(),
                    name: "Pinned".into(),
                    position: 0,
                    created_at: SEED_TIME.into(),
                    updated_at: SEED_TIME.into(),
                },
            }],
            scratchpad: vec![ScratchRecord {
                item: ScratchpadItem {
                    id: "scratch_fixture_1".into(),
                    bot_id: "bot_fixture_chief".into(),
                    title: "Plan the offsite".into(),
                    status: ScratchpadItemStatus::Open,
                    notes: "Book the Lisbon venue".into(),
                    created_at: SEED_TIME.into(),
                    updated_at: SEED_TIME.into(),
                },
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                member_user_id: None,
            }],
            installs: vec![InstallRecord {
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                organization: false,
                install: CapabilityInstall {
                    id: id_of("install_fixture_seed"),
                    kind: CapabilityInstallKind::Skill,
                    name: "Weekly review".into(),
                    source: "skill:weekly-review".into(),
                    version: None,
                    digest: None,
                    secret_configured: false,
                    config: Map::new(),
                    organization: None,
                    manageable: None,
                    availability: None,
                    created_at: SEED_TIME.into(),
                },
            }],
            flows: HashMap::new(),
            phones,
            submissions: vec![
                seed_submission(
                    "submission_fixture_pending",
                    "PendingOne",
                    PluginSubmissionStatus::Pending,
                    None,
                    None,
                ),
                seed_submission(
                    "submission_fixture_approved",
                    "ApprovedOne",
                    PluginSubmissionStatus::Approved,
                    None,
                    Some(SEED_TIME),
                ),
                seed_submission(
                    "submission_fixture_rejected",
                    "RejectedOne",
                    PluginSubmissionStatus::Rejected,
                    Some("Incomplete docs"),
                    Some(SEED_TIME),
                ),
            ],
            ext_conversations: vec![ExtRecord {
                id: "ext_conv_fixture".into(),
                space_id: FIXTURE_SPACE.into(),
                user_id: FIXTURE_USER.into(),
                bot_id: "bot_fixture_chief".into(),
                provider: "slack".into(),
                workspace_id: "workspace_fixture".into(),
                external_key: "installation_fixture:C123".into(),
                thread_id: "thread_ext_fixture".into(),
                policy: ExternalConversationPolicy {
                    team_chat_ambient_enabled: None,
                    team_chat_rules: None,
                    automated_sender_policies: BTreeMap::new(),
                },
                answers: Vec::new(),
            }],
            owners,
            overrides: HashMap::new(),
            trusted: HashMap::new(),
            admins,
            image_generation: true,
            next_install: 1,
            next_flow: 0,
            next_scratch: 1,
            next_bot: 0,
            next_section: 1,
        };
        Self {
            space_policy_store: Arc::new(crate::store::InMemoryStore::new()),
            thread_search: None,
            pg_thread_search: None,
            pg_pool: None,
            pg_ring: None,
            inner: Mutex::new(inner),
        }
    }

    pub(crate) fn with_memory_space_policy(
        mut self,
        store: Arc<crate::store::InMemoryStore>,
    ) -> Self {
        self.space_policy_store = store;
        self
    }

    /// Wire the BTS thread-history search (H1 served path).
    pub fn with_thread_search(mut self, provider: ThreadSearchProvider) -> Self {
        self.thread_search = Some(provider);
        self
    }

    pub fn with_pg_thread_search(mut self, store: Arc<crate::store_pg::PgStore>) -> Self {
        self.pg_thread_search = Some(store);
        self
    }

    /// Wire the Postgres pool for scratchpad and trusted-link-site
    /// procedures (T6 landing).
    pub fn with_pg_pool(mut self, pool: sqlx::PgPool) -> Self {
        self.pg_pool = Some(pool);
        self
    }

    pub fn with_pg_ring(
        mut self,
        ring: Option<std::sync::Arc<rakazo_auth::content_rows::ContentKeyRing>>,
    ) -> Self {
        self.pg_ring = ring;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Test/scripted seam: mark a begun device-flow session authorized,
    /// as the upstream provider would once the user confirms.
    pub fn seed_device_flow_authorized(&self, session_token: &str) {
        if let Some(flow) = self.lock().flows.get_mut(session_token) {
            flow.authorized = true;
        }
    }

    /// Test/scripted seam: toggle image generation availability.
    pub fn seed_image_generation(&self, available: bool) {
        self.lock().image_generation = available;
    }

    fn is_admin(inner: &Inner, actor: &Actor) -> bool {
        actor.is_deployment_owner || inner.admins.contains(actor.user_id.as_str())
    }

    fn is_owner(inner: &Inner, actor: &Actor) -> bool {
        inner
            .owners
            .get(actor.space_id.as_str())
            .is_some_and(|set| set.contains(actor.user_id.as_str()))
    }

    fn visible_bot<'a>(inner: &'a Inner, actor: &Actor, bot_id: &str) -> Option<&'a BotRecord> {
        inner
            .bots
            .get(bot_id)
            .filter(|r| r.bot.space_id == actor.space_id.as_str() && !r.archived)
    }

    /// Dispatch one misc procedure. `procedure` for the device-flow
    /// pair is `deviceFlow/begin` / `deviceFlow/poll` (3-segment paths).
    pub fn dispatch(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("capabilities", "list") => self.capabilities_list(actor),
            ("capabilities", "sourcePresets") => Ok(json!(seed_presets())),
            ("capabilities", "deviceFlow/begin") => self.device_flow_begin(actor, input),
            ("capabilities", "deviceFlow/poll") => self.device_flow_poll(actor, input),
            ("capabilities", "catalogSearch") => self.catalog_search(input),
            ("capabilities", "install") => self.capabilities_install(actor, input),
            ("capabilities", "pluginParts") => self.plugin_parts(actor, input),
            ("capabilities", "remove") => self.capabilities_remove(actor, input),
            ("marketplace", "submissions") => self.marketplace_submissions(actor, input),
            ("marketplace", "submissionCounts") => self.marketplace_counts(actor),
            ("marketplace", "review") => self.marketplace_review(actor, input),
            ("devices", "phone") => self.devices_phone(actor, input),
            ("devices", "claim") => self.devices_claim(actor, input),
            ("devices", "result") => self.devices_result(actor, input),
            ("externalConversations", "updatePolicy") => self.ext_update_policy(actor, input),
            ("externalConversations", "botChoices") => self.ext_bot_choices(actor, input),
            ("externalConversations", "answer") => self.ext_answer(actor, input),
            ("scratchpad", "list") => self.scratchpad_list(actor, input),
            ("scratchpad", "create") => self.scratchpad_create(actor, input),
            ("scratchpad", "update") => self.scratchpad_update(actor, input),
            ("scratchpad", "remove") => self.scratchpad_remove(actor, input),
            ("botAvatars", "generation") => {
                Ok(json!({ "available": self.lock().image_generation }))
            }
            ("botAvatars", "createDesigner") => self.create_designer(actor),
            ("botSections", "create") => self.bot_section_create(actor, input),
            ("botSections", "update") => self.bot_section_update(actor, input),
            ("botSections", "remove") => self.bot_section_remove(actor, input),
            ("links", "favicon") => self.link_favicon(input),
            ("search", "query") => self.search_query(actor, input),
            ("spacePolicy", "get") => self.space_policy_get(actor),
            ("spacePolicy", "save") => self.space_policy_save(actor, input),
            ("spaceSettings", "overrides") => self.space_settings_overrides(actor),
            ("spaceSettings", "setOverride") => self.space_settings_set_override(actor, input),
            ("trustedLinkSites", "list") => self.trusted_list(actor),
            ("trustedLinkSites", "trust") => self.trusted_trust(actor, input),
            ("trustedLinkSites", "remove") => self.trusted_remove(actor, input),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    fn capabilities_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let rows: Vec<CapabilityInstall> = inner
            .installs
            .iter()
            .filter(|r| {
                r.space_id == actor.space_id.as_str()
                    && (r.organization || r.user_id == actor.user_id.as_str())
            })
            .map(|r| r.install.clone())
            .collect();
        Ok(json!(rows))
    }

    fn device_flow_begin(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeviceFlowBeginInput = parse(input, "capabilities.deviceFlow.begin")?;
        let preset_id = parsed.preset_id.trim();
        require(
            !preset_id.is_empty() && char_len(preset_id) <= 64,
            "presetId is invalid",
        )?;
        let preset = seed_presets()
            .into_iter()
            .find(|p| p.id == preset_id && p.url.is_some() && p.device_flow.is_some())
            .ok_or_else(|| RpcError {
                code: "NOT_FOUND",
                message: "Device sign-in is not available for this app.".into(),
                status: 404,
            })?;
        let mut inner = self.lock();
        inner.next_flow += 1;
        let n = inner.next_flow;
        let token = format!("df_fixture_{n}_{}", actor.user_id.as_str());
        let flow = preset.device_flow.clone().expect("preset has device flow");
        inner.flows.insert(
            token.clone(),
            FlowRecord {
                preset_id: preset.id.clone(),
                user_id: actor.user_id.as_str().to_string(),
                space_id: actor.space_id.as_str().to_string(),
                expires_at_ms: now_ms() + DEVICE_FLOW_EXPIRES_IN * 1000,
                last_poll_ms: now_ms() - DEVICE_FLOW_INTERVAL * 1000,
                authorized: false,
            },
        );
        let alphabet = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let code = {
            let a = alphabet.as_bytes();
            format!(
                "{}{}{}{}-{}{}{}{}",
                a[(n % 32) as usize] as char,
                a[((n * 7 + 3) % 32) as usize] as char,
                a[((n * 11 + 5) % 32) as usize] as char,
                a[((n * 13 + 9) % 32) as usize] as char,
                a[((n * 17 + 2) % 32) as usize] as char,
                a[((n * 19 + 7) % 32) as usize] as char,
                a[((n * 23 + 11) % 32) as usize] as char,
                a[((n * 29 + 13) % 32) as usize] as char,
            )
        };
        Ok(json!(DeviceFlowBeginOutput {
            session_token: token,
            user_code: code,
            verification_uri: flow.authorization_endpoint,
            expires_in: DEVICE_FLOW_EXPIRES_IN,
            interval: DEVICE_FLOW_INTERVAL,
        }))
    }

    fn device_flow_poll(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeviceFlowPollInput = parse(input, "capabilities.deviceFlow.poll")?;
        require(
            !parsed.session_token.is_empty() && parsed.session_token.len() <= 8192,
            "sessionToken is invalid",
        )?;
        let mut inner = self.lock();
        let Some(flow) = inner.flows.get_mut(&parsed.session_token) else {
            return Err(RpcError::bad_request("Invalid device sign-in session."));
        };
        if flow.user_id != actor.user_id.as_str() || flow.space_id != actor.space_id.as_str() {
            return Err(RpcError::bad_request("Invalid device sign-in session."));
        }
        let now = now_ms();
        if now > flow.expires_at_ms {
            inner.flows.remove(&parsed.session_token);
            return Ok(json!(DeviceFlowPollOutput::Expired));
        }
        if !flow.authorized && now - flow.last_poll_ms < DEVICE_FLOW_INTERVAL * 1000 {
            flow.last_poll_ms = now;
            return Ok(json!(DeviceFlowPollOutput::SlowDown {
                interval: Some(DEVICE_FLOW_INTERVAL)
            }));
        }
        flow.last_poll_ms = now;
        if !flow.authorized {
            return Ok(json!(DeviceFlowPollOutput::Pending));
        }
        let preset_id = flow.preset_id.clone();
        inner.flows.remove(&parsed.session_token);
        let preset = seed_presets()
            .into_iter()
            .find(|p| p.id == preset_id)
            .expect("flow preset is seeded");
        inner.next_install += 1;
        let install = CapabilityInstall {
            id: id_of(&format!("install_fixture_{}", inner.next_install)),
            kind: CapabilityInstallKind::Mcp,
            name: preset.name.clone(),
            source: preset.url.clone().unwrap_or_default(),
            version: None,
            digest: None,
            secret_configured: true,
            config: {
                let mut m = Map::new();
                m.insert("preset".into(), json!(preset.id));
                m
            },
            organization: None,
            manageable: None,
            availability: None,
            created_at: now_iso(),
        };
        inner.installs.push(InstallRecord {
            space_id: actor.space_id.as_str().to_string(),
            user_id: actor.user_id.as_str().to_string(),
            organization: false,
            install: install.clone(),
        });
        Ok(json!(DeviceFlowPollOutput::Connected {
            install: Box::new(install),
        }))
    }

    fn catalog_search(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: CatalogSearchInput = parse(input, "capabilities.catalogSearch")?;
        let query = parsed.query.trim();
        require(char_len(query) <= CATALOG_QUERY_MAX, "query is too long")?;
        if !parsed.use_public_catalog {
            return Ok(json!(CatalogSearchOutput {
                enabled: false,
                results: Vec::new()
            }));
        }
        let needle = query.to_lowercase();
        let results: Vec<IntegrationCatalogResult> = seed_catalog()
            .into_iter()
            .filter(|r| {
                needle.is_empty()
                    || r.name.to_lowercase().contains(&needle)
                    || r.domain.to_lowercase().contains(&needle)
                    || r.description.to_lowercase().contains(&needle)
            })
            .collect();
        Ok(json!(CatalogSearchOutput {
            enabled: true,
            results
        }))
    }

    fn capabilities_install(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CapabilityInstallRpcInput = parse(input, "capabilities.install")?;
        let name = parsed.name.clone();
        let source = parsed.source.trim().to_string();
        require(
            !name.trim().is_empty() && char_len(&name) <= 120,
            "name is invalid",
        )?;
        require(
            !source.is_empty() && char_len(&source) <= 2048,
            "source is invalid",
        )?;
        let is_plugin = matches!(parsed.kind, CapabilityInstallRpcKind::Plugin);
        if parsed.organization == Some(true) && !is_plugin {
            return Err(RpcError::bad_request("Only plugins can be shared here."));
        }
        if is_plugin {
            let digest_ok = parsed.plugin_digest.as_deref().is_some_and(|d| {
                d.len() == 7 + 64
                    && d.starts_with("sha256:")
                    && d[7..]
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            });
            require(digest_ok, "pluginDigest is invalid")?;
        }
        let credential = parsed.credential.clone().filter(|c| !c.trim().is_empty());
        if let Some(cred) = &credential {
            let config_json = serde_json::to_string(&parsed.config).unwrap_or_default();
            if cred.len() >= 8
                && (source.contains(cred.as_str()) || config_json.contains(cred.as_str()))
            {
                return Err(RpcError::bad_request(
                    "Put credentials only in the encrypted credential field",
                ));
            }
        }
        let config_json = serde_json::to_string(&parsed.config).unwrap_or_default();
        require(
            config_json.len() <= 2_000_000,
            "Capability configuration is too large",
        )?;
        if credential.is_some()
            && !matches!(
                parsed.kind,
                CapabilityInstallRpcKind::Mcp
                    | CapabilityInstallRpcKind::Api
                    | CapabilityInstallRpcKind::Graphql
            )
        {
            return Err(RpcError::bad_request(
                "Credentials are only accepted for MCP, API, and GraphQL tool sources",
            ));
        }
        let kind = match parsed.kind {
            CapabilityInstallRpcKind::Skill => CapabilityInstallKind::Skill,
            CapabilityInstallRpcKind::Plugin => CapabilityInstallKind::Plugin,
            CapabilityInstallRpcKind::Mcp => CapabilityInstallKind::Mcp,
            CapabilityInstallRpcKind::Api => CapabilityInstallKind::Api,
            CapabilityInstallRpcKind::Graphql => CapabilityInstallKind::Graphql,
        };
        let organization = is_plugin && parsed.organization == Some(true);
        let mut inner = self.lock();
        inner.next_install += 1;
        let install = CapabilityInstall {
            id: id_of(&format!("install_fixture_{}", inner.next_install)),
            kind,
            name,
            source,
            version: None,
            digest: if is_plugin {
                parsed.plugin_digest.clone()
            } else {
                None
            },
            secret_configured: credential.is_some(),
            config: parsed.config.clone(),
            organization: organization.then_some(true),
            manageable: None,
            availability: None,
            created_at: now_iso(),
        };
        inner.installs.push(InstallRecord {
            space_id: actor.space_id.as_str().to_string(),
            user_id: actor.user_id.as_str().to_string(),
            organization,
            install: install.clone(),
        });
        Ok(json!(install))
    }

    fn find_install(inner: &Inner, actor: &Actor, id: &str) -> Option<usize> {
        inner.installs.iter().position(|r| {
            r.install.id.as_str() == id
                && r.space_id == actor.space_id.as_str()
                && (r.organization || r.user_id == actor.user_id.as_str())
        })
    }

    fn capabilities_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let id = input
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::bad_request("capabilities.remove input is invalid: missing id")
            })?;
        let mut inner = self.lock();
        let Some(idx) = Self::find_install(&inner, actor, id) else {
            return Err(isolation_not_found());
        };
        inner.installs.remove(idx);
        Ok(json!({ "ok": true }))
    }

    fn plugin_parts(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PluginPartsInput = parse(input, "capabilities.pluginParts")?;
        require(parsed.parts.len() <= 2, "parts is invalid")?;
        let mut inner = self.lock();
        let Some(idx) = Self::find_install(&inner, actor, parsed.id.as_str()) else {
            return Err(isolation_not_found());
        };
        if inner.installs[idx].install.kind != CapabilityInstallKind::Plugin {
            return Err(RpcError::bad_request("Only plugins have parts."));
        }
        if parsed.parts.is_empty() {
            inner.installs.remove(idx);
            return Ok(json!({ "install": null }));
        }
        let names: Vec<Value> = parsed
            .parts
            .iter()
            .map(|p| {
                json!(match p {
                    PluginPart::Connector => "connector",
                    PluginPart::Skills => "skills",
                })
            })
            .collect();
        inner.installs[idx]
            .install
            .config
            .insert("pluginParts".into(), Value::Array(names));
        let install = inner.installs[idx].install.clone();
        Ok(json!({ "install": install }))
    }

    fn marketplace_submissions(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SubmissionsInput = if input.is_null() {
            SubmissionsInput {
                status: PluginSubmissionStatus::Pending,
            }
        } else {
            parse(input, "marketplace.submissions")?
        };
        let inner = self.lock();
        if !Self::is_admin(&inner, actor) {
            return Err(forbidden());
        }
        let rows: Vec<PluginSubmission> = inner
            .submissions
            .iter()
            .filter(|s| s.status == parsed.status)
            .cloned()
            .collect();
        Ok(json!(rows))
    }

    fn marketplace_counts(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        if !Self::is_admin(&inner, actor) {
            return Err(forbidden());
        }
        let mut counts = PluginSubmissionCounts {
            pending: 0,
            approved: 0,
            rejected: 0,
        };
        for s in &inner.submissions {
            match s.status {
                PluginSubmissionStatus::Pending => counts.pending += 1,
                PluginSubmissionStatus::Approved => counts.approved += 1,
                PluginSubmissionStatus::Rejected => counts.rejected += 1,
            }
        }
        Ok(json!(counts))
    }

    fn marketplace_review(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: PluginSubmissionReview = parse(input, "marketplace.review")?;
        let (id, decision, reason) = match &parsed {
            PluginSubmissionReview::Approve { id } => (id.as_str(), "approve", None),
            PluginSubmissionReview::Reject { id, reason } => {
                require(
                    !reason.trim().is_empty() && char_len(reason) <= 1000,
                    "reason is invalid",
                )?;
                (id.as_str(), "reject", Some(reason.clone()))
            }
        };
        let mut inner = self.lock();
        if !Self::is_admin(&inner, actor) {
            return Err(forbidden());
        }
        let Some(row) = inner.submissions.iter_mut().find(|s| s.id == id) else {
            return Err(isolation_not_found());
        };
        if row.status != PluginSubmissionStatus::Pending {
            return Err(conflict("This submission was already reviewed."));
        }
        row.status = if decision == "approve" {
            PluginSubmissionStatus::Approved
        } else {
            PluginSubmissionStatus::Rejected
        };
        row.reason = reason;
        row.reviewed_at = Some(now_iso());
        Ok(json!(row.clone()))
    }

    fn paired_phone<'a>(inner: &'a Inner, actor: &Actor, token: &str) -> Option<&'a PhoneRecord> {
        inner
            .phones
            .get(token)
            .filter(|p| p.user_id == actor.user_id.as_str())
    }

    fn devices_phone(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeviceTokenInput = parse(input, "devices.phone")?;
        let inner = self.lock();
        let phone = match Self::paired_phone(&inner, actor, &parsed.device_token) {
            Some(p) => DevicePhone {
                paired: true,
                grants: p.grants.clone(),
            },
            None => DevicePhone {
                paired: false,
                grants: Vec::new(),
            },
        };
        Ok(json!(phone))
    }

    fn devices_claim(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeviceTokenInput = parse(input, "devices.claim")?;
        let mut inner = self.lock();
        if Self::paired_phone(&inner, actor, &parsed.device_token).is_none() {
            return Ok(json!(DeviceClaimOutput { work: Vec::new() }));
        }
        let now = now_iso();
        let mut work = Vec::new();
        if let Some(rec) = inner.phones.get_mut(&parsed.device_token) {
            for item in rec.work.iter_mut() {
                if item.phase == "queued"
                    && rec.grants.contains(&item.work.action)
                    && item.work.deadline.as_str() > now.as_str()
                {
                    item.phase = "claimed";
                    work.push(item.work.clone());
                }
            }
        }
        work.sort_by(|a, b| a.deadline.cmp(&b.deadline));
        Ok(json!(DeviceClaimOutput { work }))
    }

    fn devices_result(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: DeviceResultInput = parse(input, "devices.result")?;
        let mut inner = self.lock();
        if Self::paired_phone(&inner, actor, &parsed.device_token).is_none() {
            return Ok(json!(DeviceResultOutput { accepted: false }));
        }
        let result_ok =
            serde_json::from_value::<AppUsageTodayResult>(parsed.result.clone()).is_ok();
        if !result_ok {
            return Ok(json!(DeviceResultOutput { accepted: false }));
        }
        let now = now_iso();
        let accepted = match inner.phones.get_mut(&parsed.device_token) {
            Some(rec) => {
                let grants = rec.grants.clone();
                match rec
                    .work
                    .iter_mut()
                    .find(|w| w.work.invocation_id == parsed.invocation_id)
                {
                    Some(item)
                        if item.phase == "claimed"
                            && item.work.deadline.as_str() > now.as_str()
                            && grants.contains(&item.work.action) =>
                    {
                        item.phase = "done";
                        true
                    }
                    _ => false,
                }
            }
            None => false,
        };
        Ok(json!(DeviceResultOutput { accepted }))
    }

    fn ext_bot_choices_inner(inner: &Inner, actor: &Actor, conv: &ExtRecord) -> Vec<Value> {
        // Seeded installation mirrors the movable-channel check: the
        // conversation's workspace installation belongs to the linking
        // member and keys its channels under the installation id.
        let movable = conv.user_id == actor.user_id.as_str()
            && conv.space_id == actor.space_id.as_str()
            && conv.external_key.starts_with("installation_fixture:");
        if !movable {
            return Vec::new();
        }
        let mut rows: Vec<&BotRecord> = inner
            .bots
            .values()
            .filter(|b| {
                b.bot.space_id == actor.space_id.as_str()
                    && b.creator == actor.user_id.as_str()
                    && !b.archived
            })
            .collect();
        rows.sort_by(|a, b| a.bot.name.cmp(&b.bot.name).then(a.bot.id.cmp(&b.bot.id)));
        rows.iter()
            .map(|b| json!({ "id": b.bot.id, "name": b.bot.name }))
            .collect()
    }

    fn ext_find<'a>(inner: &'a Inner, actor: &Actor, id: &str) -> Option<&'a ExtRecord> {
        inner.ext_conversations.iter().find(|c| {
            c.id == id
                && c.space_id == actor.space_id.as_str()
                && c.user_id == actor.user_id.as_str()
        })
    }

    fn ext_bot_choices(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let id = input
            .get("externalConversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::bad_request("externalConversations.botChoices input is invalid: missing externalConversationId"))?;
        let inner = self.lock();
        let choices = match Self::ext_find(&inner, actor, id) {
            Some(conv) => Self::ext_bot_choices_inner(&inner, actor, conv),
            None => Vec::new(),
        };
        Ok(json!(choices))
    }

    fn ext_update_policy(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let id = input
            .get("externalConversationId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| RpcError::bad_request("externalConversations.updatePolicy input is invalid: missing externalConversationId"))?
            .to_string();
        let policy: ExternalConversationPolicy = {
            let mut body = Map::new();
            for key in [
                "teamChatAmbientEnabled",
                "teamChatRules",
                "automatedSenderPolicies",
            ] {
                if let Some(v) = input.get(key) {
                    body.insert(key.to_string(), v.clone());
                }
            }
            if !body.contains_key("automatedSenderPolicies") {
                body.insert("automatedSenderPolicies".into(), json!({}));
            }
            parse(&Value::Object(body), "externalConversations.updatePolicy")?
        };
        if let Err(errors) = validate_automated_sender_policies(&policy.automated_sender_policies) {
            return Err(RpcError::bad_request(format!(
                "externalConversations.updatePolicy input is invalid: {errors}"
            )));
        }
        let previous: Option<ExternalConversationPolicy> = match input.get("previousPolicy") {
            None | Some(Value::Null) => None,
            Some(v) => Some(parse(
                v,
                "externalConversations.updatePolicy.previousPolicy",
            )?),
        };
        let bot_id = input
            .get("botId")
            .and_then(Value::as_str)
            .map(str::to_string);
        let mut inner = self.lock();
        let Some(idx) = inner.ext_conversations.iter().position(|c| {
            c.id == id
                && c.space_id == actor.space_id.as_str()
                && c.user_id == actor.user_id.as_str()
        }) else {
            return Err(isolation_not_found());
        };
        if let Some(want) = &bot_id {
            let choices =
                Self::ext_bot_choices_inner(&inner, actor, &inner.ext_conversations[idx].clone());
            if !choices
                .iter()
                .any(|c| c.get("id").and_then(Value::as_str) == Some(want.as_str()))
            {
                return Err(isolation_not_found());
            }
        }
        if let Some(prev) = &previous
            && &inner.ext_conversations[idx].policy != prev
        {
            return Err(conflict("This conversation changed. Reload its settings."));
        }
        inner.ext_conversations[idx].policy = policy.clone();
        if let Some(want) = bot_id {
            inner.ext_conversations[idx].bot_id = want;
        }
        Ok(json!(policy))
    }

    fn ext_answer(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let get_str = |key: &str| input.get(key).and_then(Value::as_str).map(str::to_string);
        let conv_id = get_str("externalConversationId")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                RpcError::bad_request(
                    "externalConversations.answer input is invalid: missing externalConversationId",
                )
            })?;
        let run_id = get_str("runId").unwrap_or_default();
        let message_id = get_str("messageId").unwrap_or_default();
        let answer = get_str("answer").unwrap_or_default();
        require(
            !run_id.is_empty() && !message_id.is_empty(),
            "runId and messageId are required",
        )?;
        let client_nonce = get_str("clientNonce");
        let username = get_str("username");
        let has_fields = input
            .get("fields")
            .is_some_and(|v| v.as_array().is_some_and(|a| !a.is_empty()));
        let remember_false = input.get("remember") == Some(&Value::Bool(false));
        let dismiss = input.get("dismiss") == Some(&Value::Bool(true));
        let saves_login = !remember_false || has_fields || username.is_some();
        require(
            saves_login,
            "Only a website login can be used without saving it",
        )?;
        let answers_ok = if dismiss {
            answer.is_empty() && username.is_none() && !has_fields && client_nonce.is_none()
        } else if has_fields {
            answer.is_empty() && username.is_none()
        } else {
            !answer.is_empty()
        };
        require(answers_ok, "Send either an answer or a dismissal")?;
        let mut inner = self.lock();
        let Some(idx) = inner.ext_conversations.iter().position(|c| {
            c.id == conv_id
                && c.space_id == actor.space_id.as_str()
                && c.user_id == actor.user_id.as_str()
        }) else {
            return Err(isolation_not_found());
        };
        inner.ext_conversations[idx].answers.push(input.clone());
        Ok(json!({ "ok": true }))
    }

    fn scratchpad_visible(inner: &Inner, actor: &Actor, rec: &ScratchRecord) -> bool {
        if rec.space_id != actor.space_id.as_str() {
            return false;
        }
        match inner.bots.get(&rec.item.bot_id) {
            Some(bot) if bot.private => {
                rec.member_user_id.as_deref() == Some(actor.user_id.as_str())
                    || rec.user_id == actor.user_id.as_str()
            }
            Some(_) => true,
            None => false,
        }
    }

    fn scratchpad_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadListInput = parse(input, "scratchpad.list")?;
        let inner = self.lock();
        if Self::visible_bot(&inner, actor, &parsed.bot_id).is_none() {
            return Err(isolation_not_found());
        }
        let include_done = parsed.include_done.unwrap_or(false);
        let rows: Vec<ScratchpadItem> = inner
            .scratchpad
            .iter()
            .filter(|r| {
                r.item.bot_id == parsed.bot_id && Self::scratchpad_visible(&inner, actor, r)
            })
            .filter(|r| match parsed.status {
                Some(status) => r.item.status == status,
                None => include_done || r.item.status != ScratchpadItemStatus::Done,
            })
            .map(|r| r.item.clone())
            .collect();
        Ok(json!(rows))
    }

    fn scratchpad_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateScratchpadItemInput = parse(input, "scratchpad.create")?;
        let title = parsed.title.trim();
        require(
            !title.is_empty() && char_len(title) <= 200,
            "scratchpad.create input is invalid: title",
        )?;
        require(
            char_len(&parsed.notes) <= 4000,
            "scratchpad.create input is invalid: notes",
        )?;
        let mut inner = self.lock();
        let Some(bot) = Self::visible_bot(&inner, actor, &parsed.bot_id).cloned() else {
            return Err(isolation_not_found());
        };
        if let Some(mode) = parsed.conversation_mode
            && mode != bot.bot.conversation_mode
        {
            return Err(conflict("This chat moved. Reload and try again."));
        }
        inner.next_scratch += 1;
        let ts = now_iso();
        let item = ScratchpadItem {
            id: format!("scratch_fixture_{}", inner.next_scratch),
            bot_id: parsed.bot_id.clone(),
            title: title.to_string(),
            status: parsed.status,
            notes: parsed.notes.trim().to_string(),
            created_at: ts.clone(),
            updated_at: ts,
        };
        inner.scratchpad.push(ScratchRecord {
            item: item.clone(),
            space_id: actor.space_id.as_str().to_string(),
            user_id: actor.user_id.as_str().to_string(),
            member_user_id: bot.private.then(|| actor.user_id.as_str().to_string()),
        });
        Ok(json!(item))
    }

    fn scratchpad_editable<'a>(
        inner: &'a Inner,
        actor: &Actor,
        item_id: &str,
    ) -> Option<&'a ScratchRecord> {
        inner
            .scratchpad
            .iter()
            .find(|r| r.item.id == item_id && Self::scratchpad_visible(inner, actor, r))
    }

    fn scratchpad_update(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadUpdateInput = parse(input, "scratchpad.update")?;
        if let Some(title) = &parsed.title {
            let t = title.trim();
            require(
                !t.is_empty() && char_len(t) <= 200,
                "scratchpad.update input is invalid: title",
            )?;
        }
        if let Some(notes) = &parsed.notes {
            require(
                char_len(notes) <= 4000,
                "scratchpad.update input is invalid: notes",
            )?;
        }
        let mut inner = self.lock();
        let Some(idx) = inner.scratchpad.iter().position(|r| {
            Self::scratchpad_editable(&inner, actor, &parsed.item_id)
                .is_some_and(|e| e.item.id == r.item.id)
        }) else {
            return Err(isolation_not_found());
        };
        if let Some(title) = &parsed.title {
            inner.scratchpad[idx].item.title = title.trim().to_string();
        }
        if let Some(status) = parsed.status {
            inner.scratchpad[idx].item.status = status;
        }
        if let Some(notes) = &parsed.notes {
            inner.scratchpad[idx].item.notes = notes.trim().to_string();
        }
        inner.scratchpad[idx].item.updated_at = now_iso();
        Ok(json!(inner.scratchpad[idx].item.clone()))
    }

    fn scratchpad_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadRemoveInput = parse(input, "scratchpad.remove")?;
        let mut inner = self.lock();
        let Some(idx) = inner.scratchpad.iter().position(|r| {
            Self::scratchpad_editable(&inner, actor, &parsed.item_id)
                .is_some_and(|e| e.item.id == r.item.id)
        }) else {
            return Err(isolation_not_found());
        };
        inner.scratchpad.remove(idx);
        Ok(json!({ "ok": true }))
    }

    fn create_designer(&self, actor: &Actor) -> Result<Value, RpcError> {
        let mut inner = self.lock();
        inner.next_bot += 1;
        let bot_id = format!("bot_fixture_designer_{}", inner.next_bot);
        let thread_id = format!("thread_fixture_designer_{}", inner.next_bot);
        let mut bot = pool_bot(
            &bot_id,
            actor.space_id.as_str(),
            Some(actor.user_id.as_str().to_string()),
            "Avatar designer",
            &thread_id,
        );
        bot.description = String::new();
        bot.instructions = String::new();
        bot.notify_on_finish = true;
        bot.updated_at = now_iso();
        bot.created_at = bot.updated_at.clone();
        inner.bots.insert(
            bot_id.clone(),
            BotRecord {
                bot: bot.clone(),
                creator: actor.user_id.as_str().to_string(),
                private: false,
                archived: false,
            },
        );
        Ok(json!(bot))
    }

    fn section_name_ok(name: &str) -> Result<String, RpcError> {
        let trimmed = name.trim();
        require(
            !trimmed.is_empty() && char_len(trimmed) <= BOT_SECTION_NAME_MAX_LENGTH,
            "botSections input is invalid: name",
        )?;
        Ok(trimmed.to_string())
    }

    fn bot_section_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateBotSectionInput = parse(input, "botSections.create")?;
        require(
            !(parsed.bot_id.is_some() && parsed.group_id.is_some()),
            "Provide at most one of botId or groupId",
        )?;
        let name = Self::section_name_ok(&parsed.name)?;
        let mut inner = self.lock();
        let space = actor.space_id.as_str();
        if let Some(bot_id) = &parsed.bot_id
            && Self::visible_bot(&inner, actor, bot_id).is_none()
        {
            return Err(isolation_not_found());
        }
        if let Some(group_id) = &parsed.group_id {
            let ok = inner
                .groups
                .get(group_id)
                .is_some_and(|g| g.space_id == space && !g.archived);
            if !ok {
                return Err(isolation_not_found());
            }
        }
        let has_target = parsed.bot_id.is_some() || parsed.group_id.is_some();
        let existing_idx = inner
            .sections
            .iter()
            .position(|s| s.space_id == space && s.section.name == name);
        if existing_idx.is_some() && !has_target {
            return Err(conflict("A section with this name already exists."));
        }
        let section = match existing_idx {
            Some(idx) => inner.sections[idx].section.clone(),
            None => {
                let position = inner
                    .sections
                    .iter()
                    .filter(|s| s.space_id == space)
                    .map(|s| s.section.position)
                    .max()
                    .map(|m| m + 1)
                    .unwrap_or(0);
                inner.next_section += 1;
                let ts = now_iso();
                let section = BotSection {
                    id: format!("section_fixture_{}", inner.next_section),
                    name: name.clone(),
                    position,
                    created_at: ts.clone(),
                    updated_at: ts,
                };
                inner.sections.push(SectionRecord {
                    space_id: space.to_string(),
                    section: section.clone(),
                });
                section
            }
        };
        if let Some(bot_id) = &parsed.bot_id
            && let Some(rec) = inner.bots.get_mut(bot_id)
        {
            rec.bot.section_id = Some(section.id.clone());
        }
        if let Some(group_id) = &parsed.group_id
            && let Some(rec) = inner.groups.get_mut(group_id)
        {
            rec.section_id = Some(section.id.clone());
        }
        Ok(json!(section))
    }

    fn bot_section_update(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateBotSectionInput = parse(input, "botSections.update")?;
        let name = Self::section_name_ok(&parsed.name)?;
        let mut inner = self.lock();
        let space = actor.space_id.as_str();
        let Some(idx) = inner
            .sections
            .iter()
            .position(|s| s.space_id == space && s.section.id == parsed.section_id)
        else {
            return Err(isolation_not_found());
        };
        if inner.sections[idx].section.name == name {
            return Ok(json!(inner.sections[idx].section.clone()));
        }
        let taken = inner.sections.iter().any(|s| {
            s.space_id == space && s.section.name == name && s.section.id != parsed.section_id
        });
        if taken {
            return Err(conflict("A section with this name already exists."));
        }
        inner.sections[idx].section.name = name;
        inner.sections[idx].section.updated_at = now_iso();
        Ok(json!(inner.sections[idx].section.clone()))
    }

    fn bot_section_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: RemoveBotSectionInput = parse(input, "botSections.remove")?;
        let mut inner = self.lock();
        let space = actor.space_id.as_str().to_string();
        let Some(idx) = inner
            .sections
            .iter()
            .position(|s| s.space_id == space && s.section.id == parsed.section_id)
        else {
            return Err(isolation_not_found());
        };
        let released_bots = inner
            .bots
            .values()
            .filter(|b| {
                b.bot.space_id == space
                    && b.bot.section_id.as_deref() == Some(parsed.section_id.as_str())
            })
            .count() as i64;
        let released_groups = inner
            .groups
            .values()
            .filter(|g| {
                g.space_id == space && g.section_id.as_deref() == Some(parsed.section_id.as_str())
            })
            .count() as i64;
        for b in inner.bots.values_mut() {
            if b.bot.section_id.as_deref() == Some(parsed.section_id.as_str()) {
                b.bot.section_id = None;
            }
        }
        for g in inner.groups.values_mut() {
            if g.section_id.as_deref() == Some(parsed.section_id.as_str()) {
                g.section_id = None;
            }
        }
        inner.sections.remove(idx);
        Ok(json!(RemoveBotSectionOutput {
            id: parsed.section_id.clone(),
            released_bots,
            released_groups,
        }))
    }

    fn link_favicon(&self, input: &Value) -> Result<Value, RpcError> {
        let origin = input.get("origin").and_then(Value::as_str).ok_or_else(|| {
            RpcError::bad_request("links.favicon input is invalid: missing origin")
        })?;
        require(char_len(origin) <= FAVICON_ORIGIN_MAX, "origin is too long")?;
        let host = parse_origin(origin);
        let icon = match host.as_deref() {
            Some("example.com") => Some(
                "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHdpZHRoPSIxNiIgaGVpZ2h0PSIxNiI+PHJlY3Qgd2lkdGg9IjE2IiBoZWlnaHQ9IjE2Ii8+PC9zdmc+"
                    .to_string(),
            ),
            _ => None,
        };
        Ok(json!({ "icon": icon }))
    }

    fn search_query(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let q = search_input(input)?;
        let needle = q.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(json!(SearchQueryOutput { hits: Vec::new() }));
        }
        let thread_search = self.thread_search.clone();
        let inner = self.lock();
        let space = actor.space_id.as_str();
        let mut hits: Vec<SearchHit> = Vec::new();
        let mut conversation_hits = 0usize;
        let mut bots: Vec<&BotRecord> = inner
            .bots
            .values()
            .filter(|b| b.bot.space_id == space && !b.archived)
            .collect();
        bots.sort_by(|a, b| a.bot.name.cmp(&b.bot.name).then(a.bot.id.cmp(&b.bot.id)));
        for b in &bots {
            if conversation_hits >= 5 {
                break;
            }
            if b.bot.name.to_lowercase().contains(&needle) {
                conversation_hits += 1;
                hits.push(SearchHit {
                    kind: SearchHitKind::Conversation,
                    bot_id: Some(b.bot.id.clone()),
                    bot_name: Some(b.bot.name.clone()),
                    group_id: None,
                    group_name: None,
                    title: b.bot.name.clone(),
                    snippet: b.bot.preview.clone(),
                    message_id: None,
                    seq: None,
                    artifact_id: None,
                    routine_id: None,
                    url: None,
                });
            }
        }
        if let Some(provider) = &thread_search {
            hits.extend(provider(actor, q));
        }
        let (title, routine_id) = ("Nightly report", "routine_fixture_1");
        {
            let chief_in_space = bots.iter().any(|b| b.bot.id == "bot_fixture_chief");
            if chief_in_space && title.to_lowercase().contains(&needle) {
                hits.push(SearchHit {
                    kind: SearchHitKind::Routine,
                    bot_id: Some("bot_fixture_chief".into()),
                    bot_name: Some("Chief".into()),
                    group_id: None,
                    group_name: None,
                    title: title.into(),
                    snippet: title.into(),
                    message_id: None,
                    seq: None,
                    artifact_id: None,
                    routine_id: Some(routine_id.into()),
                    url: None,
                });
            }
        }
        hits.truncate(25);
        Ok(json!(SearchQueryOutput { hits }))
    }

    fn space_policy_view(&self, inner: &Inner, actor: &Actor) -> SpacePolicyView {
        let policy = self
            .space_policy_store
            .space_policy(actor.space_id.as_str());
        let can_edit = Self::is_owner(inner, actor);
        let tools = if can_edit {
            let mut entries: Vec<SpaceToolEntry> = vec![
                SpaceToolEntry {
                    key: "app:slack".into(),
                    kind: SpaceToolKind::App,
                    name: "Slack".into(),
                },
                SpaceToolEntry {
                    key: "app:github".into(),
                    kind: SpaceToolKind::App,
                    name: "GitHub".into(),
                },
            ];
            if let Some(allowed) = &policy.allowed_tools {
                for key in allowed {
                    if entries.iter().any(|e| &e.key == key) {
                        continue;
                    }
                    let (kind, name) = match key.split_once(':') {
                        Some(("mcp", id)) => (SpaceToolKind::Mcp, id.to_string()),
                        Some(("capability", id)) => (SpaceToolKind::Capability, id.to_string()),
                        Some((_, id)) => (SpaceToolKind::App, id.to_string()),
                        None => continue,
                    };
                    entries.push(SpaceToolEntry {
                        key: key.clone(),
                        kind,
                        name,
                    });
                }
            }
            Some(entries)
        } else {
            None
        };
        SpacePolicyView {
            policy,
            can_edit,
            tools,
        }
    }

    fn space_policy_get(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(json!(self.space_policy_view(&inner, actor)))
    }

    fn space_policy_save(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: SpacePolicy = parse(input, "spacePolicy.save")?;
        if let Some(model) = &parsed.model {
            let provider = model.provider.trim();
            require(
                !provider.is_empty()
                    && char_len(provider) <= 100
                    && !model.model_id.is_empty()
                    && char_len(&model.model_id) <= 300,
                "spacePolicy.save input is invalid: model",
            )?;
        }
        let mut allowed_tools: Option<Vec<String>> = None;
        if let Some(keys) = &parsed.allowed_tools {
            require(
                keys.len() <= 5000,
                "spacePolicy.save input is invalid: allowedTools",
            )?;
            let mut canonical = Vec::with_capacity(keys.len());
            for key in keys {
                require(
                    char_len(key) <= 240,
                    "spacePolicy.save input is invalid: tool key",
                )?;
                let Some((kind, id)) = key.split_once(':') else {
                    return Err(RpcError::bad_request(
                        "spacePolicy.save input is invalid: tool key",
                    ));
                };
                require(
                    matches!(kind, "app" | "mcp" | "capability")
                        && !id.is_empty()
                        && !id.chars().any(char::is_whitespace),
                    "spacePolicy.save input is invalid: tool key",
                )?;
                if kind == "app" {
                    canonical.push(format!("app:{}", id.trim().to_lowercase()));
                } else {
                    canonical.push(format!("{kind}:{}", id.trim()));
                }
            }
            allowed_tools = Some(canonical);
        }
        let inner = self.lock();
        if !Self::is_owner(&inner, actor) {
            return Err(forbidden());
        }
        let mut policy = parsed;
        if let Some(model) = &mut policy.model {
            model.provider = model.provider.trim().to_string();
        }
        policy.allowed_tools = allowed_tools;
        self.space_policy_store
            .set_space_policy(actor.space_id.as_str(), policy);
        Ok(json!(self.space_policy_view(&inner, actor)))
    }

    fn overrides_list(inner: &Inner, actor: &Actor) -> Vec<SpaceSetting> {
        const ORDER: [SpaceSetting; 4] = [
            SpaceSetting::Models,
            SpaceSetting::Voice,
            SpaceSetting::Confirmations,
            SpaceSetting::Credentials,
        ];
        let stored = inner
            .overrides
            .get(&(
                actor.user_id.as_str().to_string(),
                actor.space_id.as_str().to_string(),
            ))
            .cloned()
            .unwrap_or_default();
        ORDER.into_iter().filter(|s| stored.contains(s)).collect()
    }

    fn space_settings_overrides(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(json!(Self::overrides_list(&inner, actor)))
    }

    fn space_settings_set_override(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct SetOverrideInput {
            setting: SpaceSetting,
            enabled: bool,
        }
        let parsed: SetOverrideInput = parse(input, "spaceSettings.setOverride")?;
        let mut inner = self.lock();
        let key = (
            actor.user_id.as_str().to_string(),
            actor.space_id.as_str().to_string(),
        );
        let entry = inner.overrides.entry(key).or_default();
        if parsed.enabled {
            if !entry.contains(&parsed.setting) {
                entry.push(parsed.setting);
            }
        } else {
            entry.retain(|s| *s != parsed.setting);
        }
        Ok(json!(Self::overrides_list(&inner, actor)))
    }

    fn trusted_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let inner = self.lock();
        let rows: Vec<String> = inner
            .trusted
            .get(actor.user_id.as_str())
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        Ok(json!(rows))
    }

    fn trusted_trust(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let url = input
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && char_len(s) <= 8192)
            .ok_or_else(|| RpcError::bad_request("trustedLinkSites.trust input is invalid: url"))?;
        let Some(site) = url_site(url) else {
            return Err(RpcError::bad_request("Not a web link."));
        };
        let mut inner = self.lock();
        inner
            .trusted
            .entry(actor.user_id.as_str().to_string())
            .or_default()
            .insert(site.clone());
        Ok(json!({ "site": site }))
    }

    fn trusted_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let site = input.get("site").and_then(Value::as_str).ok_or_else(|| {
            RpcError::bad_request("trustedLinkSites.remove input is invalid: missing site")
        })?;
        require(
            char_len(site) <= 253 && !site.contains('\0'),
            "trustedLinkSites.remove input is invalid: site",
        )?;
        let mut inner = self.lock();
        if let Some(set) = inner.trusted.get_mut(actor.user_id.as_str()) {
            set.remove(site);
        }
        Ok(json!({ "ok": true }))
    }

    // ---- Postgres paths (T6): scratchpad.* and trustedLinkSites.* ----

    async fn pg_begin(
        &self,
        reason: &'static str,
    ) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, RpcError> {
        let pool = self.pg_pool.as_ref().expect("pg_pool wired");
        rakazo_db::system_tx::begin(
            pool,
            reason,
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(pg_storage_error)
    }

    /// Dispatch one scratchpad or trusted-link-site procedure over
    /// Postgres. Called from the envelope only when a pool is wired.
    pub async fn dispatch_pg(
        &self,
        actor: &Actor,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        match (domain, procedure) {
            ("scratchpad", "list") => self.pg_scratchpad_list(actor, input).await,
            ("scratchpad", "create") => self.pg_scratchpad_create(actor, input).await,
            ("scratchpad", "update") => self.pg_scratchpad_update(actor, input).await,
            ("scratchpad", "remove") => self.pg_scratchpad_remove(actor, input).await,
            ("trustedLinkSites", "list") => self.pg_trusted_list(actor).await,
            ("trustedLinkSites", "trust") => self.pg_trusted_trust(actor, input).await,
            ("trustedLinkSites", "remove") => self.pg_trusted_remove(actor, input).await,
            ("externalConversations", "botChoices") => {
                crate::external_conversations_pg::bot_choices(
                    self.pg_pool.as_ref().expect("pg_pool wired"),
                    actor,
                    input,
                )
                .await
            }
            ("externalConversations", "updatePolicy") => {
                crate::external_conversations_pg::update_policy(
                    self.pg_pool.as_ref().expect("pg_pool wired"),
                    actor,
                    input,
                )
                .await
            }
            ("externalConversations", "asks") => {
                crate::external_conversations_pg::asks(
                    self.pg_pool.as_ref().expect("pg_pool wired"),
                    self.pg_ring.as_deref(),
                    actor,
                    input,
                )
                .await
            }
            ("externalConversations", "answer") => {
                crate::external_conversations_pg::answer(
                    self.pg_pool.as_ref().expect("pg_pool wired"),
                    self.pg_ring.clone(),
                    actor,
                    input,
                )
                .await
            }
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }

    async fn pg_scratchpad_list(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadListInput = parse(input, "scratchpad.list")?;
        let mut tx = self.pg_begin("list scratchpad items").await?;
        let Some(bot) = pg_visible_bot(&mut tx, actor, &parsed.bot_id).await? else {
            return Err(isolation_not_found());
        };
        let member: Option<String> = bot.private.then(|| actor.user_id.as_str().to_owned());
        let status: Option<String> = parsed.status.map(|s| scratch_status_text(s).to_owned());
        let include_done = status.is_some() || parsed.include_done.unwrap_or(false);
        let rows: Vec<(String, String, String, String, String, chrono::NaiveDateTime, chrono::NaiveDateTime)> =
            sqlx::query_as(
                r#"SELECT id, "botId", title, status, notes, "createdAt", "updatedAt"
                   FROM "scratchpad_items"
                   WHERE "spaceId" = $1 AND "botId" = $2
                     AND "memberUserId" IS NOT DISTINCT FROM $3
                     AND ($4::text IS NULL OR status = $4)
                     AND ($5 OR status IN ('open', 'parked'))
                   ORDER BY "updatedAt" DESC, "createdAt" DESC"#,
            )
            .bind(actor.space_id.as_str())
            .bind(&parsed.bot_id)
            .bind(member.as_deref())
            .bind(status.as_deref())
            .bind(include_done)
            .fetch_all(&mut *tx)
            .await
            .map_err(pg_storage_error)?;
        tx.rollback().await.ok();
        Ok(json!(rows.into_iter().map(pg_map_scratchpad).collect::<Vec<_>>()))
    }

    async fn pg_scratchpad_create(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateScratchpadItemInput = parse(input, "scratchpad.create")?;
        let title = parsed.title.trim();
        require(
            !title.is_empty() && char_len(title) <= 200,
            "scratchpad.create input is invalid: title",
        )?;
        require(
            char_len(&parsed.notes) <= 4000,
            "scratchpad.create input is invalid: notes",
        )?;
        let mut tx = self.pg_begin("create a scratchpad item").await?;
        let Some(before) = pg_visible_bot(&mut tx, actor, &parsed.bot_id).await? else {
            return Err(isolation_not_found());
        };
        // TS lockBotForSettings: hold the bot row, then refuse a draft
        // made under a conversation mode the bot no longer has.
        let locked = pg_lock_bot(&mut tx, actor, &parsed.bot_id).await?;
        let drafted = parsed
            .conversation_mode
            .map(|m| match m {
                ConversationMode::Private => "private".to_owned(),
                ConversationMode::Shared => "shared".to_owned(),
            })
            .unwrap_or_else(|| before.mode.clone());
        if drafted != locked.mode {
            return Err(conflict("This chat moved. Reload and try again."));
        }
        let member: Option<String> = locked.private.then(|| actor.user_id.as_str().to_owned());
        let row: (String, String, String, String, String, chrono::NaiveDateTime, chrono::NaiveDateTime) =
            sqlx::query_as(
                r#"INSERT INTO "scratchpad_items"
                     (id, "spaceId", "botId", "userId", "memberUserId", title, status, notes, "updatedAt")
                   VALUES (gen_random_uuid()::text, $1, $2, $3, $4, $5, $6, $7, now())
                   RETURNING id, "botId", title, status, notes, "createdAt", "updatedAt""#,
            )
            .bind(actor.space_id.as_str())
            .bind(&parsed.bot_id)
            .bind(actor.user_id.as_str())
            .bind(member.as_deref())
            .bind(title)
            .bind(scratch_status_text(parsed.status))
            .bind(parsed.notes.trim())
            .fetch_one(&mut *tx)
            .await
            .map_err(pg_storage_error)?;
        tx.commit().await.map_err(pg_storage_error)?;
        Ok(pg_map_scratchpad(row))
    }

    async fn pg_scratchpad_update(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadUpdateInput = parse(input, "scratchpad.update")?;
        if let Some(title) = &parsed.title {
            let t = title.trim();
            require(
                !t.is_empty() && char_len(t) <= 200,
                "scratchpad.update input is invalid: title",
            )?;
        }
        if let Some(notes) = &parsed.notes {
            require(
                char_len(notes) <= 4000,
                "scratchpad.update input is invalid: notes",
            )?;
        }
        let mut tx = self.pg_begin("update a scratchpad item").await?;
        let row = pg_editable_scratchpad(&mut tx, actor, &parsed.item_id).await?;
        let updated: (String, String, String, String, String, chrono::NaiveDateTime, chrono::NaiveDateTime) =
            sqlx::query_as(
                r#"UPDATE "scratchpad_items"
                   SET title = COALESCE($2, title), status = COALESCE($3, status),
                       notes = COALESCE($4, notes), "updatedAt" = now()
                   WHERE id = $1
                   RETURNING id, "botId", title, status, notes, "createdAt", "updatedAt""#,
            )
            .bind(&row.id)
            .bind(parsed.title.as_deref().map(str::trim))
            .bind(parsed.status.map(scratch_status_text))
            .bind(parsed.notes.as_deref().map(str::trim))
            .fetch_one(&mut *tx)
            .await
            .map_err(pg_storage_error)?;
        tx.commit().await.map_err(pg_storage_error)?;
        Ok(pg_map_scratchpad(updated))
    }

    async fn pg_scratchpad_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let parsed: ScratchpadRemoveInput = parse(input, "scratchpad.remove")?;
        let mut tx = self.pg_begin("remove a scratchpad item").await?;
        let row = pg_editable_scratchpad(&mut tx, actor, &parsed.item_id).await?;
        sqlx::query(r#"DELETE FROM "scratchpad_items" WHERE id = $1"#)
            .bind(&row.id)
            .execute(&mut *tx)
            .await
            .map_err(pg_storage_error)?;
        tx.commit().await.map_err(pg_storage_error)?;
        Ok(json!({ "ok": true }))
    }

    async fn pg_trusted_list(&self, actor: &Actor) -> Result<Value, RpcError> {
        let mut tx = self.pg_begin("list trusted link sites").await?;
        let rows: Vec<String> = sqlx::query_scalar(
            r#"SELECT site FROM "trusted_link_sites" WHERE "userId" = $1 ORDER BY site ASC"#,
        )
        .bind(actor.user_id.as_str())
        .fetch_all(&mut *tx)
        .await
        .map_err(pg_storage_error)?;
        tx.rollback().await.ok();
        Ok(json!(rows))
    }

    async fn pg_trusted_trust(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let url = input
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && char_len(s) <= 8192)
            .ok_or_else(|| RpcError::bad_request("trustedLinkSites.trust input is invalid: url"))?;
        let Some(site) = url_site(url) else {
            return Err(RpcError::bad_request("Not a web link."));
        };
        let mut tx = self.pg_begin("trust a link site").await?;
        sqlx::query(
            r#"INSERT INTO "trusted_link_sites" (id, "userId", site)
               VALUES (gen_random_uuid()::text, $1, $2)
               ON CONFLICT ("userId", site) DO NOTHING"#,
        )
        .bind(actor.user_id.as_str())
        .bind(&site)
        .execute(&mut *tx)
        .await
        .map_err(pg_storage_error)?;
        tx.commit().await.map_err(pg_storage_error)?;
        Ok(json!({ "site": site }))
    }

    async fn pg_trusted_remove(&self, actor: &Actor, input: &Value) -> Result<Value, RpcError> {
        let site = input.get("site").and_then(Value::as_str).ok_or_else(|| {
            RpcError::bad_request("trustedLinkSites.remove input is invalid: missing site")
        })?;
        require(
            char_len(site) <= 253 && !site.contains('\0'),
            "trustedLinkSites.remove input is invalid: site",
        )?;
        let mut tx = self.pg_begin("remove a trusted link site").await?;
        sqlx::query(r#"DELETE FROM "trusted_link_sites" WHERE "userId" = $1 AND site = $2"#)
            .bind(actor.user_id.as_str())
            .bind(site)
            .execute(&mut *tx)
            .await
            .map_err(pg_storage_error)?;
        tx.commit().await.map_err(pg_storage_error)?;
        Ok(json!({ "ok": true }))
    }
}

fn pg_storage_error(error: sqlx::Error) -> RpcError {
    let _ = error;
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Internal Server Error".into(),
        status: 500,
    }
}

fn scratch_status_text(status: ScratchpadItemStatus) -> &'static str {
    match status {
        ScratchpadItemStatus::Open => "open",
        ScratchpadItemStatus::Parked => "parked",
        ScratchpadItemStatus::Done => "done",
    }
}

fn pg_map_scratchpad(
    row: (String, String, String, String, String, chrono::NaiveDateTime, chrono::NaiveDateTime),
) -> Value {
    let (id, bot_id, title, status, notes, created_at, updated_at) = row;
    let status = match status.as_str() {
        "parked" => "parked",
        "done" => "done",
        _ => "open",
    };
    let stamp = |t: chrono::NaiveDateTime| {
        chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(t, chrono::Utc)
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string()
    };
    json!({
        "id": id,
        "botId": bot_id,
        "title": title,
        "status": status,
        "notes": notes,
        "createdAt": stamp(created_at),
        "updatedAt": stamp(updated_at),
    })
}

struct PgBotRow {
    user_id: String,
    mode: String,
    private: bool,
}

/// A bot the actor may see in their space (TS `getBot` read side).
async fn pg_visible_bot(
    tx: &mut sqlx::PgConnection,
    actor: &Actor,
    bot_id: &str,
) -> Result<Option<PgBotRow>, RpcError> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT "userId", "conversationMode" FROM "bots"
           WHERE id = $1 AND "spaceId" = $2 AND "archivedAt" IS NULL"#,
    )
    .bind(bot_id)
    .bind(actor.space_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_storage_error)?;
    Ok(row.map(|(user_id, mode)| {
        let mode = mode.unwrap_or_default();
        let private = mode == "private";
        PgBotRow { user_id, mode: if private { "private".into() } else { "shared".into() }, private }
    }))
}

/// TS `lockBotForSettings`: the bot row held FOR UPDATE.
async fn pg_lock_bot(
    tx: &mut sqlx::PgConnection,
    actor: &Actor,
    bot_id: &str,
) -> Result<PgBotRow, RpcError> {
    let row: Option<(String, Option<String>)> = sqlx::query_as(
        r#"SELECT "userId", "conversationMode" FROM "bots"
           WHERE id = $1 AND "spaceId" = $2 FOR UPDATE"#,
    )
    .bind(bot_id)
    .bind(actor.space_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_storage_error)?;
    let Some((user_id, mode)) = row else {
        return Err(isolation_not_found());
    };
    let private = mode.as_deref() == Some("private");
    Ok(PgBotRow {
        user_id,
        mode: if private { "private".into() } else { "shared".into() },
        private,
    })
}

/// TS `assertCanChangeLockedBot` for a shared scratchpad item: a
/// private bot's shared rows change only by its creator or a Space
/// owner.
async fn pg_assert_can_change_shared(
    tx: &mut sqlx::PgConnection,
    actor: &Actor,
    bot_id: &str,
) -> Result<(), RpcError> {
    let bot = pg_lock_bot(tx, actor, bot_id).await?;
    if bot.private && bot.user_id != actor.user_id.as_str() {
        let owner: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (SELECT 1 FROM "space_members"
                             WHERE "spaceId" = $1 AND "userId" = $2 AND role = 'owner')"#,
        )
        .bind(actor.space_id.as_str())
        .bind(actor.user_id.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(pg_storage_error)?;
        if !owner {
            return Err(RpcError {
                code: "FORBIDDEN",
                message: "Only this bot's creator or a Space owner can change this bot's settings."
                    .into(),
                status: 403,
            });
        }
    }
    Ok(())
}

struct PgScratchRow {
    id: String,
    #[allow(dead_code)]
    bot_id: String,
    #[allow(dead_code)]
    member_user_id: Option<String>,
}

/// TS `editableScratchpadItem`: the actor's space, shared or own
/// member rows, with the locked-bot assert on shared rows.
async fn pg_editable_scratchpad(
    tx: &mut sqlx::PgConnection,
    actor: &Actor,
    item_id: &str,
) -> Result<PgScratchRow, RpcError> {
    let row: Option<(String, String, Option<String>)> = sqlx::query_as(
        r#"SELECT id, "botId", "memberUserId" FROM "scratchpad_items"
           WHERE id = $1 AND "spaceId" = $2
             AND ("memberUserId" IS NULL OR "memberUserId" = $3)
           FOR UPDATE"#,
    )
    .bind(item_id)
    .bind(actor.space_id.as_str())
    .bind(actor.user_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(pg_storage_error)?;
    let Some((id, bot_id, member_user_id)) = row else {
        return Err(isolation_not_found());
    };
    if member_user_id.is_none() {
        pg_assert_can_change_shared(tx, actor, &bot_id).await?;
    }
    Ok(PgScratchRow { id, bot_id, member_user_id })
}

/// Router with a freshly seeded store (unguarded legacy mount).
pub fn router() -> Router {
    router_with_store(Arc::new(Misc2Store::new_seeded()))
}

/// Router over a caller-supplied store.
pub fn router_with_store(store: Arc<Misc2Store>) -> Router {
    build_router(store, None)
}

/// Router with the `signedIn` guard over every procedure.
pub fn router_with_guard(store: Arc<Misc2Store>, guard: SignedInGuard) -> Router {
    build_router(store, Some(guard))
}

fn build_router(store: Arc<Misc2Store>, guard: Option<SignedInGuard>) -> Router {
    const NESTED: [(&str, &str, &str); 36] = [
        ("/rpc/capabilities/list", "capabilities", "list"),
        (
            "/rpc/capabilities/sourcePresets",
            "capabilities",
            "sourcePresets",
        ),
        (
            "/rpc/capabilities/deviceFlow/begin",
            "capabilities",
            "deviceFlow/begin",
        ),
        (
            "/rpc/capabilities/deviceFlow/poll",
            "capabilities",
            "deviceFlow/poll",
        ),
        (
            "/rpc/capabilities/catalogSearch",
            "capabilities",
            "catalogSearch",
        ),
        ("/rpc/capabilities/install", "capabilities", "install"),
        (
            "/rpc/capabilities/pluginParts",
            "capabilities",
            "pluginParts",
        ),
        ("/rpc/capabilities/remove", "capabilities", "remove"),
        ("/rpc/marketplace/submissions", "marketplace", "submissions"),
        (
            "/rpc/marketplace/submissionCounts",
            "marketplace",
            "submissionCounts",
        ),
        ("/rpc/marketplace/review", "marketplace", "review"),
        ("/rpc/devices/phone", "devices", "phone"),
        ("/rpc/devices/claim", "devices", "claim"),
        ("/rpc/devices/result", "devices", "result"),
        (
            "/rpc/externalConversations/updatePolicy",
            "externalConversations",
            "updatePolicy",
        ),
        (
            "/rpc/externalConversations/botChoices",
            "externalConversations",
            "botChoices",
        ),
        (
            "/rpc/externalConversations/answer",
            "externalConversations",
            "answer",
        ),
        (
            "/rpc/externalConversations/asks",
            "externalConversations",
            "asks",
        ),
        ("/rpc/scratchpad/list", "scratchpad", "list"),
        ("/rpc/scratchpad/create", "scratchpad", "create"),
        ("/rpc/scratchpad/update", "scratchpad", "update"),
        ("/rpc/scratchpad/remove", "scratchpad", "remove"),
        ("/rpc/botAvatars/generation", "botAvatars", "generation"),
        (
            "/rpc/botAvatars/createDesigner",
            "botAvatars",
            "createDesigner",
        ),
        ("/rpc/botSections/create", "botSections", "create"),
        ("/rpc/botSections/update", "botSections", "update"),
        ("/rpc/botSections/remove", "botSections", "remove"),
        ("/rpc/links/favicon", "links", "favicon"),
        ("/rpc/search/query", "search", "query"),
        ("/rpc/spacePolicy/get", "spacePolicy", "get"),
        ("/rpc/spacePolicy/save", "spacePolicy", "save"),
        ("/rpc/spaceSettings/overrides", "spaceSettings", "overrides"),
        (
            "/rpc/spaceSettings/setOverride",
            "spaceSettings",
            "setOverride",
        ),
        ("/rpc/trustedLinkSites/list", "trustedLinkSites", "list"),
        ("/rpc/trustedLinkSites/trust", "trustedLinkSites", "trust"),
        ("/rpc/trustedLinkSites/remove", "trustedLinkSites", "remove"),
    ];
    // `asks` is served by the registry-fill router in
    // memory mode and by the PG dispatch here (MSG-26):
    // mount it only behind a wired pool, where the fill
    // router excludes it.
    let include_asks = store.pg_pool.is_some();
    let state = MiscState { store };
    let mut authed = Router::new();
    for (path, domain, procedure) in NESTED {
        if procedure == "asks" && domain == "externalConversations" && !include_asks {
            continue;
        }
        authed = authed.route(path, procedure_route(procedure, domain));
    }
    let authed = authed.with_state(state);
    match guard {
        Some(guard) => authed.layer(middleware::from_fn_with_state(guard, signed_in_guard)),
        None => authed,
    }
}

#[derive(Clone)]
struct MiscState {
    store: Arc<Misc2Store>,
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` route in rpc.rs (matchit priority).
fn procedure_route(procedure: &'static str, domain: &'static str) -> MethodRouter<MiscState> {
    post(
        move |State(state): State<MiscState>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            let actor = actor
                .map(|Extension(ctx)| ctx.actor)
                .unwrap_or_else(fixture_actor);
            handle_envelope(&state.store, &actor, domain, procedure, body).await
        },
    )
}

fn search_input(input: &Value) -> Result<&str, RpcError> {
    let q = input
        .get("q")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::bad_request("search.query input is invalid: missing q"))?;
    require(char_len(q) <= SEARCH_QUERY_MAX_LENGTH, "q is too long")?;
    Ok(q)
}

async fn pg_search_query(
    store: &crate::store_pg::PgStore,
    actor: &Actor,
    input: &Value,
) -> Result<Value, RpcError> {
    let query = search_input(input)?;
    let mut hits = store
        .search_thread_messages(actor, query)
        .await
        .map_err(|_| RpcError {
            code: "INTERNAL_SERVER_ERROR",
            message: "Internal Server Error".into(),
            status: 500,
        })?;
    hits.truncate(25);
    Ok(json!(SearchQueryOutput { hits }))
}

async fn handle_envelope(
    store: &Arc<Misc2Store>,
    actor: &Actor,
    domain: &str,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(err) => {
                return error_response(RpcError::bad_request(format!(
                    "Request body is not valid JSON: {err}"
                )));
            }
        }
    };
    let result = match (domain, procedure, store.pg_thread_search.as_deref()) {
        ("search", "query", Some(pg)) => pg_search_query(pg, actor, &input).await,
        _ if store.pg_pool.is_some()
            && matches!(domain, "scratchpad" | "trustedLinkSites" | "externalConversations") =>
        {
            // Postgres twins for the example area (T6).
            store.dispatch_pg(actor, domain, procedure, &input).await
        }
        _ => store.dispatch(actor, domain, procedure, &input),
    };
    match result {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn actor(user: &str, space: &str) -> Actor {
        Actor {
            user_id: id_of(user),
            space_id: id_of(space),
            email: format!("{user}@example.com"),
            is_deployment_owner: false,
        }
    }

    fn fixture() -> Actor {
        actor(FIXTURE_USER, FIXTURE_SPACE)
    }

    fn call(store: &Misc2Store, who: &Actor, domain: &str, proc: &str, input: Value) -> Value {
        store
            .dispatch(who, domain, proc, &input)
            .expect("procedure succeeds")
    }

    fn call_err(
        store: &Misc2Store,
        who: &Actor,
        domain: &str,
        proc: &str,
        input: Value,
    ) -> RpcError {
        store
            .dispatch(who, domain, proc, &input)
            .expect_err("procedure fails")
    }

    #[test]
    fn capabilities_list_presets_install_remove() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let list = call(&store, &me, "capabilities", "list", Value::Null);
        assert_eq!(list.as_array().unwrap().len(), 1);
        let presets = call(&store, &me, "capabilities", "sourcePresets", Value::Null);
        assert_eq!(presets.as_array().unwrap().len(), 2);
        let installed = call(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "skill", "name": "Demo skill", "source": "skill:demo"}),
        );
        assert_eq!(installed["kind"], "skill");
        assert_eq!(installed["secretConfigured"], false);
        let id = installed["id"].as_str().unwrap().to_string();
        let removed = call(&store, &me, "capabilities", "remove", json!({"id": id}));
        assert_eq!(removed["ok"], true);
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "remove",
            json!({"id": "install_missing"}),
        );
        assert_eq!(err.status, 404);
    }

    #[test]
    fn capabilities_install_validation() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        // organization on a non-plugin
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "skill", "name": "X", "source": "skill:x", "organization": true}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // credential on a skill
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "skill", "name": "X", "source": "skill:x", "credential": "supersecret1"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        // credential leaked into source
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "mcp", "name": "X", "source": "https://h.example/supersecret1", "credential": "supersecret1"}),
        );
        assert_eq!(
            err.message,
            "Put credentials only in the encrypted credential field"
        );
        // plugin without digest
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "plugin", "name": "X", "source": "https://github.com/o/r"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn capabilities_plugin_parts_and_catalog() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let digest = format!("sha256:{}", "a".repeat(64));
        let installed = call(
            &store,
            &me,
            "capabilities",
            "install",
            json!({"kind": "plugin", "name": "Plug", "source": "https://github.com/o/r", "pluginDigest": digest}),
        );
        let id = installed["id"].clone();
        let updated = call(
            &store,
            &me,
            "capabilities",
            "pluginParts",
            json!({"id": id, "parts": ["skills"]}),
        );
        assert_eq!(
            updated["install"]["config"]["pluginParts"],
            json!(["skills"])
        );
        let emptied = call(
            &store,
            &me,
            "capabilities",
            "pluginParts",
            json!({"id": id, "parts": []}),
        );
        assert_eq!(emptied["install"], Value::Null);
        let off = call(
            &store,
            &me,
            "capabilities",
            "catalogSearch",
            json!({"query": "", "usePublicCatalog": false}),
        );
        assert_eq!(off["enabled"], false);
        let on = call(
            &store,
            &me,
            "capabilities",
            "catalogSearch",
            json!({"query": "slack", "usePublicCatalog": true}),
        );
        assert_eq!(on["results"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn device_flow_begin_poll_connected_and_slow_down() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "deviceFlow/begin",
            json!({"presetId": "plain-api"}),
        );
        assert_eq!(err.status, 404);
        let begun = call(
            &store,
            &me,
            "capabilities",
            "deviceFlow/begin",
            json!({"presetId": "github"}),
        );
        assert_eq!(begun["expiresIn"], 600);
        assert_eq!(begun["interval"], 5);
        let token = begun["sessionToken"].as_str().unwrap().to_string();
        let first = call(
            &store,
            &me,
            "capabilities",
            "deviceFlow/poll",
            json!({"sessionToken": token}),
        );
        assert_eq!(first["status"], "pending");
        let second = call(
            &store,
            &me,
            "capabilities",
            "deviceFlow/poll",
            json!({"sessionToken": token}),
        );
        assert_eq!(second["status"], "slow_down");
        store.seed_device_flow_authorized(&token);
        let done = call(
            &store,
            &me,
            "capabilities",
            "deviceFlow/poll",
            json!({"sessionToken": token}),
        );
        assert_eq!(done["status"], "connected");
        assert_eq!(done["install"]["kind"], "mcp");
        let err = call_err(
            &store,
            &me,
            "capabilities",
            "deviceFlow/poll",
            json!({"sessionToken": "df_nope"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[test]
    fn marketplace_admin_gates_and_review() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let outsider = actor("user_outsider", FIXTURE_SPACE);
        let rows = call(
            &store,
            &me,
            "marketplace",
            "submissions",
            json!({"status": "pending"}),
        );
        assert_eq!(rows.as_array().unwrap().len(), 1);
        let counts = call(&store, &me, "marketplace", "submissionCounts", Value::Null);
        assert_eq!(counts["pending"], 1);
        assert_eq!(counts["approved"], 1);
        assert_eq!(counts["rejected"], 1);
        let err = call_err(
            &store,
            &outsider,
            "marketplace",
            "submissionCounts",
            Value::Null,
        );
        assert_eq!(err.code, "FORBIDDEN");
        let reviewed = call(
            &store,
            &me,
            "marketplace",
            "review",
            json!({"id": "submission_fixture_pending", "decision": "reject", "reason": "Needs docs"}),
        );
        assert_eq!(reviewed["status"], "rejected");
        assert_eq!(reviewed["reason"], "Needs docs");
        let err = call_err(
            &store,
            &me,
            "marketplace",
            "review",
            json!({"id": "submission_fixture_pending", "decision": "approve"}),
        );
        assert_eq!(err.code, "CONFLICT");
        let err = call_err(
            &store,
            &me,
            "marketplace",
            "review",
            json!({"id": "submission_missing", "decision": "approve"}),
        );
        assert_eq!(err.status, 404);
    }

    #[test]
    fn devices_phone_claim_result() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let other = actor("user_other", FIXTURE_SPACE);
        let phone = call(
            &store,
            &me,
            "devices",
            "phone",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN}),
        );
        assert_eq!(phone["paired"], true);
        assert_eq!(phone["grants"], json!(["app_usage.today"]));
        let unknown = call(
            &store,
            &other,
            "devices",
            "phone",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN}),
        );
        assert_eq!(unknown["paired"], false);
        let claimed = call(
            &store,
            &me,
            "devices",
            "claim",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN}),
        );
        let work = claimed["work"].as_array().unwrap();
        assert_eq!(work.len(), 1);
        assert_eq!(work[0]["invocationId"], "invocation_fixture_1");
        let again = call(
            &store,
            &me,
            "devices",
            "claim",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN}),
        );
        assert_eq!(again["work"].as_array().unwrap().len(), 0);
        let bad = call(
            &store,
            &me,
            "devices",
            "result",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN, "invocationId": "invocation_fixture_1", "result": {"bogus": true}}),
        );
        assert_eq!(bad["accepted"], false);
        let ok = call(
            &store,
            &me,
            "devices",
            "result",
            json!({"deviceToken": FIXTURE_DEVICE_TOKEN, "invocationId": "invocation_fixture_1", "result": {"status": "ok", "from": "2026-12-11T00:00:00.000Z", "to": "2026-12-12T00:00:00.000Z", "timeZone": "UTC", "apps": []}}),
        );
        assert_eq!(ok["accepted"], true);
    }

    #[test]
    fn external_conversations_policy_choices_answer() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let outsider = actor("user_outsider", FIXTURE_SPACE);
        let choices = call(
            &store,
            &me,
            "externalConversations",
            "botChoices",
            json!({"externalConversationId": "ext_conv_fixture"}),
        );
        let names: Vec<&str> = choices
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, vec!["Chief", "Helper"]);
        let none = call(
            &store,
            &me,
            "externalConversations",
            "botChoices",
            json!({"externalConversationId": "ext_missing"}),
        );
        assert_eq!(none.as_array().unwrap().len(), 0);
        let policy = call(
            &store,
            &me,
            "externalConversations",
            "updatePolicy",
            json!({"externalConversationId": "ext_conv_fixture", "teamChatAmbientEnabled": true, "teamChatRules": "Be brief", "automatedSenderPolicies": {}, "botId": "bot_fixture_helper"}),
        );
        assert_eq!(policy["teamChatAmbientEnabled"], true);
        let conflicted = call_err(
            &store,
            &me,
            "externalConversations",
            "updatePolicy",
            json!({"externalConversationId": "ext_conv_fixture", "teamChatAmbientEnabled": false, "teamChatRules": null, "automatedSenderPolicies": {}, "previousPolicy": {"teamChatAmbientEnabled": false, "teamChatRules": null, "automatedSenderPolicies": {}}}),
        );
        assert_eq!(conflicted.code, "CONFLICT");
        let bad_bot = call_err(
            &store,
            &me,
            "externalConversations",
            "updatePolicy",
            json!({"externalConversationId": "ext_conv_fixture", "teamChatAmbientEnabled": null, "teamChatRules": null, "automatedSenderPolicies": {}, "botId": "bot_fixture_other"}),
        );
        assert_eq!(bad_bot.status, 404);
        let rollup = call_err(
            &store,
            &me,
            "externalConversations",
            "updatePolicy",
            json!({"externalConversationId": "ext_conv_fixture", "teamChatAmbientEnabled": null, "teamChatRules": null, "automatedSenderPolicies": {"noisy": {"name": "Noisy", "mode": "rollup"}}}),
        );
        assert_eq!(rollup.code, "BAD_REQUEST");
        let answered = call(
            &store,
            &me,
            "externalConversations",
            "answer",
            json!({"externalConversationId": "ext_conv_fixture", "runId": "run_1", "messageId": "msg_1", "answer": "Yes, proceed"}),
        );
        assert_eq!(answered["ok"], true);
        let empty = call_err(
            &store,
            &me,
            "externalConversations",
            "answer",
            json!({"externalConversationId": "ext_conv_fixture", "runId": "run_1", "messageId": "msg_1", "answer": ""}),
        );
        assert_eq!(empty.code, "BAD_REQUEST");
        let remember = call_err(
            &store,
            &me,
            "externalConversations",
            "answer",
            json!({"externalConversationId": "ext_conv_fixture", "runId": "run_1", "messageId": "msg_1", "answer": "x", "remember": false}),
        );
        assert_eq!(remember.code, "BAD_REQUEST");
        let not_owner = call_err(
            &store,
            &outsider,
            "externalConversations",
            "answer",
            json!({"externalConversationId": "ext_conv_fixture", "runId": "run_1", "messageId": "msg_1", "answer": "hi"}),
        );
        assert_eq!(not_owner.status, 404);
    }

    #[test]
    fn scratchpad_crud_and_filters() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let rows = call(
            &store,
            &me,
            "scratchpad",
            "list",
            json!({"botId": "bot_fixture_chief"}),
        );
        assert_eq!(rows.as_array().unwrap().len(), 1);
        let created = call(
            &store,
            &me,
            "scratchpad",
            "create",
            json!({"botId": "bot_fixture_chief", "title": "  Ship it  ", "notes": "  soon "}),
        );
        assert_eq!(created["title"], "Ship it");
        assert_eq!(created["notes"], "soon");
        assert_eq!(created["status"], "open");
        let id = created["id"].as_str().unwrap().to_string();
        let updated = call(
            &store,
            &me,
            "scratchpad",
            "update",
            json!({"itemId": id, "status": "done"}),
        );
        assert_eq!(updated["status"], "done");
        let open = call(
            &store,
            &me,
            "scratchpad",
            "list",
            json!({"botId": "bot_fixture_chief"}),
        );
        assert_eq!(open.as_array().unwrap().len(), 1);
        let all = call(
            &store,
            &me,
            "scratchpad",
            "list",
            json!({"botId": "bot_fixture_chief", "includeDone": true}),
        );
        assert_eq!(all.as_array().unwrap().len(), 2);
        let removed = call(&store, &me, "scratchpad", "remove", json!({"itemId": id}));
        assert_eq!(removed["ok"], true);
        let err = call_err(
            &store,
            &me,
            "scratchpad",
            "create",
            json!({"botId": "bot_fixture_chief", "title": "   "}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let err = call_err(
            &store,
            &me,
            "scratchpad",
            "list",
            json!({"botId": "bot_missing"}),
        );
        assert_eq!(err.status, 404);
        let moved = call_err(
            &store,
            &me,
            "scratchpad",
            "create",
            json!({"botId": "bot_fixture_chief", "title": "Mode", "conversationMode": "private"}),
        );
        assert_eq!(moved.code, "CONFLICT");
    }

    #[test]
    fn bot_avatars_generation_and_designer() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let avail = call(&store, &me, "botAvatars", "generation", Value::Null);
        assert_eq!(avail["available"], true);
        store.seed_image_generation(false);
        let avail = call(&store, &me, "botAvatars", "generation", Value::Null);
        assert_eq!(avail["available"], false);
        let bot = call(&store, &me, "botAvatars", "createDesigner", Value::Null);
        assert_eq!(bot["name"], "Avatar designer");
        assert_eq!(bot["description"], "");
        assert_eq!(bot["notifyOnFinish"], true);
    }

    #[test]
    fn bot_sections_create_update_remove() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let created = call(
            &store,
            &me,
            "botSections",
            "create",
            json!({"botId": "bot_fixture_helper", "name": "Focus"}),
        );
        assert_eq!(created["position"], 1);
        let id = created["id"].as_str().unwrap().to_string();
        // Filing under the same name reuses the section.
        let filed = call(
            &store,
            &me,
            "botSections",
            "create",
            json!({"botId": "bot_fixture_chief", "name": "Focus"}),
        );
        assert_eq!(filed["id"], created["id"]);
        // Standalone duplicate conflicts.
        let err = call_err(
            &store,
            &me,
            "botSections",
            "create",
            json!({"name": "Focus"}),
        );
        assert_eq!(err.code, "CONFLICT");
        // Both targets is a validation error.
        let err = call_err(
            &store,
            &me,
            "botSections",
            "create",
            json!({"botId": "bot_fixture_chief", "groupId": "group_fixture_1", "name": "Both"}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let updated = call(
            &store,
            &me,
            "botSections",
            "update",
            json!({"sectionId": id, "name": "Deep work"}),
        );
        assert_eq!(updated["name"], "Deep work");
        let name_err = call_err(
            &store,
            &me,
            "botSections",
            "update",
            json!({"sectionId": id, "name": "Pinned"}),
        );
        assert_eq!(name_err.code, "CONFLICT");
        let removed = call(
            &store,
            &me,
            "botSections",
            "remove",
            json!({"sectionId": id}),
        );
        assert_eq!(removed["releasedBots"], 2);
        assert_eq!(removed["releasedGroups"], 0);
        let err = call_err(
            &store,
            &me,
            "botSections",
            "remove",
            json!({"sectionId": "section_missing"}),
        );
        assert_eq!(err.status, 404);
    }

    #[test]
    fn search_wires_bts_thread_history() {
        let me = fixture();
        let bts = Arc::new(crate::store::InMemoryStore::new());
        let input: rakazo_contracts::bots::CreateBotInput =
            serde_json::from_value(json!({"name": "Chief"})).unwrap();
        let bot = bts.create_bot(&me, &input).expect("create bot");
        let message = bts
            .seed_bot_message(&me, bot.id.as_str(), "Lisbon offsite notes and agenda")
            .expect("seed reply");
        let provider: ThreadSearchProvider = {
            let bts = bts.clone();
            Arc::new(move |actor, query| bts.search_thread_messages(actor, query))
        };
        let store = Misc2Store::new_seeded().with_thread_search(provider);
        let hits = call(&store, &me, "search", "query", json!({"q": "lisbon"}));
        let arr = hits["hits"].as_array().unwrap();
        assert_eq!(arr.len(), 1, "{hits}");
        assert_eq!(arr[0]["kind"], "message");
        assert_eq!(arr[0]["messageId"], message.id.as_str());
        assert_eq!(arr[0]["botId"], bot.id.as_str());
        assert!(arr[0]["snippet"].as_str().unwrap().contains("Lisbon"));

        // Another space sees nothing.
        let mut other = me.clone();
        other.space_id = rakazo_contracts::ids::Id::new("space_other").unwrap();
        let hits = call(&store, &other, "search", "query", json!({"q": "lisbon"}));
        assert_eq!(hits["hits"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn links_search_trusted_sites() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let fav = call(
            &store,
            &me,
            "links",
            "favicon",
            json!({"origin": "https://example.com"}),
        );
        assert!(
            fav["icon"]
                .as_str()
                .unwrap()
                .starts_with("data:image/svg+xml")
        );
        let miss = call(
            &store,
            &me,
            "links",
            "favicon",
            json!({"origin": "https://unknown.example.org"}),
        );
        assert_eq!(miss["icon"], Value::Null);
        // Without a thread-search provider there are no message hits
        // (the old fixture corpus is gone; H1 served path below).
        let hits = call(&store, &me, "search", "query", json!({"q": "lisbon"}));
        assert_eq!(hits["hits"].as_array().unwrap().len(), 0);
        let by_name = call(&store, &me, "search", "query", json!({"q": "chief"}));
        assert_eq!(by_name["hits"][0]["kind"], "conversation");
        let empty = call(&store, &me, "search", "query", json!({"q": "  "}));
        assert_eq!(empty["hits"].as_array().unwrap().len(), 0);
        let long = call_err(
            &store,
            &me,
            "search",
            "query",
            json!({"q": "x".repeat(201)}),
        );
        assert_eq!(long.code, "BAD_REQUEST");
        let trusted = call(
            &store,
            &me,
            "trustedLinkSites",
            "trust",
            json!({"url": "https://docs.github.com/en/repo"}),
        );
        assert_eq!(trusted["site"], "github.com");
        let list = call(&store, &me, "trustedLinkSites", "list", Value::Null);
        assert_eq!(list, json!(["github.com"]));
        let removed = call(
            &store,
            &me,
            "trustedLinkSites",
            "remove",
            json!({"site": "github.com"}),
        );
        assert_eq!(removed["ok"], true);
        let err = call_err(
            &store,
            &me,
            "trustedLinkSites",
            "trust",
            json!({"url": "ftp://example.com/file"}),
        );
        assert_eq!(err.message, "Not a web link.");
        assert_eq!(
            url_site("https://alice.github.io/x"),
            Some("alice.github.io".into())
        );
        assert_eq!(
            url_site("https://www.bbc.co.uk/news"),
            Some("bbc.co.uk".into())
        );
        assert_eq!(
            url_site("http://127.0.0.1:8080/a"),
            Some("127.0.0.1".into())
        );
    }

    #[test]
    fn space_policy_and_settings() {
        let store = Misc2Store::new_seeded();
        let me = fixture();
        let outsider = actor("user_outsider", FIXTURE_SPACE);
        let view = call(&store, &me, "spacePolicy", "get", Value::Null);
        assert_eq!(view["canEdit"], true);
        assert_eq!(view["membersCreateBots"], true);
        assert_eq!(view["allowedTools"], Value::Null);
        assert!(view["tools"].as_array().unwrap().len() >= 2);
        let member_view = call(&store, &outsider, "spacePolicy", "get", Value::Null);
        assert_eq!(member_view["canEdit"], false);
        assert_eq!(member_view["tools"], Value::Null);
        let saved = call(
            &store,
            &me,
            "spacePolicy",
            "save",
            json!({"model": {"provider": "anthropic", "modelId": "claude-x"}, "membersCreateBots": false, "allowedTools": ["app:SLACK"]}),
        );
        assert_eq!(saved["model"]["modelId"], "claude-x");
        assert_eq!(saved["allowedTools"], json!(["app:slack"]));
        let err = call_err(
            &store,
            &outsider,
            "spacePolicy",
            "save",
            json!({"model": null, "membersCreateBots": true, "allowedTools": null}),
        );
        assert_eq!(err.code, "FORBIDDEN");
        let err = call_err(
            &store,
            &me,
            "spacePolicy",
            "save",
            json!({"model": null, "membersCreateBots": true, "allowedTools": ["bogus"]}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
        let none = call(&store, &me, "spaceSettings", "overrides", Value::Null);
        assert_eq!(none.as_array().unwrap().len(), 0);
        let one = call(
            &store,
            &me,
            "spaceSettings",
            "setOverride",
            json!({"setting": "models", "enabled": true}),
        );
        assert_eq!(one, json!(["models"]));
        let off = call(
            &store,
            &me,
            "spaceSettings",
            "setOverride",
            json!({"setting": "models", "enabled": false}),
        );
        assert_eq!(off.as_array().unwrap().len(), 0);
        let err = call_err(
            &store,
            &me,
            "spaceSettings",
            "setOverride",
            json!({"setting": "bogus", "enabled": true}),
        );
        assert_eq!(err.code, "BAD_REQUEST");
    }

    #[tokio::test]
    async fn http_envelope_and_typed_error() {
        let app = router_with_store(Arc::new(Misc2Store::new_seeded()));
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/trustedLinkSites/trust")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"json": {"url": "https://example.com/docs"}}))
                            .unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["json"]["site"], "example.com");
        let err_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/trustedLinkSites/trust")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&json!({"json": {"url": "not a url"}})).unwrap(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(err_resp.status(), axum::http::StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(err_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["code"], "BAD_REQUEST");
        assert_eq!(value["status"], 400);
    }
}
