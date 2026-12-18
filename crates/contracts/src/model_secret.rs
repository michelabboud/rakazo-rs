//! The stored format of a model connection's secret.
//!
//! TS source: `packages/adapters/src/models/model-secret.ts`. Text that
//! is not a JSON object with a known `kind` is a bare API key, taken
//! literally. Serialization follows the TS field order so a stored text
//! round-trips byte for byte.

use std::fmt;

use serde_json::{Map, Value};

use crate::ids::ThinkingLevel;
use crate::models::{
    CacheCapabilities, CacheRetentionMode, CacheScope, ModelApiProtocol, ModelContextLimits,
    ModelSettings, MAX_MODEL_CONTEXT_WINDOW, MAX_MODEL_MAX_TOKENS,
};

/// Refusal text for a secret that cannot be read as any known kind.
pub const CORRUPT_MODEL_SECRET_MESSAGE: &str =
    "Stored model credential is corrupt. Connect the provider again.";

/// A stored secret that does not parse as its declared kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CorruptModelSecret;

impl fmt::Display for CorruptModelSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(CORRUPT_MODEL_SECRET_MESSAGE)
    }
}

impl std::error::Error for CorruptModelSecret {}

/// JS null/undefined stringify to the literals "null" / "undefined";
/// those are not catalog ids. Blank also counts as unset.
pub fn usable_model_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed == "null" || trimmed == "undefined" {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// An OAuth credential, every field kept in the order it arrived.
#[derive(Clone, PartialEq)]
pub struct OAuthCredential {
    fields: Vec<(String, Value)>,
}

impl OAuthCredential {
    /// Build from the typed parts; extra fields follow in given order.
    pub fn new(
        access: String,
        refresh: String,
        expires: f64,
        extra: Vec<(String, Value)>,
    ) -> OAuthCredential {
        let mut fields = vec![
            ("type".to_owned(), Value::String("oauth".to_owned())),
            ("access".to_owned(), Value::String(access)),
            ("refresh".to_owned(), Value::String(refresh)),
            (
                "expires".to_owned(),
                serde_json::Number::from_f64(expires)
                    .map_or(Value::Null, Value::Number),
            ),
        ];
        fields.extend(extra);
        OAuthCredential { fields }
    }

    /// Wrap fields already validated by `read_oauth_credential`.
    pub fn from_fields(fields: Vec<(String, Value)>) -> OAuthCredential {
        OAuthCredential { fields }
    }

    pub fn fields(&self) -> &[(String, Value)] {
        &self.fields
    }

    fn string_field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .find(|(key, _)| key == name)
            .and_then(|(_, value)| value.as_str())
    }

    pub fn access(&self) -> &str {
        self.string_field("access").unwrap_or_default()
    }

    pub fn refresh(&self) -> &str {
        self.string_field("refresh").unwrap_or_default()
    }

    pub fn expires(&self) -> f64 {
        self.fields
            .iter()
            .find(|(key, _)| key == "expires")
            .and_then(|(_, value)| value.as_f64())
            .unwrap_or(0.0)
    }

    fn to_object(&self) -> Map<String, Value> {
        self.fields.iter().cloned().collect()
    }
}

impl fmt::Debug for OAuthCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OAuthCredential(…)")
    }
}

/// What a server's model list said about one model when last saved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListedModelDetails {
    pub context_window: Option<i64>,
    pub max_tokens: Option<i64>,
    pub images: Option<bool>,
    pub reasoning: Option<bool>,
}

/// One parsed stored secret. `Debug` never prints a value.
#[derive(Clone, PartialEq)]
pub enum StoredModelSecret {
    ApiKey {
        key: String,
        zero_data_retention: bool,
        max_tokens: Option<i64>,
        account_id: Option<String>,
        gateway_id: Option<String>,
        project_id: Option<String>,
        region: Option<String>,
        limits: ModelContextLimits,
        models: Option<Vec<(String, ModelSettings)>>,
    },
    Oauth {
        credential: Option<OAuthCredential>,
        reconnect_required: bool,
        max_tokens: Option<i64>,
        models: Option<Vec<(String, ModelSettings)>>,
    },
    OpenAiCompatible {
        base_url: String,
        api_protocol: Option<ModelApiProtocol>,
        headers: Option<std::collections::BTreeMap<String, String>>,
        api_key: Option<String>,
        reasoning: Option<bool>,
        thinking_level: Option<Option<ThinkingLevel>>,
        max_tokens: Option<i64>,
        vision_model_ids: Option<Vec<String>>,
        enabled_model_ids: Option<Vec<String>>,
        max_images_per_prompt: Option<i64>,
        listed_models: Option<Vec<(String, ListedModelDetails)>>,
        limits: ModelContextLimits,
        models: Option<Vec<(String, ModelSettings)>>,
    },
    Cli {
        max_tokens: Option<i64>,
        enabled_model_ids: Option<Vec<String>>,
        limits: ModelContextLimits,
        models: Option<Vec<(String, ModelSettings)>>,
    },
}

