//! The connect procedure's saved paths (P1): validation, the built
//! secret for API-key and compatible connections, key checks, the
//! compatible list probe, and the transaction that saves it all.
//! Sign-in (MOD-7) and CLI (MOD-17) connect paths plug in beside this.

use std::collections::BTreeMap;

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::endpoint::{
    check_url, normalize_base_url, require_https, ConnectionSetupError,
};
use rakazo_adapters::models::key_check::verify_catalog_provider_api_key;
use rakazo_adapters::models::model_list::{list_model_details, ListInput};
use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::model_secret::{
    parse_model_secret, serialize_model_secret, usable_model_id, validate_connect_input,
    ConnectValidationInput, StoredModelSecret,
};
use rakazo_contracts::models::{
    canonical_pi_provider_id, model_output_leaves_input_room, model_routing_id,
    ModelConnectInput, ModelContextLimits, ModelSettings,
    MAX_ENABLED_MODEL_IDS, OPENAI_COMPATIBLE_PROVIDER_ID,
};
use rakazo_db::model_connections::rows::{
    credential_by_id, credentials_for_provider, insert_credential, insert_secret, labels_taken,
    NewCredential, RoleChoiceRow, RoleTarget,
};
use serde_json::Value;
use sqlx::PgConnection;

use super::credential_handlers::ActorIds;
use super::connect_verify::{sanitize_connection_error, verify_preset_key};
use super::{bad_request, conflict, credential_dto, db_error, not_found, parse, publish_preferences, ModelsPgState};
use crate::rpc::RpcError;

const CHATGPT_OAUTH_PROVIDER: &str = "openai-codex";
const CHATGPT_SUBSCRIPTION_REQUIRED: &str =
    "ChatGPT subscription sign-in is required for this provider.";

/// Build the plaintext to store for one connect attempt (TS
/// `buildModelConnectPlaintext`, api-key and compatible kinds).
/// `previous` is the target connection's opened secret, when readable.
pub fn build_secret(
    input: &ModelConnectInput,
    previous: Option<&StoredModelSecret>,
    allow_private: bool,
    listed_models: Option<&BTreeMap<String, rakazo_contracts::model_secret::ListedModelDetails>>,
) -> Result<StoredModelSecret, String> {
    let inherited = match previous {
        Some(secret @ StoredModelSecret::ApiKey { .. }) => Some(secret),
        _ => None,
    };
    let cache_capabilities = input
        .context_limits
        .cache_capabilities
        .clone()
        .or_else(|| inherited.and_then(|secret| secret.limits().cache_capabilities));
    let inherited_window = inherited.and_then(|secret| secret.limits().context_window);
    let context_window = input.context_limits.context_window.or(inherited_window);
    let limits = ModelContextLimits {
        cache_capabilities,
        context_window,
    };
    let zero_data_retention = data_retention_for_connect(
        &input.provider,
        input.zero_data_retention,
        inherited.and_then(|secret| match secret {
            StoredModelSecret::ApiKey {
                zero_data_retention,
                ..
            } => Some(*zero_data_retention),
            _ => None,
        }),
    )?;
    if input.provider == OPENAI_COMPATIBLE_PROVIDER_ID {
        return build_compatible_secret(input, previous, allow_private, listed_models);
    }
    if input.cli == Some(true) {
        return Err("This provider does not support local CLI connections.".to_owned());
    }
    let api_key = input.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
    if input.provider == CHATGPT_OAUTH_PROVIDER && api_key.is_some() {
        return Err(CHATGPT_SUBSCRIPTION_REQUIRED.to_owned());
    }
    let max_tokens = connect_max_tokens(input, previous.and_then(|secret| secret.max_tokens()));
    if !model_output_leaves_input_room(max_tokens, context_window) {
        return Err("Maximum output tokens must leave room for input".to_owned());
    }
    let routing = connect_routing(input, inherited)?;
    let models = previous.and_then(|secret| secret.models()).map(|models| models.to_vec());
    if let Some(api_key) = api_key {
        if api_key.len() < 8 {
            return Err("API key must contain at least 8 characters".to_owned());
        }
        assert_header_safe(api_key)?;
        return Ok(StoredModelSecret::ApiKey {
            key: api_key.to_owned(),
            zero_data_retention,
            max_tokens,
            account_id: routing.0,
            gateway_id: routing.1,
            project_id: routing.2,
            region: routing.3,
            limits,
            models,
        });
    }
    if let Some(StoredModelSecret::ApiKey { key, .. }) = previous
        && key.trim().len() >= 8
    {
        if input.provider == CHATGPT_OAUTH_PROVIDER {
            return Err(CHATGPT_SUBSCRIPTION_REQUIRED.to_owned());
        }
        return Ok(StoredModelSecret::ApiKey {
            key: key.clone(),
            zero_data_retention,
            max_tokens,
            account_id: routing.0,
            gateway_id: routing.1,
            project_id: routing.2,
            region: routing.3,
            limits,
            models,
        });
    }
    if let Some(StoredModelSecret::Cli { .. }) = previous {
        let enabled = match previous {
            Some(StoredModelSecret::Cli {
                enabled_model_ids,
                ..
            }) => enabled_model_ids.clone(),
            _ => None,
        };
        return Ok(StoredModelSecret::Cli {
            max_tokens,
            enabled_model_ids: enabled,
            limits,
            models,
        });
    }
    if let Some(StoredModelSecret::Oauth {
        credential,
        reconnect_required,
        ..
    }) = previous
    {
        return Ok(StoredModelSecret::Oauth {
            credential: credential.clone(),
            reconnect_required: *reconnect_required,
            max_tokens,
            models,
        });
    }
    if input.provider == CHATGPT_OAUTH_PROVIDER {
        return Err(CHATGPT_SUBSCRIPTION_REQUIRED.to_owned());
    }
    Err("API key must contain at least 8 characters".to_owned())
}

