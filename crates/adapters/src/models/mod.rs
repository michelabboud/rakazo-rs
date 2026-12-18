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
pub mod codex_catalog;
pub mod decision;
pub mod endpoint;
pub mod endpoint_transport;
pub mod key_check;
pub mod live_cache;
pub mod live_catalog;
pub mod local;
pub mod model_list;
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
pub use codex_catalog::{
    apply_codex_live_catalog, codex_live_lists_model, codex_live_model, fetch_codex_catalog,
    parse_codex_catalog, resolve_codex_default_model, CodexCatalogAccount, CodexCatalogCache,
    CodexCatalogModel, CodexCatalogResult, CodexFailure, CODEX_MODELS_ENDPOINT,
};
pub use endpoint::{
    allow_private_from_env, assert_request_url, check_addresses, check_url, headers_carry_authorization,
    ip_literal, ip_version, is_cloud_metadata_address, is_cloud_metadata_host,
    is_link_local_address, is_loopback_host, is_non_public_address, is_private_hostname,
    loopback_on_host, normalize_base_url, normalize_host, parse_env_flag, parse_model_headers,
    preset_hosts_for, require_https, ConnectionSetupError, EndpointPolicy, MCP_ALLOW_PRIVATE_ENDPOINT,
    PRIVATE_MODEL_ENDPOINT_MESSAGE,
};
pub use endpoint_transport::{ModelHttp, ModelHttpError, ModelHttpRequest, MODEL_CONNECT_TIMEOUT_MS};
pub use key_check::{
    assert_header_safe_api_key, key_check_rejection, verify_catalog_provider_api_key,
    KEY_CHECK_CANCELLED,
};
pub use live_cache::{
    live_model_catalog_enabled, live_model_catalog_enabled_from_env, CatalogFetch, CatalogFetchFn,
    LiveCatalogCache, LiveCatalogOptions,
};
pub use live_catalog::{
    apply_provider_live_catalog, catalog_version, natural_cmp, overlay_live_catalog,
    trusted_provider_models, CatalogSpaceAuth, ProviderCatalogCache,
};
pub use model_list::{
    list_model_details, list_models, listed_model_details, listed_model_pricing,
    preset_key_verdict, probe_catalog_provider_models, ListInput, ListedModel, ListedPricing,
    PROBE_HAND_FILL_HINT,
};