impl StoredModelSecret {
    /// The stored kind, for billing and auth-kind answers.
    pub fn kind(&self) -> &'static str {
        match self {
            StoredModelSecret::ApiKey { .. } => "api_key",
            StoredModelSecret::Oauth { .. } => "oauth",
            StoredModelSecret::OpenAiCompatible { .. } => "openai_compatible",
            StoredModelSecret::Cli { .. } => "cli",
        }
    }

    /// The per-model settings map, when any survived parsing.
    pub fn models(&self) -> Option<&[(String, ModelSettings)]> {
        match self {
            StoredModelSecret::ApiKey { models, .. }
            | StoredModelSecret::Oauth { models, .. }
            | StoredModelSecret::OpenAiCompatible { models, .. }
            | StoredModelSecret::Cli { models, .. } => models.as_deref(),
        }
    }

    pub fn max_tokens(&self) -> Option<i64> {
        match self {
            StoredModelSecret::ApiKey { max_tokens, .. }
            | StoredModelSecret::Oauth { max_tokens, .. }
            | StoredModelSecret::OpenAiCompatible { max_tokens, .. }
            | StoredModelSecret::Cli { max_tokens, .. } => *max_tokens,
        }
    }

    /// Connection-wide limits (never for a sign-in secret).
    pub fn limits(&self) -> ModelContextLimits {
        match self {
            StoredModelSecret::ApiKey { limits, .. }
            | StoredModelSecret::OpenAiCompatible { limits, .. }
            | StoredModelSecret::Cli { limits, .. } => limits.clone(),
            StoredModelSecret::Oauth { .. } => ModelContextLimits {
                cache_capabilities: None,
                context_window: None,
            },
        }
    }
}

impl fmt::Debug for StoredModelSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoredModelSecret::Oauth {
                reconnect_required: true,
                ..
            } => f.write_str("StoredModelSecret(oauth reconnect)"),
            StoredModelSecret::Oauth { .. } => f.write_str("StoredModelSecret(oauth)"),
            StoredModelSecret::ApiKey { .. } => f.write_str("StoredModelSecret(api_key)"),
            StoredModelSecret::OpenAiCompatible { .. } => {
                f.write_str("StoredModelSecret(openai_compatible)")
            }
            StoredModelSecret::Cli { .. } => f.write_str("StoredModelSecret(cli)"),
        }
    }
}

/// Settings a connection keeps when its sign-in is renewed or replaced.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct KeptModelSettings {
    pub max_tokens: Option<i64>,
    pub models: Option<Vec<(String, ModelSettings)>>,
}

/// The settings kept across a sign-in renewal (F11).
pub fn kept_settings(secret: Option<&StoredModelSecret>) -> KeptModelSettings {
    match secret {
        None => KeptModelSettings::default(),
        Some(secret) => KeptModelSettings {
            max_tokens: secret.max_tokens(),
            models: secret.models().map(|models| {
                models
                    .iter()
                    .filter(|(_, settings)| {
                        validate_model_settings_value(&settings_to_value(settings)).is_some()
                    })
                    .cloned()
                    .collect()
            }),
        },
    }
}

/// Who pays for a call (F10).
pub fn model_billing(credits: bool, secret_kind: Option<&str>) -> &'static str {
    if credits {
        return "credits";
    }
    match secret_kind {
        Some("oauth") | Some("cli") => "subscription",
        Some("api_key") => "api_key",
        Some("openai_compatible") => "custom_endpoint",
        _ => "deployment",
    }
}

