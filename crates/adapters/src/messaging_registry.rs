//! The platform registry (MSG-1): one answer, for the API and the
//! worker alike, to "which chat platforms are connected now, what
//! can each do, under which address, and with which credentials".
//! It composes the three TS sources:
//! `messaging-platforms.ts` (environment mounts),
//! `deployment-messaging-surface.ts` + `deployment-messaging-settings.ts`
//! (encrypted deployment connections replacing env mounts), and
//! `messaging-composition.ts` + `installed-messaging-surface.ts`
//! (Slack workspace mode, R11–R15).
//!
//! `platforms()` returns credential-free descriptors; only
//! `platform()`/`resolve_thread()` hand out mounts with secrets, and
//! `Paused` carries none. Telegram link addresses resolve through
//! the fixed Bot API origin (R19): lookups are cached per bot,
//! failures keep no address, and nothing in this path logs a URL
//! (it contains the bot token).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde_json::Value;

use rakazo_core::messaging_connections::{
    MessagingConnections, MessagingInstallationRecord, MessagingInstallationSummary,
};

use crate::messaging_rest::{
    MessagingCapabilities, MessagingEnvironment, MessagingMountOptions, MountedPlatform,
    OutboundSpec, PlatformConfig, SLACK_DESCRIPTOR, clean_env, is_whatsapp_recipient_eligible,
    messaging_platforms_from_env, telegram_link_address,
};
use crate::messaging_settings::{DeploymentMessagingSettings, LoadedDeployment, PausedDeployment};

/// Slack workspace-install callback path under `API_URL` (R11).
pub const SLACK_INSTALL_CALLBACK_PATH: &str = "/api/v1/messaging/install/slack/callback";

/// Fixed Telegram Bot API origin for `getMe` (R19). Production never
/// leaves it; tests point `telegram_base_url` at a loopback server.
const TELEGRAM_API_ORIGIN: &str = "https://api.telegram.org";

/// How a registry lookup failed. Messages are fixed strings (the
/// TS wording where TS specifies it); no variant carries a stored
/// value, so formatting an error can never leak a credential.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// Startup configuration is invalid (R3/R11 exact messages).
    #[error("{0}")]
    InvalidConfig(String),
    /// The connection store failed.
    #[error("messaging registry unavailable")]
    Unavailable,
    /// No active installation answers for this caller (R15).
    #[error("Messaging workspace unavailable")]
    WorkspaceUnavailable,
    /// The provider's deployment connection is paused (R10).
    #[error("messaging provider {provider} is paused")]
    Paused { provider: String },
    /// No mount exists for this provider.
    #[error("unknown messaging provider {provider}")]
    UnknownProvider { provider: String },
    /// The thread id is malformed for its namespace (R14).
    #[error("{0}")]
    InvalidThread(String),
}

/// Slack workspace mode (R11): the OAuth install trio plus the API
/// origin. Secrets print redacted.
pub struct SlackWorkspaceMode {
    pub client_id: String,
    client_secret: String,
    signing_secret: String,
    pub api_url: String,
    pub redirect_uri: String,
}

impl SlackWorkspaceMode {
    pub fn client_secret(&self) -> &str {
        &self.client_secret
    }

    pub fn signing_secret(&self) -> &str {
        &self.signing_secret
    }
}

impl std::fmt::Debug for SlackWorkspaceMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlackWorkspaceMode")
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("signing_secret", &"<redacted>")
            .field("api_url", &self.api_url)
            .field("redirect_uri", &self.redirect_uri)
            .finish()
    }
}

/// Credential-free platform descriptor (TS
/// `MessagingPlatformDescriptor`): what `platforms()` reports.
#[derive(Clone, Debug, PartialEq)]
pub struct PlatformInfo {
    pub provider: String,
    pub capabilities: MessagingCapabilities,
    pub outbound: Option<OutboundSpec>,
    pub address: Option<String>,
}

impl PlatformInfo {
    fn from_mount(mount: &MountedPlatform) -> Self {
        Self {
            provider: mount.provider.clone(),
            capabilities: mount.capabilities,
            outbound: mount.outbound,
            address: mount.address.clone(),
        }
    }

    fn slack_workspace() -> Self {
        Self {
            provider: "slack".into(),
            capabilities: SLACK_DESCRIPTOR.capabilities,
            outbound: SLACK_DESCRIPTOR.outbound,
            address: None,
        }
    }
}

