//! Postgres-backed model connection procedures (`models.*` saved
//! paths). TS sources: `apps/api/src/models/model-credentials.ts`
//! (handlers), `apps/api/src/routes/models.ts` (routes),
//! `packages/adapters/src/models/model-connect.ts` (DTO and plaintext
//! building pieces this package saves).

pub mod connect_saved;
pub mod connect_verify;
pub mod credential_handlers;
pub mod funding;
pub mod live_lists;
pub mod space_auth;
pub mod space_catalog;

use std::sync::Arc;

use chrono::NaiveDateTime;
use rakazo_adapters::models::catalog::Catalog;
use rakazo_adapters::models::codex_catalog::CodexCatalogCache;
use rakazo_adapters::models::endpoint::EndpointPolicy;
use rakazo_adapters::models::endpoint_transport::ModelHttp;
use rakazo_adapters::models::live_catalog::ProviderCatalogCache;
use rakazo_adapters::models::registry::provider_facts;
use rakazo_adapters::safe_http::SystemResolver;
use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::model_secret::StoredModelSecret;
use rakazo_contracts::models::{canonical_pi_provider_id, ModelSettings};
use rakazo_db::model_connections::serve::{CardFacts, ModelFacts};
use rakazo_db::model_connections::CredentialRow;
use serde_json::{Map, Value};
use sqlx::PgPool;

use crate::rpc::{client_error_status, ClientErrorKind, RpcError};

/// Shared state of the saved-paths procedures.
#[derive(Clone)]
pub struct ModelsPgState {
    pub pool: PgPool,
    pub catalog: Arc<Catalog>,
    pub policy: EndpointPolicy,
    pub http: Arc<ModelHttp<SystemResolver>>,
    pub provider_catalog: Arc<ProviderCatalogCache>,
    pub provider_live: Arc<dyn live_lists::ProviderLiveLists>,
    pub codex_live: Arc<dyn live_lists::CodexLiveLists>,
}

impl ModelsPgState {
    pub fn new(pool: PgPool) -> ModelsPgState {
        let catalog_env = rakazo_adapters::models::catalog::CatalogEnv::from_process_env();
        let catalog = Catalog::load(&catalog_env).expect("bundled catalog loads");
        let allow_private = std::env::var("MCP_ALLOW_PRIVATE_ENDPOINT").ok().as_deref() == Some("true");
        let allowlist = rakazo_adapters::models::allowlist::ProviderAllowlist::from_raw(
            catalog_env.model_provider_allowlist.as_deref(),
        );
        let policy = EndpointPolicy::from_process_env(allow_private, &allowlist)
            .unwrap_or_else(|_| EndpointPolicy {
                allow_private,
                allow_public: true,
                private_hosts: Default::default(),
                loopback_host: None,
                preset_hosts: Default::default(),
            });
        let provider_catalog = Arc::new(ProviderCatalogCache::new(None));
        ModelsPgState {
            pool,
            catalog: Arc::new(catalog),
            policy,
            http: Arc::new(ModelHttp::new(SystemResolver)),
            provider_live: Arc::new(live_lists::ProviderCacheLive {
                cache: provider_catalog.clone(),
            }),
            codex_live: Arc::new(live_lists::CodexCacheLive {
                cache: Arc::new(CodexCatalogCache::new(None)),
            }),
            provider_catalog,
        }
    }

    /// Deployment facts for the serving rules (MOD-1 catalog + env keys).
    pub fn facts(&self) -> ApiModelFacts<'_> {
        ApiModelFacts { catalog: &self.catalog }
    }
}

/// `ModelFacts` over the bundled catalog and deployment env keys.
pub struct ApiModelFacts<'a> {
    pub catalog: &'a Catalog,
}

