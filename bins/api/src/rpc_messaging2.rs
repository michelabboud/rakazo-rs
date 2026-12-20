//! Wave 9 messaging procedures: installations, status, link, identities,
//! channels and agent connections.
//! TS sources: apps/api/src/routes/messaging.ts (`messagingRoutes`), the
//! slack-install adapter in packages/adapters/src/messaging/
//! messaging-installations.ts (start/complete/setBot/remove semantics),
//! contracts in packages/contracts/src/integrations/{integrations-rpc.ts
//! (messaging block), messaging.ts}.
//!
//! Wire shapes are the `rakazo-contracts` integration structs. Behavior
//! mirrors the TS route per procedure: installations.* are BAD_REQUEST when
//! no workspace-installations port is configured and `list` answers
//! `available:false` with no installations; `complete` refuses unknown or
//! expired state with BAD_REQUEST (TS `MessagingInstallRefusedError` ->
//! ClientError BAD_REQUEST); start/setBot on an unknown bot or workspace
//! are NOT_FOUND (TS `IsolationError` -> NOT_FOUND in rpc-errors.ts);
//! installations.remove is idempotent (TS adapter no-ops on a miss);
//! link/start on an already-linked bot is BAD_REQUEST with the TS message;
//! channels.respond only answers `invited` memberships (NOT_FOUND
//! otherwise); connections.respond only answers pending incoming ones
//! (NOT_FOUND otherwise) and notifies the requester on accept; unlink,
//! leave and revoke are NOT_FOUND on a miss.
//!
//! Store: module-scoped in-memory [`MessagingStore`] seeded with fixture
//! bots/identities/channels/connections/installations. TODO(wave-8+):
//! swap for Postgres stores + actor resolution (the store assumes the
//! rpc.rs fixture actor `user_fixture` in `space_fixture`, like rpc_rrsm).
//!
//! Platform seam: [`MessagingPlatformPort`] abstracts the live
//! messaging_twa/messaging_rest surfaces; the seeded store runs on
//! [`EmulatorMessagingPlatforms`] (adapter emulators, recorded sends, no
//! network). Env gating derives providers from the messaging_rest
//! platform descriptors' required env vars via
//! [`MessagingPlatformConfig::from_env`].