/// Values to hide in texts (F9): key, long header values, tokens.
pub fn values_to_hide(secret: &StoredModelSecret) -> Vec<String> {
    match secret {
        StoredModelSecret::Cli { .. } => Vec::new(),
        StoredModelSecret::ApiKey { key, .. } => {
            if key.is_empty() {
                Vec::new()
            } else {
                vec![key.clone()]
            }
        }
        StoredModelSecret::OpenAiCompatible {
            api_key, headers, ..
        } => {
            let mut values: Vec<String> = Vec::new();
            if let Some(api_key) = api_key.as_ref().filter(|key| !key.is_empty()) {
                values.push(api_key.clone());
            }
            if let Some(headers) = headers {
                for value in headers.values() {
                    // chars, as the JS length test counts UTF-16 units;
                    // header values are printable ASCII, so bytes agree.
                    if value.len() >= 8 {
                        values.push(value.clone());
                    }
                }
            }
            values
        }
        StoredModelSecret::Oauth {
            credential: Some(credential),
            reconnect_required: false,
            ..
        } => [credential.access(), credential.refresh()]
            .into_iter()
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect(),
        StoredModelSecret::Oauth { .. } => Vec::new(),
    }
}

/// Validate one settings object the way the schema does; unknown keys
/// are dropped. `None` means the entry does not survive.
pub fn validate_model_settings_value(value: &Value) -> Option<ModelSettings> {
    let object = value.as_object()?;
    let int_field = |name: &str, max: i64| -> Option<Option<i64>> {
        match object.get(name) {
            None => Some(None),
            Some(number) => {
                let number = number.as_i64()?;
                if (1..=max).contains(&number) {
                    Some(Some(number))
                } else {
                    None
                }
            }
        }
    };
    let bool_field = |name: &str| -> Option<Option<bool>> {
        match object.get(name) {
            None => Some(None),
            Some(value) => value.as_bool().map(Some),
        }
    };
    let settings = ModelSettings {
        context_window: int_field("contextWindow", MAX_MODEL_CONTEXT_WINDOW)?,
        max_tokens: int_field("maxTokens", MAX_MODEL_MAX_TOKENS)?,
        images: bool_field("images")?,
        max_images_per_prompt: int_field("maxImagesPerPrompt", 1000)?,
        reasoning: bool_field("reasoning")?,
        thinking_level: match object.get("thinkingLevel") {
            None => None,
            Some(level) => Some(
                serde_json::from_value::<ThinkingLevel>(level.clone()).ok()?,
            ),
        },
    };
    if !crate::models::model_output_leaves_input_room(
        settings.max_tokens,
        settings.context_window,
    ) {
        return None;
    }
    Some(settings)
}

fn settings_to_value(settings: &ModelSettings) -> Value {
    serde_json::to_value(settings).unwrap_or(Value::Null)
}

fn parsed_model_settings(value: Option<&Value>) -> Option<Vec<(String, ModelSettings)>> {
    let object = value.and_then(Value::as_object)?;
    let mut models: Vec<(String, ModelSettings)> = Vec::new();
    for (model_id, settings) in object {
        if model_id.trim().is_empty() {
            continue;
        }
        if let Some(parsed) = validate_model_settings_value(settings) {
            models.push((model_id.clone(), parsed));
        }
    }
    if models.is_empty() {
        None
    } else {
        Some(models)
    }
}

fn listed_details_from(settings: &ModelSettings) -> ListedModelDetails {
    ListedModelDetails {
        context_window: settings.context_window,
        max_tokens: settings.max_tokens,
        images: settings.images,
        reasoning: settings.reasoning,
    }
}

fn parsed_listed_models(
    value: Option<&Value>,
) -> Option<Vec<(String, ListedModelDetails)>> {
    let models = parsed_model_settings(value)?;
    Some(
        models
            .into_iter()
            .map(|(id, settings)| (id, listed_details_from(&settings)))
            .collect(),
    )
}

fn parsed_max_tokens(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_i64()?;
    if (1..=MAX_MODEL_MAX_TOKENS).contains(&number) {
        Some(number)
    } else {
        None
    }
}

fn parsed_bounded_int(value: Option<&Value>, max: i64) -> Option<i64> {
    let number = value?.as_i64()?;
    if (1..=max).contains(&number) {
        Some(number)
    } else {
        None
    }
}