impl ModelFacts for ApiModelFacts<'_> {
    fn card_facts(&self, provider: &str, model_id: &str) -> Option<CardFacts> {
        let card = self.catalog.card(provider, model_id)?;
        Some(CardFacts {
            reasoning: card.reasoning,
            thinking_levels: rakazo_adapters::models::card::supported_thinking_levels(card),
            context_window: card.context_window,
            max_tokens: card.max_tokens,
            images: card.input.contains(&rakazo_adapters::models::card::InputKind::Image),
        })
    }

    fn deployment_default_model(&self, provider: &str) -> Option<&'static str> {
        let facts = provider_facts(provider)?;
        let deployment = facts.deployment.as_ref()?;
        let key = std::env::var(deployment.key_env).ok()?;
        if key.trim().is_empty() {
            None
        } else {
            Some(deployment.default_model)
        }
    }
}

pub(crate) fn bad_request(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "BAD_REQUEST",
        message: message.into(),
        status: 400,
    }
}

pub(crate) fn not_found(message: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: message.to_owned(),
        status: 404,
    }
}

pub(crate) fn conflict(message: &str) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.to_owned(),
        status: 409,
    }
}

/// The encryption key for stored secrets; absent reads as a store
/// outage (503), never as a corrupt row.
pub(crate) fn secret_key() -> Result<String, RpcError> {
    std::env::var("ENCRYPTION_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())
        .ok_or_else(secret_unavailable)
}

/// Seal one plaintext for a secret row (scrypt, off the executor).
pub(crate) async fn seal_for(record_id: &str, plaintext: &str) -> Result<String, RpcError> {
    let key = secret_key()?;
    let record_id = record_id.to_owned();
    let plaintext = plaintext.to_owned();
    tokio::task::spawn_blocking(move || {
        rakazo_auth::secret_seal::seal_secret(&key, &record_id, &plaintext)
    })
    .await
    .map_err(|_| secret_unavailable())
}

/// Open one sealed text. A remote reference or missing key is an
/// outage (503); malformed or failed opens are corrupt (500).
pub(crate) async fn open_for(record_id: &str, ciphertext: &str) -> Result<String, RpcError> {
    let key = secret_key()?;
    let record_id = record_id.to_owned();
    let ciphertext = ciphertext.to_owned();
    let opened = tokio::task::spawn_blocking(move || {
        rakazo_auth::secret_seal::open_secret(&key, &record_id, &ciphertext)
    })
    .await
    .map_err(|_| secret_unavailable())?;
    opened.map_err(|error| match error {
        rakazo_auth::secret_seal::SecretSealError::RemoteReference => secret_unavailable(),
        _ => RpcError {
            code: "INTERNAL",
            message: "Internal server error".to_owned(),
            status: 500,
        },
    })
}

pub(crate) fn secret_unavailable() -> RpcError {
    RpcError {
        code: "SERVICE_UNAVAILABLE",
        message: "Secret store unavailable. Try again.".to_owned(),
        status: client_error_status(ClientErrorKind::ServiceUnavailable),
    }
}


pub(crate) fn db_error<E: std::fmt::Display>(error: E) -> RpcError {
    tracing::error!(error = %error, "model connection procedure failed");
    RpcError {
        code: "INTERNAL",
        message: "Internal server error".to_owned(),
        status: 500,
    }
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(input: &Value, procedure: &str) -> Result<T, RpcError> {
    serde_json::from_value(input.clone())
        .map_err(|error| bad_request(format!("{procedure} input is invalid: {error}")))
}

/// Publish the account preferences change every saved path announces.
pub async fn publish_preferences(pool: &PgPool, user_id: &str) {
    rakazo_db::space_changes::publish(
        pool,
        &rakazo_db::space_changes::preferences_scope(user_id),
        rakazo_contracts::spaces::SpaceChangeKind::Preferences,
    )
    .await;
}

/// ISO text of a stored timestamp (millisecond precision, UTC).
pub fn iso_ms(value: NaiveDateTime) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Whether a saved secret carries a key (TS `storedModelSecretHasApiKey`).
pub fn secret_has_key(secret: Option<&StoredModelSecret>) -> bool {
    match secret {
        Some(StoredModelSecret::ApiKey { key, .. }) => !key.is_empty(),
        Some(StoredModelSecret::OpenAiCompatible { api_key, .. }) => {
            api_key.as_deref().is_some_and(|key| !key.is_empty())
        }
        _ => false,
    }
}

/// The DTO auth kind of a parsed secret.
pub fn secret_auth_kind(secret: &StoredModelSecret) -> &'static str {
    secret.kind()
}

fn settings_map_json(models: &[(String, ModelSettings)]) -> Value {
    let mut object = Map::new();
    for (id, settings) in models {
        object.insert(id.clone(), serde_json::to_value(settings).unwrap_or(Value::Null));
    }
    Value::Object(object)
}

/// Build the wire DTO of one connection (TS `modelCredentialDto`).
/// `default_model`/`thinking_level` are the row's own preference pair;
/// the caller passes the main pair for the connection running main.
pub fn credential_dto(
    row: &CredentialRow,
    secret: Option<&StoredModelSecret>,
    default_model: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
    is_default: bool,
    catalog: &Catalog,
) -> Value {
    let provider = canonical_pi_provider_id(&row.provider).to_owned();
    let mut dto = Map::new();
    dto.insert("id".into(), Value::String(row.id.clone()));
    dto.insert("provider".into(), Value::String(provider.clone()));
    dto.insert("label".into(), Value::String(row.label.clone()));
    if provider_facts(&provider).is_some_and(|facts| facts.preserve_model_order) {
        dto.insert("preserveModelOrder".into(), Value::Bool(true));
    }
    dto.insert("hasKey".into(), Value::Bool(secret_has_key(secret)));
    dto.insert("isDefault".into(), Value::Bool(is_default));
    if let Some(model) = default_model.filter(|model| !model.is_empty()) {
        dto.insert("modelId".into(), Value::String(model.to_owned()));
    }
    if let Some(level) = thinking_level {
        dto.insert(
            "thinkingLevel".into(),
            serde_json::to_value(level).unwrap_or(Value::Null),
        );
    }
    let Some(secret) = secret else {
        return Value::Object(dto);
    };
    if provider != "openai-compatible" {
        dto.insert("authKind".into(), Value::String(secret_auth_kind(secret).to_owned()));
        if let StoredModelSecret::Oauth {
            reconnect_required: true,
            ..
        } = secret
        {
            dto.insert("reconnectRequired".into(), Value::Bool(true));
        }
        if let Some(max_tokens) = secret.max_tokens() {
            dto.insert("maxTokens".into(), Value::from(max_tokens));
        }
        if !matches!(secret, StoredModelSecret::Oauth { .. }) {
            let limits = secret.limits();
            dto.insert(
                "cacheCapabilities".into(),
                limits
                    .cache_capabilities
                    .as_ref()
                    .map(|cache| serde_json::to_value(cache).unwrap_or(Value::Null))
                    .unwrap_or(Value::Null),
            );
            dto.insert(
                "contextWindow".into(),
                limits
                    .context_window
                    .map(Value::from)
                    .unwrap_or(Value::Null),
            );
        }
        if let StoredModelSecret::ApiKey {
            account_id,
            gateway_id,
            project_id,
            region,
            zero_data_retention,
            ..
        } = secret
        {
            if let Some(value) = account_id {
                dto.insert("accountId".into(), Value::String(value.clone()));
            }
            if let Some(value) = gateway_id {
                dto.insert("gatewayId".into(), Value::String(value.clone()));
            }
            if let Some(value) = project_id {
                dto.insert("projectId".into(), Value::String(value.clone()));
            }
            if let Some(value) = region {
                dto.insert("region".into(), Value::String(value.clone()));
            }
            if *zero_data_retention {
                dto.insert("zeroDataRetention".into(), Value::Bool(true));
            }
        }
        if let StoredModelSecret::Cli {
            enabled_model_ids: Some(enabled),
            ..
        } = secret
        {
            let mut ids: Vec<String> = Vec::new();
            if let Some(model) = default_model.filter(|model| !model.trim().is_empty()) {
                ids.push(model.to_owned());
            }
            for id in enabled {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
            dto.insert(
                "enabledModelIds".into(),
                Value::Array(ids.into_iter().map(Value::String).collect()),
            );
        }
        if let Some(models) = secret.models() {
            dto.insert("modelSettings".into(), settings_map_json(models));
        }
        return Value::Object(dto);
    }

    // openai-compatible branch
    dto.insert("supportsImages".into(), Value::Bool(row.supports_images));
    let StoredModelSecret::OpenAiCompatible {
        base_url,
        api_protocol,
        headers,
        api_key: _,
        reasoning,
        thinking_level: _,
        max_tokens,
        vision_model_ids,
        enabled_model_ids,
        max_images_per_prompt,
        listed_models: _,
        limits,
        models,
    } = secret
    else {
        dto.insert("authKind".into(), Value::String(secret_auth_kind(secret).to_owned()));
        return Value::Object(dto);
    };
    dto.insert(
        "authKind".into(),
        Value::String("openai_compatible".to_owned()),
    );
    let enabled = enabled_compatible_ids(enabled_model_ids.as_deref(), default_model);
    let supports_images = match vision_model_ids {
        Some(vision) => default_model.is_some_and(|model| vision.iter().any(|id| id == model)),
        None => row.supports_images,
    };
    dto.insert("supportsImages".into(), Value::Bool(supports_images));
    dto.insert("baseUrl".into(), Value::String(base_url.clone()));
    if let Some(preset) =
        rakazo_adapters::models::allowlist::compatible_endpoint_presets()
            .iter()
            .find(|preset| preset.base_url == *base_url)
    {
        dto.insert("endpointName".into(), Value::String(preset.name.clone()));
    }
    if let Some(protocol) = api_protocol {
        dto.insert(
            "apiProtocol".into(),
            serde_json::to_value(protocol).unwrap_or(Value::Null),
        );
    }
    if let Some(headers) = headers {
        dto.insert(
            "headerNames".into(),
            Value::Array(headers.keys().map(|name| Value::String(name.clone())).collect()),
        );
    }
    dto.insert("reasoning".into(), Value::Bool(reasoning.unwrap_or(false)));
    if let Some(max_tokens) = max_tokens {
        dto.insert("maxTokens".into(), Value::from(*max_tokens));
    }
    if let Some(window) = limits.context_window {
        dto.insert("contextWindow".into(), Value::from(window));
    }
    dto.insert(
        "cacheCapabilities".into(),
        limits
            .cache_capabilities
            .as_ref()
            .map(|cache| serde_json::to_value(cache).unwrap_or(Value::Null))
            .unwrap_or(Value::Null),
    );
    if let Some(limit) = max_images_per_prompt {
        dto.insert("maxImagesPerPrompt".into(), Value::from(*limit));
    }
    if enabled_model_ids.is_some() {
        dto.insert(
            "enabledModelIds".into(),
            Value::Array(enabled.iter().map(|id| Value::String(id.clone())).collect()),
        );
    }
    let vision: Vec<String> = enabled
        .iter()
        .filter(|id| {
            connection_settings(secret, id, default_model, row.supports_images)
                .images
                .unwrap_or(false)
                || catalog
                    .card("openai-compatible", id)
                    .is_some_and(|card| {
                        card.input.contains(&rakazo_adapters::models::card::InputKind::Image)
                    })
        })
        .cloned()
        .collect();
    dto.insert(
        "visionModelIds".into(),
        Value::Array(vision.into_iter().map(Value::String).collect()),
    );
    if let Some(models) = models {
        dto.insert("modelSettings".into(), settings_map_json(models));
    }
    // modelDefaults: enabled models the catalog does not know, with settings.
    let defaults: Vec<(String, ModelSettings)> = enabled
        .iter()
        .filter(|id| catalog.card("openai-compatible", id).is_none())
        .map(|id| {
            (
                id.clone(),
                connection_settings(secret, id, default_model, row.supports_images),
            )
        })
        .filter(|(_, settings)| !settings_is_empty(settings))
        .collect();
    if !defaults.is_empty() {
        dto.insert("modelDefaults".into(), settings_map_json(&defaults));
    }
    let levels = compatible_thinking_levels(
        secret,
        default_model.unwrap_or("custom"),
        default_model,
        row.supports_images,
    );
    dto.insert(
        "thinkingLevels".into(),
        Value::Array(
            levels
                .into_iter()
                .map(|level| serde_json::to_value(level).unwrap_or(Value::Null))
                .collect(),
        ),
    );
    match default_model {
        Some(model) if !model.is_empty() => {
            dto.insert("modelId".into(), Value::String(model.to_owned()));
        }
        _ => {
            dto.remove("modelId");
        }
    }
    Value::Object(dto)
}

pub(crate) fn settings_is_empty(settings: &ModelSettings) -> bool {
    settings.context_window.is_none()
        && settings.max_tokens.is_none()
        && settings.images.is_none()
        && settings.max_images_per_prompt.is_none()
        && settings.reasoning.is_none()
        && settings.thinking_level.is_none()
}

/// Effective enabled ids of a compatible secret (TS
/// `enabledOpenAiCompatibleModelIds`).
pub fn enabled_compatible_ids(
    enabled: Option<&[String]>,
    default_model: Option<&str>,
) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    if let Some(model) = default_model.filter(|model| !model.trim().is_empty()) {
        ids.push(model.to_owned());
    }
    if let Some(enabled) = enabled {
        for id in enabled {
            if !ids.contains(id) {
                ids.push(id.clone());
            }
        }
    }
    ids
}

/// One compatible model's effective settings (TS `connectionModelSettings`
/// over `savedModelSettings` + compatible defaults).
pub fn connection_settings(
    secret: &StoredModelSecret,
    model_id: &str,
    default_model: Option<&str>,
    supports_images: bool,
) -> ModelSettings {
    let _ = default_model;
    if let Some(models) = secret.models()
        && let Some((_, own)) = models.iter().find(|(id, _)| id == model_id)
    {
        return own.clone();
    }
    let StoredModelSecret::OpenAiCompatible {
        max_tokens,
        limits,
        reasoning,
        vision_model_ids,
        max_images_per_prompt,
        listed_models,
        ..
    } = secret
    else {
        return ModelSettings::default();
    };
    let mut settings = ModelSettings::default();
    if let Some(listed) = listed_models
        .as_ref()
        .and_then(|models| models.iter().find(|(id, _)| id == model_id))
    {
        settings.context_window = listed.1.context_window;
        settings.max_tokens = listed.1.max_tokens;
        settings.images = listed.1.images;
        settings.reasoning = listed.1.reasoning;
    }
    if settings.max_tokens.is_none() {
        settings.max_tokens = *max_tokens;
    }
    if settings.context_window.is_none() {
        settings.context_window = limits.context_window;
    }
    if settings.reasoning.is_none() {
        settings.reasoning = reasoning.filter(|value| *value);
    }
    let _ = supports_images;
    if settings.images.is_none()
        && vision_model_ids
            .as_ref()
            .is_some_and(|vision| vision.iter().any(|id| id == model_id))
    {
        settings.images = Some(true);
    }
    if settings.max_images_per_prompt.is_none() {
        settings.max_images_per_prompt = *max_images_per_prompt;
    }
    settings
}

fn compatible_thinking_levels(
    secret: &StoredModelSecret,
    model_id: &str,
    default_model: Option<&str>,
    supports_images: bool,
) -> Vec<ThinkingLevel> {
    let settings = connection_settings(secret, model_id, default_model, supports_images);
    if settings.reasoning == Some(true) {
        vec![
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ]
    } else {
        vec![ThinkingLevel::Off]
    }
}
