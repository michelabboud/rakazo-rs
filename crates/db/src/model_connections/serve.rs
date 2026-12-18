//! Whether a connection serves a model, and a connection's saved
//! settings for one model (H3-H5).

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::model_secret::{
    parse_model_secret, usable_model_id, StoredModelSecret,
};
use rakazo_contracts::models::{ModelApiProtocol, ModelSettings};

use super::rows::PreferenceRow;

/// Catalog and deployment facts the serving rules read. The api and
/// worker build one from MOD-1's catalog and the environment.
pub trait ModelFacts {
    /// Facts of a bundled or live card, when the catalog knows the model.
    fn card_facts(&self, provider: &str, model_id: &str) -> Option<CardFacts>;
    /// The deployment key's default model for a provider, when its
    /// environment key is set.
    fn deployment_default_model(&self, provider: &str) -> Option<&'static str>;
}

/// Card facts a serving rule needs.
#[derive(Clone, Debug, PartialEq)]
pub struct CardFacts {
    pub reasoning: bool,
    pub thinking_levels: Vec<ThinkingLevel>,
    pub context_window: i64,
    pub max_tokens: i64,
    pub images: bool,
}

fn is_batch_model(model_id: &str) -> bool {
    model_id.ends_with(":batch")
}

/// Whether `secret` (already opened) can serve `provider`/`modelId`
/// (H4). With no secret, only the deployment key's default model.
pub fn secret_serves_agents(
    secret: Option<&StoredModelSecret>,
    provider: &str,
    model_id: &str,
    facts: &dyn ModelFacts,
) -> bool {
    match secret {
        Some(StoredModelSecret::OpenAiCompatible {
            enabled_model_ids: Some(enabled),
            ..
        }) => enabled.iter().any(|id| id == model_id),
        Some(_) => !is_batch_model(model_id),
        None => facts.deployment_default_model(provider) == Some(model_id),
    }
}

/// Whether the connection with this sealed secret serves the model.
/// An unopenable secret serves nothing.
pub fn serves_agents(
    sealed: Option<&str>,
    provider: &str,
    model_id: &str,
    facts: &dyn ModelFacts,
) -> bool {
    let secret = sealed.and_then(|text| parse_model_secret(text).ok());
    secret_serves_agents(secret.as_ref(), provider, model_id, facts)
}

/// Open a sealed secret; corrupt text reads as absent.
pub fn open_secret(sealed: &str) -> Option<StoredModelSecret> {
    parse_model_secret(sealed).ok()
}

/// The saved settings for one model on one connection (H3): the
/// preference's model (usable) or the secret map's first entry picks
/// the model; its per-model settings apply, with the preference's
/// thinking level on top when the entry has none.
pub fn settings_for(
    secret: &StoredModelSecret,
    preference: Option<&PreferenceRow>,
) -> Option<(String, ModelSettings)> {
    let model_id = preference
        .and_then(|row| row.model_id.as_deref())
        .and_then(usable_model_id)
        .or_else(|| secret.models().and_then(|models| models.first()).map(|(id, _)| id.clone()))?;
    let mut settings = secret
        .models()
        .and_then(|models| models.iter().find(|(id, _)| id == &model_id))
        .map(|(_, settings)| settings.clone())
        .unwrap_or_default();
    if settings.thinking_level.is_none() {
        settings.thinking_level = preference
            .and_then(|row| row.thinking_level.as_deref())
            .and_then(|level| serde_json::from_value::<ThinkingLevel>(serde_json::Value::String(level.to_owned())).ok());
    }
    Some((model_id, settings))
}

/// Whether a secret's kind may serve an images purpose at all:
/// only chat-shaped connections (never a sign-in secret for media).
pub fn secret_kind_for_media(secret: &StoredModelSecret) -> bool {
    matches!(
        secret,
        StoredModelSecret::ApiKey { .. } | StoredModelSecret::OpenAiCompatible { .. }
    )
}

/// The endpoint a secret calls: compatible servers carry their own;
/// catalog providers use their pinned base URL through the facts.
pub fn secret_base_url(secret: &StoredModelSecret) -> Option<&str> {
    match secret {
        StoredModelSecret::OpenAiCompatible { base_url, .. } => Some(base_url),
        _ => None,
    }
}

/// The wire protocol a secret calls with.
pub fn secret_api_protocol(secret: &StoredModelSecret) -> Option<ModelApiProtocol> {
    match secret {
        StoredModelSecret::OpenAiCompatible { api_protocol, .. } => *api_protocol,
        _ => None,
    }
}