fn parsed_model_ids(value: Option<&Value>) -> Option<Vec<String>> {
    let items = value?.as_array()?;
    Some(
        items
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn parsed_routing_id(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn read_oauth_credential(value: &Value) -> Option<OAuthCredential> {
    let object = value.as_object()?;
    if object.get("type").and_then(Value::as_str) != Some("oauth") {
        return None;
    }
    if !object.get("access").is_some_and(Value::is_string)
        || !object.get("refresh").is_some_and(Value::is_string)
        || !object.get("expires").is_some_and(Value::is_number)
    {
        return None;
    }
    Some(OAuthCredential {
        fields: object.iter().map(|(key, value)| (key.clone(), value.clone())).collect(),
    })
}

fn validate_cache_capabilities(value: Option<&Value>) -> Option<CacheCapabilities> {
    let object = value?.as_object()?;
    let scope = match object.get("scope").and_then(Value::as_str) {
        Some("account") => CacheScope::Account,
        Some("connection") => CacheScope::Connection,
        _ => return None,
    };
    let int_in = |name: &str, min: i64| -> Option<Option<i64>> {
        match object.get(name) {
            None => Some(None),
            Some(number) => {
                let number = number.as_i64()?;
                if number >= min && number <= MAX_MODEL_MAX_TOKENS {
                    Some(Some(number))
                } else {
                    None
                }
            }
        }
    };
    let cost = |name: &str| -> Option<Option<f64>> {
        match object.get(name) {
            None => Some(None),
            Some(number) => {
                let number = number.as_f64()?;
                if number.is_finite() && number >= 0.0 {
                    Some(Some(number))
                } else {
                    None
                }
            }
        }
    };
    Some(CacheCapabilities {
        retention_ms: int_in("retentionMs", 1)?,
        minimum_tokens: int_in("minimumTokens", 0)?,
        scope,
        retention_mode: match object.get("retentionMode") {
            None => None,
            Some(Value::String(text)) => match text.as_str() {
                "none" => Some(CacheRetentionMode::None),
                "short" => Some(CacheRetentionMode::Short),
                "long" => Some(CacheRetentionMode::Long),
                _ => return None,
            },
            Some(_) => return None,
        },
        input_cost_per_million: cost("inputCostPerMillion")?,
        read_cost_per_million: cost("readCostPerMillion")?,
        write_cost_per_million: cost("writeCostPerMillion")?,
    })
}

fn model_limits(object: &Map<String, Value>) -> ModelContextLimits {
    ModelContextLimits {
        cache_capabilities: validate_cache_capabilities(object.get("cacheCapabilities")),
        context_window: parsed_bounded_int(
            object.get("contextWindow"),
            MAX_MODEL_CONTEXT_WINDOW,
        ),
    }
}

/// Parse a stored secret text (F1-F7).
pub fn parse_model_secret(plaintext: &str) -> Result<StoredModelSecret, CorruptModelSecret> {
    let trimmed = plaintext.trim();
    if !trimmed.starts_with('{') {
        return Ok(bare_api_key(plaintext));
    }
    let parsed: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => return Ok(bare_api_key(plaintext)),
    };
    let Some(object) = parsed.as_object() else {
        return Ok(bare_api_key(plaintext));
    };
    let kind = object.get("kind").and_then(Value::as_str);
    match kind {
        Some("openai_compatible") => parse_openai_compatible(object),
        Some("api_key") => parse_api_key(object),
        Some("cli") => Ok(StoredModelSecret::Cli {
            max_tokens: parsed_max_tokens(object.get("maxTokens")),
            enabled_model_ids: parsed_model_ids(object.get("enabledModelIds")),
            limits: model_limits(object),
            models: parsed_model_settings(object.get("models")),
        }),
        Some("oauth") => parse_oauth(object),
        _ => {
            if object.get("type").and_then(Value::as_str) == Some("oauth") {
                let credential =
                    read_oauth_credential(&Value::Object(object.clone())).ok_or(CorruptModelSecret)?;
                return Ok(StoredModelSecret::Oauth {
                    credential: Some(credential),
                    reconnect_required: false,
                    max_tokens: None,
                    models: None,
                });
            }
            Ok(bare_api_key(plaintext))
        }
    }
}

fn bare_api_key(plaintext: &str) -> StoredModelSecret {
    StoredModelSecret::ApiKey {
        key: plaintext.to_owned(),
        zero_data_retention: false,
        max_tokens: None,
        account_id: None,
        gateway_id: None,
        project_id: None,
        region: None,
        limits: ModelContextLimits {
            cache_capabilities: None,
            context_window: None,
        },
        models: None,
    }
}

fn parse_openai_compatible(
    object: &Map<String, Value>,
) -> Result<StoredModelSecret, CorruptModelSecret> {
    let base_url = object
        .get("baseUrl")
        .and_then(Value::as_str)
        .filter(|url| !url.trim().is_empty())
        .ok_or(CorruptModelSecret)?;
    let api_protocol = match object.get("apiProtocol") {
        None => None,
        Some(value) => Some(
            serde_json::from_value::<ModelApiProtocol>(value.clone())
                .map_err(|_| CorruptModelSecret)?,
        ),
    };
    let headers = match object.get("headers") {
        None => None,
        Some(value) => Some(parse_stored_headers(value)?),
    };
    let api_key = object
        .get("apiKey")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    let thinking_level = match object.get("thinkingLevel") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(value) => match serde_json::from_value::<ThinkingLevel>(value.clone()) {
            Ok(level) => Some(Some(level)),
            Err(_) => None,
        },
    };
    Ok(StoredModelSecret::OpenAiCompatible {
        base_url: base_url.trim().to_owned(),
        api_protocol,
        headers,
        api_key,
        reasoning: object.get("reasoning").and_then(Value::as_bool),
        thinking_level,
        max_tokens: parsed_max_tokens(object.get("maxTokens")),
        vision_model_ids: parsed_model_ids(object.get("visionModelIds")),
        enabled_model_ids: parsed_model_ids(object.get("enabledModelIds")),
        max_images_per_prompt: parsed_bounded_int(object.get("maxImagesPerPrompt"), 1000),
        listed_models: parsed_listed_models(object.get("listedModels")),
        limits: model_limits(object),
        models: parsed_model_settings(object.get("models")),
    })
}

/// TS `parseModelHeaders`: token names, no reserved or proxy-/sec-
/// names, at most eight unique names, printable values; names trimmed.
/// (`Err` carries no text: stored-header failures are corrupt secrets.)
fn validate_headers_map(
    input: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, String>, ()> {
    const RESERVED: [&str; 13] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "host",
        "content-length",
        "content-type",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "upgrade",
        "te",
        "trailer",
        "expect",
    ];
    if input.len() > 8 {
        return Err(());
    }
    let token_chars = b"!#$%&'*+.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-";
    let mut seen = std::collections::HashSet::new();
    let mut out = std::collections::BTreeMap::new();
    for (name, value) in input {
        if name.is_empty() || name.len() > 256 {
            return Err(());
        }
        let trimmed = name.trim();
        if trimmed.is_empty() || !trimmed.bytes().all(|byte| token_chars.contains(&byte)) {
            return Err(());
        }
        let lowered = trimmed.to_ascii_lowercase();
        if RESERVED.contains(&lowered.as_str())
            || lowered.starts_with("proxy-")
            || lowered.starts_with("sec-")
            || !seen.insert(lowered)
        {
            return Err(());
        }
        if value.is_empty() || value.len() > 1024 || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(());
        }
        out.insert(trimmed.to_owned(), value.clone());
    }
    Ok(out)
}

