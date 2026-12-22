//! The deployment webhook registry (TS
//! `DeploymentMessagingSurface` resolution plus the
//! environment fallback platforms): paused deployment
//! configs first, then workspace-mode Slack, then the
//! environment platforms. Split out of
//! `messaging_webhooks.rs` at the ratchet boundary.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use sqlx::PgPool;

use rakazo_adapters::messaging_receive::{PlatformConfig, PlatformFamily, SinkFailure};
use rakazo_adapters::object_storage::BoxFuture;

use crate::messaging_webhooks::{ResolvedPlatform, WebhookRegistry};

/// Slack bot user ids by token (`auth.test`), learned
/// once per token (W10 own-message and mention checks).
pub struct SlackBotIds {
    client: reqwest::Client,
    cache: StdMutex<HashMap<String, Option<String>>>,
}

impl SlackBotIds {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            cache: StdMutex::new(HashMap::new()),
        }
    }

    pub async fn resolve(&self, token: &str) -> Option<String> {
        if let Some(cached) = self.cache.lock().expect("bot id cache").get(token) {
            return cached.clone();
        }
        let learned = match self
            .client
            .get("https://slack.com/api/auth.test")
            .bearer_auth(token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) => match response.json::<serde_json::Value>().await {
                Ok(body) if body.get("ok").and_then(serde_json::Value::as_bool) == Some(true) => {
                    body.get("user_id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                }
                _ => None,
            },
            Err(_) => None,
        };
        self.cache
            .lock()
            .expect("bot id cache")
            .insert(token.to_owned(), learned.clone());
        learned
    }
}

impl Default for SlackBotIds {
    fn default() -> Self {
        Self::new()
    }
}

type BotIdentity = (String, Option<String>);
/// Telegram bot identities by token (`getMe`), learned
/// once per token (departure and mention checks).
pub struct TelegramBotIdentities {
    client: reqwest::Client,
    cache: StdMutex<HashMap<String, Option<BotIdentity>>>,
}

impl TelegramBotIdentities {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
            cache: StdMutex::new(HashMap::new()),
        }
    }

    pub async fn resolve(&self, token: &str) -> Option<(String, Option<String>)> {
        if let Some(cached) = self.cache.lock().expect("bot identity cache").get(token) {
            return cached.clone();
        }
        let learned = match self
            .client
            .get(format!("https://api.telegram.org/bot{token}/getMe"))
            .timeout(Duration::from_secs(10))
            .send()
            .await
        {
            Ok(response) => match response.json::<serde_json::Value>().await {
                Ok(body) => {
                    let result = body.get("result");
                    let id = result
                        .and_then(|r| r.get("id"))
                        .and_then(serde_json::Value::as_i64)
                        .map(|id| id.to_string());
                    let username = result
                        .and_then(|r| r.get("username"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned);
                    id.map(|id| (id, username))
                }
                Err(_) => None,
            },
            Err(_) => None,
        };
        self.cache
            .lock()
            .expect("bot identity cache")
            .insert(token.to_owned(), learned.clone());
        learned
    }
}

impl Default for TelegramBotIdentities {
    fn default() -> Self {
        Self::new()
    }
}

/// The deployment registry: paused deployment configs
/// first, then workspace-mode Slack, then the
/// environment platforms (TS composition order).
pub struct EnvWebhookRegistry {
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) pool: Option<PgPool>,
    pub(crate) secret_key: Option<String>,
    pub(crate) slack_bots: Arc<SlackBotIds>,
    pub(crate) telegram_bots: Arc<TelegramBotIdentities>,
}

impl EnvWebhookRegistry {
    pub fn new(
        env: BTreeMap<String, String>,
        pool: Option<PgPool>,
        secret_key: Option<String>,
    ) -> Self {
        Self {
            env,
            pool,
            secret_key,
            slack_bots: Arc::new(SlackBotIds::new()),
            telegram_bots: Arc::new(TelegramBotIdentities::new()),
        }
    }