fn assert_header_safe(api_key: &str) -> Result<(), String> {
    rakazo_adapters::models::key_check::assert_header_safe_api_key(api_key)
        .map_err(|error| error.message().to_owned())
}

fn connect_max_tokens(input: &ModelConnectInput, previous: Option<i64>) -> Option<i64> {
    match input.max_tokens {
        Some(Some(value)) => Some(value),
        Some(None) => None,
        None => previous,
    }
}

fn data_retention_for_connect(
    provider: &str,
    requested: Option<bool>,
    previous: Option<bool>,
) -> Result<bool, String> {
    let want = requested.or(previous).unwrap_or(false);
    if !want {
        return Ok(false);
    }
    let has_control = rakazo_adapters::models::registry::provider_facts(provider)
        .is_some_and(|facts| facts.data_retention_control);
    if !has_control {
        if requested == Some(true) {
            return Err("This provider cannot restrict data retention.".to_owned());
        }
        return Ok(false);
    }
    Ok(true)
}

type RoutingIds = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
);

fn connect_routing(
    input: &ModelConnectInput,
    inherited: Option<&StoredModelSecret>,
) -> Result<RoutingIds, String> {
    let previous_ids = match inherited {
        Some(StoredModelSecret::ApiKey {
            account_id,
            gateway_id,
            project_id,
            region,
            ..
        }) => (
            account_id.clone(),
            gateway_id.clone(),
            project_id.clone(),
            region.clone(),
        ),
        _ => (None, None, None, None),
    };
    let pick = |value: &Option<String>, previous: &Option<String>| -> Option<String> {
        value
            .clone()
            .or_else(|| previous.clone())
            .and_then(|text| model_routing_id(Some(&text)))
    };
    if input.provider == "google-vertex" {
        let project = input.project_id.clone().or(previous_ids.2.clone());
        let region = input.region.clone().or(previous_ids.3.clone());
        if project.is_none() && region.is_none() {
            return Ok((None, None, None, None));
        }
        let project_id = model_routing_id(project.as_deref());
        let region_id = model_routing_id(region.as_deref());
        let region_ok = region_id.as_deref().is_some_and(|region| {
            region.len() <= 52
                && !region.is_empty()
                && region
                    .split('-')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit()))
        });
        if project_id.is_none() || !region_ok {
            return Err("Enter a valid project ID and region.".to_owned());
        }
        return Ok((
            None,
            None,
            project_id.map(|_| project.unwrap().trim().to_owned()),
            region_id.map(|_| region.unwrap().trim().to_owned()),
        ));
    }
    if rakazo_adapters::models::registry::provider_facts(&input.provider).is_some_and(|facts| {
        facts
            .routing_fields
            .map(|fields| fields.contains(&rakazo_contracts::models::ModelRoutingField::GatewayId))
            .unwrap_or(false)
    }) {
        // Cloudflare AI Gateway: account + gateway, saved wins over input.
        let account = pick(&input.account_id, &previous_ids.0);
        let gateway = pick(&input.gateway_id, &previous_ids.1);
        if account.is_none() {
            return Err("Cloudflare AI Gateway needs an account ID and a gateway ID.".to_owned());
        }
        if gateway.is_none() {
            return Err("Cloudflare AI Gateway needs an account ID and a gateway ID.".to_owned());
        }
        return Ok((account, gateway, None, None));
    }
    if input.provider == "cloudflare-workers-ai" {
        let account = pick(&input.account_id, &previous_ids.0);
        if account.is_none() {
            return Err("Cloudflare Workers AI needs an account ID.".to_owned());
        }
        return Ok((account, None, None, None));
    }
    Ok((None, None, None, None))
}

