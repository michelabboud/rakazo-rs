//! The model catalog: cards, provider facts, the allow list, decision
//! models, the local server, and the types other areas ask models through.
//!
//! TS sources: `runtime/pi/models/*`, `models/model-provider-registry.ts`,
//! `models/model-provider-allowlist.ts`, `models/model-modalities.ts`,
//! `approvals/decision-*.ts`. Bundled data lives in `data/`.

pub mod allowlist;
pub mod ask;
pub mod card;
pub mod catalog;
pub mod decision;
pub mod local;
pub mod registry;

pub use allowlist::{
    carried_bot_pin, carried_routine_pin, compatible_endpoint_presets_for, CarriedBotPin,
    CarriedRoutinePin, ModelProviderNotAllowedError, ProviderAllowlist,
    compatible_endpoint_presets, MODEL_PROVIDER_NOT_ALLOWED_CODE,
    MODEL_PROVIDER_NOT_ALLOWED_ERROR,
};
pub use ask::{Ask, AskError, AskModel, AskScope, BotModel};
pub use card::{
    apply_compatibility, calculate_cost, clamp_thinking_level, maximum_call_cost,
    supported_thinking_levels, CostParts, InputKind, ModelApi, ModelCard, ModelCost,
    ModelCostTier, TokenCounts,
};
pub use catalog::{
    catalog_model_available_for_auth, catalog_model_label, is_chat_model_id, is_recommended,
    serves_agents, Catalog, CatalogAuthKind, CatalogEnv, CatalogError, Sibling,
};
pub use decision::{
    decision_input_cost, decision_model, decision_model_catalog, ConfidenceScale,
    decision_model_specs, DecisionCalibration, DecisionModelSpec,
};
pub use local::{
    declared_model_ids, input_modalities, local_base_url, local_cards, local_model_ids,
    LOCAL_PROVIDER_NAME,
};
pub use registry::{
    provider_facts, provider_table, CliConnection, DeploymentKey, HostCredentials, KeyCheck,
    MediaKinds, ProviderFacts, ProviderSignIn, SubscriptionModel,
};