fn parse_stored_headers(
    value: &Value,
) -> Result<std::collections::BTreeMap<String, String>, CorruptModelSecret> {
    let object = value.as_object().ok_or(CorruptModelSecret)?;
    let mut map = std::collections::BTreeMap::new();
    for (name, header_value) in object {
        let text = header_value.as_str().ok_or(CorruptModelSecret)?;
        map.insert(name.clone(), text.to_owned());
    }
    validate_headers_map(&map).map_err(|_| CorruptModelSecret)
}

fn parse_api_key(object: &Map<String, Value>) -> Result<StoredModelSecret, CorruptModelSecret> {
    let key = object
        .get("key")
        .and_then(Value::as_str)
        .filter(|key| !key.is_empty())
        .ok_or(CorruptModelSecret)?;
    Ok(StoredModelSecret::ApiKey {
        key: key.to_owned(),
        zero_data_retention: object.get("zeroDataRetention") == Some(&Value::Bool(true)),
        max_tokens: parsed_max_tokens(object.get("maxTokens")),
        account_id: parsed_routing_id(object.get("accountId")),
        gateway_id: parsed_routing_id(object.get("gatewayId")),
        project_id: parsed_routing_id(object.get("projectId")),
        region: parsed_routing_id(object.get("region")),
        limits: model_limits(object),
        models: parsed_model_settings(object.get("models")),
    })
}