fn build_compatible_secret(
    input: &ModelConnectInput,
    previous: Option<&StoredModelSecret>,
    allow_private: bool,
    listed_models: Option<&BTreeMap<String, rakazo_contracts::model_secret::ListedModelDetails>>,
) -> Result<StoredModelSecret, String> {
    let policy = compatible_policy(allow_private);
    let prepared = prepare_compatible(input, None, &policy)?;
    let same_endpoint = matches!(
        previous,
        Some(StoredModelSecret::OpenAiCompatible { base_url, .. }) if base_url == &prepared.0
    );
    let compatible_previous = if same_endpoint { previous } else { None };
    let mut api_key = prepared.1.clone();
    if input.api_key.is_none()
        && same_endpoint
        && let Some(StoredModelSecret::OpenAiCompatible {
            api_key: previous_key,
            ..
        }) = previous
    {
        let mut owned = input.clone();
        owned.api_key = previous_key.clone();
        api_key = prepare_compatible(&owned, None, &policy)?.1;
    }
    let headers = input.headers.clone()
        .or_else(|| match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible { headers, .. }) => headers.clone(),
            _ => None,
        });
    // Re-run the https rule over the final key + headers (E5).
    {
        let url = normalize_base_url(&prepared.0).map_err(|error| error.message().to_owned())?;
        require_https(
            &url,
            api_key.is_some(),
            headers.as_ref().is_some_and(|headers| !headers.is_empty()),
            &policy,
        )
        .map_err(|error: ConnectionSetupError| error.message().to_owned())?;
    }
    if let Some(key) = &api_key {
        assert_header_safe(key)?;
    }
    let previous_vision = match compatible_previous {
        Some(StoredModelSecret::OpenAiCompatible {
            vision_model_ids,
            ..
        }) => vision_model_ids.clone(),
        _ => None,
    };
    let vision_model_ids = update_image_capabilities(
        previous_vision.as_deref(),
        &prepared.2,
        input.supports_images,
        &policy,
    );
    let include_vision = input.supports_images.is_some() || previous_vision.is_some();
    let enabled_source: Option<Vec<String>> = input
        .enabled_model_ids
        .clone()
        .or_else(|| match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible {
                enabled_model_ids,
                ..
            }) => enabled_model_ids.clone(),
            _ => None,
        });
    let mut enabled = super::enabled_compatible_ids(enabled_source.as_deref(), Some(&prepared.2));
    if enabled.len() > MAX_ENABLED_MODEL_IDS {
        enabled.retain(|id| id != &prepared.2);
    }
    let reasoning = input.reasoning.or(match compatible_previous {
        Some(StoredModelSecret::OpenAiCompatible { reasoning, .. }) => *reasoning,
        _ => None,
    });
    let cache_capabilities = input
        .context_limits
        .cache_capabilities
        .clone()
        .or_else(|| match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible { limits, .. }) => {
                limits.cache_capabilities.clone()
            }
            _ => None,
        });
    let limits = ModelContextLimits {
        cache_capabilities,
        context_window: input.context_limits.context_window.or(match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible { limits, .. }) => limits.context_window,
            _ => None,
        }),
    };
    let max_tokens = connect_max_tokens(
        input,
        match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible { max_tokens, .. }) => *max_tokens,
            _ => None,
        },
    );
    if !model_output_leaves_input_room(max_tokens, limits.context_window) {
        return Err("Maximum output tokens must leave room for input".to_owned());
    }
    let max_images = match input.max_images_per_prompt {
        Some(None) => None,
        Some(Some(value)) => Some(value),
        None => match compatible_previous {
            Some(StoredModelSecret::OpenAiCompatible {
                max_images_per_prompt,
                ..
            }) => *max_images_per_prompt,
            _ => None,
        },
    };
    let listed_source: Option<std::collections::BTreeMap<
        String,
        rakazo_contracts::model_secret::ListedModelDetails,
    >> = listed_models.cloned().or_else(|| match compatible_previous {
        Some(StoredModelSecret::OpenAiCompatible {
            listed_models: Some(listed),
            ..
        }) => Some(listed.iter().cloned().collect()),
        _ => None,
    });
    let listed_kept: Option<Vec<(String, rakazo_contracts::model_secret::ListedModelDetails)>> =
        listed_source.map(|listed| {
            enabled
                .iter()
                .filter_map(|id| listed.get(id).map(|details| (id.clone(), *details)))
                .collect()
        });
    let listed_kept = listed_kept.filter(|kept| !kept.is_empty());
    let models = match compatible_previous {
        Some(StoredModelSecret::OpenAiCompatible { models, .. }) => {
            let kept: Vec<(String, ModelSettings)> = models
                .as_ref()
                .map(|models| {
                    models
                        .iter()
                        .filter(|(id, _)| enabled.contains(id))
                        .cloned()
                        .collect()
                })
                .unwrap_or_default();
            if kept.is_empty() {
                None
            } else {
                Some(kept)
            }
        }
        _ => None,
    };
    let api_protocol = input.api_protocol.or(match compatible_previous {
        Some(StoredModelSecret::OpenAiCompatible { api_protocol, .. }) => *api_protocol,
        _ => None,
    });
    Ok(StoredModelSecret::OpenAiCompatible {
        base_url: prepared.0,
        api_protocol,
        headers,
        api_key,
        reasoning,
        thinking_level: input.thinking_level,
        max_tokens,
        vision_model_ids: if include_vision { vision_model_ids } else { None },
        enabled_model_ids: Some(enabled),
        max_images_per_prompt: max_images,
        listed_models: listed_kept,
        limits,
        models,
    })
}

