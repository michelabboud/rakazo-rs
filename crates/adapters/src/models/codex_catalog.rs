//! The ChatGPT account's codex catalog: which models a subscription can
//! call, merged over the bundled `openai-codex` rows.
//!
//! TS source: `runtime/pi/models/pi-codex-catalog.ts`. The Prisma and
//! secret-store reads of that file belong to MOD-5; this module carries
//! the fetch, the strict parse, the cache, and the pure merges.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::ModelCatalogEntry;
use serde_json::Value;

use super::catalog::{Catalog, CatalogAuthKind};
use super::live_cache::{
    live_model_catalog_enabled_from_env, CatalogFetch, CatalogFetchFn, LiveCatalogCache,
    LiveCatalogOptions,
};
use super::live_catalog::{overlay_live_catalog, CatalogSpaceAuth};
use crate::types::{AbortSignal, BoxFuture};

/// The backend endpoint for per-account codex models.
pub const CODEX_MODELS_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex/models";
const CODEX_CLIENT_VERSION: &str = "0.169.1";
const CODEX_TIMEOUT: Duration = Duration::from_secs(12);
const CODEX_MAX_BYTES: usize = 1024 * 1024;
const MAX_CODEX_MODELS: usize = 128;
const MAX_CODEX_LIST_ITEMS: usize = 32;
const MAX_REASONING_LEVELS: usize = 16;

/// One model the account list reports.
#[derive(Clone, Debug, PartialEq)]
pub struct CodexCatalogModel {
    pub slug: String,
    pub reasoning_efforts: Vec<String>,
    pub context_window: Option<i64>,
    /// Absent when the account list omits `input_modalities`.
    pub supports_images: Option<bool>,
    pub supports_fast_tier: bool,
}

/// Why a codex catalog fetch failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexFailure {
    Transport,
    Timeout,
    Http,
    Malformed,
}

/// The outcome of one backend read; failures are values, never errors.
#[derive(Clone, Debug, PartialEq)]
pub enum CodexCatalogResult {
    Ok(Vec<CodexCatalogModel>),
    Error {
        reason: CodexFailure,
        http_status: Option<u16>,
    },
}

/// A ChatGPT account whose token the catalog may use. The token closure
/// returns `None` once it expires and fires the caller's refresh hook;
/// this module never refreshes or writes credentials itself.
pub trait CodexCatalogAccount: Send + Sync {
    fn account_id(&self) -> &str;
    fn access_token<'a>(&'a self) -> BoxFuture<'a, Option<String>>;
}

/// Parse the backend response: keep only `visibility == "list"` with
/// `supported_in_api`. One malformed entry fails the whole catalog.
pub fn parse_codex_catalog(payload: &Value) -> Option<Vec<CodexCatalogModel>> {
    let models = payload.get("models")?.as_array()?;
    if models.len() > MAX_CODEX_MODELS {
        return None;
    }
    let mut catalog: Vec<CodexCatalogModel> = Vec::new();
    for item in models {
        let entry = item.as_object()?;
        let visibility = entry.get("visibility")?.as_str()?;
        let supported = entry.get("supported_in_api")?.as_bool()?;
        if visibility != "list" || !supported {
            continue;
        }
        let slug = entry.get("slug")?.as_str()?;
        if !is_valid_slug(slug) {
            return None;
        }
        let reasoning_efforts = parse_reasoning_efforts(entry.get("supported_reasoning_levels"))?;
        let context_window = parse_context_window(entry.get("context_window"))?;
        let supports_images = parse_supports_images(entry.get("input_modalities"))?;
        let supports_fast_tier = string_list_contains(entry.get("additional_speed_tiers"), "fast")?;
        catalog.push(CodexCatalogModel {
            slug: slug.to_owned(),
            reasoning_efforts,
            context_window,
            supports_images,
            supports_fast_tier,
        });
    }
    Some(catalog)
}

fn is_valid_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= 1024
        && slug.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

fn parse_reasoning_efforts(value: Option<&Value>) -> Option<Vec<String>> {
    match value {
        None | Some(Value::Null) => Some(Vec::new()),
        Some(value) => {
            let items = value.as_array()?;
            if items.len() > MAX_REASONING_LEVELS {
                return None;
            }
            let mut efforts = Vec::new();
            for item in items {
                let effort = item.as_object()?.get("effort")?.as_str()?;
                if effort.is_empty()
                    || effort.len() > 64
                    || !effort
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
                {
                    return None;
                }
                efforts.push(effort.to_owned());
            }
            Some(efforts)
        }
    }
}