/// One provider answered by name (R10).
pub enum ResolvedPlatform {
    /// A live mount with credentials, for authorized resolution.
    Mounted(Box<MountedPlatform>),
    /// A paused deployment connection; descriptor facts only.
    Paused(PausedDeployment),
    /// Slack in workspace mode: listed with Slack's capabilities,
    /// but there is no deployment mount; sends go through
    /// `resolve_thread` installations.
    SlackWorkspace(PlatformInfo),
    /// Nothing mounted under this provider.
    Unknown,
}

/// A thread id resolved to the mount and native id that answer it.
pub struct ResolvedThread {
    pub provider: String,
    /// The id in the answering adapter's own namespace (R17).
    pub native_thread_id: String,
    pub mount: Box<MountedPlatform>,
    /// The Slack installation behind a workspace thread (R14/R15).
    pub installation: Option<Box<MessagingInstallationRecord>>,
}

/// Provider segment of a thread id: text before the first `:`, then
/// before the first `~` (R16; `slack~<installationId>:…` → `slack`).
pub fn provider_of_thread_id(thread_id: &str) -> &str {
    let before_colon = thread_id.split(':').next().unwrap_or("");
    before_colon.split('~').next().unwrap_or("")
}

/// Rakazo thread id → the id the mount's adapter expects (R17).
/// Ids without the provider prefix pass unchanged.
pub fn to_adapter_thread_id(mount: &MountedPlatform, thread_id: &str) -> String {
    if mount.adapter_name == mount.provider {
        return thread_id.to_owned();
    }
    let prefix = format!("{}:", mount.provider);
    match thread_id.strip_prefix(&prefix) {
        Some(rest) => format!("{}:{rest}", mount.adapter_name),
        None => thread_id.to_owned(),
    }
}

/// Adapter-native thread id → Rakazo thread id (R17).
pub fn to_provider_thread_id(mount: &MountedPlatform, thread_id: &str) -> String {
    if mount.adapter_name == mount.provider {
        return thread_id.to_owned();
    }
    let prefix = format!("{}:", mount.adapter_name);
    match thread_id.strip_prefix(&prefix) {
        Some(rest) => format!("{}:{rest}", mount.provider),
        None => thread_id.to_owned(),
    }
}

#[derive(Default)]
struct TelegramIdentityState {
    address: Option<String>,
    next_lookup_at: Option<Instant>,
}

/// Composes env mounts, deployment connections and Slack workspace
/// mode behind one credential-aware resolution API. Constructed
/// from the raw environment map and a `MessagingConnections` store;
/// construction fails fast on invalid configuration (R3/R11), the
/// way TS composition throws at startup.
pub struct MessagingRegistry {
    env_mounts: Vec<MountedPlatform>,
    options: MessagingMountOptions,
    settings: Arc<DeploymentMessagingSettings>,
    store: Arc<dyn MessagingConnections>,
    slack_workspace: Option<SlackWorkspaceMode>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
    telegram_identities: Mutex<HashMap<String, Arc<tokio::sync::Mutex<TelegramIdentityState>>>>,
    http: reqwest::Client,
}