fn compatible_policy(allow_private: bool) -> rakazo_adapters::models::endpoint::EndpointPolicy {
    rakazo_adapters::models::endpoint::EndpointPolicy {
        allow_private,
        allow_public: true,
        private_hosts: Default::default(),
        loopback_host: None,
        preset_hosts: Default::default(),
    }
}

/// TS `prepareOpenAiCompatibleConnect`: (normalized base URL, trimmed
/// key, trimmed model id). `headers` only gates the https rule.
fn prepare_compatible(
    input: &ModelConnectInput,
    _headers: Option<&BTreeMap<String, String>>,
    policy: &rakazo_adapters::models::endpoint::EndpointPolicy,
) -> Result<(String, Option<String>, String), String> {
    let base_url = input
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| "Base URL is required for OpenAI-compatible models".to_owned())?;
    let model_id = input
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Model id is required for OpenAI-compatible models".to_owned())?;
    let allowed = check_url(base_url, policy).map_err(|error| error.message().to_owned())?;
    let api_key = input
        .api_key
        .as_deref()
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned);
    let has_headers = input
        .headers
        .as_ref()
        .is_some_and(|headers| !headers.is_empty());
    require_https(&allowed, api_key.is_some(), has_headers, policy)
        .map_err(|error| error.message().to_owned())?;
    Ok((allowed.to_string(), api_key, model_id.to_owned()))
}