fn parse_context_window(value: Option<&Value>) -> Option<Option<i64>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(Value::Number(number)) => {
            let window = number.as_i64()?;
            if window <= 0 || window > 0xffff_ffff {
                return None;
            }
            Some(Some(window))
        }
        Some(_) => None,
    }
}

fn parse_supports_images(value: Option<&Value>) -> Option<Option<bool>> {
    match value {
        None | Some(Value::Null) => Some(None),
        Some(_) => string_list_contains(value, "image").map(Some),
    }
}

fn string_list_contains(value: Option<&Value>, expected: &str) -> Option<bool> {
    match value {
        None | Some(Value::Null) => Some(false),
        Some(value) => {
            let items = value.as_array()?;
            if items.len() > MAX_CODEX_LIST_ITEMS {
                return None;
            }
            let mut found = false;
            for item in items {
                let text = item.as_str()?;
                if text == expected {
                    found = true;
                }
            }
            Some(found)
        }
    }
}

/// GET the backend's per-account model list (V5).
pub async fn fetch_codex_catalog(
    access_token: &str,
    account_id: &str,
) -> CodexCatalogResult {
    let url = format!("{CODEX_MODELS_ENDPOINT}?client_version={CODEX_CLIENT_VERSION}");
    let client = match reqwest::Client::builder()
        .timeout(CODEX_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(_) => {
            return CodexCatalogResult::Error {
                reason: CodexFailure::Transport,
                http_status: None,
            }
        }
    };
    let response = client
        .get(&url)
        .header("authorization", format!("Bearer {access_token}"))
        .header("chatgpt-account-id", account_id)
        .header("originator", "rakazo")
        .header("accept", "application/json")
        .send()
        .await;
    let mut response = match response {
        Ok(response) => response,
        Err(error) => {
            return CodexCatalogResult::Error {
                reason: if error.is_timeout() {
                    CodexFailure::Timeout
                } else {
                    CodexFailure::Transport
                },
                http_status: None,
            };
        }
    };
    if !response.status().is_success() {
        return CodexCatalogResult::Error {
            reason: CodexFailure::Http,
            http_status: Some(response.status().as_u16()),
        };
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() > CODEX_MAX_BYTES {
                    return CodexCatalogResult::Error {
                        reason: CodexFailure::Malformed,
                        http_status: None,
                    };
                }
            }
            Ok(None) => break,
            Err(error) => {
                return CodexCatalogResult::Error {
                    reason: if error.is_timeout() {
                        CodexFailure::Timeout
                    } else {
                        CodexFailure::Transport
                    },
                    http_status: None,
                };
            }
        }
    }
    let payload: Value = match serde_json::from_slice(&bytes) {
        Ok(payload) => payload,
        Err(_) => {
            return CodexCatalogResult::Error {
                reason: CodexFailure::Malformed,
                http_status: None,
            }
        }
    };
    match parse_codex_catalog(&payload) {
        Some(models) => CodexCatalogResult::Ok(models),
        None => CodexCatalogResult::Error {
            reason: CodexFailure::Malformed,
            http_status: None,
        },
    }
}

/// The per-account codex cache (V5): 15 min fresh, 1 min failure,
/// 22 s deadline, 4 h stale.
pub struct CodexCatalogCache {
    cache: LiveCatalogCache<CodexCatalogModel>,
    enabled_override: Option<bool>,
}

impl Default for CodexCatalogCache {
    fn default() -> CodexCatalogCache {
        CodexCatalogCache::new(None)
    }
}

impl CodexCatalogCache {
    pub fn new(enabled: Option<bool>) -> CodexCatalogCache {
        CodexCatalogCache {
            cache: LiveCatalogCache::new(LiveCatalogOptions::new(
                Duration::from_secs(15 * 60),
                Duration::from_secs(60),
                Duration::from_millis(1_500),
                Duration::from_secs(22),
                Duration::from_secs(4 * 60 * 60),
                256,
            )),
            enabled_override: enabled,
        }
    }

    pub fn enabled(&self) -> bool {
        match self.enabled_override {
            Some(enabled) => enabled,
            None => live_model_catalog_enabled_from_env().unwrap_or(false),
        }
    }

