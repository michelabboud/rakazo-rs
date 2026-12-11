//! TS source: packages/contracts/src/models/deployment-model.ts, media-models.ts,
//! model-provider.ts, model-roles.ts, model-backups.ts, provider-settings.ts, voice.ts,
//! voice-errors.ts, model-headers.ts, model-connections.ts, models-rpc.ts,
//! openai-compatible-ui.ts (constants), voice-connection-ui.ts (constants).
//! Provider-settings field shape is shared with computers (computers re-exports the alias).

use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer, Serialize};

use crate::ids::{Id, ThinkingLevel};
use crate::spaces::SettingsScope;

/// Distinguishes explicit JSON `null` from an omitted field for `Option<Option<T>>`.
pub(crate) fn de_opt_nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    let value = Option::<T>::deserialize(deserializer)?;
    Ok(Some(value))
}

pub const MODEL_KEY_REJECTED_ERROR: &str = "API key was rejected by the provider.";
pub const GOOGLE_KEY_AUTHENTICATION_ERROR: &str = "Google API key authentication failed. Copy the full key from Google AI Studio, or create a new key there.";
pub const MODEL_SIGN_IN_EXPIRED_ERROR: &str = "This code expired. Start again.";
pub const MODEL_KEY_FORMAT_ERROR: &str = "That doesn't look like an API key. Paste only the key.";
pub const DEFAULT_MODEL_MAX_TOKENS: i64 = 4_096;
pub const DEFAULT_MODEL_CONTEXT_WINDOW: i64 = 262_144;
pub const MAX_MODEL_CONTEXT_WINDOW: i64 = 2_147_483_647;
pub const MAX_MODEL_MAX_TOKENS: i64 = MAX_MODEL_CONTEXT_WINDOW;
pub const MAX_MODEL_SETTINGS_PER_CONNECTION: usize = 200;
pub const MAX_MODEL_BACKUPS: usize = 10;
pub const OPENAI_COMPATIBLE_PROVIDER_ID: &str = "openai-compatible";
pub const MAX_ENABLED_MODEL_IDS: usize = 500;
pub const MAX_MODEL_DISCONNECT_NAMES: usize = 3;
pub const MAX_MODEL_CONNECTION_LABEL: usize = 80;
pub const MODEL_ROUTING_ID_MESSAGE: &str =
    "Use only letters, numbers, dashes, and underscores, up to 64 characters.";
pub const ORGANIZATION_MODEL_API_KEY_MIN_LENGTH: usize = 8;
pub const DEFAULT_COMPATIBLE_TTS_MODEL: &str = "mlx-community/Kokoro-82M-bf16";
pub const DEFAULT_COMPATIBLE_STT_MODEL: &str = "mlx-community/whisper-large-v3-turbo-asr-fp16";
pub const MAX_TRANSCRIPTION_VOCABULARY_LENGTH: usize = 500;
pub const MIN_VOICE_API_KEY_LENGTH: usize = 8;

pub fn canonical_pi_provider_id(provider: &str) -> &str {
    if provider == "azure-openai-responses" {
        "azure"
    } else {
        provider
    }
}

pub fn stored_pi_provider_ids(provider: &str) -> Vec<String> {
    let canonical = canonical_pi_provider_id(provider);
    if canonical == "azure" {
        vec!["azure".to_owned(), "azure-openai-responses".to_owned()]
    } else {
        vec![provider.to_owned()]
    }
}