    fn env_nonempty(&self, name: &str) -> Option<String> {
        self.env
            .get(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    }

    /// Deployment rows `messaging-{provider}` with
    /// `enabled: false` pause the provider (TS
    /// `DeploymentMessagingSettings.load`).
    async fn deployment_paused(&self, provider: &str) -> bool {
        let Some(pool) = &self.pool else {
            return false;
        };
        let row_id = format!("messaging-{provider}");
        let Ok(ciphertext) = sqlx::query_scalar::<_, String>(
            "SELECT ciphertext FROM integration_provider_configs WHERE id = $1",
        )
        .bind(&row_id)
        .fetch_optional(pool)
        .await
        else {
            return false;
        };
        let Some(ciphertext) = ciphertext else {
            return false;
        };
        let key = match &self.secret_key {
            Some(key) => key.clone(),
            None => match std::env::var("BETTER_AUTH_SECRET") {
                Ok(key) if !key.trim().is_empty() => key,
                _ => return false,
            },
        };
        let plaintext = if let Some(plain) = ciphertext.strip_prefix("plain:") {
            plain.to_owned()
        } else {
            match rakazo_auth::secret_seal::open_secret(&key, &row_id, &ciphertext) {
                Ok(plain) => plain,
                Err(_) => return false,
            }
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&plaintext) else {
            return false;
        };
        value.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
    }

    async fn slack_config(&self) -> Option<PlatformConfig> {
        let signing_secret = self.env_nonempty("SLACK_SIGNING_SECRET")?;
        let install_configured = self.env_nonempty("SLACK_CLIENT_ID").is_some()
            && self.env_nonempty("SLACK_CLIENT_SECRET").is_some();
        if install_configured {
            return Some(PlatformConfig {
                provider: "slack".into(),
                adapter_name: "slack".into(),
                family: PlatformFamily::Slack,
                groups_enabled: true,
                workspace_mode: true,
                signing_secret: Some(signing_secret),
                webhook_secret: None,
                bot_token: None,
                bot_username: None,
                bot_user_id: None,
                bot_id: None,
                options: Default::default(),
            });
        }
        let bot_token = self.env_nonempty("SLACK_BOT_TOKEN")?;
        let bot_id = self.slack_bots.resolve(&bot_token).await;
        Some(PlatformConfig {
            provider: "slack".into(),
            adapter_name: "slack".into(),
            family: PlatformFamily::Slack,
            groups_enabled: true,
            workspace_mode: false,
            signing_secret: Some(signing_secret),
            webhook_secret: None,
            bot_token: Some(bot_token),
            bot_username: None,
            bot_user_id: None,
            bot_id,
            options: Default::default(),
        })
    }

    async fn telegram_config(
        &self,
        provider: &str,
        bot_token: String,
        webhook_secret: String,
    ) -> Result<Option<PlatformConfig>, SinkFailure> {
        let groups_enabled = rakazo_adapters::messaging_rest::telegram_groups_enabled(
            self.env_nonempty("TELEGRAM_GROUPS").as_deref(),
        )
        .map_err(|error| SinkFailure(error.to_string()))?;
        let (bot_user_id, bot_username) = self
            .telegram_bots
            .resolve(&bot_token)
            .await
            .map(|(id, username)| (Some(id), username))
            .unwrap_or((None, None));
        Ok(Some(PlatformConfig {
            provider: provider.to_owned(),
            adapter_name: "telegram".into(),
            family: PlatformFamily::Telegram,
            groups_enabled,
            workspace_mode: false,
            signing_secret: None,
            webhook_secret: Some(webhook_secret),
            bot_token: Some(bot_token),
            bot_username,
            bot_user_id,
            bot_id: None,
            options: Default::default(),
        }))
    }

    /// Every mounted Telegram bot for polling (MSG-13): the
    /// plain bot plus the named `TELEGRAM_BOT_TOKEN_<NAME>`
    /// bots, each with its secret.
    pub(crate) async fn telegram_platforms(&self) -> Vec<PlatformConfig> {
        let mut platforms = Vec::new();
        if let (Some(token), Some(secret)) = (
            self.env_nonempty("TELEGRAM_BOT_TOKEN"),
            self.env_nonempty("TELEGRAM_WEBHOOK_SECRET_TOKEN"),
        ) && let Ok(Some(config)) = self.telegram_config("telegram", token, secret).await
        {
            platforms.push(config);
        }
        for bot in rakazo_adapters::messaging_rest::telegram_bots_from_env(&self.env) {
            let provider = format!("telegram-{}", bot.name);
            if let Ok(Some(config)) = self
                .telegram_config(&provider, bot.bot_token, bot.webhook_secret)
                .await
            {
                platforms.push(config);
            }
        }
        platforms
    }

    /// Photon receiving facts (MSG-30 V4/V7): the
    /// default project mounts with its project id and
    /// secret present; a named project mounts unless
    /// it reuses the default project id (the mount
    /// list skips it the same way). The webhook secret
    /// is optional here; without one the decoder
    /// refuses as the vendor adapter does.
    fn photon_config(&self, provider: &str) -> Option<PlatformConfig> {
        let webhook_secret = if provider == "photon" {
            if self.env_nonempty("PHOTON_PROJECT_ID").is_none()
                || self.env_nonempty("PHOTON_PROJECT_SECRET").is_none()
            {
                return None;
            }
            self.env_nonempty("PHOTON_WEBHOOK_SECRET")
        } else {
            let name = provider.strip_prefix("photon-")?;
            let projects = rakazo_adapters::messaging_rest::photon_projects_from_env(&self.env);
            let project = projects.iter().find(|project| project.name == name)?;
            let default_id = if self.env_nonempty("PHOTON_PROJECT_ID").is_some()
                && self.env_nonempty("PHOTON_PROJECT_SECRET").is_some()
            {
                self.env_nonempty("PHOTON_PROJECT_ID")
            } else {
                None
            };
            if default_id.as_deref() == Some(project.project_id.as_str()) {
                return None;
            }
            project.webhook_secret.clone()
        };
        let mut options = BTreeMap::new();
        if let Some(secret) = webhook_secret {
            options.insert("photonWebhookSecret".to_owned(), secret);
        }
        Some(PlatformConfig {
            provider: provider.to_owned(),
            adapter_name: "imessage".into(),
            family: PlatformFamily::Photon,
            groups_enabled: false,
            workspace_mode: false,
            signing_secret: None,
            webhook_secret: None,
            bot_token: None,
            bot_username: None,
            bot_user_id: None,
            bot_id: None,
            options,
        })
    }

    fn other_config(&self, provider: &str) -> Option<PlatformConfig> {
        let descriptor = rakazo_adapters::messaging_rest::descriptor(provider)?;
        if descriptor.named != rakazo_adapters::messaging_rest::NamedShape::None {
            return None;
        }
        let configured = descriptor
            .required_options()
            .iter()
            .all(|name| self.env_nonempty(name).is_some());
        if !configured {
            return None;
        }
        let family = match provider {
            "whatsapp" => PlatformFamily::WhatsApp,
            "sendblue" => PlatformFamily::Sendblue,
            "linq" => PlatformFamily::Linq,
            "linq-whatsapp" => PlatformFamily::LinqWhatsApp,
            "lark" => PlatformFamily::Lark,
            "teams" => PlatformFamily::Teams,
            _ => PlatformFamily::Other,
        };
        let options: std::collections::BTreeMap<String, String> = descriptor
            .env
            .iter()
            .filter_map(|(name, binding)| {
                let env_name = match binding {
                    rakazo_adapters::messaging_rest::EnvBinding::Var { name, .. } => *name,
                    rakazo_adapters::messaging_rest::EnvBinding::Reader(_) => return None,
                };
                self.env_nonempty(env_name)
                    .map(|value| (name.to_string(), value))
            })
            .collect();
        Some(PlatformConfig {
            provider: provider.to_owned(),
            adapter_name: provider.to_owned(),
            family,
            groups_enabled: true,
            workspace_mode: false,
            signing_secret: None,
            webhook_secret: None,
            bot_token: None,
            bot_username: None,
            bot_user_id: None,
            bot_id: None,
            options,
        })
    }
}

impl WebhookRegistry for EnvWebhookRegistry {
    fn resolve<'a>(
        &'a self,
        provider: &'a str,
    ) -> BoxFuture<'a, Result<Option<ResolvedPlatform>, SinkFailure>> {
        Box::pin(async move {
            if self.deployment_paused(provider).await {
                return Ok(Some(ResolvedPlatform::Paused));
            }
            let config = match provider {
                "slack" => self.slack_config().await,
                "telegram" => {
                    match (
                        self.env_nonempty("TELEGRAM_BOT_TOKEN"),
                        self.env_nonempty("TELEGRAM_WEBHOOK_SECRET_TOKEN"),
                    ) {
                        (Some(token), Some(secret)) => {
                            return Ok(self
                                .telegram_config("telegram", token, secret)
                                .await?
                                .map(|config| ResolvedPlatform::Platform(Box::new(config))));
                        }
                        _ => None,
                    }
                }
                named if named.starts_with("telegram-") => {
                    let name = &named["telegram-".len()..];
                    let bots = rakazo_adapters::messaging_rest::telegram_bots_from_env(&self.env);
                    match bots.iter().find(|bot| bot.name == name) {
                        Some(bot) => {
                            return Ok(self
                                .telegram_config(
                                    named,
                                    bot.bot_token.clone(),
                                    bot.webhook_secret.clone(),
                                )
                                .await?
                                .map(|config| ResolvedPlatform::Platform(Box::new(config))));
                        }
                        None => None,
                    }
                }
                named if named == "photon" || named.starts_with("photon-") => {
                    self.photon_config(named)
                }
                _ => self.other_config(provider),
            };
            Ok(config.map(|config| ResolvedPlatform::Platform(Box::new(config))))
        })
    }
}
