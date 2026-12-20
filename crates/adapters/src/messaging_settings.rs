//! Deployment-owned messaging connections (MSG-1): the encrypted
//! `integration_provider_configs` rows for `linq` and
//! `linq-whatsapp`, ported from
//! `packages/adapters/src/messaging/deployment-messaging-settings.ts`
//! plus the two provider codecs. Both API and worker read through
//! this so pause, re-enable and credential rotation apply without a
//! restart: the row is re-read on every call and the parsed config
//! is cached per provider only while the sealed text is unchanged
//! (R9, compared by the store's ciphertext digest). A per-provider
//! lock spans each read through cache publication, so a slow older
//! lookup cannot overwrite a newer rotation.
//!
//! Error split (R7/R8): a row that opens but does not parse, or
//! names another provider, counts as absent with a provider-only
//! warning in both lookup modes; a row that cannot be opened is an
//! error for a targeted load and absent in bulk. Config types carry
//! credentials: they implement no derived `Debug`/`Serialize`, and
//! warnings name only the provider and a fixed reason kind.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use rakazo_core::messaging_connections::MessagingConnections;

use crate::messaging_rest::{
    LINQ_DESCRIPTOR, LINQ_WHATSAPP_DESCRIPTOR, MessagingCapabilities, MessagingMountOptions,
    MountedPlatform, OutboundSpec, PlatformConfig, decode_standard_webhook_secret, normalize_e164,
    normalize_whatsapp_e164, normalize_whatsapp_phone_digits, parse_whatsapp_allowed_markets,
    parse_whatsapp_allowed_recipients,
};

/// Why a targeted deployment load failed. Fixed text, no values.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum SettingsError {
    #[error("deployment messaging connection unavailable")]
    Unavailable,
}

/// The outcome of loading one provider's deployment connection.
pub enum LoadedDeployment {
    /// No row, or a row that opened but did not parse (R7). Callers
    /// fall back to the environment mount.
    Absent,
    /// A row exists with `enabled: false` (R4/R10). Carries no
    /// credentials: descriptor facts only, so a paused provider can
    /// be reported by name without exposing its secrets.
    Paused(PausedDeployment),
    /// A row exists and is enabled; the mount is built from it.
    Enabled(Box<MountedPlatform>),
}

/// Credential-free facts about a paused deployment connection.
#[derive(Clone, Debug, PartialEq)]
pub struct PausedDeployment {
    pub provider: String,
    pub capabilities: MessagingCapabilities,
    pub outbound: Option<OutboundSpec>,
    pub address: Option<String>,
}

impl PausedDeployment {
    fn from_mount(mount: &MountedPlatform) -> Self {
        Self {
            provider: mount.provider.clone(),
            capabilities: mount.capabilities,
            outbound: mount.outbound,
            address: mount.address.clone(),
        }
    }
}

/// Parsed `linq` connection JSON (R5). No `Debug`: holds secrets.
#[derive(Clone, PartialEq)]
pub struct LinqConnectionConfig {
    pub enabled: bool,
    pub api_key: String,
    pub signing_secret: String,
    pub phone_number: String,
    pub base_url: Option<String>,
}

impl std::fmt::Debug for LinqConnectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinqConnectionConfig")
            .field("enabled", &self.enabled)
            .field("api_key", &"<redacted>")
            .field("signing_secret", &"<redacted>")
            .field("phone_number", &self.phone_number)
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// Parsed `linq-whatsapp` connection JSON (R6). No `Debug`: secrets.
#[derive(Clone, PartialEq)]
pub struct LinqWhatsAppConnectionConfig {
    pub enabled: bool,
    pub api_key: String,
    pub signing_secret: String,
    pub previous_signing_secret: Option<String>,
    pub phone_number: String,
    pub allowed_markets: Vec<String>,
    pub allowed_recipients: Option<Vec<String>>,
    pub base_url: Option<String>,
}

