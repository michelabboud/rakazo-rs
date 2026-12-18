//! The model list of a server: bounded reads, chat-only DeepInfra
//! filtering, anthropic-messages pagination, preset key checks, listed
//! details and prices.
//!
//! TS sources: `probeOpenAiCompatibleModels` in
//! `runtime/pi/models/pi-openai-compatible-provider.ts` and
//! `models/endpoints/listed-model-details.ts`.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use rakazo_contracts::models::{model_output_leaves_input_room, ModelApiProtocol};
use reqwest::{Method, Url};
use serde_json::Value;

use super::catalog::Catalog;
use super::endpoint::{
    check_url, require_https, ConnectionSetupError, EndpointPolicy,
};
use super::endpoint_transport::{ModelHttp, ModelHttpError, ModelHttpRequest};
use crate::models::key_check::verify_catalog_provider_api_key;
use crate::safe_http::ResolveHostname;

/// Shared suffix of the probe refusals: the probe is optional when the
/// member already knows a model id.
pub const PROBE_HAND_FILL_HINT: &str = "You can still Connect with an explicit model id.";

const MAX_MODELS_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODEL_IDS: usize = 4_000;
const CATALOG_MAX_MODELS_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const CATALOG_MAX_MODEL_IDS: usize = 8_000;
const MAX_MODEL_ID_LENGTH: usize = 256;
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const ANTHROPIC_MESSAGES_VERSION: &str = "2023-06-01";

fn probe_limits(catalog_probe: bool) -> (usize, usize) {
    if catalog_probe {
        (CATALOG_MAX_MODELS_RESPONSE_BYTES, CATALOG_MAX_MODEL_IDS)
    } else {
        (MAX_MODELS_RESPONSE_BYTES, MAX_MODEL_IDS)
    }
}

/// What a server's model list says one model can do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ListedModel {
    pub context_window: Option<i64>,
    pub max_tokens: Option<i64>,
    pub images: Option<bool>,
    pub reasoning: Option<bool>,
}

/// Token prices in USD per 1M tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ListedPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// One model-list probe.
#[derive(Clone, Debug)]
pub struct ListInput {
    pub base_url: String,
    pub api_key: Option<String>,
    pub headers: Option<BTreeMap<String, String>>,
    pub api_protocol: Option<ModelApiProtocol>,
    /// Pinned catalog probe (larger limits; preset counts here too).
    pub catalog_probe: bool,
}

/// The ids a server lists, trimmed and bounded (L1-L7).
pub async fn list_models<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    input: &ListInput,
) -> Result<Vec<String>, ConnectionSetupError> {
    list_models_inner(http, policy, input, None).await
}

/// Listed details keyed by model id (L8). The caller's key was already
/// checked, so the preset key check is skipped.
pub async fn list_model_details<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    input: &ListInput,
) -> Result<BTreeMap<String, ListedModel>, ConnectionSetupError> {
    let mut details: BTreeMap<String, ListedModel> = BTreeMap::new();
    list_models_inner(http, policy, input, Some(&mut details)).await?;
    Ok(details)
}

async fn list_models_inner<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    input: &ListInput,
    details: Option<&mut BTreeMap<String, ListedModel>>,
) -> Result<Vec<String>, ConnectionSetupError> {
    let base_url = check_url(&input.base_url, policy)?;
    let api_key = input.api_key.as_deref().map(str::trim).filter(|key| !key.is_empty());
    require_https(
        &base_url,
        api_key.is_some(),
        input.headers.as_ref().is_some_and(|headers| !headers.is_empty()),
        policy,
    )?;
    if details.is_none() {
        verify_preset_api_key(http, policy, &base_url, api_key).await?;
    }
    let outcome = tokio::time::timeout(
        PROBE_TIMEOUT,
        list_pages(http, policy, input, &base_url, api_key, details),
    )
    .await;
    match outcome {
        Ok(result) => result,
        Err(_) => Err(ConnectionSetupError::new(format!(
            "Model server probe timed out. {PROBE_HAND_FILL_HINT}"
        ))),
    }
}

