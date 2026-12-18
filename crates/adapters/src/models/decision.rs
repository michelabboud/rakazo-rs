//! Decision models (`protocol: "decisions"`): the approval role's catalog.
//!
//! TS source: `approvals/decision-specs.ts` pulling the per-host specs of
//! `providers/decision/*/decision-model.ts`, and the catalog half in
//! `approvals/decision-models.ts`.

use rakazo_contracts::models::{ModelCatalogAuth, ModelCatalogEntry, ModelCatalogProtocol};

/// How a decision model's confidence relates to its answer probability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfidenceScale {
    /// Confidence is `2p - 1`.
    Linear,
}

impl ConfidenceScale {
    pub fn as_str(&self) -> &'static str {
        match self {
            ConfidenceScale::Linear => "linear",
        }
    }
}

/// Calibration of one decision model spec.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DecisionCalibration {
    pub confidence_scale: ConfidenceScale,
    /// The p a pass needs before the action runs without asking.
    pub min_pass_probability: f64,
}

/// One decision model: identity, pricing provenance and its catalog entry.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionModelSpec {
    pub provider: &'static str,
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub input_usd_per_million: f64,
    pub pricing_version: &'static str,
    pub pricing_url: &'static str,
    pub calibration: DecisionCalibration,
    /// Environment variable carrying the deployment key, when there is one.
    pub deployment_key_env: Option<&'static str>,
    /// Whether its host can keep requests to endpoints that retain no prompts.
    pub data_retention_control: bool,
    pub included_by_default: bool,
    pub catalog: Option<ModelCatalogEntry>,
}

/// All decision model specs, in TS order.
pub fn decision_model_specs() -> &'static [DecisionModelSpec] {
    static SPECS: std::sync::OnceLock<Vec<DecisionModelSpec>> = std::sync::OnceLock::new();
    SPECS.get_or_init(|| {
        vec![
    DecisionModelSpec {
        provider: "openrouter",
        id: "typesafe/jev-1.14",
        aliases: &[],
        input_usd_per_million: 0.042,
        pricing_version: "decision-pricing-2026-11-17",
        pricing_url: "https://openrouter.ai/typesafe/jev-1.14",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: Some("OPENROUTER_API_KEY"),
        data_retention_control: true,
        included_by_default: true,
        catalog: Some(decision_catalog_entry(
            "openrouter",
            "OpenRouter",
            "typesafe/jev-1.14",
            "Jev 1.14",
        )),
    },
    DecisionModelSpec {
        provider: "openrouter",
        id: "microsoft/microsoft-decision-1.1",
        aliases: &[],
        input_usd_per_million: 0.042,
        pricing_version: "decision-pricing-2026-11-20",
        pricing_url: "https://openrouter.ai/microsoft/microsoft-decision-1.1",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.66,
        },
        deployment_key_env: Some("OPENROUTER_API_KEY"),
        data_retention_control: true,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "openrouter",
            "OpenRouter",
            "microsoft/microsoft-decision-1.1",
            "Microsoft Decision 1.1",
        )),
    },
    DecisionModelSpec {
        provider: "typesafe",
        id: "jev-1.14",
        aliases: &["jev-latest"],
        input_usd_per_million: 0.042,
        pricing_version: "decision-pricing-2026-11-17",
        pricing_url: "https://help.typesafe.ai/articles/5187202169-how-much-does-jev-cost",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: Some("TYPESAFE_API_KEY"),
        data_retention_control: false,
        included_by_default: false,
        catalog: None,
    },
    DecisionModelSpec {
        provider: "opencode-go",
        id: "jev-1.14",
        aliases: &[],
        input_usd_per_million: 0.042,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/go/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode-go",
            "OpenCode Go",
            "jev-1.14",
            "Jev 1.14",
        )),
    },
    DecisionModelSpec {
        provider: "opencode-go",
        id: "gemini-decision-1",
        aliases: &[],
        input_usd_per_million: 0.1,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/go/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode-go",
            "OpenCode Go",
            "gemini-decision-1",
            "Gemini Decision 1",
        )),
    },
    DecisionModelSpec {
        provider: "opencode-go",
        id: "gpt-6-luna-decision",
        aliases: &[],
        input_usd_per_million: 0.1,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/go/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode-go",
            "OpenCode Go",
            "gpt-6-luna-decision",
            "GPT-6 Luna Decision",
        )),
    },
    DecisionModelSpec {
        provider: "opencode",
        id: "jev-1.14",
        aliases: &[],
        input_usd_per_million: 0.042,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/models/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode",
            "OpenCode Zen",
            "jev-1.14",
            "Jev 1.14",
        )),
    },
    DecisionModelSpec {
        provider: "opencode",
        id: "gemini-decision-1",
        aliases: &[],
        input_usd_per_million: 0.1,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/models/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode",
            "OpenCode Zen",
            "gemini-decision-1",
            "Gemini Decision 1",
        )),
    },
    DecisionModelSpec {
        provider: "opencode",
        id: "gpt-6-luna-decision",
        aliases: &[],
        input_usd_per_million: 0.1,
        pricing_version: "decision-pricing-2026-12-11",
        pricing_url: "https://opencode.ai/docs/console/models/",
        calibration: DecisionCalibration {
            confidence_scale: ConfidenceScale::Linear,
            min_pass_probability: 0.75,
        },
        deployment_key_env: None,
        data_retention_control: false,
        included_by_default: false,
        catalog: Some(decision_catalog_entry(
            "opencode",
            "OpenCode Zen",
            "gpt-6-luna-decision",
            "GPT-6 Luna Decision",
        )),
    },
        ]
    })
}