    /// Read one account's list. An expired token attempts nothing.
    pub async fn read(
        &self,
        user_id: &str,
        account: &std::sync::Arc<dyn CodexCatalogAccount>,
        wait: Option<Duration>,
    ) -> Option<Vec<CodexCatalogModel>> {
        if !self.enabled() {
            return None;
        }
        let account_id = account.account_id().to_owned();
        let shared = account.clone();
        let fetch: CatalogFetchFn<CodexCatalogModel> =
            std::sync::Arc::new(move |_signal: AbortSignal| {
                let account = shared.clone();
                let account_id = account_id.clone();
                Box::pin(async move {
                    let token = match account.access_token().await {
                        Some(token) => token,
                        None => return CatalogFetch::NotAttempted,
                    };
                    match fetch_codex_catalog(&token, &account_id).await {
                        CodexCatalogResult::Ok(models) => CatalogFetch::Attempted(Some(models)),
                        CodexCatalogResult::Error { .. } => CatalogFetch::Attempted(None),
                    }
                })
            });
        self.cache
            .read(&format!("{user_id}:{}", account.account_id()), fetch, wait)
            .await
    }
}

/// The account's own row for this slug, when the catalog can be read.
pub async fn codex_live_model(
    catalog: &CodexCatalogCache,
    user_id: &str,
    account: &std::sync::Arc<dyn CodexCatalogAccount>,
    model_id: &str,
    wait: Option<Duration>,
) -> Option<CodexCatalogModel> {
    catalog
        .read(user_id, account, wait)
        .await?
        .into_iter()
        .find(|model| model.slug == model_id)
}

/// Whether the account list carries this model.
pub async fn codex_live_lists_model(
    catalog: &CodexCatalogCache,
    user_id: &str,
    account: &std::sync::Arc<dyn CodexCatalogAccount>,
    model_id: &str,
    wait: Option<Duration>,
) -> bool {
    codex_live_model(catalog, user_id, account, model_id, wait)
        .await
        .is_some()
}

fn known_codex_slugs(catalog: &Catalog) -> HashSet<String> {
    catalog
        .entries(&super::allowlist::ProviderAllowlist::unrestricted())
        .into_iter()
        .filter(|entry| entry.provider == "openai-codex")
        .map(|entry| entry.id)
        .collect()
}

/// Merge the account lists over the bundled codex rows (V8).
pub fn apply_codex_live_catalog(
    catalog: &Catalog,
    base: &[ModelCatalogEntry],
    auth: &CatalogSpaceAuth,
    live_by_secret: &HashMap<String, Vec<CodexCatalogModel>>,
) -> Vec<ModelCatalogEntry> {
    let known_slugs = known_codex_slugs(catalog);
    let mut trusted: HashMap<String, HashMap<String, CodexCatalogModel>> = HashMap::new();
    for (secret_id, models) in live_by_secret {
        if !models.iter().any(|model| known_slugs.contains(&model.slug)) {
            continue;
        }
        trusted.insert(
            secret_id.clone(),
            models
                .iter()
                .map(|model| (model.slug.clone(), model.clone()))
                .collect(),
        );
    }
    if trusted.is_empty() {
        return base.to_vec();
    }
    let resolve_live = |entry: &ModelCatalogEntry| -> Option<&HashMap<String, CodexCatalogModel>> {
        if entry.provider != "openai-codex" {
            return None;
        }
        let (kind, secret_id) =
            match auth.by_model.get("openai-codex").and_then(|models| models.get(&entry.id)) {
                Some(model_kind) => (
                    Some(*model_kind),
                    auth.secret_id_by_model
                        .get("openai-codex")
                        .and_then(|models| models.get(&entry.id))
                        .cloned(),
                ),
                None => (
                    auth.by_provider.get("openai-codex").copied(),
                    auth.secret_id_by_provider.get("openai-codex").cloned(),
                ),
            };
        let secret_id = secret_id?;
        if kind != Some(CatalogAuthKind::Oauth) {
            return None;
        }
        trusted.get(&secret_id)
    };
    let retained: Vec<ModelCatalogEntry> = base
        .iter()
        .filter(|entry| match resolve_live(entry) {
            None => true,
            Some(live) => live.contains_key(&entry.id),
        })
        .cloned()
        .collect();

    let mut additions: Vec<ModelCatalogEntry> = Vec::new();
    let mut candidate_ids: HashSet<String> = HashSet::new();
    for secret_id in oauth_codex_secret_ids(auth) {
        if let Some(models) = trusted.get(&secret_id) {
            candidate_ids.extend(models.keys().cloned());
        }
    }
    for id in &candidate_ids {
        if known_slugs.contains(id) {
            continue;
        }
        let Some(entry) = catalog.live_entry("openai-codex", id, &Default::default()) else {
            continue;
        };
        if let Some(model) = resolve_live(&entry).and_then(|live| live.get(id)) {
            additions.push(with_live_fields(entry, model));
        }
    }
    overlay_live_catalog(
        &retained,
        &catalog.entries(&super::allowlist::ProviderAllowlist::unrestricted()),
        &|entry| {
            resolve_live(entry)
                .and_then(|live| live.get(&entry.id))
                .map(|model| with_live_fields(entry.clone(), model))
        },
        &additions,
    )
}