async fn list_pages<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    input: &ListInput,
    base_url: &Url,
    api_key: Option<&str>,
    mut details: Option<&mut BTreeMap<String, ListedModel>>,
) -> Result<Vec<String>, ConnectionSetupError> {
    let mut headers: Vec<(String, String)> =
        vec![("Accept".to_owned(), "application/json".to_owned())];
    if input.api_protocol == Some(ModelApiProtocol::AnthropicMessages) {
        headers.push((
            "anthropic-version".to_owned(),
            ANTHROPIC_MESSAGES_VERSION.to_owned(),
        ));
        if let Some(key) = api_key {
            headers.push(("x-api-key".to_owned(), key.to_owned()));
        }
    } else if let Some(key) = api_key {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    let chat_only = base_url.host_str() == Some("api.deepinfra.com");
    let (_, max_model_ids) = probe_limits(input.catalog_probe);
    let mut models_url = format!("{}/models", base_url.as_str().trim_end_matches('/'));
    let mut ids: Vec<String> = Vec::new();
    let mut cursors: HashSet<String> = HashSet::new();
    loop {
        let url = Url::parse(&models_url)
            .map_err(|_| ConnectionSetupError::new("Model server URL must be an absolute HTTP(S) URL"))?;
        let response = http
            .send(
                policy,
                ModelHttpRequest {
                    method: Method::GET,
                    url,
                    headers: headers.clone(),
                    custom_headers: input.headers.clone(),
                    body: None,
                    stream: false,
                    deadline: None,
                },
            )
            .await
            .map_err(transport_error)?;
        let status = response.status().as_u16();
        if (300..400).contains(&status) {
            return Err(ConnectionSetupError::new(format!(
                "Model server redirects are not allowed. {PROBE_HAND_FILL_HINT}"
            )));
        }
        if !response.status().is_success() {
            return Err(ConnectionSetupError::new(format!(
                "Model server returned {status}. {PROBE_HAND_FILL_HINT}"
            )));
        }
        let body = read_bounded_json(response, input.catalog_probe).await?;
        let page_ids = probe_model_ids(&body, chat_only, input.catalog_probe, details.as_deref_mut())?;
        if ids.len() + page_ids.len() > max_model_ids {
            return Err(ConnectionSetupError::new(
                "Model server returned too many or overly long model ids",
            ));
        }
        let has_more = body.get("has_more") == Some(&Value::Bool(true));
        ids.extend(page_ids.iter().cloned());
        let page_len = page_ids.len();
        if input.api_protocol != Some(ModelApiProtocol::AnthropicMessages) || !has_more {
            return Ok(ids);
        }
        let cursor = body
            .get("last_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if cursor.trim().is_empty()
            || cursor.chars().count() > MAX_MODEL_ID_LENGTH
            || cursors.contains(&cursor)
            || page_len == 0
        {
            return Err(ConnectionSetupError::new(format!(
                "Model server returned invalid pagination. {PROBE_HAND_FILL_HINT}"
            )));
        }
        if ids.len() >= max_model_ids {
            return Err(ConnectionSetupError::new(
                "Model server returned too many or overly long model ids",
            ));
        }
        cursors.insert(cursor.clone());
        models_url = format!(
            "{models_url}{}",
            if models_url.contains('?') { '&' } else { '?' }
        );
        models_url.push_str(&format!("after_id={}", query_escape(&cursor)));
    }
}

fn transport_error(error: ModelHttpError) -> ConnectionSetupError {
    match error {
        ModelHttpError::Setup(setup) => setup,
        ModelHttpError::Unreachable => {
            ConnectionSetupError::new("Could not reach the model server. Check that it's running.")
        }
        ModelHttpError::Timeout => ConnectionSetupError::new(format!(
            "Model server probe timed out. {PROBE_HAND_FILL_HINT}"
        )),
        ModelHttpError::Failed => ConnectionSetupError::new("Model server request failed."),
    }
}

fn query_escape(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn probe_model_ids(
    body: &Value,
    chat_only: bool,
    catalog_probe: bool,
    mut details: Option<&mut BTreeMap<String, ListedModel>>,
) -> Result<Vec<String>, ConnectionSetupError> {
    let (_, max_model_ids) = probe_limits(catalog_probe);
    let entries = match body.get("data").and_then(Value::as_array) {
        Some(data) => data,
        None => match body.get("models").and_then(Value::as_array) {
            Some(models) => models,
            None => {
                return Err(ConnectionSetupError::new(format!(
                    "Model server response did not include a models list. {PROBE_HAND_FILL_HINT}"
                )))
            }
        },
    };
    let mut ids: Vec<String> = Vec::new();
    for entry in entries {
        let id = entry
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if id.is_empty() || (chat_only && is_tagged_non_chat(entry)) {
            continue;
        }
        if id.chars().count() > MAX_MODEL_ID_LENGTH || ids.len() >= max_model_ids {
            return Err(ConnectionSetupError::new(
                "Model server returned too many or overly long model ids",
            ));
        }
        ids.push(id.to_owned());
        if let Some(details) = details.as_deref_mut() {
            let listed = listed_model_details(entry);
            if listed != ListedModel::default() {
                details.insert(id.to_owned(), listed);
            }
        }
    }
    Ok(ids)
}

fn is_tagged_non_chat(entry: &Value) -> bool {
    match entry.get("metadata").and_then(|meta| meta.get("tags")).and_then(Value::as_array) {
        Some(tags) => !tags.is_empty() && !tags.iter().any(|tag| tag == "chat"),
        None => false,
    }
}

async fn read_bounded_json(
    mut response: reqwest::Response,
    catalog_probe: bool,
) -> Result<Value, ConnectionSetupError> {
    let (max_bytes, _) = probe_limits(catalog_probe);
    let declared = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(0);
    if declared > max_bytes {
        return Err(ConnectionSetupError::new(format!(
            "Model server response is too large. {PROBE_HAND_FILL_HINT}"
        )));
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > max_bytes {
                    return Err(ConnectionSetupError::new(format!(
                        "Model server response is too large. {PROBE_HAND_FILL_HINT}"
                    )));
                }
            }
            Ok(None) => break,
            Err(_) => {
                return Err(ConnectionSetupError::new(
                    "Could not reach the model server. Check that it's running.",
                ));
            }
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    serde_json::from_str(&text).map_err(|_| {
        ConnectionSetupError::new(format!(
            "Model server returned invalid JSON. {PROBE_HAND_FILL_HINT}"
        ))
    })
}

/// Hosts whose public list needs the key checked first (L7).
const KEY_CHECK_URLS: [(&str, &str); 2] = [
    ("ollama.com", "https://ollama.com/api/balance"),
    ("api.deepinfra.com", "https://api.deepinfra.com/v1/me"),
];

async fn verify_preset_api_key<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    base_url: &Url,
    api_key: Option<&str>,
) -> Result<(), ConnectionSetupError> {
    let Some(check_url) = KEY_CHECK_URLS
        .iter()
        .find(|(host, _)| base_url.host_str() == Some(host))
        .map(|(_, url)| *url)
    else {
        return Ok(());
    };
    let Some(key) = api_key else {
        return Err(ConnectionSetupError::new(
            rakazo_contracts::models::MODEL_KEY_REJECTED_ERROR,
        ));
    };
    let url = Url::parse(check_url)
        .map_err(|_| ConnectionSetupError::new("Could not verify the API key. Try again."))?;
    let response = http
        .send(
            policy,
            ModelHttpRequest {
                method: Method::GET,
                url,
                headers: vec![("Authorization".to_owned(), format!("Bearer {key}"))],
                custom_headers: None,
                body: None,
                stream: false,
                deadline: Some(Duration::from_secs(30)),
            },
        )
        .await
        .map_err(|_| ConnectionSetupError::new("Could not verify the API key. Try again."))?;
    preset_key_verdict(response.status().as_u16())
}

/// 401/403 refuse the key; any other non-2xx cannot verify it (L7).
pub fn preset_key_verdict(status: u16) -> Result<(), ConnectionSetupError> {
    if status == 401 || status == 403 {
        return Err(ConnectionSetupError::new(
            rakazo_contracts::models::MODEL_KEY_REJECTED_ERROR,
        ));
    }
    if !(200..300).contains(&status) {
        return Err(ConnectionSetupError::new("Could not verify the API key. Try again."));
    }
    Ok(())
}

/// List a pinned catalog provider's models (L10): key check first, then
/// the larger limits with public hosts allowed.
pub async fn probe_catalog_provider_models<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    catalog: &Catalog,
    provider: &str,
    api_key: &str,
) -> Result<Vec<String>, ConnectionSetupError> {
    let Some(base_url) = catalog.probe_base_url(provider).map(str::to_owned) else {
        return Err(ConnectionSetupError::new(
            "This provider cannot be tested without saving.",
        ));
    };
    verify_catalog_provider_api_key(http, policy, provider, api_key, None).await?;
    let mut policy = policy.clone();
    policy.allow_public = true;
    list_models(
        http,
        &policy,
        &ListInput {
            base_url,
            api_key: Some(api_key.to_owned()),
            headers: None,
            api_protocol: None,
            catalog_probe: true,
        },
    )
    .await
}

/// Details a list entry reports (L8).
pub fn listed_model_details(entry: &Value) -> ListedModel {
    let Some(model) = entry.as_object() else {
        return ListedModel::default();
    };
    let capabilities = model.get("capabilities").and_then(Value::as_object);
    let supported = |value: Option<&Value>| -> Option<bool> {
        value
            .and_then(|value| value.as_object())
            .and_then(|obj| obj.get("supported"))
            .and_then(Value::as_bool)
    };
    let listed = |values: Option<&Value>, name: &str| -> Option<bool> {
        values
            .and_then(Value::as_array)
            .map(|items| items.iter().any(|item| item == name))
    };
    let tokens = |values: &[Option<&Value>]| -> Option<i64> {
        values.iter().filter_map(|value| value.and_then(Value::as_i64)).find(|value| *value > 0)
    };
    let mut details = ListedModel {
        context_window: tokens(&[
            model.get("max_input_tokens"),
            model.get("context_length"),
            model.get("context_window"),
        ]),
        max_tokens: tokens(&[
            model.get("max_tokens"),
            model.get("max_output_tokens"),
            model
                .get("top_provider")
                .and_then(|top| top.as_object())
                .and_then(|top| top.get("max_completion_tokens")),
        ]),
        images: supported(capabilities.and_then(|caps| caps.get("image_input")))
            .or_else(|| listed(model.get("architecture").and_then(|a| a.as_object()).and_then(|a| a.get("input_modalities")), "image")),
        reasoning: supported(capabilities.and_then(|caps| caps.get("thinking")))
            .or_else(|| listed(model.get("supported_parameters"), "reasoning")),
    };
    if !model_output_leaves_input_room(details.max_tokens, details.context_window) {
        details.max_tokens = None;
    }
    // Out-of-range limits drop out with the settings bounds; images and
    // reasoning survive (L8).
    let in_range = |value: Option<i64>| value.filter(|value| (1..=2_147_483_647).contains(value));
    let context = in_range(details.context_window);
    let max_tokens = in_range(details.max_tokens);
    if context != details.context_window || max_tokens != details.max_tokens {
        return ListedModel {
            context_window: None,
            max_tokens: None,
            images: details.images,
            reasoning: details.reasoning,
        };
    }
    details.context_window = context;
    details.max_tokens = max_tokens;
    details
}

/// Prices a list entry reports (L9): Concentrate's form first, then
/// OpenRouter's.
pub fn listed_model_pricing(entry: &Value, preferred_provider: Option<&str>) -> Option<ListedPricing> {
    let model = entry.as_object()?;
    if let Some(providers) = model.get("providers").and_then(Value::as_object) {
        let candidates: Vec<&Value> = match preferred_provider.and_then(|slug| providers.get(slug)) {
            Some(provider) => vec![provider],
            None => providers.values().collect(),
        };
        for provider in candidates {
            let tiers = provider
                .get("pricing")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let tier = tiers
                .iter()
                .find(|item| {
                    item.as_object().is_some_and(|obj| {
                        !matches!(obj.get("condition"), Some(value) if is_truthy(value))
                    })
                })
                .or(tiers.first())
                .and_then(Value::as_object)?;
            let tokens = tier.get("tokens").and_then(Value::as_object)?;
            let input = usd_per_million(tokens.get("input"))?;
            let output = usd_per_million(tokens.get("output"))?;
            if input > 0.0 {
                let cache = tokens.get("cache").and_then(Value::as_object);
                let write = cache.and_then(|cache| cache.get("write")).and_then(Value::as_object);
                return Some(ListedPricing {
                    input,
                    output,
                    cache_read: cache.and_then(|cache| usd_per_million(cache.get("read"))).unwrap_or(0.0),
                    cache_write: write
                        .and_then(|write| usd_per_million(write.get("ephemeral_5m_input_tokens")))
                        .or_else(|| write.and_then(|write| usd_per_million(write.get("ephemeral_1h_input_tokens"))))
                        .or_else(|| cache.and_then(|cache| usd_per_million(cache.get("write"))))
                        .unwrap_or(0.0),
                });
            }
        }
    }
    let pricing = model.get("pricing").and_then(Value::as_object)?;
    let input = per_token_to_per_million(pricing.get("prompt"))?;
    let output = per_token_to_per_million(pricing.get("completion"))?;
    if input > 0.0 {
        return Some(ListedPricing {
            input,
            output,
            cache_read: per_token_to_per_million(pricing.get("input_cache_read")).unwrap_or(0.0),
            cache_write: per_token_to_per_million(pricing.get("input_cache_write")).unwrap_or(0.0),
        });
    }
    None
}

fn is_truthy(value: &Value) -> bool {
    !matches!(value, Value::Null | Value::Bool(false))
}

fn usd_per_million(value: Option<&Value>) -> Option<f64> {
    let bucket = value?.as_object()?;
    let usd = bucket.get("price").and_then(Value::as_object)?.get("USD")?.as_f64()?;
    let units = bucket.get("units")?.as_f64()?;
    if !usd.is_finite() || usd < 0.0 || !units.is_finite() || units <= 0.0 {
        return None;
    }
    Some(usd / units * 1_000_000.0)
}

fn per_token_to_per_million(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::String(text) => text.parse::<f64>().ok()?,
        other => other.as_f64()?,
    };
    if number.is_finite() && number >= 0.0 {
        Some(number * 1_000_000.0)
    } else {
        None
    }
}