fn decision_catalog_entry(
    provider: &str,
    provider_name: &str,
    id: &str,
    label: &str,
) -> ModelCatalogEntry {
    ModelCatalogEntry {
        protocol: Some(ModelCatalogProtocol::Decisions),
        recommended: None,
        credential_ids: None,
        managed: None,
        credit_offering_id: None,
        offering_label: None,
        provider: provider.to_owned(),
        provider_name: Some(provider_name.to_owned()),
        subscription_name: None,
        subscription_name_id: None,
        id: id.to_owned(),
        label: label.to_owned(),
        billing: "Uses your API key".to_owned(),
        auth: Some(ModelCatalogAuth::ApiKey),
        oauth_label: None,
        auth_hint: None,
        subscription: None,
        sign_in: None,
        sign_in_setup: None,
        cli_setup: None,
        reasoning: None,
        thinking_levels: None,
        default_capabilities: None,
        images: None,
        context_window: None,
        max_tokens: None,
        placeholder: None,
        catalog_probe: None,
        routing_fields: None,
        data_retention_control: None,
        endpoint_presets: None,
        live: None,
    }
}

/// The spec for one provider and model id, aliases included.
pub fn decision_model(provider: &str, id: &str) -> Option<&'static DecisionModelSpec> {
    decision_model_specs()
        .iter()
        .find(|model| model.provider == provider && (model.id == id || model.aliases.contains(&id)))
}

/// Catalog entries of the specs that carry one, with data retention added
/// where the spec offers it.
pub fn decision_model_catalog() -> Vec<ModelCatalogEntry> {
    decision_model_specs()
        .iter()
        .filter_map(|model| {
            model.catalog.as_ref().map(|entry| {
                let mut entry = entry.clone();
                if model.data_retention_control {
                    entry.data_retention_control = Some(true);
                }
                entry
            })
        })
        .collect()
}

/// Input cost of a decision call at the spec's price (USD).
pub fn decision_input_cost(spec: &DecisionModelSpec, tokens: f64) -> f64 {
    tokens * spec.input_usd_per_million / 1_000_000.0
}