use std::{
    collections::{BTreeMap, HashMap},
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_adapters::messaging_rest;
use rakazo_adapters::messaging_twa::{
    EmulatorTelegramSurface, MessagingSendRequest, MessagingSurface, TelegramSurface,
};
use rakazo_contracts::{
    ids::Id,
    integrations::{
        MessagingAgentConnection, MessagingAgentConnectionStatus, MessagingBotChoice,
        MessagingChannelBot, MessagingChannelMembership, MessagingChannelMembershipStatus,
        MessagingChannelRespondInput, MessagingCompleteInput, MessagingConnectionRespondInput,
        MessagingInstallationRefInput, MessagingInstallationSummary, MessagingInstallationsStatus,
        MessagingLinkStartOutput, MessagingLinkableBot, MessagingLinkedIdentity,
        MessagingSetBotInput, MessagingStartInput, MessagingStatus, MessagingStatusInput,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};

/// Fixture actor (rpc.rs / rpc_rrsm seeded actor).
pub const FIXTURE_USER_ID: &str = "user_fixture";
/// Fixture current space.
pub const FIXTURE_SPACE_ID: &str = "space_fixture";

fn id(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

/// TS `MESSAGING_LINK_CODE_TTL_MS` (db messaging.ts): 10 minutes.
const LINK_CODE_TTL_SECONDS: i64 = 10 * 60;

/// Deterministic short hash for emulator workspace names / ids.
fn fnv_hex(text: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Env-derived platform configuration (the TS `deps.messaging` /
/// `deps.messagingInstallations` presence gate).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagingPlatformConfig {
    pub providers: Vec<String>,
    pub addresses: BTreeMap<String, String>,
    pub open_signup: bool,
    /// TS `deps.messagingInstallations` configured (slack workspace app).
    pub installations_available: bool,
    pub personal_link_available: bool,
    /// TS `messagingInstallations.provider.provider` (e.g. "slack").
    pub workspace_provider: Option<String>,
}

impl MessagingPlatformConfig {
    /// Nothing configured: status disabled, installations unavailable.
    pub fn disabled() -> Self {
        Self {
            providers: Vec::new(),
            addresses: BTreeMap::new(),
            open_signup: false,
            installations_available: false,
            personal_link_available: false,
            workspace_provider: None,
        }
    }

    /// Derive providers from the messaging_rest descriptors: a provider is
    /// mounted when every required env var for it is present and non-empty.
    /// The workspace-installations port follows the slack descriptor.
    pub fn from_env(env: &HashMap<String, String>) -> Self {
        let present = |name: &str| env.get(name).is_some_and(|value| !value.trim().is_empty());
        let mut providers: Vec<String> = messaging_rest::PLATFORM_DESCRIPTORS
            .iter()
            .filter(|descriptor| {
                descriptor.required_options().iter().all(|option| {
                    descriptor
                        .env
                        .iter()
                        .find(|(name, _)| name == option)
                        .is_some_and(|(_, binding)| match binding {
                            messaging_rest::EnvBinding::Var { name, .. } => present(name),
                            _ => false,
                        })
                })
            })
            .map(|descriptor| descriptor.id.to_string())
            .collect();
        providers.sort();
        let workspace_provider = providers
            .iter()
            .any(|provider| provider == "slack")
            .then(|| "slack".to_string());
        let mut addresses = BTreeMap::new();
        if let Some(address) = env
            .get("TELEGRAM_BOT_USERNAME")
            .and_then(|name| rakazo_adapters::messaging_twa::telegram_link_address(Some(name)))
        {
            addresses.insert("telegram".to_string(), address);
        }
        Self {
            providers,
            addresses,
            open_signup: env
                .get("RAKAZO_MESSAGING_OPEN_SIGNUP")
                .is_some_and(|value| value.trim() == "true"),
            installations_available: workspace_provider.is_some(),
            personal_link_available: false,
            workspace_provider,
        }
    }
}

/// Live-platform seam (TS `deps.messagingInstallations` +
/// `deps.messagingDelivery`). Production swaps in surfaces backed by
/// rakazo-adapters messaging_twa/messaging_rest; offline handlers run on
/// [`EmulatorMessagingPlatforms`].
pub trait MessagingPlatformPort: Send + Sync {
    fn config(&self) -> &MessagingPlatformConfig;
    /// Authorize URL for one installation start (TS adapter `start`).
    fn start_url(&self, state: &str, bot_id: &Id) -> String;
    /// Resolve an authorization code to a workspace name. `Err` is the
    /// refused-install path (BAD_REQUEST at the route).
    fn complete_workspace(&self, code: &str) -> Result<String, RpcError>;
    /// Record/queue a DM (TS delivery `recordIn` + `send` on accept).
    fn notify(&self, identity_id: &Id, connection_id: &Id, body: &str);
    /// Sends recorded by emulator impls, as JSON values (test seam).
    fn recorded_sends(&self) -> Vec<Value> {
        Vec::new()
    }
}

/// Offline platform port over the adapter emulators: installation URLs and
/// workspace resolution are deterministic functions, and `notify` records
/// sends on an [`EmulatorTelegramSurface`] instead of transmitting.
pub struct EmulatorMessagingPlatforms {
    config: MessagingPlatformConfig,
    telegram: EmulatorTelegramSurface,
}

impl EmulatorMessagingPlatforms {
    pub fn new(config: MessagingPlatformConfig) -> Self {
        let surface = TelegramSurface::new(
            "telegram",
            "emulated-telegram-token",
            "emulated-telegram-secret",
            true,
        )
        .expect("emulator telegram credentials are non-empty");
        Self {
            config,
            telegram: EmulatorTelegramSurface::new(surface),
        }
    }

    /// Seeded config matching the fixture store: slack workspace installs
    /// plus server-wide telegram/slack providers.
    pub fn seeded() -> Self {
        Self::new(MessagingPlatformConfig {
            providers: vec!["slack".to_string(), "telegram".to_string()],
            addresses: BTreeMap::from([("telegram".to_string(), "@rakazo_bot".to_string())]),
            open_signup: false,
            installations_available: true,
            personal_link_available: false,
            workspace_provider: Some("slack".to_string()),
        })
    }

    /// No providers mounted and no installations port (env-gating tests).
    pub fn disabled() -> Self {
        Self::new(MessagingPlatformConfig::disabled())
    }
}

impl MessagingPlatformPort for EmulatorMessagingPlatforms {
    fn config(&self) -> &MessagingPlatformConfig {
        &self.config
    }

    fn start_url(&self, state: &str, bot_id: &Id) -> String {
        format!("https://slack.com/oauth/v2/authorize?state={state}&botId={bot_id}")
    }

    fn complete_workspace(&self, code: &str) -> Result<String, RpcError> {
        if code.trim().is_empty() {
            return Err(RpcError::bad_request("Bad Request"));
        }
        Ok(format!("Connected Workspace {}", &fnv_hex(code)[..8]))
    }

    fn notify(&self, identity_id: &Id, connection_id: &Id, body: &str) {
        let request = MessagingSendRequest {
            thread_id: identity_id.to_string(),
            body: body.to_string(),
            idempotency_key: Some(format!("command:connected:{connection_id}")),
            attachment: None,
            broadcast_to_channel: None,
        };
        // The emulator future never awaits, so one poll completes it; no
        // executor feature is needed offline.
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        let mut send = Box::pin(self.telegram.send_to_thread(&request));
        let _ = send.as_mut().poll(&mut context);
    }

    fn recorded_sends(&self) -> Vec<Value> {
        self.telegram
            .recorded()
            .iter()
            .map(|sent| {
                json!({
                    "idempotencyKey": sent.idempotency_key,
                    "threadId": sent.thread_id,
                    "handle": sent.handle,
                    "payloads": sent.payloads,
                })
            })
            .collect()
    }
}

#[derive(Clone)]
struct BotRecord {
    id: Id,
    name: String,
    space_id: Id,
    user_id: String,
    /// Peer owner display name for connection DTOs (first word is shown).
    owner_label: String,
}

#[derive(Clone)]
struct IdentityRecord {
    id: Id,
    provider: String,
    address: String,
    display_name: Option<String>,
    bot_id: Id,
    installation_id: Option<Id>,
    space_id: Id,
    user_id: String,
}

#[derive(Clone)]
struct ChannelRecord {
    id: Id,
    provider: String,
    name: Option<String>,
}

#[derive(Clone)]
struct MembershipRecord {
    id: Id,
    channel_id: Id,
    identity_id: Id,
    status: MessagingChannelMembershipStatus,
}

#[derive(Clone)]
struct ConnectionRecord {
    id: Id,
    requester_bot_id: Id,
    target_bot_id: Id,
    status: MessagingAgentConnectionStatus,
}

#[derive(Clone)]
struct InstallationRecord {
    id: Id,
    provider: String,
    workspace_id: String,
    workspace_name: String,
    bot_id: Id,
    space_id: Id,
}

#[derive(Clone)]
struct InstallSession {
    state: String,
    bot_id: Id,
    space_id: Id,
}

/// Issued link code (consumed by the inbound messaging path, not these
/// procedures; stored for the Postgres swap seam).
#[derive(Clone)]
#[allow(dead_code)]
struct LinkCodeRecord {
    bot_id: Id,
    raw_code: String,
    expires_at: String,
}

#[derive(Default)]
struct Inner {
    bots: Vec<BotRecord>,
    identities: Vec<IdentityRecord>,
    channels: Vec<ChannelRecord>,
    memberships: Vec<MembershipRecord>,
    connections: Vec<ConnectionRecord>,
    installations: Vec<InstallationRecord>,
    install_sessions: Vec<InstallSession>,
    link_codes: Vec<LinkCodeRecord>,
    next_installation: u64,
    next_session: u64,
    next_link_code: u64,
}

fn seed_bots() -> Vec<BotRecord> {
    let mine = |bot_id: &str, name: &str| BotRecord {
        id: id(bot_id),
        name: name.to_string(),
        space_id: id(FIXTURE_SPACE_ID),
        user_id: FIXTURE_USER_ID.to_string(),
        owner_label: "Alice Example".to_string(),
    };
    vec![
        mine("bot_fixture_chief", "Chief"),
        mine("bot_fixture_helper", "Helper"),
        mine("bot_fixture_solo", "Solo"),
        BotRecord {
            id: id("bot_fixture_peer"),
            name: "Peer Bot".to_string(),
            space_id: id("space_fixture_other"),
            user_id: "user_peer".to_string(),
            owner_label: "Pat Peer".to_string(),
        },
    ]
}

fn seed_inner() -> Inner {
    Inner {
        bots: seed_bots(),
        identities: vec![
            IdentityRecord {
                id: id("identity_fixture_telegram"),
                provider: "telegram".to_string(),
                address: "@alice".to_string(),
                display_name: Some("Alice".to_string()),
                bot_id: id("bot_fixture_chief"),
                installation_id: None,
                space_id: id(FIXTURE_SPACE_ID),
                user_id: FIXTURE_USER_ID.to_string(),
            },
            IdentityRecord {
                id: id("identity_fixture_slack"),
                provider: "slack".to_string(),
                address: "U123ALICE".to_string(),
                display_name: None,
                bot_id: id("bot_fixture_helper"),
                installation_id: Some(id("installation_fixture_slack")),
                space_id: id(FIXTURE_SPACE_ID),
                user_id: FIXTURE_USER_ID.to_string(),
            },
            // The peer owner's link to their bot (connection notify target).
            IdentityRecord {
                id: id("identity_fixture_peer"),
                provider: "telegram".to_string(),
                address: "@pat".to_string(),
                display_name: Some("Pat".to_string()),
                bot_id: id("bot_fixture_peer"),
                installation_id: None,
                space_id: id("space_fixture_other"),
                user_id: "user_peer".to_string(),
            },
        ],
        channels: vec![
            ChannelRecord {
                id: id("channel_fixture_general"),
                provider: "slack".to_string(),
                name: Some("general".to_string()),
            },
            ChannelRecord {
                id: id("channel_fixture_random"),
                provider: "telegram".to_string(),
                name: Some("Random".to_string()),
            },
        ],
        memberships: vec![
            MembershipRecord {
                id: id("membership_fixture_invited"),
                channel_id: id("channel_fixture_general"),
                identity_id: id("identity_fixture_slack"),
                status: MessagingChannelMembershipStatus::Invited,
            },
            MembershipRecord {
                id: id("membership_fixture_approved"),
                channel_id: id("channel_fixture_random"),
                identity_id: id("identity_fixture_telegram"),
                status: MessagingChannelMembershipStatus::Approved,
            },
        ],
        connections: vec![
            ConnectionRecord {
                id: id("connection_fixture_pending_incoming"),
                requester_bot_id: id("bot_fixture_peer"),
                target_bot_id: id("bot_fixture_chief"),
                status: MessagingAgentConnectionStatus::Pending,
            },
            ConnectionRecord {
                id: id("connection_fixture_pending_outgoing"),
                requester_bot_id: id("bot_fixture_chief"),
                target_bot_id: id("bot_fixture_peer"),
                status: MessagingAgentConnectionStatus::Pending,
            },
            ConnectionRecord {
                id: id("connection_fixture_approved"),
                requester_bot_id: id("bot_fixture_helper"),
                target_bot_id: id("bot_fixture_peer"),
                status: MessagingAgentConnectionStatus::Approved,
            },
        ],
        installations: vec![InstallationRecord {
            id: id("installation_fixture_slack"),
            provider: "slack".to_string(),
            workspace_id: "T123ACME".to_string(),
            workspace_name: "Acme Workspace".to_string(),
            bot_id: id("bot_fixture_helper"),
            space_id: id(FIXTURE_SPACE_ID),
        }],
        next_installation: 1,
        next_session: 1,
        next_link_code: 1,
        ..Default::default()
    }
}

/// In-memory messaging store. TODO(wave-8+): replace with Postgres stores.
pub struct MessagingStore {
    inner: Mutex<Inner>,
    platform: Arc<dyn MessagingPlatformPort>,
}

impl Default for MessagingStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl MessagingStore {
    pub fn new_seeded() -> Self {
        Self::with_platform(Arc::new(EmulatorMessagingPlatforms::seeded()))
    }

    pub fn with_platform(platform: Arc<dyn MessagingPlatformPort>) -> Self {
        Self {
            inner: Mutex::new(seed_inner()),
            platform,
        }
    }

    /// The platform port (test seam for recorded emulator sends).
    pub fn platform(&self) -> &Arc<dyn MessagingPlatformPort> {
        &self.platform
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one messaging procedure by path segments, e.g.
    /// `["messaging", "installations", "list"]`.
    pub fn dispatch(&self, path: &[&str], input: &Value) -> Result<Value, RpcError> {
        match path {
            ["messaging", "status"] => self.status(input),
            ["messaging", "installations", "list"] => self.installations_list(),
            ["messaging", "installations", "start"] => self.installations_start(input),
            ["messaging", "installations", "complete"] => self.installations_complete(input),
            ["messaging", "installations", "remove"] => self.installations_remove(input),
            ["messaging", "installations", "setBot"] => self.installations_set_bot(input),
            ["messaging", "link", "start"] => self.link_start(input),
            ["messaging", "identities", "setBot"] => self.identities_set_bot(input),
            ["messaging", "identities", "unlink"] => self.identities_unlink(input),
            ["messaging", "channels", "list"] => self.channels_list(),
            ["messaging", "channels", "respond"] => self.channels_respond(input),
            ["messaging", "channels", "leave"] => self.channels_leave(input),
            ["messaging", "connections", "list"] => self.connections_list(),
            ["messaging", "connections", "respond"] => self.connections_respond(input),
            ["messaging", "connections", "revoke"] => self.connections_revoke(input),
            _ => Err(RpcError::not_found(&path.join("/"))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdInput {
    id: Id,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityIdInput {
    identity_id: Id,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LinkStartInput {
    bot_id: Id,
}

fn parse<T>(input: &Value, procedure: &str) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|err| RpcError::bad_request(format!("{procedure} input is invalid: {err}")))
}

fn not_found(procedure: &str, message: impl Into<String>) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{procedure}: {}", message.into()),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict_like(procedure: &str, message: impl Into<String>) -> RpcError {
    // TS raises these as BAD_REQUEST ClientErrors, not CONFLICT.
    let _ = procedure;
    RpcError::bad_request(message)
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

fn bot_name(inner: &Inner, bot_id: &Id) -> String {
    inner
        .bots
        .iter()
        .find(|bot| &bot.id == bot_id)
        .map(|bot| bot.name.clone())
        .unwrap_or_default()
}

fn identity_dto(inner: &Inner, identity: &IdentityRecord) -> MessagingLinkedIdentity {
    MessagingLinkedIdentity {
        id: identity.id.clone(),
        provider: identity.provider.clone(),
        address: identity.address.clone(),
        display_name: identity.display_name.clone(),
        bot_id: identity.bot_id.clone(),
        bot_name: bot_name(inner, &identity.bot_id),
        workspace_space_id: identity
            .installation_id
            .as_ref()
            .map(|_| identity.space_id.clone()),
    }
}

fn my_identities<'a>(inner: &'a Inner) -> impl Iterator<Item = &'a IdentityRecord> + 'a {
    inner
        .identities
        .iter()
        .filter(|identity| identity.user_id == FIXTURE_USER_ID)
}

fn own_bot_ids(inner: &Inner) -> Vec<Id> {
    // TS ownLinkedBotIds: linked bots the caller owns.
    let linked: Vec<Id> = my_identities(inner)
        .map(|identity| identity.bot_id.clone())
        .collect();
    inner
        .bots
        .iter()
        .filter(|bot| bot.user_id == FIXTURE_USER_ID && linked.contains(&bot.id))
        .map(|bot| bot.id.clone())
        .collect()
}

fn bot_choices(inner: &Inner, space_id: Option<&Id>) -> Vec<MessagingBotChoice> {
    let mut bots: Vec<&BotRecord> = inner
        .bots
        .iter()
        .filter(|bot| bot.user_id == FIXTURE_USER_ID)
        .filter(|bot| space_id.is_none_or(|space| &bot.space_id == space))
        .collect();
    bots.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    bots.iter()
        .map(|bot| MessagingBotChoice {
            id: bot.id.clone(),
            name: bot.name.clone(),
            space_name: (space_id.is_some() && bot.space_id != id(FIXTURE_SPACE_ID))
                .then(|| bot.space_id.to_string()),
        })
        .collect()
}

fn installation_dto(
    inner: &Inner,
    installation: &InstallationRecord,
) -> MessagingInstallationSummary {
    MessagingInstallationSummary {
        id: installation.id.clone(),
        provider: installation.provider.clone(),
        workspace_name: installation.workspace_name.clone(),
        bot_id: installation.bot_id.clone(),
        bot_name: Some(bot_name(inner, &installation.bot_id)),
        bots: Some(bot_choices(inner, Some(&installation.space_id))),
    }
}

impl MessagingStore {
    fn status(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MessagingStatusInput = if input.is_null() {
            MessagingStatusInput {
                include_linkable_bots: None,
            }
        } else {
            parse(input, "messaging/status")?
        };
        let config = self.platform.config().clone();
        let inner = self.lock();
        let identities: Vec<MessagingLinkedIdentity> = my_identities(&inner)
            .map(|identity| identity_dto(&inner, identity))
            .collect();
        let (linkable_bots, has_workspace_bot) = if parsed.include_linkable_bots == Some(true) {
            let linked: Vec<Id> = identities.iter().map(|item| item.bot_id.clone()).collect();
            let mut bots: Vec<&BotRecord> = inner
                .bots
                .iter()
                .filter(|bot| bot.user_id == FIXTURE_USER_ID)
                .collect();
            bots.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
            let has_workspace_bot = bots.iter().any(|bot| bot.space_id == id(FIXTURE_SPACE_ID));
            let linkable: Vec<MessagingLinkableBot> = bots
                .iter()
                .filter(|bot| !linked.contains(&bot.id))
                .map(|bot| MessagingLinkableBot {
                    id: bot.id.clone(),
                    name: bot.name.clone(),
                    space_id: bot.space_id.clone(),
                    space_name: bot.space_id.to_string(),
                })
                .collect();
            (Some(linkable), Some(has_workspace_bot))
        } else {
            (None, None)
        };
        // Approx of TS externalConversation rooms: distinct (bot, provider)
        // over the caller's approved channel memberships, mounted only.
        let mut channel_bots: Vec<MessagingChannelBot> = Vec::new();
        for membership in &inner.memberships {
            if membership.status != MessagingChannelMembershipStatus::Approved {
                continue;
            }
            let Some(identity) =
                my_identities(&inner).find(|item| item.id == membership.identity_id)
            else {
                continue;
            };
            let Some(channel) = inner
                .channels
                .iter()
                .find(|channel| channel.id == membership.channel_id)
            else {
                continue;
            };
            if !config.providers.contains(&channel.provider) {
                continue;
            }
            let entry = MessagingChannelBot {
                bot_id: identity.bot_id.clone(),
                provider: channel.provider.clone(),
            };
            if !channel_bots.contains(&entry) {
                channel_bots.push(entry);
            }
        }
        let enabled = !config.providers.is_empty() || config.installations_available;
        Ok(to_value(&MessagingStatus {
            enabled,
            providers: config.providers.clone(),
            addresses: Some(config.addresses.clone()),
            open_signup: config.open_signup,
            identities,
            linkable_bots,
            has_workspace_bot,
            channel_bots: (!channel_bots.is_empty()).then_some(channel_bots),
            workspace_providers: config
                .workspace_provider
                .clone()
                .map(|provider| vec![provider]),
        }))
    }

    fn installations_list(&self) -> Result<Value, RpcError> {
        let config = self.platform.config();
        if !config.installations_available {
            return Ok(to_value(&MessagingInstallationsStatus {
                available: false,
                personal_link_available: Some(false),
                installations: Vec::new(),
                bots: None,
            }));
        }
        let inner = self.lock();
        let installations: Vec<MessagingInstallationSummary> = inner
            .installations
            .iter()
            .map(|installation| installation_dto(&inner, installation))
            .collect();
        Ok(to_value(&MessagingInstallationsStatus {
            available: true,
            personal_link_available: Some(config.personal_link_available),
            installations,
            bots: Some(bot_choices(&inner, None)),
        }))
    }

    fn installations_start(&self, input: &Value) -> Result<Value, RpcError> {
        if !self.platform.config().installations_available {
            return Err(RpcError::bad_request(
                "messaging/installations/start: installations unavailable",
            ));
        }
        let parsed: MessagingStartInput = if input.is_null() {
            MessagingStartInput { bot_id: None }
        } else {
            parse(input, "messaging/installations/start")?
        };
        let mut inner = self.lock();
        let bot = match &parsed.bot_id {
            Some(bot_id) => inner
                .bots
                .iter()
                .find(|bot| &bot.id == bot_id && bot.user_id == FIXTURE_USER_ID)
                .cloned(),
            None => inner
                .bots
                .iter()
                .filter(|bot| bot.user_id == FIXTURE_USER_ID)
                .min_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)))
                .cloned(),
        }
        .ok_or_else(|| not_found("messaging/installations/start", "Bot not found"))?;
        inner.next_session += 1;
        let state = format!("install-session-{}", inner.next_session);
        inner.install_sessions.push(InstallSession {
            state: state.clone(),
            bot_id: bot.id.clone(),
            space_id: bot.space_id.clone(),
        });
        let url = self.platform.start_url(&state, &bot.id);
        Ok(json!({ "url": url }))
    }

    fn installations_complete(&self, input: &Value) -> Result<Value, RpcError> {
        if !self.platform.config().installations_available {
            return Err(RpcError::bad_request(
                "messaging/installations/complete: installations unavailable",
            ));
        }
        let parsed: MessagingCompleteInput = parse(input, "messaging/installations/complete")?;
        // Contract limits (zod state.max(64), code.max(4096)) plus the
        // adapter refusal for blank codes.
        if parsed.state.len() > 64 || parsed.code.len() > 4096 || parsed.code.trim().is_empty() {
            return Err(RpcError::bad_request("Bad Request"));
        }
        let workspace_name = self.platform.complete_workspace(&parsed.code)?;
        let workspace_id = format!("T{}", fnv_hex(&parsed.code)[..8].to_uppercase());
        let mut inner = self.lock();
        let Some(position) = inner
            .install_sessions
            .iter()
            .position(|session| session.state == parsed.state)
        else {
            return Err(RpcError::bad_request("Bad Request"));
        };
        let session = inner.install_sessions.remove(position);
        if inner
            .installations
            .iter()
            .any(|installation| installation.workspace_id == workspace_id)
        {
            return Err(RpcError::bad_request("Bad Request"));
        }
        inner.next_installation += 1;
        let new_installation_id = id(&format!("installation_fixture_{}", inner.next_installation));
        inner.installations.push(InstallationRecord {
            id: new_installation_id,
            provider: self
                .platform
                .config()
                .workspace_provider
                .clone()
                .unwrap_or_else(|| "slack".to_string()),
            workspace_id,
            workspace_name,
            bot_id: session.bot_id,
            space_id: session.space_id,
        });
        Ok(json!({ "ok": true }))
    }

    fn installations_remove(&self, input: &Value) -> Result<Value, RpcError> {
        if !self.platform.config().installations_available {
            return Err(RpcError::bad_request(
                "messaging/installations/remove: installations unavailable",
            ));
        }
        let parsed: IdInput = parse(input, "messaging/installations/remove")?;
        let mut inner = self.lock();
        // TS adapter: findFirst miss is a no-op (idempotent disconnect).
        inner.retain_installation(&parsed.id);
        Ok(json!({ "ok": true }))
    }

    fn installations_set_bot(&self, input: &Value) -> Result<Value, RpcError> {
        if !self.platform.config().installations_available {
            return Err(RpcError::bad_request(
                "messaging/installations/setBot: installations unavailable",
            ));
        }
        let parsed: MessagingInstallationRefInput = parse(input, "messaging/installations/setBot")?;
        let Some(bot_id) = parsed.bot_id else {
            return Err(RpcError::bad_request(
                "messaging/installations/setBot input is invalid: missing botId",
            ));
        };
        let mut inner = self.lock();
        let space_id = {
            let Some(installation) = inner
                .installations
                .iter()
                .find(|installation| installation.id == parsed.id)
            else {
                return Err(not_found(
                    "messaging/installations/setBot",
                    "Workspace not found",
                ));
            };
            installation.space_id.clone()
        };
        if !inner.bots.iter().any(|bot| {
            bot.id == bot_id && bot.space_id == space_id && bot.user_id == FIXTURE_USER_ID
        }) {
            return Err(not_found("messaging/installations/setBot", "Bot not found"));
        }
        let installation = inner
            .installations
            .iter_mut()
            .find(|installation| installation.id == parsed.id)
            .expect("installation checked above");
        installation.bot_id = bot_id;
        Ok(json!({ "ok": true }))
    }

    fn link_start(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: LinkStartInput = parse(input, "messaging/link/start")?;
        let mut inner = self.lock();
        let Some(bot) = inner
            .bots
            .iter()
            .find(|bot| bot.id == parsed.bot_id && bot.user_id == FIXTURE_USER_ID)
            .cloned()
        else {
            return Err(not_found("messaging/link/start", "Bot not found"));
        };
        // Seeded bots are non-private: one chat identity per bot (TS route).
        if inner
            .identities
            .iter()
            .any(|identity| identity.bot_id == bot.id)
        {
            return Err(conflict_like(
                "messaging/link/start",
                "That bot is already linked to a chat app; unlink it first.",
            ));
        }
        inner.next_link_code += 1;
        let raw_code = format!("{:08X}", inner.next_link_code * 7919 % 100_000_000);
        let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(LINK_CODE_TTL_SECONDS))
            .format("%Y-%m-%dT%H:%M:%S%.3fZ")
            .to_string();
        inner.link_codes.push(LinkCodeRecord {
            bot_id: bot.id.clone(),
            raw_code: raw_code.clone(),
            expires_at: expires_at.clone(),
        });
        // TS formatMessagingLinkCode: first4 + "-" + rest. Space is shared
        // when another user also has bots there (seeded: it does not).
        let shared = inner
            .bots
            .iter()
            .any(|other| other.space_id == bot.space_id && other.user_id != FIXTURE_USER_ID);
        Ok(to_value(&MessagingLinkStartOutput {
            code: format!("{}-{}", &raw_code[..4], &raw_code[4..]),
            expires_at,
            shared: shared.then_some(true),
        }))
    }

    fn identities_unlink(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: IdentityIdInput = parse(input, "messaging/identities/unlink")?;
        let mut inner = self.lock();
        let Some(position) = inner.identities.iter().position(|identity| {
            identity.id == parsed.identity_id && identity.user_id == FIXTURE_USER_ID
        }) else {
            return Err(not_found(
                "messaging/identities/unlink",
                "Identity not found",
            ));
        };
        inner.identities.remove(position);
        Ok(json!({ "ok": true }))
    }

    fn identities_set_bot(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MessagingSetBotInput = parse(input, "messaging/identities/setBot")?;
        let mut inner = self.lock();
        let Some(identity) = inner
            .identities
            .iter()
            .find(|identity| {
                identity.id == parsed.identity_id && identity.user_id == FIXTURE_USER_ID
            })
            .cloned()
        else {
            return Err(not_found(
                "messaging/identities/setBot",
                "Identity not found",
            ));
        };
        if identity.installation_id.is_some() && identity.space_id != id(FIXTURE_SPACE_ID) {
            return Err(conflict_like(
                "messaging/identities/setBot",
                "Pick a bot in the space this Slack workspace is connected to.",
            ));
        }
        if !inner.bots.iter().any(|bot| {
            bot.id == parsed.bot_id
                && bot.space_id == id(FIXTURE_SPACE_ID)
                && bot.user_id == FIXTURE_USER_ID
        }) {
            return Err(not_found("messaging/identities/setBot", "Bot not found"));
        }
        if inner
            .identities
            .iter()
            .any(|other| other.id != parsed.identity_id && other.bot_id == parsed.bot_id)
        {
            return Err(conflict_like(
                "messaging/identities/setBot",
                "That bot is already linked to a chat app.",
            ));
        }
        let updated = {
            let record = inner
                .identities
                .iter_mut()
                .find(|item| item.id == parsed.identity_id)
                .expect("identity checked above");
            record.bot_id = parsed.bot_id.clone();
            record.space_id = id(FIXTURE_SPACE_ID);
            record.clone()
        };
        Ok(to_value(&identity_dto(&inner, &updated)))
    }

    fn channels_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mine: Vec<Id> = my_identities(&inner).map(|item| item.id.clone()).collect();
        let memberships: Vec<Value> = inner
            .memberships
            .iter()
            .filter(|membership| mine.contains(&membership.identity_id))
            .map(|membership| to_value(&channel_dto(&inner, membership)))
            .collect();
        Ok(Value::Array(memberships))
    }

    fn channels_respond(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MessagingChannelRespondInput = parse(input, "messaging/channels/respond")?;
        let mut inner = self.lock();
        let mine: Vec<Id> = my_identities(&inner).map(|item| item.id.clone()).collect();
        let Some(membership) = inner.memberships.iter_mut().find(|membership| {
            membership.id == parsed.membership_id
                && mine.contains(&membership.identity_id)
                && membership.status == MessagingChannelMembershipStatus::Invited
        }) else {
            return Err(not_found(
                "messaging/channels/respond",
                "Membership not found",
            ));
        };
        membership.status = if parsed.accept {
            MessagingChannelMembershipStatus::Approved
        } else {
            MessagingChannelMembershipStatus::Declined
        };
        let updated = membership.clone();
        Ok(to_value(&channel_dto(&inner, &updated)))
    }

    fn channels_leave(&self, input: &Value) -> Result<Value, RpcError> {
        // Contract input is `{ membershipId }` (like respond).
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct MembershipIdInput {
            membership_id: Id,
        }
        let parsed: MembershipIdInput = parse(input, "messaging/channels/leave")?;
        let mut inner = self.lock();
        let mine: Vec<Id> = my_identities(&inner).map(|item| item.id.clone()).collect();
        let Some(membership) = inner.memberships.iter_mut().find(|membership| {
            membership.id == parsed.membership_id && mine.contains(&membership.identity_id)
        }) else {
            return Err(not_found(
                "messaging/channels/leave",
                "Membership not found",
            ));
        };
        membership.status = MessagingChannelMembershipStatus::Left;
        Ok(json!({ "ok": true }))
    }

    fn connections_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let mine = own_bot_ids(&inner);
        let connections: Vec<Value> = inner
            .connections
            .iter()
            .filter(|connection| {
                mine.contains(&connection.requester_bot_id)
                    || mine.contains(&connection.target_bot_id)
            })
            .map(|connection| to_value(&connection_dto(&inner, &mine, connection)))
            .collect();
        Ok(Value::Array(connections))
    }

    fn connections_respond(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: MessagingConnectionRespondInput =
            parse(input, "messaging/connections/respond")?;
        let requester_identity_id;
        let dto;
        {
            let mut inner = self.lock();
            let mine = own_bot_ids(&inner);
            let Some(connection) = inner.connections.iter_mut().find(|connection| {
                connection.id == parsed.connection_id
                    && mine.contains(&connection.target_bot_id)
                    && connection.status == MessagingAgentConnectionStatus::Pending
            }) else {
                return Err(not_found(
                    "messaging/connections/respond",
                    "Connection not found",
                ));
            };
            connection.status = if parsed.accept {
                MessagingAgentConnectionStatus::Approved
            } else {
                MessagingAgentConnectionStatus::Declined
            };
            let requester_bot_id = connection.requester_bot_id.clone();
            let updated = connection.clone();
            requester_identity_id = inner
                .identities
                .iter()
                .find(|identity| identity.bot_id == requester_bot_id)
                .map(|identity| identity.id.clone());
            dto = connection_dto(&inner, &mine, &updated);
        }
        if parsed.accept
            && let Some(identity_id) = requester_identity_id
        {
            self.platform.notify(
                &identity_id,
                &parsed.connection_id,
                "Your connection request was accepted. Your agents can now message each other.",
            );
        }
        Ok(to_value(&dto))
    }

    fn connections_revoke(&self, input: &Value) -> Result<Value, RpcError> {
        // Contract input is `{ connectionId }` (see ConnectionIdInput).
        use rakazo_contracts::integrations::ConnectionIdInput;
        let parsed: ConnectionIdInput = parse(input, "messaging/connections/revoke")?;
        let mut inner = self.lock();
        let mine = own_bot_ids(&inner);
        let Some(connection) = inner.connections.iter_mut().find(|connection| {
            connection.id == parsed.connection_id
                && (mine.contains(&connection.requester_bot_id)
                    || mine.contains(&connection.target_bot_id))
        }) else {
            return Err(not_found(
                "messaging/connections/revoke",
                "Connection not found",
            ));
        };
        connection.status = MessagingAgentConnectionStatus::Revoked;
        Ok(json!({ "ok": true }))
    }
}

impl Inner {
    /// TS adapter removeOwned: drop the installation and its identities.
    fn retain_installation(&mut self, installation_id: &Id) {
        self.installations
            .retain(|installation| &installation.id != installation_id);
        self.identities
            .retain(|identity| identity.installation_id.as_ref() != Some(installation_id));
    }
}

fn channel_dto(inner: &Inner, membership: &MembershipRecord) -> MessagingChannelMembership {
    let channel = inner
        .channels
        .iter()
        .find(|channel| channel.id == membership.channel_id);
    // TS ACTIVE_CHANNEL_MEMBERS: invited|approved rows in the channel.
    let member_count = inner
        .memberships
        .iter()
        .filter(|row| {
            row.channel_id == membership.channel_id
                && matches!(
                    row.status,
                    MessagingChannelMembershipStatus::Invited
                        | MessagingChannelMembershipStatus::Approved
                )
        })
        .count();
    MessagingChannelMembership {
        id: membership.id.clone(),
        channel_id: membership.channel_id.clone(),
        identity_id: membership.identity_id.clone(),
        provider: channel
            .map(|channel| channel.provider.clone())
            .unwrap_or_default(),
        name: channel.and_then(|channel| channel.name.clone()),
        status: membership.status,
        member_count: member_count as i64,
    }
}

fn connection_dto(
    inner: &Inner,
    my_bot_ids: &[Id],
    connection: &ConnectionRecord,
) -> MessagingAgentConnection {
    let incoming = my_bot_ids.contains(&connection.target_bot_id);
    let bot_id = if incoming {
        connection.target_bot_id.clone()
    } else {
        connection.requester_bot_id.clone()
    };
    // TS: the target's identity stays opaque until approved (outgoing only).
    if !incoming && connection.status != MessagingAgentConnectionStatus::Approved {
        return MessagingAgentConnection {
            id: connection.id.clone(),
            bot_id,
            peer_bot_name: "agent".to_string(),
            peer_owner_label: "owner".to_string(),
            status: connection.status,
            incoming,
        };
    }
    let peer_bot_id = if incoming {
        &connection.requester_bot_id
    } else {
        &connection.target_bot_id
    };
    let peer = inner.bots.iter().find(|bot| &bot.id == peer_bot_id);
    MessagingAgentConnection {
        id: connection.id.clone(),
        bot_id,
        peer_bot_name: peer.map(|bot| bot.name.clone()).unwrap_or_default(),
        peer_owner_label: peer
            .map(|bot| {
                bot.owner_label
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string()
            })
            .unwrap_or_default(),
        status: connection.status,
        incoming,
    }
}

fn procedure_route(path: &'static [&'static str]) -> MethodRouter<Arc<MessagingStore>> {
    post(
        move |State(store): State<Arc<MessagingStore>>, body: Bytes| async move {
            handle_envelope(&store, path, body)
        },
    )
}

fn handle_envelope(store: &Arc<MessagingStore>, path: &[&str], body: Bytes) -> Response {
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
    match store.dispatch(path, &input) {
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

/// Router for the messaging procedures with a freshly seeded store.
pub fn router() -> Router {
    router_with_store(Arc::new(MessagingStore::new_seeded()))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
pub fn router_with_store(store: Arc<MessagingStore>) -> Router {
    router_inner(store, true, true)
}

/// The memory router without the five installation
/// procedures, which Postgres mode answers from
/// `messaging_installations_pg` instead (MSG-2 identical
/// paths cannot register twice).
pub fn router_without_installations() -> Router {
    router_inner(Arc::new(MessagingStore::new_seeded()), true, false)
}

/// The memory router without the installation or account
/// procedures, which Postgres mode answers from
/// `messaging_installations_pg` and `messaging_accounts_pg`
/// (MSG-2/MSG-3).
pub fn router_without_installations_and_accounts() -> Router {
    router_inner(Arc::new(MessagingStore::new_seeded()), false, false)
}

fn router_inner(
    store: Arc<MessagingStore>,
    include_accounts: bool,
    include_installations: bool,
) -> Router {
    let mut router = Router::new();
    if include_accounts {
        router = router
            .route(
                "/rpc/messaging/status",
                procedure_route(&["messaging", "status"]),
            )
            .route(
                "/rpc/messaging/link/start",
                procedure_route(&["messaging", "link", "start"]),
            )
            .route(
                "/rpc/messaging/identities/setBot",
                procedure_route(&["messaging", "identities", "setBot"]),
            )
            .route(
                "/rpc/messaging/identities/unlink",
                procedure_route(&["messaging", "identities", "unlink"]),
            )
            .route(
                "/rpc/messaging/channels/list",
                procedure_route(&["messaging", "channels", "list"]),
            )
            .route(
                "/rpc/messaging/channels/respond",
                procedure_route(&["messaging", "channels", "respond"]),
            )
            .route(
                "/rpc/messaging/channels/leave",
                procedure_route(&["messaging", "channels", "leave"]),
            )
            .route(
                "/rpc/messaging/connections/list",
                procedure_route(&["messaging", "connections", "list"]),
            )
            .route(
                "/rpc/messaging/connections/respond",
                procedure_route(&["messaging", "connections", "respond"]),
            )
            .route(
                "/rpc/messaging/connections/revoke",
                procedure_route(&["messaging", "connections", "revoke"]),
            );
    }
    if include_installations {
        router = router
            .route(
                "/rpc/messaging/installations/list",
                procedure_route(&["messaging", "installations", "list"]),
            )
            .route(
                "/rpc/messaging/installations/start",
                procedure_route(&["messaging", "installations", "start"]),
            )
            .route(
                "/rpc/messaging/installations/complete",
                procedure_route(&["messaging", "installations", "complete"]),
            )
            .route(
                "/rpc/messaging/installations/remove",
                procedure_route(&["messaging", "installations", "remove"]),
            )
            .route(
                "/rpc/messaging/installations/setBot",
                procedure_route(&["messaging", "installations", "setBot"]),
            );
    }
    router.with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> MessagingStore {
        MessagingStore::new_seeded()
    }

    #[test]
    fn status_shapes_and_linkable_bots() {
        let store = store();
        let out = store
            .dispatch(&["messaging", "status"], &Value::Null)
            .unwrap();
        assert_eq!(out["enabled"], true);
        assert_eq!(out["providers"], json!(["slack", "telegram"]));
        assert_eq!(out["addresses"]["telegram"], "@rakazo_bot");
        assert_eq!(out["openSignup"], false);
        assert_eq!(out["workspaceProviders"], json!(["slack"]));
        let identities = out["identities"].as_array().unwrap();
        assert_eq!(identities.len(), 2);
        assert_eq!(identities[0]["provider"], "telegram");
        assert_eq!(identities[0]["botName"], "Chief");
        assert_eq!(identities[0]["displayName"], "Alice");
        assert!(identities[0].get("workspaceSpaceId").is_none());
        assert_eq!(identities[1]["workspaceSpaceId"], FIXTURE_SPACE_ID);
        assert_eq!(identities[1]["botName"], "Helper");
        // Without the flag: no linkable bots / hasWorkspaceBot keys.
        assert!(out.get("linkableBots").is_none());
        assert_eq!(
            out["channelBots"],
            json!([{"botId": "bot_fixture_chief", "provider": "telegram"}])
        );

        let out = store
            .dispatch(
                &["messaging", "status"],
                &json!({"includeLinkableBots": true}),
            )
            .unwrap();
        let linkable = out["linkableBots"].as_array().unwrap();
        assert_eq!(linkable.len(), 1);
        assert_eq!(linkable[0]["id"], "bot_fixture_solo");
        assert_eq!(linkable[0]["name"], "Solo");
        assert_eq!(out["hasWorkspaceBot"], true);

        let bad = store
            .dispatch(
                &["messaging", "status"],
                &json!({"includeLinkableBots": "yes"}),
            )
            .unwrap_err();
        assert_eq!((bad.code, bad.status), ("BAD_REQUEST", 400));
    }

    #[test]
    fn env_gating_disabled_platform() {
        let store = MessagingStore::with_platform(Arc::new(EmulatorMessagingPlatforms::disabled()));
        let out = store
            .dispatch(&["messaging", "status"], &Value::Null)
            .unwrap();
        assert_eq!(out["enabled"], false);
        assert_eq!(out["providers"], json!([]));
        assert_eq!(out["addresses"], json!({}));
        assert!(out.get("workspaceProviders").is_none());

        let list = store
            .dispatch(&["messaging", "installations", "list"], &Value::Null)
            .unwrap();
        assert_eq!(list["available"], false);
        assert_eq!(list["installations"], json!([]));
        assert_eq!(list["personalLinkAvailable"], false);
        assert!(list.get("bots").is_none());

        for (path, input) in [
            (vec!["messaging", "installations", "start"], json!({})),
            (
                vec!["messaging", "installations", "complete"],
                json!({"state": "s", "code": "c"}),
            ),
            (
                vec!["messaging", "installations", "remove"],
                json!({"id": "installation_fixture_slack"}),
            ),
            (
                vec!["messaging", "installations", "setBot"],
                json!({"id": "installation_fixture_slack", "botId": "bot_fixture_chief"}),
            ),
        ] {
            let refs: Vec<&str> = path.to_vec();
            let err = store.dispatch(&refs, &input).unwrap_err();
            assert_eq!((err.code, err.status), ("BAD_REQUEST", 400), "{refs:?}");
        }
    }

    #[test]
    fn config_from_env_derives_providers() {
        let env: HashMap<String, String> = [
            ("SLACK_BOT_TOKEN", "x"),
            ("SLACK_SIGNING_SECRET", "y"),
            ("TELEGRAM_BOT_TOKEN", "t"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "s"),
            ("TELEGRAM_BOT_USERNAME", "rakazo_bot"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let config = MessagingPlatformConfig::from_env(&env);
        // Slack descriptor requires more than the two provided vars may
        // still gate it off; telegram needs token+secret only.
        assert!(config.providers.contains(&"telegram".to_string()));
        assert_eq!(config.addresses["telegram"], "@rakazo_bot");
        let empty = MessagingPlatformConfig::from_env(&HashMap::new());
        assert!(empty.providers.is_empty());
        assert!(!empty.installations_available);
        assert_eq!(empty.workspace_provider, None);
    }

    #[test]
    fn installations_lifecycle() {
        let store = store();
        let list = store
            .dispatch(&["messaging", "installations", "list"], &Value::Null)
            .unwrap();
        assert_eq!(list["available"], true);
        assert_eq!(list["personalLinkAvailable"], false);
        let installations = list["installations"].as_array().unwrap();
        assert_eq!(installations.len(), 1);
        assert_eq!(installations[0]["workspaceName"], "Acme Workspace");
        assert_eq!(installations[0]["botId"], "bot_fixture_helper");
        assert_eq!(installations[0]["botName"], "Helper");
        assert_eq!(installations[0]["bots"].as_array().unwrap().len(), 3);
        assert_eq!(list["bots"].as_array().unwrap().len(), 3);

        // start: explicit bot, default bot, unknown bot, bad input.
        let started = store
            .dispatch(
                &["messaging", "installations", "start"],
                &json!({"botId": "bot_fixture_solo"}),
            )
            .unwrap();
        let url = started["url"].as_str().unwrap();
        assert!(url.contains("state=install-session-2"), "{url}");
        assert!(url.contains("bot_fixture_solo"), "{url}");
        let defaulted = store
            .dispatch(&["messaging", "installations", "start"], &json!({}))
            .unwrap();
        assert!(
            defaulted["url"]
                .as_str()
                .unwrap()
                .contains("bot_fixture_chief")
        );
        let unknown_bot = store
            .dispatch(
                &["messaging", "installations", "start"],
                &json!({"botId": "bot_nope"}),
            )
            .unwrap_err();
        assert_eq!((unknown_bot.code, unknown_bot.status), ("NOT_FOUND", 404));
        let bad_input = store
            .dispatch(
                &["messaging", "installations", "start"],
                &json!({"botId": 7}),
            )
            .unwrap_err();
        assert_eq!(bad_input.status, 400);

        // complete: unknown state refused, happy path, replay refused,
        // over-long state refused, duplicate workspace refused.
        let refused = store
            .dispatch(
                &["messaging", "installations", "complete"],
                &json!({"state": "nope", "code": "auth-code"}),
            )
            .unwrap_err();
        assert_eq!((refused.code, refused.status), ("BAD_REQUEST", 400));
        let done = store
            .dispatch(
                &["messaging", "installations", "complete"],
                &json!({"state": "install-session-2", "code": "auth-code"}),
            )
            .unwrap();
        assert_eq!(done, json!({"ok": true}));
        let replay = store
            .dispatch(
                &["messaging", "installations", "complete"],
                &json!({"state": "install-session-2", "code": "auth-code"}),
            )
            .unwrap_err();
        assert_eq!(replay.status, 400);
        let long_state = "x".repeat(65);
        let too_long = store
            .dispatch(
                &["messaging", "installations", "complete"],
                &json!({"state": long_state, "code": "auth-code"}),
            )
            .unwrap_err();
        assert_eq!(too_long.status, 400);
        let dup = store
            .dispatch(
                &["messaging", "installations", "complete"],
                &json!({"state": "install-session-3", "code": "auth-code"}),
            )
            .unwrap_err();
        assert_eq!(dup.status, 400);
        let after = store
            .dispatch(&["messaging", "installations", "list"], &Value::Null)
            .unwrap();
        assert_eq!(after["installations"].as_array().unwrap().len(), 2);

        // setBot: happy, same-bot no-op, unknown workspace/bot, missing botId.
        let moved = store
            .dispatch(
                &["messaging", "installations", "setBot"],
                &json!({"id": "installation_fixture_slack", "botId": "bot_fixture_chief"}),
            )
            .unwrap();
        assert_eq!(moved, json!({"ok": true}));
        let list = store
            .dispatch(&["messaging", "installations", "list"], &Value::Null)
            .unwrap();
        assert_eq!(list["installations"][0]["botId"], "bot_fixture_chief");
        let bad_ws = store
            .dispatch(
                &["messaging", "installations", "setBot"],
                &json!({"id": "installation_nope", "botId": "bot_fixture_chief"}),
            )
            .unwrap_err();
        assert_eq!(bad_ws.status, 404);
        let bad_bot = store
            .dispatch(
                &["messaging", "installations", "setBot"],
                &json!({"id": "installation_fixture_slack", "botId": "bot_fixture_peer"}),
            )
            .unwrap_err();
        assert_eq!(bad_bot.status, 404);
        let missing = store
            .dispatch(
                &["messaging", "installations", "setBot"],
                &json!({"id": "installation_fixture_slack"}),
            )
            .unwrap_err();
        assert_eq!(missing.status, 400);

        // remove: idempotent on a miss, drops installation + its identities.
        let gone = store
            .dispatch(
                &["messaging", "installations", "remove"],
                &json!({"id": "installation_nope"}),
            )
            .unwrap();
        assert_eq!(gone, json!({"ok": true}));
        let removed = store
            .dispatch(
                &["messaging", "installations", "remove"],
                &json!({"id": "installation_fixture_slack"}),
            )
            .unwrap();
        assert_eq!(removed, json!({"ok": true}));
        let status = store
            .dispatch(&["messaging", "status"], &Value::Null)
            .unwrap();
        assert_eq!(status["identities"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn link_start_and_identity_unlink_set_bot() {
        let store = store();
        let issued = store
            .dispatch(
                &["messaging", "link", "start"],
                &json!({"botId": "bot_fixture_solo"}),
            )
            .unwrap();
        let code = issued["code"].as_str().unwrap();
        assert_eq!(code.len(), 9, "{code}");
        assert_eq!(&code[4..5], "-");
        assert!(issued["expiresAt"].as_str().is_some());
        assert!(issued.get("shared").is_none());

        // Already linked (seeded chief) -> TS BAD_REQUEST message.
        let linked = store
            .dispatch(
                &["messaging", "link", "start"],
                &json!({"botId": "bot_fixture_chief"}),
            )
            .unwrap_err();
        assert_eq!((linked.code, linked.status), ("BAD_REQUEST", 400));
        assert!(
            linked.message.contains("already linked"),
            "{}",
            linked.message
        );
        let unknown = store
            .dispatch(
                &["messaging", "link", "start"],
                &json!({"botId": "bot_nope"}),
            )
            .unwrap_err();
        assert_eq!(unknown.status, 404);
        let missing = store
            .dispatch(&["messaging", "link", "start"], &json!({}))
            .unwrap_err();
        assert_eq!(missing.status, 400);

        // identities/setBot: move telegram identity chief -> solo.
        let moved = store
            .dispatch(
                &["messaging", "identities", "setBot"],
                &json!({"identityId": "identity_fixture_telegram", "botId": "bot_fixture_solo"}),
            )
            .unwrap();
        assert_eq!(moved["botId"], "bot_fixture_solo");
        assert_eq!(moved["botName"], "Solo");
        // Target now taken by another identity.
        let taken = store
            .dispatch(
                &["messaging", "identities", "setBot"],
                &json!({"identityId": "identity_fixture_slack", "botId": "bot_fixture_solo"}),
            )
            .unwrap_err();
        assert_eq!(taken.status, 400);
        let unknown_identity = store
            .dispatch(
                &["messaging", "identities", "setBot"],
                &json!({"identityId": "identity_nope", "botId": "bot_fixture_solo"}),
            )
            .unwrap_err();
        assert_eq!(unknown_identity.status, 404);

        // unlink: happy then 404 on replay/unknown.
        let unlinked = store
            .dispatch(
                &["messaging", "identities", "unlink"],
                &json!({"identityId": "identity_fixture_telegram"}),
            )
            .unwrap();
        assert_eq!(unlinked, json!({"ok": true}));
        let replay = store
            .dispatch(
                &["messaging", "identities", "unlink"],
                &json!({"identityId": "identity_fixture_telegram"}),
            )
            .unwrap_err();
        assert_eq!(replay.status, 404);
    }

    #[test]
    fn channels_respond_and_leave() {
        let store = store();
        let list = store
            .dispatch(&["messaging", "channels", "list"], &Value::Null)
            .unwrap();
        let rows = list.as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "membership_fixture_invited");
        assert_eq!(rows[0]["provider"], "slack");
        assert_eq!(rows[0]["name"], "general");
        assert_eq!(rows[0]["status"], "invited");
        assert_eq!(rows[0]["memberCount"], 1);
        assert_eq!(rows[1]["status"], "approved");

        // Respond to a non-invited membership -> NOT_FOUND (TS).
        let not_invited = store
            .dispatch(
                &["messaging", "channels", "respond"],
                &json!({"membershipId": "membership_fixture_approved", "accept": true}),
            )
            .unwrap_err();
        assert_eq!(not_invited.status, 404);
        let unknown = store
            .dispatch(
                &["messaging", "channels", "respond"],
                &json!({"membershipId": "membership_nope", "accept": true}),
            )
            .unwrap_err();
        assert_eq!(unknown.status, 404);
        let bad_input = store
            .dispatch(
                &["messaging", "channels", "respond"],
                &json!({"membershipId": "membership_fixture_invited"}),
            )
            .unwrap_err();
        assert_eq!(bad_input.status, 400);

        let approved = store
            .dispatch(
                &["messaging", "channels", "respond"],
                &json!({"membershipId": "membership_fixture_invited", "accept": true}),
            )
            .unwrap();
        assert_eq!(approved["status"], "approved");
        assert_eq!(approved["memberCount"], 1);

        let left = store
            .dispatch(
                &["messaging", "channels", "leave"],
                &json!({"membershipId": "membership_fixture_approved"}),
            )
            .unwrap();
        assert_eq!(left, json!({"ok": true}));
        let list = store
            .dispatch(&["messaging", "channels", "list"], &Value::Null)
            .unwrap();
        assert_eq!(list.as_array().unwrap()[1]["status"], "left");
        assert_eq!(list.as_array().unwrap()[1]["memberCount"], 0);
        let leave_unknown = store
            .dispatch(
                &["messaging", "channels", "leave"],
                &json!({"membershipId": "membership_nope"}),
            )
            .unwrap_err();
        assert_eq!(leave_unknown.status, 404);
    }

    #[test]
    fn connections_list_respond_revoke_and_notify() {
        let store = store();
        let list = store
            .dispatch(&["messaging", "connections", "list"], &Value::Null)
            .unwrap();
        let rows = list.as_array().unwrap();
        assert_eq!(rows.len(), 3);
        let incoming = rows
            .iter()
            .find(|row| row["id"] == "connection_fixture_pending_incoming")
            .unwrap();
        assert_eq!(incoming["incoming"], true);
        assert_eq!(incoming["botId"], "bot_fixture_chief");
        assert_eq!(incoming["peerBotName"], "Peer Bot");
        assert_eq!(incoming["peerOwnerLabel"], "Pat");
        let outgoing_pending = rows
            .iter()
            .find(|row| row["id"] == "connection_fixture_pending_outgoing")
            .unwrap();
        assert_eq!(outgoing_pending["incoming"], false);
        // Opaque until approved (TS messagingConnectionDto).
        assert_eq!(outgoing_pending["peerBotName"], "agent");
        assert_eq!(outgoing_pending["peerOwnerLabel"], "owner");

        // Only the target answers: outgoing pending -> NOT_FOUND.
        let wrong_side = store
            .dispatch(
                &["messaging", "connections", "respond"],
                &json!({"connectionId": "connection_fixture_pending_outgoing", "accept": true}),
            )
            .unwrap_err();
        assert_eq!(wrong_side.status, 404);

        // Accept incoming: approved DTO + requester notified via emulator.
        let accepted = store
            .dispatch(
                &["messaging", "connections", "respond"],
                &json!({"connectionId": "connection_fixture_pending_incoming", "accept": true}),
            )
            .unwrap();
        assert_eq!(accepted["status"], "approved");
        assert_eq!(accepted["incoming"], true);
        let sends = store.platform().recorded_sends();
        assert_eq!(sends.len(), 1);
        assert_eq!(
            sends[0]["idempotencyKey"],
            "command:connected:connection_fixture_pending_incoming"
        );
        assert_eq!(sends[0]["threadId"], "identity_fixture_peer");

        // No longer pending -> NOT_FOUND.
        let replay = store
            .dispatch(
                &["messaging", "connections", "respond"],
                &json!({"connectionId": "connection_fixture_pending_incoming", "accept": false}),
            )
            .unwrap_err();
        assert_eq!(replay.status, 404);

        // Revoke the approved outgoing connection; unknown -> 404.
        let revoked = store
            .dispatch(
                &["messaging", "connections", "revoke"],
                &json!({"connectionId": "connection_fixture_approved"}),
            )
            .unwrap();
        assert_eq!(revoked, json!({"ok": true}));
        let list = store
            .dispatch(&["messaging", "connections", "list"], &Value::Null)
            .unwrap();
        let row = list
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "connection_fixture_approved")
            .unwrap();
        assert_eq!(row["status"], "revoked");
        assert_eq!(row["peerBotName"], "agent");
        let unknown = store
            .dispatch(
                &["messaging", "connections", "revoke"],
                &json!({"connectionId": "connection_nope"}),
            )
            .unwrap_err();
        assert_eq!(unknown.status, 404);
    }

    #[test]
    fn unknown_procedure_is_typed_not_found() {
        let err = store()
            .dispatch(&["messaging", "nope"], &Value::Null)
            .unwrap_err();
        assert_eq!((err.code, err.status), ("NOT_FOUND", 404));
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/messaging/status")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"json": {}}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"]["enabled"], true);
        assert_eq!(body["json"]["providers"], json!(["slack", "telegram"]));

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/messaging/channels/leave")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"membershipId": "membership_nope"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "NOT_FOUND");
        assert_eq!(body["status"], 404);
    }
}
