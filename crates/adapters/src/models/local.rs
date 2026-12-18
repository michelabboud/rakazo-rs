//! The operator's local model server (`local` provider) cards.
//!
//! TS source: `runtime/pi/models/pi-local-provider.ts` and
//! `pi-local-provider-id.ts`, plus `declaredVisionModelIds` from
//! `models/model-modalities.ts`.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map, Value};

use super::card::{InputKind, ModelApi, ModelCard, ModelCost};
use super::catalog::{CatalogEnv, CatalogError};
use crate::pi_runtime::LOCAL_PROVIDER_ID;

/// Display name of the local provider as the package gives it.
pub const LOCAL_PROVIDER_NAME: &str = "Local (Ollama / LM Studio)";

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434/v1";
const DEFAULT_CONTEXT_WINDOW: i64 = 32_768;
const DEFAULT_MAX_TOKENS: i64 = 4_096;

/// Comma-separated model ids exactly as the local server names them:
/// trimmed, empty parts dropped, order kept.
pub fn local_model_ids(raw: Option<&str>) -> Vec<String> {
    raw.unwrap_or("")
        .split(',')
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect()
}

/// Comma-separated model ids an operator declares for one purpose.
pub fn declared_model_ids(raw: Option<&str>) -> HashSet<String> {
    raw.unwrap_or("")
        .split(',')
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
        .collect()
}

/// Input modalities of a local card: text, plus image when declared.
pub fn input_modalities(accepts_images: bool) -> Vec<InputKind> {
    if accepts_images {
        vec![InputKind::Text, InputKind::Image]
    } else {
        vec![InputKind::Text]
    }
}

/// The local server's base URL: operator value or the Ollama default,
/// validated, then normalized like a compatible endpoint.
pub fn local_base_url(raw: Option<&str>) -> Result<String, CatalogError> {
    let value = raw.map(str::trim).filter(|value| !value.is_empty()).unwrap_or(DEFAULT_BASE_URL);
    let url = reqwest::Url::parse(value).map_err(|_| {
        CatalogError::Message("RAKAZO_LOCAL_MODELS_URL must be an absolute HTTP(S) URL".to_owned())
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(CatalogError::Message(
            "RAKAZO_LOCAL_MODELS_URL must be an absolute HTTP(S) URL".to_owned(),
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(CatalogError::Message(
            "RAKAZO_LOCAL_MODELS_URL must not contain credentials; set RAKAZO_LOCAL_MODELS_API_KEY instead"
                .to_owned(),
        ));
    }
    Ok(normalize_compatible_base_url(&url))
}

/// TS `normalizeOpenAiCompatibleBaseUrl`: origin plus path without
/// trailing slashes or a pasted endpoint suffix, with `/v1` appended
/// when no path segment already looks like a version.
fn normalize_compatible_base_url(url: &reqwest::Url) -> String {
    let origin = url.origin().ascii_serialization();
    let mut path = url.path().trim_end_matches('/').to_owned();
    for suffix in ["chat/completions", "completions", "responses", "models", "embeddings"] {
        let marker = format!("/{suffix}");
        if path.len() >= marker.len()
            && path.to_ascii_lowercase().ends_with(&marker)
        {
            path.truncate(path.len() - marker.len());
            break;
        }
    }
    let has_version = path
        .split('/')
        .any(is_version_segment);
    if !has_version {
        if path.is_empty() {
            path = "/v1".to_owned();
        } else {
            path = format!("{path}/v1");
        }
    }
    format!("{origin}{path}")
}

fn is_version_segment(segment: &str) -> bool {
    // /^v\d+[a-z]*$/
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    digits > 0 && rest[digits..].chars().all(|ch| ch.is_ascii_lowercase())
}

/// A positive-integer token limit, or a start error naming the raw value.
fn token_limit(name: &str, raw: Option<&str>, fallback: i64) -> Result<i64, CatalogError> {
    let raw = raw.map(str::trim).filter(|raw| !raw.is_empty());
    let Some(raw) = raw else {
        return Ok(fallback);
    };
    let value: f64 = raw.parse().unwrap_or(f64::NAN);
    if !value.is_finite() || value.fract() != 0.0 || value <= 0.0 || value > i64::MAX as f64 {
        return Err(CatalogError::Message(format!(
            "{name} must be a positive integer, received \"{raw}\""
        )));
    }
    Ok(value as i64)
}

/// Cards of the local server, one per declared model id. Empty when the
/// operator names no models.
pub fn local_cards(env: &CatalogEnv) -> Result<Vec<ModelCard>, CatalogError> {
    let ids = local_model_ids(env.local_models.as_deref());
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let base_url = local_base_url(env.local_models_url.as_deref())?;
    let vision = declared_model_ids(env.local_vision_models.as_deref());
    let reasoning_ids = declared_model_ids(env.local_reasoning_models.as_deref());
    let context_window = token_limit(
        "RAKAZO_LOCAL_CONTEXT_WINDOW",
        env.local_context_window.as_deref(),
        DEFAULT_CONTEXT_WINDOW,
    )?;
    let max_tokens = token_limit(
        "RAKAZO_LOCAL_MAX_TOKENS",
        env.local_max_tokens.as_deref(),
        DEFAULT_MAX_TOKENS,
    )?;
    Ok(ids
        .into_iter()
        .map(|id| {
            let reasoning = reasoning_ids.contains(&id);
            let mut compat: Map<String, Value> = Map::new();
            compat.insert(
                "supportsDeveloperRole".to_owned(),
                Value::Bool(false),
            );
            let thinking_level_map = if reasoning {
                compat.insert(
                    "supportsReasoningEffort".to_owned(),
                    Value::Bool(true),
                );
                compat.insert(
                    "thinkingFormat".to_owned(),
                    Value::String("openai".to_owned()),
                );
                BTreeMap::from([
                    ("off".to_owned(), Some("none".to_owned())),
                    ("xhigh".to_owned(), Some("xhigh".to_owned())),
                    ("max".to_owned(), Some("max".to_owned())),
                ])
            } else {
                compat.insert(
                    "supportsReasoningEffort".to_owned(),
                    Value::Bool(false),
                );
                BTreeMap::new()
            };
            ModelCard {
                id: id.clone(),
                name: id.clone(),
                api: ModelApi::OpenAiCompletions,
                provider: LOCAL_PROVIDER_ID.to_owned(),
                base_url: base_url.clone(),
                reasoning,
                input: input_modalities(vision.contains(&id)),
                cost: ModelCost::default(),
                context_window,
                max_tokens,
                thinking_level_map,
                compat,
                headers: BTreeMap::new(),
                prompt_cache: None,
                input_limits: None,
            }
        })
        .collect())
}