impl MessagingRegistry {
    /// Builds the registry from raw environment variables (the same
    /// map `MessagingEnvironment::from_map` reads) plus mount
    /// options and the connection store.
    pub fn new(
        source: &BTreeMap<String, String>,
        options: MessagingMountOptions,
        store: Arc<dyn MessagingConnections>,
    ) -> Result<Self, RegistryError> {
        let env = MessagingEnvironment::from_map(source, None)
            .map_err(|e| RegistryError::InvalidConfig(e.to_string()))?;
        let env_mounts = messaging_platforms_from_env(&env, &options)
            .map_err(|e| RegistryError::InvalidConfig(e.to_string()))?;
        let slack_workspace = slack_workspace_mode(source, env.api_url.as_deref())?;
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| RegistryError::Unavailable)?;
        let settings = Arc::new(DeploymentMessagingSettings::new(
            store.clone(),
            options.clone(),
        ));
        Ok(Self {
            env_mounts,
            options,
            settings,
            store,
            slack_workspace,
            clock: Arc::new(Instant::now),
            telegram_identities: Mutex::new(HashMap::new()),
            http,
        })
    }

    /// Test seam: inject the clock the Telegram identity cache reads.
    pub fn with_link_clock(mut self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn settings(&self) -> &DeploymentMessagingSettings {
        &self.settings
    }

    /// The environment mounts as configured, before deployment
    /// connections override any of them (R10).
    pub fn environment_mounts(&self) -> &[MountedPlatform] {
        &self.env_mounts
    }

    pub fn slack_workspace(&self) -> Option<&SlackWorkspaceMode> {
        self.slack_workspace.as_ref()
    }

    /// Effective mounts: env mounts minus providers a deployment
    /// row overrides (enabled or paused, R10) and minus static
    /// slack in workspace mode (R12), plus enabled DB mounts in
    /// codec order.
    async fn effective_mounts(&self) -> Vec<MountedPlatform> {
        let loaded = self.settings.load_all().await;
        let overridden: HashSet<&str> = loaded
            .iter()
            .filter(|(_, state)| !matches!(state, LoadedDeployment::Absent))
            .map(|(provider, _)| provider.as_str())
            .collect();
        let mut mounts: Vec<MountedPlatform> = self
            .env_mounts
            .iter()
            .filter(|m| !overridden.contains(m.provider.as_str()))
            .filter(|m| !(self.slack_workspace.is_some() && m.provider == "slack"))
            .cloned()
            .collect();
        for provider in self.settings.providers() {
            if let Some(LoadedDeployment::Enabled(mount)) = loaded.get(provider) {
                mounts.push((**mount).clone());
            }
        }
        mounts
    }

    /// Listed platforms in mount order (R10/R12): env mounts, DB
    /// mounts replacing their env counterparts, then the slack
    /// workspace descriptor last in workspace mode. Credential-free.
    pub async fn platforms(&self) -> Vec<PlatformInfo> {
        let mut infos: Vec<PlatformInfo> = self
            .effective_mounts()
            .await
            .iter()
            .map(PlatformInfo::from_mount)
            .collect();
        if self.slack_workspace.is_some() {
            infos.push(PlatformInfo::slack_workspace());
        }
        infos
    }

    /// One provider by name (R10): a deployment row wins over the
    /// env mount, paused suppresses the fallback, absent falls back.
    pub async fn platform(&self, provider: &str) -> Result<ResolvedPlatform, RegistryError> {
        if provider == "slack" && self.slack_workspace.is_some() {
            return Ok(ResolvedPlatform::SlackWorkspace(
                PlatformInfo::slack_workspace(),
            ));
        }
        if self.settings.has(provider) {
            match self
                .settings
                .load(provider)
                .await
                .map_err(|_| RegistryError::Unavailable)?
            {
                LoadedDeployment::Enabled(mount) => return Ok(ResolvedPlatform::Mounted(mount)),
                LoadedDeployment::Paused(paused) => return Ok(ResolvedPlatform::Paused(paused)),
                LoadedDeployment::Absent => {}
            }
        }
        match self.env_mounts.iter().find(|m| m.provider == provider) {
            Some(mount) => Ok(ResolvedPlatform::Mounted(Box::new(mount.clone()))),
            None => Ok(ResolvedPlatform::Unknown),
        }
    }

    /// Resolves a Rakazo thread id to its answering mount and
    /// native id (R14–R17). `space_id` scopes Slack workspace
    /// installations to the caller's space (R15).
    pub async fn resolve_thread(
        &self,
        thread_id: &str,
        space_id: Option<&str>,
    ) -> Result<ResolvedThread, RegistryError> {
        let provider = provider_of_thread_id(thread_id).to_owned();
        if provider == "slack" && self.slack_workspace.is_some() {
            return self.resolve_slack_thread(thread_id, space_id).await;
        }
        if self.settings.has(&provider) {
            match self
                .settings
                .load(&provider)
                .await
                .map_err(|_| RegistryError::Unavailable)?
            {
                LoadedDeployment::Enabled(mount) => {
                    let native = to_adapter_thread_id(&mount, thread_id);
                    return Ok(ResolvedThread {
                        provider,
                        native_thread_id: native,
                        mount,
                        installation: None,
                    });
                }
                LoadedDeployment::Paused(_) => {
                    return Err(RegistryError::Paused { provider });
                }
                LoadedDeployment::Absent => {}
            }
        }
        let mount = self
            .env_mounts
            .iter()
            .find(|m| m.provider == provider)
            .cloned()
            .ok_or_else(|| RegistryError::UnknownProvider {
                provider: provider.clone(),
            })?;
        let native = to_adapter_thread_id(&mount, thread_id);
        Ok(ResolvedThread {
            provider,
            native_thread_id: native,
            mount: Box::new(mount),
            installation: None,
        })
    }

    async fn resolve_slack_thread(
        &self,
        thread_id: &str,
        space_id: Option<&str>,
    ) -> Result<ResolvedThread, RegistryError> {
        if thread_id.starts_with("slack:") {
            return Err(RegistryError::InvalidThread(
                "Workspace-scoped messaging thread required".into(),
            ));
        }
        let invalid = || RegistryError::InvalidThread("Invalid messaging thread".into());
        let rest = thread_id.strip_prefix("slack~").ok_or_else(invalid)?;
        let separator = rest.find(':').ok_or_else(invalid)?;
        let installation_id = &rest[..separator];
        if installation_id.is_empty() {
            return Err(invalid());
        }
        let installation = self
            .store
            .installation_by_id(installation_id, "slack", space_id)
            .await
            .map_err(|_| RegistryError::Unavailable)?
            .ok_or(RegistryError::WorkspaceUnavailable)?;
        let mode = self
            .slack_workspace
            .as_ref()
            .expect("workspace mode checked by caller");
        let mount = MountedPlatform {
            provider: "slack".into(),
            adapter_name: "slack".into(),
            capabilities: SLACK_DESCRIPTOR.capabilities,
            outbound: SLACK_DESCRIPTOR.outbound,
            address: None,
            config: PlatformConfig::Slack {
                bot_token: installation.credential.clone(),
                signing_secret: mode.signing_secret.clone(),
            },
            webhook: SLACK_DESCRIPTOR.webhook,
        };
        let native = format!("slack{}", &thread_id[("slack~".len() + separator)..]);
        Ok(ResolvedThread {
            provider: "slack".into(),
            native_thread_id: native,
            mount: Box::new(mount),
            installation: Some(Box::new(installation)),
        })
    }

    /// Public addresses by provider (R18): line numbers for
    /// sendblue/linq/linq-whatsapp, `@username` for Telegram via
    /// `getMe` (R19). Providers without an address are omitted.
    pub async fn addresses(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        for mount in self.effective_mounts().await {
            let address = if mount.adapter_name == "telegram" {
                self.telegram_link_address(&mount).await
            } else {
                mount.address.clone()
            };
            if let Some(address) = address {
                out.insert(mount.provider.clone(), address);
            }
        }
        out
    }

    /// The Telegram `@username` for one mount, cached per bot:
    /// reused for 300 s after a success, retried after 30 s of
    /// failure, one lookup at a time, 10 s deadline (R19). A
    /// failure keeps no address. Errors are swallowed to `None`:
    /// the request URL carries the bot token and never surfaces.
    async fn telegram_link_address(&self, mount: &MountedPlatform) -> Option<String> {
        let PlatformConfig::Telegram { bot_token, .. } = &mount.config else {
            return None;
        };
        let state = {
            let mut identities = self
                .telegram_identities
                .lock()
                .expect("telegram identity map mutex");
            identities
                .entry(mount.provider.clone())
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Mutex::new(TelegramIdentityState::default()))
                })
                .clone()
        };
        let mut guard = state.lock().await;
        let now = (self.clock)();
        if let Some(until) = guard.next_lookup_at
            && now < until
        {
            return guard.address.clone();
        }
        let base = self
            .options
            .telegram_base_url
            .as_deref()
            .unwrap_or(TELEGRAM_API_ORIGIN)
            .trim_end_matches('/');
        let url = format!("{base}/bot{bot_token}/getMe");
        let fetched = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(10))
            .send()
            .await;
        let address = match fetched {
            Ok(response) if response.status().is_success() => {
                let body: Value = response.json().await.unwrap_or(Value::Null);
                body.get("result")
                    .and_then(|r| r.get("username"))
                    .and_then(Value::as_str)
                    .and_then(|u| telegram_link_address(Some(u)))
            }
            _ => None,
        };
        let ttl = if address.is_some() { 300 } else { 30 };
        guard.address = address.clone();
        guard.next_lookup_at = Some(now + Duration::from_secs(ttl));
        address
    }

    /// Whether a direct send may be queued for `provider` (R20):
    /// true except linq-whatsapp, which needs an eligible market
    /// and, when configured, an allowed recipient. A paused or
    /// unreadable deployment provider answers true; the send
    /// itself is held or fails at execution time.
    pub async fn can_send_direct(
        &self,
        provider: &str,
        address: &str,
        _last_inbound_at: Option<DateTime<Utc>>,
    ) -> bool {
        if self.settings.has(provider) {
            match self.settings.load(provider).await {
                Ok(LoadedDeployment::Enabled(mount)) => {
                    return direct_eligible(&mount, address);
                }
                Ok(LoadedDeployment::Paused(_)) => return true,
                Ok(LoadedDeployment::Absent) => {}
                Err(_) => return true,
            }
        }
        match self.env_mounts.iter().find(|m| m.provider == provider) {
            Some(mount) => direct_eligible(mount, address),
            None => true,
        }
    }

    /// The active installation with this id, scoped to the provider
    /// and caller space (R13/R15), credential opened. The sender's
    /// authorized resolution path; `None` when nothing eligible
    /// matches.
    pub async fn installation_by_id(
        &self,
        id: &str,
        provider: &str,
        space_id: Option<&str>,
    ) -> Result<Option<MessagingInstallationRecord>, RegistryError> {
        self.store
            .installation_by_id(id, provider, space_id)
            .await
            .map_err(|_| RegistryError::Unavailable)
    }

    /// The active installation for (`provider`, `workspace_id`),
    /// scoped as [`Self::installation_by_id`].
    pub async fn installation_by_workspace(
        &self,
        provider: &str,
        workspace_id: &str,
        space_id: Option<&str>,
    ) -> Result<Option<MessagingInstallationRecord>, RegistryError> {
        self.store
            .installation_by_workspace(provider, workspace_id, space_id)
            .await
            .map_err(|_| RegistryError::Unavailable)
    }

    /// Every Slack workspace installation row (R12's listing side),
    /// oldest first. Empty outside workspace mode.
    pub async fn slack_workspaces(
        &self,
    ) -> Result<Vec<MessagingInstallationSummary>, RegistryError> {
        if self.slack_workspace.is_none() {
            return Ok(Vec::new());
        }
        self.store
            .installations("slack")
            .await
            .map_err(|_| RegistryError::Unavailable)
    }

    /// Whether the messaging surface is enabled at all (R21),
    /// judged on the effective platform list: with open sign-up the
    /// deployment needs a configured model, without it any mounted
    /// platform (workspace slack included) enables the surface.
    pub async fn surface_enabled(
        &self,
        deployment_model_configured: bool,
        open_signup: bool,
    ) -> bool {
        if self.platforms().await.is_empty() {
            return false;
        }
        if open_signup {
            deployment_model_configured
        } else {
            true
        }
    }
}

