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

#[cfg(test)]
mod tests {
    use super::*;
    use rakazo_contracts::models::ModelContextLimits;

    struct Facts {
        deployment: Option<(&'static str, &'static str)>,
    }

    impl ModelFacts for Facts {
        fn card_facts(&self, _provider: &str, _model_id: &str) -> Option<CardFacts> {
            None
        }
        fn deployment_default_model(&self, provider: &str) -> Option<&'static str> {
            self.deployment
                .filter(|(owner, _)| *owner == provider)
                .map(|(_, model)| model)
        }
    }

    fn empty_limits() -> ModelContextLimits {
        ModelContextLimits {
            cache_capabilities: None,
            context_window: None,
        }
    }

    fn api_key() -> StoredModelSecret {
        StoredModelSecret::ApiKey {
            key: "sk-test-1234".to_owned(),
            zero_data_retention: false,
            max_tokens: None,
            account_id: None,
            gateway_id: None,
            project_id: None,
            region: None,
            limits: empty_limits(),
            models: None,
        }
    }

    fn compatible(enabled: Option<Vec<String>>) -> StoredModelSecret {
        StoredModelSecret::OpenAiCompatible {
            base_url: "https://api.example.test/v1".to_owned(),
            api_protocol: None,
            headers: None,
            api_key: None,
            reasoning: None,
            thinking_level: None,
            max_tokens: None,
            vision_model_ids: None,
            enabled_model_ids: enabled,
            max_images_per_prompt: None,
            listed_models: None,
            limits: empty_limits(),
            models: None,
        }
    }

    fn preference(model_id: Option<&str>, thinking: Option<&str>) -> PreferenceRow {
        PreferenceRow {
            user_id: "u1".to_owned(),
            credential_id: "c1".to_owned(),
            model_id: model_id.map(str::to_owned),
            thinking_level: thinking.map(str::to_owned),
            updated_at: chrono::NaiveDateTime::default(),
        }
    }

    #[test]
    fn api_key_secret_serves_anything_except_batch() {
        let facts = Facts { deployment: None };
        let secret = api_key();
        assert!(secret_serves_agents(Some(&secret), "openai", "gpt-5.5", &facts));
        assert!(!secret_serves_agents(Some(&secret), "openai", "gpt-5.5:batch", &facts));
        let oauth = StoredModelSecret::Oauth {
            credential: None,
            reconnect_required: true,
            max_tokens: None,
            models: None,
        };
        assert!(secret_serves_agents(Some(&oauth), "openai", "gpt-5.5", &facts));
        assert!(!secret_serves_agents(Some(&oauth), "openai", "gpt-5.5:batch", &facts));
    }

    #[test]
    fn compatible_secret_serves_only_enabled_models() {
        let facts = Facts { deployment: None };
        let listed = compatible(Some(vec!["m1".to_owned()]));
        assert!(secret_serves_agents(Some(&listed), "openai-compatible", "m1", &facts));
        assert!(!secret_serves_agents(Some(&listed), "openai-compatible", "m2", &facts));
        let open = compatible(None);
        assert!(secret_serves_agents(Some(&open), "openai-compatible", "m2", &facts));
        assert!(!secret_serves_agents(Some(&open), "openai-compatible", "m2:batch", &facts));
    }

    #[test]
    fn no_secret_serves_only_the_deployment_default() {
        let facts = Facts {
            deployment: Some(("openai", "gpt-5.5")),
        };
        assert!(secret_serves_agents(None, "openai", "gpt-5.5", &facts));
        assert!(!secret_serves_agents(None, "openai", "gpt-4o", &facts));
        assert!(!secret_serves_agents(None, "anthropic", "gpt-5.5", &facts));
        assert!(serves_agents(None, "openai", "gpt-5.5", &facts));
        assert!(serves_agents(Some("sk-bare-key-1"), "openai", "anything", &facts));
    }

    #[test]
    fn settings_for_prefers_preference_model_and_thinking() {
        let mut secret = api_key();
        if let StoredModelSecret::ApiKey { models, .. } = &mut secret {
            *models = Some(vec![
                (
                    "m1".to_owned(),
                    ModelSettings {
                        context_window: Some(10),
                        ..ModelSettings::default()
                    },
                ),
                ("m2".to_owned(), ModelSettings::default()),
            ]);
        }
        let pref = preference(Some("m2"), Some("high"));
        let (model, settings) = settings_for(&secret, Some(&pref)).expect("settings");
        assert_eq!(model, "m2");
        assert_eq!(settings.thinking_level, Some(ThinkingLevel::High));
        assert_eq!(settings.context_window, None);

        let pref = preference(Some("m9"), Some("low"));
        let (model, settings) = settings_for(&secret, Some(&pref)).expect("settings");
        assert_eq!(model, "m9");
        assert_eq!(settings.thinking_level, Some(ThinkingLevel::Low));

        let (model, settings) = settings_for(&secret, None).expect("settings");
        assert_eq!(model, "m1");
        assert_eq!(settings.context_window, Some(10));

        let blank = preference(Some("  "), None);
        let (model, _) = settings_for(&secret, Some(&blank)).expect("settings");
        assert_eq!(model, "m1");

        assert_eq!(settings_for(&api_key(), None), None);
    }

    #[test]
    fn media_kind_and_endpoint_accessors() {
        assert!(secret_kind_for_media(&api_key()));
        assert!(secret_kind_for_media(&compatible(None)));
        let oauth = StoredModelSecret::Oauth {
            credential: None,
            reconnect_required: false,
            max_tokens: None,
            models: None,
        };
        assert!(!secret_kind_for_media(&oauth));
        assert_eq!(
            secret_base_url(&compatible(None)),
            Some("https://api.example.test/v1")
        );
        assert_eq!(secret_base_url(&api_key()), None);
        assert_eq!(secret_api_protocol(&api_key()), None);
    }
}