/// Routing ids are a single URL path segment: letters/digits/-/_ up to 64 chars.
pub fn model_routing_id(value: Option<&str>) -> Option<String> {
    let id = value?.trim();
    if !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        Some(id.to_owned())
    } else {
        None
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeploymentProviderModel {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DeploymentProvider {
    pub id: String,
    pub name: String,
    pub models: Vec<DeploymentProviderModel>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeploymentModelSettings {
    pub provider: Option<String>,
    pub model_id: Option<String>,
    pub key_saved: bool,
    pub providers: Vec<DeploymentProvider>,
}

/// A null provider goes back to the environment's model and removes the saved key.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DeploymentModelUpdate {
    Set {
        provider: String,
        #[serde(rename = "modelId")]
        model_id: String,
        #[serde(rename = "apiKey", default, skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    Clear {
        provider: Option<()>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaModelRole {
    Image,
    Video,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaModelChoice {
    pub credential_id: Id,
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaModelOption {
    #[serde(flatten)]
    pub choice: MediaModelChoice,
    pub label: String,
    pub provider: String,
    pub connection_label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaModelRoleView {
    pub options: Vec<MediaModelOption>,
    pub selected: Option<MediaModelChoice>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaModelsView {
    pub image: MediaModelRoleView,
    pub video: MediaModelRoleView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderSettingsFieldKind {
    Text,
    Secret,
    Url,
    Select,
    Toggle,
    List,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettingsFieldOption {
    pub value: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettingsVisibleWhen {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderSettingsCheck {
    pub pattern: String,
    pub message: String,
}

/// One field of a provider's settings form (provider-settings.ts).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderSettingsField {
    pub key: String,
    pub label: String,
    pub kind: ProviderSettingsFieldKind,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ProviderSettingsFieldOption>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub validation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    #[serde(rename = "default", default, skip_serializing_if = "Option::is_none")]
    pub default_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advanced: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible_when: Option<ProviderSettingsVisibleWhen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<ProviderSettingsCheck>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes_secrets: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryProviderDescriptor {
    pub id: String,
    pub display_name: String,
    pub fields: Vec<ProviderSettingsField>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheScope {
    Account,
    Connection,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheRetentionMode {
    None,
    Short,
    Long,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_tokens: Option<i64>,
    pub scope: CacheScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_mode: Option<CacheRetentionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_cost_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_cost_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub write_cost_per_million: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelContextLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_capabilities: Option<CacheCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
}

pub fn model_output_leaves_input_room(
    max_tokens: Option<i64>,
    context_window: Option<i64>,
) -> bool {
    match (max_tokens, context_window) {
        (Some(max), Some(ctx)) => max < ctx,
        _ => true,
    }
}

/// One model's own settings on a connection.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_images_per_prompt: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<ThinkingLevel>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSettingsSave {
    pub credential_id: Id,
    pub model_id: String,
    pub settings: ModelSettings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelApiProtocol {
    #[serde(rename = "chat-completions")]
    ChatCompletions,
    #[serde(rename = "responses")]
    Responses,
    #[serde(rename = "anthropic-messages")]
    AnthropicMessages,
}

pub const MODEL_API_PROTOCOLS: [(&str, &str); 3] = [
    ("chat-completions", "Chat Completions"),
    ("responses", "Responses"),
    ("anthropic-messages", "Anthropic Messages"),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCredentialAuthKind {
    ApiKey,
    Oauth,
    OpenaiCompatible,
    Cli,
}

/// model-connections.ts ModelCredentialSchema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCredential {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preserve_model_order: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preference_rank: Option<i64>,
    #[serde(flatten)]
    pub context_limits: ModelContextLimits,
    pub id: Id,
    pub provider: String,
    pub label: String,
    pub has_key: bool,
    pub is_default: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header_names: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<ModelApiProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_data_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_images_per_prompt: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_model_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_model_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_settings: Option<BTreeMap<String, ModelSettings>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_defaults: Option<BTreeMap<String, ModelSettings>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_kind: Option<ModelCredentialAuthKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconnect_required: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelBackupChoice {
    pub provider: String,
    #[serde(rename = "modelId")]
    pub model_id: String,
}

pub fn backup_choice_key(choice: &ModelBackupChoice) -> String {
    format!(
        "[{},{}]",
        serde_json::to_string(canonical_pi_provider_id(&choice.provider)).unwrap_or_default(),
        serde_json::to_string(&choice.model_id).unwrap_or_default()
    )
}

/// An existing connection's id, null for a new one, omitted for the newest.
pub type ModelConnectionTarget = Option<Option<Id>>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDisconnectPreview {
    pub main_model: bool,
    pub other_choice: bool,
    pub used_by: Vec<String>,
    pub used_by_total: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelRoutingField {
    #[serde(rename = "accountId")]
    AccountId,
    #[serde(rename = "gatewayId")]
    GatewayId,
    #[serde(rename = "projectId")]
    ProjectId,
    #[serde(rename = "region")]
    Region,
}

/// model-headers.ts ModelHeadersSchema.
pub type ModelHeaders = BTreeMap<String, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelHeaderRow {
    pub name: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelConnectInput {
    #[serde(flatten)]
    pub context_limits: ModelContextLimits,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_data_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ModelHeaders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<ModelApiProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub credential_id: ModelConnectionTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_images_per_prompt: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_model_ids: Option<Vec<String>>,
}

/// OrganizationModelConnectInputSchema: like connect, but apiKey/modelId/label
/// are required and no existing credential may be targeted.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationModelConnectInput {
    #[serde(flatten)]
    pub context_limits: ModelContextLimits,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli: Option<bool>,
    pub api_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zero_data_retention: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ModelHeaders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<ModelApiProtocol>,
    pub label: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_tokens: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub max_images_per_prompt: Option<Option<i64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_model_ids: Option<Vec<String>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelOAuthSignInMode {
    #[serde(rename = "device-code")]
    DeviceCode,
    #[serde(rename = "auth-url")]
    AuthUrl,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all_fields = "camelCase")]
pub enum ModelOAuthBegin {
    #[serde(rename = "device-code")]
    DeviceCode {
        #[serde(rename = "loginId")]
        login_id: String,
        provider: String,
        #[serde(rename = "verificationUri")]
        verification_uri: String,
        #[serde(rename = "expiresInSeconds")]
        expires_in_seconds: i64,
        #[serde(rename = "userCode")]
        user_code: String,
    },
    #[serde(rename = "auth-url")]
    AuthUrl {
        #[serde(rename = "loginId")]
        login_id: String,
        provider: String,
        #[serde(rename = "verificationUri")]
        verification_uri: String,
        #[serde(rename = "expiresInSeconds")]
        expires_in_seconds: i64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibleEndpointPreset {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_models: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<ModelApiProtocol>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelCatalogAuth {
    #[serde(rename = "api-key")]
    ApiKey,
    #[serde(rename = "oauth")]
    Oauth,
    #[serde(rename = "both")]
    Both,
    #[serde(rename = "cli")]
    Cli,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelCatalogProtocol {
    Chat,
    Decisions,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSignInSetup {
    pub label: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCliSetup {
    pub sign_in_command: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDefaultCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_levels: Option<Vec<ThinkingLevel>>,
}

/// model-connections.ts ModelCatalogEntrySchema.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCatalogEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ModelCatalogProtocol>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ids: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_offering_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offering_label: Option<String>,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_name_id: Option<String>,
    pub id: String,
    pub label: String,
    pub billing: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<ModelCatalogAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<ModelOAuthSignInMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sign_in_setup: Option<ModelSignInSetup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_setup: Option<ModelCliSetup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_levels: Option<Vec<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_capabilities: Option<ModelDefaultCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_probe: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing_fields: Option<Vec<ModelRoutingField>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_retention_control: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_presets: Option<Vec<CompatibleEndpointPreset>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRole {
    Main,
    Approval,
    Computer,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoleChoice {
    #[serde(flatten)]
    pub choice: ModelBackupChoice,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_offering_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoleSettings {
    pub primary: Option<ModelRoleChoice>,
    pub backups: Vec<ModelRoleChoice>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplaceModelFallback {
    pub key: String,
    pub choice: ModelRoleChoice,
}

/// ModelRoleSettingsSchema.partial().
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoleUpdate {
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub primary: Option<Option<ModelRoleChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backups: Option<Vec<ModelRoleChoice>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRoleView {
    #[serde(flatten)]
    pub settings: ModelRoleSettings,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub deployment_primary: Option<Option<ModelRoleChoice>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_included: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sees_images: Option<bool>,
}

/// model-backups.ts ConnectedBackupOption.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectedBackupOption {
    #[serde(flatten)]
    pub choice: ModelBackupChoice,
    pub label: String,
    pub provider_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_offering_id: Option<String>,
    pub connection_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceModelConnectionRef {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCatalogEntry {
    pub id: String,
    pub name: String,
    pub description: String,
    pub transcribe: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_vocabulary: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyless: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_endpoint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_model: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_connection: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_connections: Option<Vec<VoiceModelConnectionRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_sign_in: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub languages: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_models: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub freeform_voice: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceInfo {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceModelInfo {
    pub id: String,
    pub label: String,
}

fn default_empty_string() -> String {
    String::new()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceCredential {
    pub id: Id,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    pub has_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_credential_id: Option<String>,
    pub is_default: bool,
    pub voice_id: String,
    pub speech_model: String,
    pub transcribe: bool,
    #[serde(default = "default_empty_string")]
    pub endpoint: String,
    #[serde(default = "default_empty_string")]
    pub stt_endpoint: String,
    #[serde(default = "default_empty_string")]
    pub tts_model: String,
    #[serde(default = "default_empty_string")]
    pub stt_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_vocabulary: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceStatus {
    pub configured: bool,
    pub ready: bool,
    pub transcribe: bool,
    pub provider: Option<String>,
    pub voice_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum VoiceAccountErrorCode {
    #[serde(rename = "VOICE_OUT_OF_CREDIT")]
    VoiceOutOfCredit,
    #[serde(rename = "VOICE_KEY_REJECTED")]
    VoiceKeyRejected,
}

/// settings-scope.ts settingsScopeInput.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SettingsScopeInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrganizationModelConnection {
    pub id: Id,
    pub provider: String,
    pub model_id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgModelConnectionWithImages {
    #[serde(flatten)]
    pub connection: OrganizationModelConnection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_images: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OrgConnectionsAvailable {
    pub connections: Vec<OrgModelConnectionWithImages>,
    pub selected_id: Option<Id>,
    pub can_manage: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectOrgConnectionInput {
    pub id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OkOutput {
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForRoleInput {
    pub role: ModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleInput {
    pub role: ModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetRoleInput {
    #[serde(flatten)]
    pub update: ModelRoleUpdate,
    pub role: ModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_active_override: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceFallbackInput {
    #[serde(flatten)]
    pub fallback: ReplaceModelFallback,
    pub role: ModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_active_override: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MediaInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetMediaInput {
    #[serde(flatten)]
    pub choice: MediaModelChoice,
    pub role: MediaModelRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_user_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_active_override: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectModelsInput {
    #[serde(flatten)]
    pub connect: ModelConnectInput,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeOpenAiCompatibleInput {
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers: Option<ModelHeaders>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<ModelApiProtocol>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeCatalogInput {
    pub provider: String,
    #[serde(rename = "apiKey")]
    pub api_key: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelsListOutput {
    pub models: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeCliInput {
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeCliModel {
    pub id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeCliOutput {
    pub models: Vec<ProbeCliModel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BeginOAuthInput {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub credential_id: ModelConnectionTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_default: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_page: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOAuthCodeInput {
    pub login_id: String,
    pub code: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum CompleteOAuthOutput {
    Pending,
    Ready,
    Error { error: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LoginIdInput {
    #[serde(rename = "loginId")]
    pub login_id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelOAuthInput {
    pub login_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDefaultModelInput {
    pub provider: String,
    pub model_id: String,
    #[serde(
        default,
        deserialize_with = "de_opt_nullable",
        skip_serializing_if = "Option::is_none"
    )]
    pub thinking_level: Option<Option<ThinkingLevel>>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameModelConnectionInput {
    pub credential_id: Id,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisconnectPreviewInput {
    pub provider: String,
    #[serde(rename = "credentialId")]
    pub credential_id: Id,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DisconnectInput {
    pub provider: String,
    #[serde(
        rename = "credentialId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub credential_id: Option<Id>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceConnectInput {
    pub provider: String,
    #[serde(rename = "apiKey", default)]
    pub api_key: String,
    #[serde(
        rename = "modelCredentialId",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub model_credential_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tts_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stt_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_vocabulary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoiceDisconnectInput {
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSetVoiceInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    pub voice_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceSetSpeechModelInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    pub provider: String,
    pub speech_model: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceVoicesInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceModelsInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
    pub provider: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoicePrepareInput {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<SettingsScope>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VoicePrepareOutput {
    pub ready: bool,
    pub utterances: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T>(value: T) -> String
    where
        T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        let json = serde_json::to_string(&value).unwrap();
        let back: T = serde_json::from_str(&json).unwrap();
        assert_eq!(back, value);
        json
    }

    #[test]
    fn credential_and_role_round_trip() {
        let json = r#"{"id":"c1","provider":"openai","label":"Work","hasKey":true,"isDefault":true,"thinkingLevel":null}"#;
        let cred: ModelCredential = serde_json::from_str(json).unwrap();
        assert_eq!(cred.thinking_level, Some(None));
        let wire = round_trip(cred);
        assert!(wire.contains(r#""thinkingLevel":null"#), "{wire}");
        let view: ModelRoleView = serde_json::from_str(
            r#"{"primary":{"provider":"openai","modelId":"gpt-x","thinkingLevel":"high"},"backups":[]}"#,
        )
        .unwrap();
        round_trip(view);
        assert_eq!(canonical_pi_provider_id("azure-openai-responses"), "azure");
        assert_eq!(
            model_routing_id(Some(" acct-1 ")).as_deref(),
            Some("acct-1")
        );
    }

    #[test]
    fn voice_and_oauth_round_trip() {
        let cred: VoiceCredential = serde_json::from_str(
            r#"{"id":"v1","provider":"openai","hasKey":true,"isDefault":true,"voiceId":"alloy","speechModel":"","transcribe":true}"#,
        )
        .unwrap();
        assert_eq!(cred.endpoint, "");
        round_trip(cred);
        let begin: ModelOAuthBegin = serde_json::from_str(
            r#"{"mode":"device-code","loginId":"l1","provider":"openai","verificationUri":"https://example.com/dev","expiresInSeconds":600,"userCode":"ABCD"}"#,
        )
        .unwrap();
        let wire = round_trip(begin);
        assert!(wire.contains(r#""mode":"device-code""#), "{wire}");
        let clear: DeploymentModelUpdate = serde_json::from_str(r#"{"provider":null}"#).unwrap();
        round_trip(clear);
    }
}