fn parse_oauth(object: &Map<String, Value>) -> Result<StoredModelSecret, CorruptModelSecret> {
    let max_tokens = parsed_max_tokens(object.get("maxTokens"));
    let models = parsed_model_settings(object.get("models"));
    if object.get("reconnectRequired") == Some(&Value::Bool(true)) {
        return Ok(StoredModelSecret::Oauth {
            credential: None,
            reconnect_required: true,
            max_tokens,
            models,
        });
    }
    let credential_value = object.get("credential").ok_or(CorruptModelSecret)?;
    let credential = read_oauth_credential(credential_value).ok_or(CorruptModelSecret)?;
    Ok(StoredModelSecret::Oauth {
        credential: Some(credential),
        reconnect_required: false,
        max_tokens,
        models,
    })
}

/// Ordered JSON object builder with JS duplicate-key semantics:
/// a repeated key keeps its first position and takes the new value.
struct ObjBuilder {
    fields: Vec<(String, Value)>,
}

impl ObjBuilder {
    fn new() -> ObjBuilder {
        ObjBuilder { fields: Vec::new() }
    }

    fn set(&mut self, key: &str, value: Value) {
        if let Some(existing) = self.fields.iter_mut().find(|(name, _)| name == key) {
            existing.1 = value;
        } else {
            self.fields.push((key.to_owned(), value));
        }
    }

    fn set_if(&mut self, key: &str, value: Option<Value>) {
        if let Some(value) = value {
            self.set(key, value);
        }
    }

    fn extend(&mut self, other: ObjBuilder) {
        for (key, value) in other.fields {
            self.set(&key, value);
        }
    }

    fn build(self) -> Value {
        Value::Object(self.fields.into_iter().collect())
    }
}

fn limits_object(limits: &ModelContextLimits) -> ObjBuilder {
    let mut builder = ObjBuilder::new();
    if let Some(cache) = &limits.cache_capabilities {
        builder.set(
            "cacheCapabilities",
            serde_json::to_value(cache).unwrap_or(Value::Null),
        );
    }
    if let Some(window) = limits.context_window {
        builder.set("contextWindow", Value::from(window));
    }
    builder
}

fn models_object(models: &Option<Vec<(String, ModelSettings)>>) -> ObjBuilder {
    let mut builder = ObjBuilder::new();
    if let Some(models) = models {
        let entries: Vec<(String, ModelSettings)> = models
            .iter()
            .filter(|(_, settings)| validate_model_settings_value(&settings_to_value(settings)).is_some())
            .cloned()
            .collect();
        if !entries.is_empty() {
            let mut object = Map::new();
            for (id, settings) in entries {
                object.insert(id, settings_to_value(&settings));
            }
            builder.set("models", Value::Object(object));
        }
    }
    builder
}