fn oauth_codex_secret_ids(auth: &CatalogSpaceAuth) -> Vec<String> {
    let mut ids: HashSet<String> = HashSet::new();
    if auth.by_provider.get("openai-codex") == Some(&CatalogAuthKind::Oauth)
        && let Some(id) = auth.secret_id_by_provider.get("openai-codex")
    {
        ids.insert(id.clone());
    }
    if let Some(models) = auth.by_model.get("openai-codex") {
        for (model_id, kind) in models {
            if *kind == CatalogAuthKind::Oauth
                && let Some(id) = auth
                    .secret_id_by_model
                    .get("openai-codex")
                    .and_then(|secrets| secrets.get(model_id))
            {
                ids.insert(id.clone());
            }
        }
    }
    ids.into_iter().collect()
}

fn with_live_fields(
    entry: ModelCatalogEntry,
    model: &CodexCatalogModel,
) -> ModelCatalogEntry {
    let mut entry = entry;
    if let Some(levels) = live_thinking_levels(model) {
        entry.reasoning = Some(true);
        entry.thinking_levels = Some(levels);
    } else {
        entry.reasoning = Some(entry.reasoning.unwrap_or(false) || !model.reasoning_efforts.is_empty());
    }
    if let Some(images) = model.supports_images {
        entry.images = Some(images);
    }
    if let Some(window) = model.context_window {
        entry.context_window = Some(window);
    }
    entry
}

fn live_thinking_levels(model: &CodexCatalogModel) -> Option<Vec<ThinkingLevel>> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut levels: Vec<ThinkingLevel> = Vec::new();
    for effort in &model.reasoning_efforts {
        if !seen.insert(effort.clone()) {
            continue;
        }
        if let Ok(level) = serde_json::from_value::<ThinkingLevel>(Value::String(effort.clone())) {
            levels.push(level);
        }
    }
    if levels.is_empty() {
        None
    } else {
        Some(levels)
    }
}

/// First model of a new ChatGPT connection (V9): the wanted one if the
/// account lists it, else the recommended listed one, else the first;
/// without a trusted list, the wanted one.
pub fn resolve_codex_default_model(
    catalog: &Catalog,
    requested: Option<&str>,
    models: Option<&[CodexCatalogModel]>,
) -> Option<String> {
    let requested = requested.map(str::trim).filter(|value| !value.is_empty());
    let Some(models) = models.filter(|models| !models.is_empty()) else {
        return requested.map(str::to_owned);
    };
    let known = known_codex_slugs(catalog);
    if !models.iter().any(|model| known.contains(&model.slug)) {
        return requested.map(str::to_owned);
    }
    let secret_id = "new-oauth-connection".to_owned();
    let mut auth = CatalogSpaceAuth::default();
    auth.by_provider
        .insert("openai-codex".to_owned(), CatalogAuthKind::Oauth);
    auth.secret_id_by_provider
        .insert("openai-codex".to_owned(), secret_id.clone());
    let base: Vec<ModelCatalogEntry> = catalog
        .available_for(
            &super::allowlist::ProviderAllowlist::unrestricted(),
            &auth.by_provider,
            &auth.by_model,
        )
        .into_iter()
        .filter(|entry| entry.provider == "openai-codex")
        .collect();
    let live: HashMap<String, Vec<CodexCatalogModel>> =
        [(secret_id, models.to_vec())].into_iter().collect();
    let available: Vec<ModelCatalogEntry> = apply_codex_live_catalog(catalog, &base, &auth, &live)
        .into_iter()
        .filter(|entry| entry.provider == "openai-codex")
        .collect();
    if let Some(requested) = requested
        && available.iter().any(|entry| entry.id == requested)
    {
        return Some(requested.to_owned());
    }
    available
        .iter()
        .find(|entry| entry.recommended == Some(true))
        .map(|entry| entry.id.clone())
        .or_else(|| available.first().map(|entry| entry.id.clone()))
        .or_else(|| requested.map(str::to_owned))
}