fn direct_eligible(mount: &MountedPlatform, address: &str) -> bool {
    let PlatformConfig::LinqWhatsApp {
        allowed_markets,
        allowed_recipients,
        ..
    } = &mount.config
    else {
        return true;
    };
    let markets: BTreeSet<String> = allowed_markets.iter().cloned().collect();
    let recipients: Option<BTreeSet<String>> = allowed_recipients
        .as_ref()
        .filter(|list| !list.is_empty())
        .map(|list| list.iter().cloned().collect());
    is_whatsapp_recipient_eligible(address, Some("phone_number"), &markets, recipients.as_ref())
}

/// R11: workspace mode needs all four settings; the id or the
/// secret set with anything missing stops the process. Whitespace
/// counts as unset (trimmed, blank is unset, R1).
fn slack_workspace_mode(
    source: &BTreeMap<String, String>,
    api_url: Option<&str>,
) -> Result<Option<SlackWorkspaceMode>, RegistryError> {
    let read = |name: &str| clean_env(source.get(name).map(String::as_str));
    let client_id = read("SLACK_CLIENT_ID");
    let client_secret = read("SLACK_CLIENT_SECRET");
    let signing_secret = read("SLACK_SIGNING_SECRET");
    let api_url = clean_env(api_url);
    let any_partial = client_id.is_some() || client_secret.is_some();
    let complete = match (client_id, client_secret, signing_secret, api_url) {
        (Some(id), Some(secret), Some(signing), Some(api)) => Some((id, secret, signing, api)),
        _ => None,
    };
    match complete {
        Some((client_id, client_secret, signing_secret, api_url)) => {
            let api_url = api_url.trim_end_matches('/');
            Ok(Some(SlackWorkspaceMode {
                redirect_uri: format!("{api_url}{SLACK_INSTALL_CALLBACK_PATH}"),
                api_url: api_url.to_owned(),
                client_id,
                client_secret,
                signing_secret,
            }))
        }
        None if any_partial => Err(RegistryError::InvalidConfig(
            "Slack workspace installs require client ID, client secret, signing secret and API_URL"
                .into(),
        )),
        None => Ok(None),
    }
}