/// Serialize a stored secret (F8), in TS field order.
pub fn serialize_model_secret(secret: &StoredModelSecret) -> String {
    match secret {
        StoredModelSecret::Oauth {
            credential,
            reconnect_required,
            max_tokens,
            models,
        } => {
            if *reconnect_required {
                let mut builder = ObjBuilder::new();
                builder.set("kind", Value::String("oauth".to_owned()));
                builder.set("reconnectRequired", Value::Bool(true));
                if let Some(max_tokens) = max_tokens {
                    builder.set("maxTokens", Value::from(*max_tokens));
                }
                builder.extend(models_object(models));
                return builder.build().to_string();
            }
            let models_obj = models_object(models);
            if max_tokens.is_none() && models_obj.fields.is_empty() {
                if let Some(credential) = credential {
                    return Value::Object(credential.to_object()).to_string();
                }
            }
            let mut builder = ObjBuilder::new();
            builder.set("kind", Value::String("oauth".to_owned()));
            if let Some(credential) = credential {
                builder.set("credential", Value::Object(credential.to_object()));
            }
            if let Some(max_tokens) = max_tokens {
                builder.set("maxTokens", Value::from(*max_tokens));
            }
            builder.extend(models_obj);
            builder.build().to_string()
        }
        StoredModelSecret::Cli {
            max_tokens,
            enabled_model_ids,
            limits,
            models,
        } => {
            let mut builder = ObjBuilder::new();
            builder.set("kind", Value::String("cli".to_owned()));
            if let Some(max_tokens) = max_tokens {
                builder.set("maxTokens", Value::from(*max_tokens));
            }
            if let Some(ids) = enabled_model_ids {
                builder.set(
                    "enabledModelIds",
                    Value::Array(ids.iter().map(|id| Value::String(id.clone())).collect()),
                );
            }
            builder.extend(limits_object(limits));
            builder.extend(models_object(models));
            builder.build().to_string()
        }
        StoredModelSecret::OpenAiCompatible {
            base_url,
            api_protocol,
            headers,
            api_key,
            reasoning,
            thinking_level,
            max_tokens,
            vision_model_ids,
            enabled_model_ids,
            max_images_per_prompt,
            listed_models,
            limits,
            models,
        } => {
            let mut builder = ObjBuilder::new();
            builder.set("kind", Value::String("openai_compatible".to_owned()));
            builder.extend(limits_object(limits));
            builder.set("baseUrl", Value::String(base_url.clone()));
            if let Some(protocol) = api_protocol {
                builder.set(
                    "apiProtocol",
                    serde_json::to_value(protocol).unwrap_or(Value::Null),
                );
            }
            if let Some(headers) = headers {
                if let Ok(parsed) = validate_headers_map(headers) {
                    builder.set(
                        "headers",
                        Value::Object(
                            parsed
                                .into_iter()
                                .map(|(name, value)| (name, Value::String(value)))
                                .collect(),
                        ),
                    );
                }
            }
            if let Some(api_key) = api_key.as_ref().filter(|key| !key.is_empty()) {
                builder.set("apiKey", Value::String(api_key.clone()));
            }
            if let Some(reasoning) = reasoning {
                builder.set("reasoning", Value::Bool(*reasoning));
            }
            match thinking_level {
                None => {}
                Some(None) => builder.set("thinkingLevel", Value::Null),
                Some(Some(level)) => {
                    builder.set(
                        "thinkingLevel",
                        serde_json::to_value(level).unwrap_or(Value::Null),
                    );
                }
            }
            if let Some(max_tokens) = max_tokens {
                builder.set("maxTokens", Value::from(*max_tokens));
            }
            if let Some(window) = limits.context_window {
                builder.set("contextWindow", Value::from(window));
            }
            if let Some(ids) = vision_model_ids {
                builder.set(
                    "visionModelIds",
                    Value::Array(ids.iter().map(|id| Value::String(id.clone())).collect()),
                );
            }
            if let Some(ids) = enabled_model_ids {
                builder.set(
                    "enabledModelIds",
                    Value::Array(ids.iter().map(|id| Value::String(id.clone())).collect()),
                );
            }
            if let Some(limit) = max_images_per_prompt {
                builder.set("maxImagesPerPrompt", Value::from(*limit));
            }
            if let Some(listed) = listed_models {
                let mut object = Map::new();
                for (id, details) in listed {
                    object.insert(id.clone(), listed_details_value(details));
                }
                builder.set("listedModels", Value::Object(object));
            }
            builder.extend(models_object(models));
            builder.build().to_string()
        }
        StoredModelSecret::ApiKey {
            key,
            zero_data_retention,
            max_tokens,
            account_id,
            gateway_id,
            project_id,
            region,
            limits,
            models,
        } => {
            let models_obj = models_object(models);
            let bare = max_tokens.is_none()
                && account_id.is_none()
                && gateway_id.is_none()
                && project_id.is_none()
                && region.is_none()
                && !zero_data_retention
                && limits.context_window.is_none()
                && limits.cache_capabilities.is_none()
                && models_obj.fields.is_empty();
            if bare {
                return key.clone();
            }
            let mut builder = ObjBuilder::new();
            builder.set("kind", Value::String("api_key".to_owned()));
            builder.set("key", Value::String(key.clone()));
            if let Some(max_tokens) = max_tokens {
                builder.set("maxTokens", Value::from(*max_tokens));
            }
            let mut routing = |builder: &mut ObjBuilder, name: &str, value: &Option<String>| {
                if let Some(value) = value {
                    builder.set(name, Value::String(value.clone()));
                }
            };
            routing(&mut builder, "accountId", account_id);
            routing(&mut builder, "gatewayId", gateway_id);
            routing(&mut builder, "projectId", project_id);
            routing(&mut builder, "region", region);
            if *zero_data_retention {
                builder.set("zeroDataRetention", Value::Bool(true));
            }
            builder.extend(limits_object(limits));
            builder.extend(models_obj);
            builder.build().to_string()
        }
    }
}