impl std::fmt::Debug for LinqWhatsAppConnectionConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinqWhatsAppConnectionConfig")
            .field("enabled", &self.enabled)
            .field("api_key", &"<redacted>")
            .field("signing_secret", &"<redacted>")
            .field(
                "previous_signing_secret",
                &self.previous_signing_secret.as_ref().map(|_| "<redacted>"),
            )
            .field("phone_number", &self.phone_number)
            .field("allowed_markets", &self.allowed_markets)
            .field(
                "allowed_recipients",
                &self.allowed_recipients.as_ref().map(|_| "<redacted>"),
            )
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// One parsed deployment connection, either provider.
#[derive(Clone, PartialEq)]
pub enum DeploymentConfig {
    Linq(LinqConnectionConfig),
    LinqWhatsApp(LinqWhatsAppConnectionConfig),
}

impl DeploymentConfig {
    pub fn provider(&self) -> &'static str {
        match self {
            Self::Linq(_) => "linq",
            Self::LinqWhatsApp(_) => "linq-whatsapp",
        }
    }

    pub fn enabled(&self) -> bool {
        match self {
            Self::Linq(c) => c.enabled,
            Self::LinqWhatsApp(c) => c.enabled,
        }
    }
}

impl std::fmt::Debug for DeploymentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Linq(c) => f.debug_tuple("Linq").field(c).finish(),
            Self::LinqWhatsApp(c) => f.debug_tuple("LinqWhatsApp").field(c).finish(),
        }
    }
}

const MAX_SECRET_CHARS: usize = 16_384;

fn as_object(raw: &Value) -> Option<&serde_json::Map<String, Value>> {
    raw.as_object()
}

/// A trimmed 1..=16384-char string field (R5/R6 secret fields).
fn secret_field(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let value = obj.get(key)?.as_str()?.trim();
    let chars = value.chars().count();
    (1..=MAX_SECRET_CHARS)
        .contains(&chars)
        .then(|| value.to_owned())
}

/// `enabled`, defaulting true; a non-boolean is invalid (R5/R6).
fn enabled_field(obj: &serde_json::Map<String, Value>) -> Option<bool> {
    match obj.get("enabled") {
        None => Some(true),
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => None,
    }
}

/// Optional https `baseUrl` (R5/R6): must parse as a URL and use
/// https with a host; stored trimmed of trailing slashes.
fn base_url_field(obj: &serde_json::Map<String, Value>) -> Option<Option<String>> {
    match obj.get("baseUrl") {
        None => Some(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            let url = reqwest::Url::parse(trimmed).ok()?;
            if url.scheme() != "https" || url.host_str().is_none() {
                return None;
            }
            Some(Some(trimmed.trim_end_matches('/').to_owned()))
        }
        Some(_) => None,
    }
}

/// `allowedMarkets` (R6): a delimited string splits on whitespace
/// and commas; an array's elements are individual values (the TS
/// distinction). `None` is invalid (including an empty result).
fn allowed_markets_field(obj: &serde_json::Map<String, Value>) -> Option<Vec<String>> {
    match obj.get("allowedMarkets")? {
        Value::String(s) => parse_whatsapp_allowed_markets(std::slice::from_ref(s)).ok(),
        Value::Array(items) => {
            let mut markets = BTreeSet::new();
            for item in items {
                let token = item.as_str()?.trim().to_ascii_uppercase();
                if token.is_empty() {
                    continue;
                }
                if token.chars().any(|c| c.is_whitespace() || c == ',') {
                    return None;
                }
                markets.extend(parse_whatsapp_allowed_markets(&[token]).ok()?);
            }
            (!markets.is_empty()).then(|| markets.into_iter().collect())
        }
        _ => None,
    }
}

/// `allowedRecipients` (R6): optional; string splits, array elements
/// are individual numbers (canonical digits-only, as TS). An empty
/// list is valid and means no pilot restriction.
fn allowed_recipients_field(obj: &serde_json::Map<String, Value>) -> Option<Option<Vec<String>>> {
    match obj.get("allowedRecipients") {
        None => Some(None),
        Some(Value::String(s)) => Some(Some(
            parse_whatsapp_allowed_recipients(std::slice::from_ref(s)).ok()?,
        )),
        Some(Value::Array(items)) => {
            let mut recipients = BTreeSet::new();
            for item in items {
                let token = item.as_str()?.trim();
                if token.is_empty() {
                    continue;
                }
                let digits = normalize_whatsapp_phone_digits(Some(token))?;
                recipients.insert(digits);
            }
            Some(Some(recipients.into_iter().collect()))
        }
        Some(_) => None,
    }
}

