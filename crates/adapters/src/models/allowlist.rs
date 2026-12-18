//! The deployment's provider allow list and the pins a copy may carry.
//!
//! TS source: `models/model-provider-allowlist.ts` and the endpoint
//! presets of `models/endpoints/openai-compatible-url.ts`.

use std::collections::HashSet;
use std::fmt;

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::{
    canonical_pi_provider_id, CompatibleEndpointPreset, ModelApiProtocol,
};

/// Refusal text shared by every allowlist gate.
pub const MODEL_PROVIDER_NOT_ALLOWED_ERROR: &str =
    "This model provider is not allowed on this server.";

/// Data code of the allowlist refusal (HTTP 400).
pub const MODEL_PROVIDER_NOT_ALLOWED_CODE: &str = "model_provider_not_allowed";

/// A provider this deployment does not offer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelProviderNotAllowedError;

impl ModelProviderNotAllowedError {
    pub fn message(&self) -> &'static str {
        MODEL_PROVIDER_NOT_ALLOWED_ERROR
    }

    pub fn code(&self) -> &'static str {
        MODEL_PROVIDER_NOT_ALLOWED_CODE
    }
}

impl fmt::Display for ModelProviderNotAllowedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(MODEL_PROVIDER_NOT_ALLOWED_ERROR)
    }
}

impl std::error::Error for ModelProviderNotAllowedError {}

/// Catalog provider ids a deployment lets its users connect. Unset or
/// blank means every provider (`ids: None`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderAllowlist {
    ids: Option<HashSet<String>>,
}

impl ProviderAllowlist {
    /// Every provider is allowed.
    pub fn unrestricted() -> ProviderAllowlist {
        ProviderAllowlist { ids: None }
    }

    /// Parse the `RAKAZO_MODEL_PROVIDER_ALLOWLIST` value: comma list,
    /// trimmed, lower case, canonical; empty means every provider.
    pub fn from_raw(raw: Option<&str>) -> ProviderAllowlist {
        let Some(raw) = raw.map(str::trim).filter(|raw| !raw.is_empty()) else {
            return ProviderAllowlist::unrestricted();
        };
        let ids: HashSet<String> = raw
            .split(',')
            .map(|id| canonical_pi_provider_id(&id.trim().to_lowercase()).to_owned())
            .filter(|id| !id.is_empty())
            .collect();
        if ids.is_empty() {
            ProviderAllowlist::unrestricted()
        } else {
            ProviderAllowlist { ids: Some(ids) }
        }
    }

    pub fn is_unrestricted(&self) -> bool {
        self.ids.is_none()
    }

    /// Whether users may connect, run, or import this provider here.
    pub fn allowed(&self, provider: &str) -> bool {
        match &self.ids {
            None => true,
            Some(ids) => ids.contains(canonical_pi_provider_id(provider)),
        }
    }

    /// Refuse a provider this deployment's allowlist leaves out.
    pub fn assert_allowed(&self, provider: &str) -> Result<(), ModelProviderNotAllowedError> {
        if self.allowed(provider) {
            Ok(())
        } else {
            Err(ModelProviderNotAllowedError)
        }
    }
}

/// The model pin a copied or restored bot may be born with. The thinking
/// level is its own setting and travels either way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarriedBotPin {
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub model_credential_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
}

/// The pin a copied bot keeps: provider and model only while the
/// deployment allowlist offers that provider.
pub fn carried_bot_pin(
    allow: &ProviderAllowlist,
    source_provider: Option<&str>,
    source_model_id: Option<&str>,
    source_credential_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
) -> CarriedBotPin {
    match source_provider {
        Some(provider) if allow.allowed(provider) => CarriedBotPin {
            model_provider: Some(provider.to_owned()),
            model_id: source_model_id.map(str::to_owned),
            model_credential_id: source_credential_id.map(str::to_owned),
            thinking_level,
        },
        _ => CarriedBotPin {
            thinking_level,
            ..CarriedBotPin::default()
        },
    }
}

/// The pin a restored routine keeps: a routine's thinking level belongs
/// to its pinned model, so it goes when the pin does.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CarriedRoutinePin {
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub thinking_level: Option<ThinkingLevel>,
}

pub fn carried_routine_pin(
    allow: &ProviderAllowlist,
    source_provider: Option<&str>,
    source_model_id: Option<&str>,
    thinking_level: Option<ThinkingLevel>,
) -> CarriedRoutinePin {
    match source_provider {
        Some(provider) if allow.allowed(provider) => CarriedRoutinePin {
            model_provider: Some(provider.to_owned()),
            model_id: source_model_id.map(str::to_owned),
            thinking_level,
        },
        _ => CarriedRoutinePin::default(),
    }
}

/// Hosted compatible services the catalog offers by name. Each needs a key.
pub fn compatible_endpoint_presets() -> &'static [CompatibleEndpointPreset] {
    static PRESETS: std::sync::OnceLock<Vec<CompatibleEndpointPreset>> =
        std::sync::OnceLock::new();
    PRESETS.get_or_init(|| {
        vec![
    CompatibleEndpointPreset {
        id: Some("ollama-cloud".to_owned()),
        name: "Ollama Cloud".to_owned(),
        base_url: "https://ollama.com/v1".to_owned(),
        public_models: None,
        api_protocol: None,
    },
    CompatibleEndpointPreset {
        id: Some("concentrate".to_owned()),
        name: "Concentrate AI".to_owned(),
        base_url: "https://api.concentrate.ai/v1".to_owned(),
        public_models: Some(true),
        api_protocol: Some(ModelApiProtocol::Responses),
    },
    CompatibleEndpointPreset {
        id: Some("deepinfra".to_owned()),
        name: "DeepInfra".to_owned(),
        base_url: "https://api.deepinfra.com/v1/openai".to_owned(),
        public_models: None,
        api_protocol: None,
    },
        ]
    })
}

/// The presets a deployment allowlist still offers: a preset stays only
/// when the list names its id.
pub fn compatible_endpoint_presets_for(
    allow: &ProviderAllowlist,
) -> Vec<CompatibleEndpointPreset> {
    if allow.is_unrestricted() {
        return compatible_endpoint_presets().to_vec();
    }
    compatible_endpoint_presets()
        .iter()
        .filter(|preset| preset.id.as_deref().is_some_and(|id| allow.allowed(id)))
        .cloned()
        .collect()
}