fn listed_details_value(details: &ListedModelDetails) -> Value {
    let mut object = Map::new();
    if let Some(window) = details.context_window {
        object.insert("contextWindow".to_owned(), Value::from(window));
    }
    if let Some(max_tokens) = details.max_tokens {
        object.insert("maxTokens".to_owned(), Value::from(max_tokens));
    }
    if let Some(images) = details.images {
        object.insert("images".to_owned(), Value::Bool(images));
    }
    if let Some(reasoning) = details.reasoning {
        object.insert("reasoning".to_owned(), Value::Bool(reasoning));
    }
    Value::Object(object)
}

/// The fields of a connect attempt the validation rules read. Mirrors
/// the DTO's checks in order (provider, room, routing ids, enabled ids,
/// kind rules); the API layer adds its procedure prefix to the message.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ConnectValidationInput {
    pub provider: String,
    /// Flattened `maxTokens` (null clears, so both absent and null read unset).
    pub max_tokens: Option<i64>,
    pub context_window: Option<i64>,
    pub account_id: Option<String>,
    pub gateway_id: Option<String>,
    pub project_id: Option<String>,
    pub region: Option<String>,
    pub enabled_model_ids: Option<Vec<String>>,
    pub base_url: Option<String>,
    pub model_id: Option<String>,
    pub cli: bool,
    pub api_key: Option<String>,
    /// `None` omitted, `Some(None)` explicit new connection,
    /// `Some(Some(id))` an existing one.
    pub credential_id: Option<Option<String>>,
    pub organization: bool,
    pub label: Option<String>,
}

/// The DTO's connect rules (contracts `ModelConnectInputSchema` refine
/// plus the schema-level checks), first failure only.
pub fn validate_connect_input(input: &ConnectValidationInput) -> Result<(), String> {
    if input.provider.trim().is_empty() {
        return Err("provider is required".to_owned());
    }
    if !crate::models::model_output_leaves_input_room(input.max_tokens, input.context_window) {
        return Err("Maximum output tokens must leave room for input".to_owned());
    }
    for (value, field) in [
        (&input.account_id, "accountId"),
        (&input.gateway_id, "gatewayId"),
        (&input.project_id, "projectId"),
        (&input.region, "region"),
    ] {
        if value.as_deref().is_some_and(|id| !id.trim().is_empty())
            && crate::models::model_routing_id(value.as_deref()).is_none()
        {
            return Err(format!("{field}: {}", crate::models::MODEL_ROUTING_ID_MESSAGE));
        }
    }
    if let Some(enabled) = &input.enabled_model_ids
        && (enabled.len() > crate::models::MAX_ENABLED_MODEL_IDS
            || enabled
                .iter()
                .any(|id| id.trim().is_empty() || id.len() > 512))
    {
        return Err("enabledModelIds are invalid".to_owned());
    }
    if input.provider == crate::models::OPENAI_COMPATIBLE_PROVIDER_ID {
        if !input.base_url.as_deref().is_some_and(|url| !url.trim().is_empty()) {
            return Err("Base URL is required for OpenAI-compatible models".to_owned());
        }
        if !input.model_id.as_deref().is_some_and(|id| !id.trim().is_empty()) {
            return Err("Model id is required for OpenAI-compatible models".to_owned());
        }
        return Ok(());
    }
    if input.cli {
        if input.api_key.as_deref().is_some_and(|key| !key.trim().is_empty()) {
            return Err("CLI connections use the CLI's own sign-in, not an API key".to_owned());
        }
        return Ok(());
    }
    let api_key = input.api_key.as_deref().map(str::trim).unwrap_or("");
    if !api_key.is_empty() && api_key.len() < 8 {
        return Err("API key must contain at least 8 characters".to_owned());
    }
    let has_target = matches!(input.credential_id, Some(Some(_)));
    if api_key.is_empty() && input.max_tokens.is_none() && !has_target {
        return Err("API key must contain at least 8 characters".to_owned());
    }
    if input.organization {
        if input.model_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
            return Err("modelId is required".to_owned());
        }
        let label = input.label.as_deref().map(str::trim).unwrap_or("");
        if label.is_empty()
            || label.len() > crate::models::MAX_MODEL_CONNECTION_LABEL
        {
            return Err("label is required".to_owned());
        }
    }
    Ok(())
}