fn provider_field(obj: &serde_json::Map<String, Value>, expected: &str) -> Option<()> {
    (obj.get("provider").and_then(Value::as_str) == Some(expected)).then_some(())
}

fn parse_linq(raw: &Value) -> Result<DeploymentConfig, ()> {
    let obj = as_object(raw).ok_or(())?;
    provider_field(obj, "linq").ok_or(())?;
    Ok(DeploymentConfig::Linq(LinqConnectionConfig {
        enabled: enabled_field(obj).ok_or(())?,
        api_key: secret_field(obj, "apiKey").ok_or(())?,
        signing_secret: secret_field(obj, "signingSecret").ok_or(())?,
        phone_number: normalize_e164(obj.get("phoneNumber").and_then(Value::as_str)).ok_or(())?,
        base_url: base_url_field(obj).ok_or(())?,
    }))
}

fn whatsapp_secret(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let secret = secret_field(obj, key)?;
    (decode_standard_webhook_secret(&secret).is_some()).then_some(secret)
}

fn parse_linq_whatsapp(raw: &Value) -> Result<DeploymentConfig, ()> {
    let obj = as_object(raw).ok_or(())?;
    provider_field(obj, "linq-whatsapp").ok_or(())?;
    let previous_signing_secret = match obj.get("previousSigningSecret") {
        None => None,
        Some(_) => Some(whatsapp_secret(obj, "previousSigningSecret").ok_or(())?),
    };
    Ok(DeploymentConfig::LinqWhatsApp(
        LinqWhatsAppConnectionConfig {
            enabled: enabled_field(obj).ok_or(())?,
            api_key: secret_field(obj, "apiKey").ok_or(())?,
            signing_secret: whatsapp_secret(obj, "signingSecret").ok_or(())?,
            previous_signing_secret,
            phone_number: normalize_whatsapp_e164(obj.get("phoneNumber").and_then(Value::as_str))
                .ok_or(())?,
            allowed_markets: allowed_markets_field(obj).ok_or(())?,
            allowed_recipients: allowed_recipients_field(obj).ok_or(())?,
            base_url: base_url_field(obj).ok_or(())?,
        },
    ))
}

struct LinqCodec;

impl LinqCodec {
    fn mount(config: &LinqConnectionConfig, options: &MessagingMountOptions) -> MountedPlatform {
        MountedPlatform {
            provider: "linq".into(),
            adapter_name: "linq".into(),
            capabilities: LINQ_DESCRIPTOR.capabilities,
            outbound: LINQ_DESCRIPTOR.outbound,
            address: Some(config.phone_number.clone()),
            config: PlatformConfig::Linq {
                api_key: config.api_key.clone(),
                signing_secret: config.signing_secret.clone(),
                phone_number: config.phone_number.clone(),
                base_url: options
                    .linq_base_url
                    .clone()
                    .or_else(|| config.base_url.clone()),
            },
            webhook: LINQ_DESCRIPTOR.webhook,
        }
    }
}

struct LinqWhatsAppCodec;

impl LinqWhatsAppCodec {
    fn mount(
        config: &LinqWhatsAppConnectionConfig,
        options: &MessagingMountOptions,
    ) -> MountedPlatform {
        let mut signing_secrets = vec![config.signing_secret.clone()];
        if let Some(previous) = &config.previous_signing_secret {
            signing_secrets.push(previous.clone());
        }
        MountedPlatform {
            provider: "linq-whatsapp".into(),
            adapter_name: "linq-whatsapp".into(),
            capabilities: LINQ_WHATSAPP_DESCRIPTOR.capabilities,
            outbound: LINQ_WHATSAPP_DESCRIPTOR.outbound,
            address: Some(config.phone_number.clone()),
            config: PlatformConfig::LinqWhatsApp {
                api_key: config.api_key.clone(),
                signing_secrets,
                phone_number: config.phone_number.clone(),
                allowed_markets: config.allowed_markets.clone(),
                allowed_recipients: config.allowed_recipients.clone(),
                base_url: options
                    .linq_whatsapp_base_url
                    .clone()
                    .or_else(|| config.base_url.clone()),
            },
            webhook: LINQ_WHATSAPP_DESCRIPTOR.webhook,
        }
    }
}