fn update_image_capabilities(
    previous: Option<&[String]>,
    model_id: &str,
    supports_images: Option<bool>,
    _policy: &rakazo_adapters::models::endpoint::EndpointPolicy,
) -> Option<Vec<String>> {
    let mut list: Vec<String> = previous.unwrap_or_default().to_vec();
    match supports_images {
        Some(true) => {
            if !list.contains(&model_id.to_owned()) {
                list.push(model_id.to_owned());
            }
        }
        Some(false) => {
            list.retain(|id| id != model_id);
        }
        None => {}
    }
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

/// `models.connect` saved paths (P1).
pub async fn connect(
    state: &ModelsPgState,
    actor: &ActorIds,
    input: &Value,
) -> Result<Value, RpcError> {
    let parsed: ModelConnectInput = parse(input, "models.connect")?;
    let allowlist = ProviderAllowlist::from_raw(
        std::env::var("RAKAZO_MODEL_PROVIDER_ALLOWLIST").ok().as_deref(),
    );
    if !allowlist.allowed(&parsed.provider) {
        return Err(RpcError {
            code: "BAD_REQUEST",
            message: rakazo_adapters::models::allowlist::MODEL_PROVIDER_NOT_ALLOWED_ERROR.to_owned(),
            status: 400,
        });
    }
    let validation = ConnectValidationInput {
        provider: parsed.provider.clone(),
        max_tokens: parsed.max_tokens.flatten(),
        context_window: parsed.context_limits.context_window,
        account_id: parsed.account_id.clone(),
        gateway_id: parsed.gateway_id.clone(),
        project_id: parsed.project_id.clone(),
        region: parsed.region.clone(),
        enabled_model_ids: parsed.enabled_model_ids.clone(),
        base_url: parsed.base_url.clone(),
        model_id: parsed.model_id.clone(),
        cli: parsed.cli == Some(true),
        api_key: parsed.api_key.clone(),
        credential_id: parsed
            .credential_id
            .as_ref()
            .map(|inner| inner.as_ref().map(|id| id.as_str().to_owned())),
        organization: false,
        label: parsed.label.clone(),
    };
    // An omitted credentialId behaves as a target for the key rule
    // only when a connection actually exists; resolved below.
    if let Err(message) = validate_connect_input(&validation) {
        return Err(bad_request(message));
    }
    if parsed.cli == Some(true) {
        let has_cli = rakazo_adapters::models::registry::provider_facts(&parsed.provider)
            .and_then(|facts| facts.cli_connection.as_ref())
            .is_some();
        if !has_cli {
            return Err(bad_request(
                "This provider does not support local CLI connections.",
            ));
        }
        return Err(bad_request(
            "Local CLI connections are not available yet.",
        ));
    }
    let has_cli_connection = rakazo_adapters::models::registry::provider_facts(&parsed.provider)
        .is_some_and(|facts| facts.cli_connection.is_some());
    if has_cli_connection && parsed.cli != Some(true) {
        return Err(bad_request("This provider connects through the local CLI."));
    }
    if parsed.provider == OPENAI_COMPATIBLE_PROVIDER_ID {
        // Address policy runs inside build_secret via check_url.
    }

    // Target connection (TS modelConnectionTarget).
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    let target = resolve_target(&mut tx, actor, &parsed).await?;
    let (previous_secret, expected_ciphertext) = match &target {
        Some(row) => {
            let ciphertext =
                rakazo_db::model_connections::rows::secret_ciphertext(&mut tx, &row.secret_id, &actor.user_id)
                    .await
                    .map_err(db_error)?;
            let previous = match ciphertext.as_deref() {
                None => None,
                Some(text) => match super::open_for(&row.secret_id, text).await {
                    Ok(plaintext) => parse_model_secret(&plaintext).ok(),
                    Err(error) if error.status == 503 => {
                        tx.rollback().await.map_err(db_error)?;
                        return Err(error);
                    }
                    Err(_) => None,
                },
            };
            (previous, ciphertext)
        }
        None => (None, None),
    };
    tx.rollback().await.map_err(db_error)?;

    let allow_private = state.policy.allow_private;
    let built = build_secret(&parsed, previous_secret.as_ref(), allow_private, None)
        .map_err(bad_request)?;
    // Compatible endpoint: verify the key, then best-effort list details.
    let mut listed_details: Option<BTreeMap<String, rakazo_contracts::model_secret::ListedModelDetails>> = None;
    if let StoredModelSecret::OpenAiCompatible {
        base_url,
        api_key,
        headers,
        api_protocol,
        ..
    } = &built
    {
        let preset = rakazo_adapters::models::allowlist::compatible_endpoint_presets()
            .iter()
            .any(|preset| preset.base_url == *base_url);
        let list_input = ListInput {
            base_url: base_url.clone(),
            api_key: api_key.clone(),
            headers: headers.clone(),
            api_protocol: *api_protocol,
            catalog_probe: preset,
        };
        if preset && let Some(key) = api_key.as_deref() {
            verify_preset_key(state, base_url, key).await?;
        }
        match list_model_details(&state.http, &state.policy, &list_input).await {
            Ok(details) => {
                listed_details = Some(
                    details
                        .into_iter()
                        .map(|(id, listed)| {
                            (
                                id,
                                rakazo_contracts::model_secret::ListedModelDetails {
                                    context_window: listed.context_window,
                                    max_tokens: listed.max_tokens,
                                    images: listed.images,
                                    reasoning: listed.reasoning,
                                },
                            )
                        })
                        .collect(),
                );
            }
            Err(error) => {
                return Err(bad_request(sanitize_connection_error(
                    error.message(),
                    api_key.as_deref(),
                    headers.as_ref(),
                )));
            }
        }
    }

    // Key check when the key is new or routing changed.
    let replacing_key = parsed.api_key.as_deref().is_some_and(|key| !key.trim().is_empty());
    let routing_changed = match (&built, &previous_secret) {
        (
            StoredModelSecret::ApiKey {
                project_id,
                region,
                ..
            },
            Some(StoredModelSecret::ApiKey {
                project_id: prev_project,
                region: prev_region,
                ..
            }),
        ) => project_id != prev_project || region != prev_region,
        (StoredModelSecret::ApiKey { .. }, _) => true,
        _ => false,
    };
    if replacing_key || routing_changed {
        let key = match &built {
            StoredModelSecret::ApiKey { key, .. } => key.clone(),
            _ => parsed.api_key.clone().unwrap_or_default(),
        };
        verify_catalog_provider_api_key(&state.http, &state.policy, &parsed.provider, &key, None)
            .await
            .map_err(|error| {
                bad_request(sanitize_connection_error(
                    error.message(),
                    Some(&key),
                    parsed.headers.as_ref(),
                ))
            })?;
    }

    let rebuilt = if listed_details.is_some() {
        build_secret(&parsed, previous_secret.as_ref(), allow_private, listed_details.as_ref())
            .map_err(bad_request)?
    } else {
        built.clone()
    };
    let plaintext = serialize_model_secret(&rebuilt);
    let model_id = usable_model_id(parsed.model_id.as_deref().unwrap_or(""))
        .or_else(|| first_listed_model(&rebuilt));
    save_connection(state, actor, &parsed, target, &rebuilt, &plaintext, model_id.as_deref(), expected_ciphertext.as_deref())
        .await
}

fn first_listed_model(secret: &StoredModelSecret) -> Option<String> {
    match secret {
        StoredModelSecret::OpenAiCompatible {
            listed_models: Some(done),
            ..
        } => done.first().map(|(id, _)| id.clone()),
        _ => None,
    }
}

async fn resolve_target(
    tx: &mut PgConnection,
    actor: &ActorIds,
    parsed: &ModelConnectInput,
) -> Result<Option<rakazo_db::model_connections::CredentialRow>, RpcError> {
    match &parsed.credential_id {
        Some(None) => Ok(None),
        None => {
            let mut rows = credentials_for_provider(tx, &actor.user_id, &parsed.provider)
                .await
                .map_err(db_error)?;
            rows.sort_by(|a, b| {
                b.updated_at
                    .and_utc()
                    .timestamp_millis()
                    .cmp(&a.updated_at.and_utc().timestamp_millis())
                    .then_with(|| b.created_at.and_utc().timestamp_millis().cmp(&a.created_at.and_utc().timestamp_millis()))
                    .then_with(|| b.id.cmp(&a.id))
            });
            Ok(rows.into_iter().next())
        }
        Some(Some(id)) => {
            let row = credential_by_id(tx, id.as_str(), &actor.user_id).await.map_err(db_error)?;
            match row {
                Some(row) => {
                    let canonical = canonical_pi_provider_id(&parsed.provider);
                    if canonical_pi_provider_id(&row.provider) != canonical
                        && !rakazo_db::model_connections::choose::provider_filter_ids(&parsed.provider)
                            .contains(&row.provider)
                    {
                        return Err(not_found("Connection not found"));
                    }
                    Ok(Some(row))
                }
                None => Err(not_found("Connection not found")),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn save_connection(
    state: &ModelsPgState,
    actor: &ActorIds,
    parsed: &ModelConnectInput,
    target: Option<rakazo_db::model_connections::CredentialRow>,
    built: &StoredModelSecret,
    plaintext: &str,
    model_id: Option<&str>,
    expected_ciphertext: Option<&str>,
) -> Result<Value, RpcError> {
    let mut tx = state.pool.begin().await.map_err(db_error)?;
    // CAS against the ciphertext read before the checks.
    if let Some(row) = &target {
        let current = rakazo_db::model_connections::rows::secret_ciphertext(
            &mut tx,
            &row.secret_id,
            &actor.user_id,
        )
        .await
        .map_err(db_error)?;
        if current.as_deref() != expected_ciphertext {
            tx.rollback().await.map_err(db_error)?;
            return Err(conflict("Model credentials changed; retry."));
        }
    }
    let secret_id = new_row_id("mcsecret");
    let sealed = super::seal_for(&secret_id, plaintext).await?;
    insert_secret(&mut tx, &secret_id, &actor.user_id, &sealed)
        .await
        .map_err(db_error)?;
    let provider = parsed.provider.clone();
    let row = match &target {
        None => {
            let base_label = parsed
                .label
                .as_deref()
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(&provider)
                .to_owned();
            let taken = labels_taken(&mut tx, &actor.user_id).await.map_err(db_error)?;
            let label = next_connection_label(&base_label, &taken);
            insert_credential(
                &mut tx,
                &NewCredential {
                    id: new_row_id("mconn"),
                    user_id: actor.user_id.clone(),
                    provider: provider.clone(),
                    label,
                    secret_id: secret_id.clone(),
                    supports_images: parsed.supports_images.unwrap_or(false),
                },
            )
            .await
            .map_err(db_error)?
        }
        Some(existing) => {
            rakazo_db::model_connections::rows::update_credential_secret(
                &mut tx,
                &existing.id,
                &secret_id,
                parsed.supports_images,
            )
            .await
            .map_err(db_error)?
            .ok_or_else(|| not_found("Connection not found"))?
        }
    };

    // Preference + main role (the connect slice of writeModelCredential).
    let target_scope = model_role_target(&mut tx, actor, parsed.scope).await?;
    let current_main = rakazo_db::model_connections::rows::role_choices(
        &mut tx,
        &target_scope,
        &actor.user_id,
        "main",
    )
    .await
    .map_err(db_error)?;
    let current_primary = current_main.first().cloned();
    let runs_main = current_primary
        .as_ref()
        .is_some_and(|choice| choice.credential_id.as_deref() == Some(row.id.as_str()));
    let repairing_dropped_cli_main = false;
    let becomes_main = parsed.make_default != Some(false)
        && model_id.is_some()
        && (current_primary.is_none() || repairing_dropped_cli_main);
    let clamped_thinking = clamp_connect_thinking(parsed, &state.catalog, &provider, model_id);
    let own_thinking = if becomes_main {
        let primary = RoleChoiceRow {
            provider: canonical_pi_provider_id(&provider).to_owned(),
            model_id: model_id.unwrap_or_default().to_owned(),
            thinking_level: clamped_thinking,
            credential_id: Some(row.id.clone()),
            credit_offering_id: None,
        };
        let saved = rakazo_db::model_connections::rows::replace_role_primary(
            &mut tx,
            &target_scope,
            &actor.user_id,
            "main",
            primary,
        )
        .await
        .map_err(db_error)?;
        saved.thinking_level
    } else {
        clamped_thinking
    };
    if becomes_main || !runs_main {
        rakazo_db::model_connections::rows::save_preference(
            &mut tx,
            &actor.user_id,
            &row.id,
            model_id,
            own_thinking.map(|level| {
                serde_json::to_value(level)
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_default()
            })
            .as_deref(),
        )
        .await
        .map_err(db_error)?;
    }
    tx.commit().await.map_err(db_error)?;

    if let Some(existing) = &target {
        let mut tx = state.pool.begin().await.map_err(db_error)?;
        rakazo_db::model_connections::rows::delete_secret_if_unreferenced(
            &mut tx,
            &existing.secret_id,
            Some(&existing.id),
        )
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
    }
    state
        .provider_catalog
        .invalidate(canonical_pi_provider_id(&provider));
    publish_preferences(&state.pool, &actor.user_id).await;

    let dto = credential_dto(
        &row,
        Some(built),
        model_id,
        own_thinking,
        becomes_main || runs_main,
        &state.catalog,
    );
    Ok(dto)
}

fn new_row_id(prefix: &str) -> String {
    if let Ok(token) = rakazo_auth::generate_session_token() {
        let short: String = token.chars().take(24).collect();
        return format!("{prefix}_{short}");
    }
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{prefix}_{nanos}_{n}")
}

fn next_connection_label(base: &str, taken: &[String]) -> String {
    let names: Vec<String> = taken.iter().map(|label| label.trim().to_ascii_lowercase()).collect();
    if !names.contains(&base.to_ascii_lowercase()) {
        return base.to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{base} {index}");
        if !names.contains(&candidate.to_ascii_lowercase()) {
            return candidate;
        }
        index += 1;
    }
}

async fn model_role_target(
    tx: &mut PgConnection,
    actor: &ActorIds,
    scope: Option<rakazo_contracts::spaces::SettingsScope>,
) -> Result<RoleTarget, RpcError> {
    let resolved = rakazo_db::settings_scope::settings_target(
        tx,
        &actor.space_id,
        &actor.user_id,
        rakazo_contracts::spaces::SpaceSetting::Models,
        scope,
    )
    .await
    .map_err(db_error)?;
    Ok(match resolved {
        rakazo_contracts::spaces::SettingsScope::Account => RoleTarget::Account,
        rakazo_contracts::spaces::SettingsScope::Space => RoleTarget::Space(actor.space_id.clone()),
    })
}

fn clamp_connect_thinking(
    parsed: &ModelConnectInput,
    catalog: &rakazo_adapters::models::catalog::Catalog,
    provider: &str,
    model_id: Option<&str>,
) -> Option<ThinkingLevel> {
    let requested = parsed.thinking_level.flatten()?;
    let model_id = model_id?;
    let card = catalog.card(provider, model_id)?;
    Some(rakazo_adapters::models::card::clamp_thinking_level(
        card,
        match requested {
            ThinkingLevel::Off => "off",
            ThinkingLevel::Minimal => "minimal",
            ThinkingLevel::Low => "low",
            ThinkingLevel::Medium => "medium",
            ThinkingLevel::High => "high",
            ThinkingLevel::Xhigh => "xhigh",
            ThinkingLevel::Max => "max",
        },
    ))
}
