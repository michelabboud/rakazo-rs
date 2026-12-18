//! The connect validation rules over one attempt's fields. Mirrors
//! the TS DTO checks in order (provider, room, routing ids, enabled
//! ids, kind rules); the API layer adds its procedure prefix to the
//! message. Split from `model_secret` to keep each file focused.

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