struct CachedConfig {
    digest: String,
    config: DeploymentConfig,
}

/// Resolves deployment-owned messaging connections (TS
/// `DeploymentMessagingSettings`), minus the write side, which the
/// operator commands own outside this package.
pub struct DeploymentMessagingSettings {
    store: Arc<dyn MessagingConnections>,
    options: MessagingMountOptions,
    cache: Mutex<HashMap<String, CachedConfig>>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl DeploymentMessagingSettings {
    pub fn new(store: Arc<dyn MessagingConnections>, options: MessagingMountOptions) -> Self {
        Self {
            store,
            options,
            cache: Mutex::new(HashMap::new()),
            locks: Mutex::new(HashMap::new()),
        }
    }

    /// Providers with a deployment codec, in mount order.
    pub fn providers(&self) -> Vec<&'static str> {
        vec!["linq", "linq-whatsapp"]
    }

    pub fn has(&self, provider: &str) -> bool {
        self.providers().contains(&provider)
    }

    fn provider_lock(&self, provider: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().expect("settings locks mutex");
        locks
            .entry(provider.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn state_for(&self, config: &DeploymentConfig) -> LoadedDeployment {
        let mount = match config {
            DeploymentConfig::Linq(c) => LinqCodec::mount(c, &self.options),
            DeploymentConfig::LinqWhatsApp(c) => LinqWhatsAppCodec::mount(c, &self.options),
        };
        if config.enabled() {
            LoadedDeployment::Enabled(Box::new(mount))
        } else {
            LoadedDeployment::Paused(PausedDeployment::from_mount(&mount))
        }
    }

    /// Loads one provider (R4/R7/R8/R9). The lock is held from the
    /// row read through cache publication, so concurrent loads of
    /// the same provider cannot publish out of order.
    pub async fn load(&self, provider: &str) -> Result<LoadedDeployment, SettingsError> {
        if !self.has(provider) {
            return Ok(LoadedDeployment::Absent);
        }
        let lock = self.provider_lock(provider);
        let _guard = lock.lock().await;
        let row = self
            .store
            .provider_config(provider)
            .await
            .map_err(|_| SettingsError::Unavailable)?;
        let Some(row) = row else {
            self.cache
                .lock()
                .expect("settings cache mutex")
                .remove(provider);
            return Ok(LoadedDeployment::Absent);
        };
        {
            let cache = self.cache.lock().expect("settings cache mutex");
            if let Some(cached) = cache.get(provider)
                && cached.digest == row.ciphertext_digest
            {
                return Ok(self.state_for(&cached.config));
            }
        }
        let raw: Value = match serde_json::from_str(&row.plaintext) {
            Ok(raw) => raw,
            Err(_) => {
                tracing::warn!(
                    provider = %provider,
                    reason = "invalid_json",
                    "deployment messaging configuration unreadable"
                );
                return Ok(LoadedDeployment::Absent);
            }
        };
        let parsed = match provider {
            "linq" => parse_linq(&raw),
            "linq-whatsapp" => parse_linq_whatsapp(&raw),
            _ => unreachable!("codec checked by has()"),
        };
        let config = match parsed {
            Ok(config) if config.provider() == provider => config,
            _ => {
                tracing::warn!(
                    provider = %provider,
                    reason = "invalid_config",
                    "deployment messaging configuration unreadable"
                );
                return Ok(LoadedDeployment::Absent);
            }
        };
        let state = self.state_for(&config);
        self.cache.lock().expect("settings cache mutex").insert(
            provider.to_owned(),
            CachedConfig {
                digest: row.ciphertext_digest,
                config,
            },
        );
        Ok(state)
    }

    /// Loads every codec provider (R8): a provider that cannot be
    /// opened counts as absent with a provider-only warning.
    pub async fn load_all(&self) -> BTreeMap<String, LoadedDeployment> {
        let mut loaded = BTreeMap::new();
        for provider in self.providers() {
            let entry = match self.load(provider).await {
                Ok(entry) => entry,
                Err(_) => {
                    tracing::warn!(
                        provider = %provider,
                        reason = "unavailable",
                        "deployment messaging configuration load failed"
                    );
                    LoadedDeployment::Absent
                }
            };
            loaded.insert(provider.to_owned(), entry);
        }
        loaded
    }
}
