//! The bundled model catalog: providers, cards, entries and their rules.
//!
//! TS source: `runtime/pi/models/pi-models.ts` (listing, labels, billing,
//! probe URLs, hidden and priced sets), `pi-catalog-availability.ts`,
//! `pi-live-model.ts` and `pi-live-catalog.ts`, and the placeholder
//! provider of `pi-openai-compatible-provider.ts`. The bundled data is
//! `data/catalog.json` (see `data/SOURCE.md`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;

use rakazo_contracts::ids::ThinkingLevel;
use rakazo_contracts::models::{
    canonical_pi_provider_id, ModelCatalogAuth, ModelCatalogEntry, ModelRoutingField,
    ModelSettings, DEFAULT_MODEL_CONTEXT_WINDOW,
};
use serde::Deserialize;

use super::allowlist::{compatible_endpoint_presets_for, ProviderAllowlist};
use super::card::{
    apply_compatibility, is_digit_suffix, maximum_call_cost, supported_thinking_levels,
    InputKind, ModelApi, ModelCard, ModelCost,
};
pub use super::card::catalog_model_label;
use super::decision::decision_model;
use super::local::{declared_model_ids, input_modalities, local_cards, LOCAL_PROVIDER_NAME};
use super::registry::provider_facts;
use crate::pi_runtime::{LOCAL_PROVIDER_ID, OPENAI_COMPATIBLE_PROVIDER_ID};

/// The embedded bundled catalog (`data/catalog.json`).
const CATALOG_JSON: &str = include_str!("data/catalog.json");

/// One bundled provider as the package gives it.
#[derive(Clone, Debug, Deserialize)]
struct RawProvider {
    id: String,
    name: String,
    #[serde(rename = "apiKey", default)]
    api_key: bool,
    #[serde(default)]
    oauth: Option<RawOAuth>,
    #[serde(default)]
    models: Vec<ModelCard>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawOAuth {
    name: String,
    #[serde(rename = "loginLabel", default)]
    login_label: Option<String>,
    #[serde(rename = "isSubscription", default)]
    is_subscription: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct RawCatalog {
    #[serde(default)]
    providers: Vec<RawProvider>,
}

/// Provider-level facts the catalog listing needs.
#[derive(Clone, Debug)]
struct ProviderInfo {
    id: String,
    name: String,
    api_key: bool,
    oauth: Option<RawOAuth>,
}

/// Environment values the catalog is built from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogEnv {
    pub model_provider_allowlist: Option<String>,
    pub local_models: Option<String>,
    pub local_models_url: Option<String>,
    pub local_context_window: Option<String>,
    pub local_max_tokens: Option<String>,
    pub local_vision_models: Option<String>,
    pub local_reasoning_models: Option<String>,
    pub pi_default_model: Option<String>,
    pub pi_default_provider: Option<String>,
    pub openai_compatible_vision_models: Option<String>,
}

impl CatalogEnv {
    /// Read every value from the process environment.
    pub fn from_process_env() -> CatalogEnv {
        let read = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
        CatalogEnv {
            model_provider_allowlist: read("RAKAZO_MODEL_PROVIDER_ALLOWLIST"),
            local_models: read("RAKAZO_LOCAL_MODELS"),
            local_models_url: read("RAKAZO_LOCAL_MODELS_URL"),
            local_context_window: read("RAKAZO_LOCAL_CONTEXT_WINDOW"),
            local_max_tokens: read("RAKAZO_LOCAL_MAX_TOKENS"),
            local_vision_models: read("RAKAZO_LOCAL_VISION_MODELS"),
            local_reasoning_models: read("RAKAZO_LOCAL_REASONING_MODELS"),
            pi_default_model: read("PI_DEFAULT_MODEL"),
            pi_default_provider: read("PI_DEFAULT_PROVIDER"),
            openai_compatible_vision_models: read("RAKAZO_OPENAI_COMPATIBLE_VISION_MODELS"),
        }
    }
}

/// Why the catalog cannot be built (a bad operator limit or URL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CatalogError {
    Message(String),
}

impl CatalogError {
    pub fn message(&self) -> &str {
        match self {
            CatalogError::Message(message) => message,
        }
    }
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for CatalogError {}

/// Credential kind governing one provider or model slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CatalogAuthKind {
    Oauth,
    ApiKey,
    OpenaiCompatible,
    Cli,
    Disconnected,
}

impl From<rakazo_contracts::models::ModelCredentialAuthKind> for CatalogAuthKind {
    fn from(kind: rakazo_contracts::models::ModelCredentialAuthKind) -> CatalogAuthKind {
        match kind {
            rakazo_contracts::models::ModelCredentialAuthKind::ApiKey => CatalogAuthKind::ApiKey,
            rakazo_contracts::models::ModelCredentialAuthKind::Oauth => CatalogAuthKind::Oauth,
            rakazo_contracts::models::ModelCredentialAuthKind::OpenaiCompatible => {
                CatalogAuthKind::OpenaiCompatible
            }
            rakazo_contracts::models::ModelCredentialAuthKind::Cli => CatalogAuthKind::Cli,
        }
    }
}

/// Whether approved credit offerings price one provider model.
pub type ApprovedOfferings<'a> = dyn Fn(&str, &str) -> bool + 'a;

/// A model's closest listed sibling, with its limits resolved.
#[derive(Clone, Debug, PartialEq)]
pub struct Sibling {
    pub card: ModelCard,
    pub same_family: bool,
}

/// The catalog built once per process from the bundled data and the
/// operator's environment values.
#[derive(Clone, Debug)]
pub struct Catalog {
    providers: Vec<ProviderInfo>,
    cards: Vec<ModelCard>,
    hidden_keys: HashSet<String>,
    priced_keys: HashSet<String>,
    probe_base_urls: HashMap<String, String>,
    base_urls: HashMap<String, HashSet<String>>,
    defaults_entry: Option<ModelCatalogEntry>,
}

impl Catalog {
    /// Build from the embedded bundled data.
    pub fn load(env: &CatalogEnv) -> Result<Catalog, CatalogError> {
        Self::from_catalog_json(CATALOG_JSON, env)
    }

    /// Build from catalog JSON text (the bundled file's shape).
    pub fn from_catalog_json(source: &str, env: &CatalogEnv) -> Result<Catalog, CatalogError> {
        let raw: RawCatalog = serde_json::from_str(source).map_err(|error| {
            CatalogError::Message(format!("bundled model catalog does not parse: {error}"))
        })?;
        let mut providers: Vec<ProviderInfo> = Vec::new();
        let mut cards: Vec<ModelCard> = Vec::new();
        for raw_provider in &raw.providers {
            let id = canonical_pi_provider_id(&raw_provider.id).to_owned();
            providers.push(ProviderInfo {
                id: id.clone(),
                name: raw_provider.name.clone(),
                api_key: raw_provider.api_key,
                oauth: raw_provider.oauth.clone(),
            });
            for card in &raw_provider.models {
                let mut card = card.clone();
                card.provider = id.clone();
                cards.push(card);
            }
        }
        apply_compatibility(&mut cards);

        let locals = local_cards(env)?;
        if !locals.is_empty() {
            providers.push(ProviderInfo {
                id: LOCAL_PROVIDER_ID.to_owned(),
                name: LOCAL_PROVIDER_NAME.to_owned(),
                api_key: true,
                oauth: None,
            });
            cards.extend(locals);
        }

        let compatible_cards = openai_compatible_cards(env);
        providers.push(ProviderInfo {
            id: OPENAI_COMPATIBLE_PROVIDER_ID.to_owned(),
            name: "OpenAI-compatible".to_owned(),
            api_key: true,
            oauth: None,
        });
        cards.extend(compatible_cards);

        // The sets the listing maintains while it walks the cards.
        let mut hidden_keys = HashSet::new();
        let mut priced_keys = HashSet::new();
        let mut probe_base_urls = HashMap::new();
        let mut base_urls: HashMap<String, HashSet<String>> = HashMap::new();
        for provider in &providers {
            let provider_cards: Vec<&ModelCard> = cards
                .iter()
                .filter(|card| card.provider == provider.id)
                .collect();
            if let Some(url) = pinned_probe_base_url(&provider.id, &provider_cards) {
                probe_base_urls.insert(provider.id.clone(), url);
            }
            let urls = provider_cards
                .iter()
                .filter(|card| !card.base_url.is_empty())
                .map(|card| trim_base_url(&card.base_url))
                .collect();
            base_urls.insert(provider.id.clone(), urls);
            for card in &provider_cards {
                if !serves_agents(&card.provider, &card.id, Some(card.cost.input), Some(card.cost.output)) {
                    hidden_keys.insert(format!("{}:{}", card.provider, card.id));
                }
                if maximum_call_cost(&card.cost, 0, 0, false).is_some() {
                    priced_keys.insert(format!("{}:{}", card.provider, card.id));
                }
            }
        }

        let defaults_entry = pi_defaults_entry(env, &cards);
        Ok(Catalog {
            providers,
            cards,
            hidden_keys,
            priced_keys,
            probe_base_urls,
            base_urls,
            defaults_entry,
        })
    }

    /// Catalog entries in bundled order, filtered by the allowlist.
    pub fn entries(&self, allow: &ProviderAllowlist) -> Vec<ModelCatalogEntry> {
        let mut out: Vec<ModelCatalogEntry> = Vec::new();
        if let Some(entry) = &self.defaults_entry
            && allow.allowed(&entry.provider)
        {
            out.push(entry.clone());
        }
        for provider in &self.providers {
            if !allow.allowed(&provider.id) {
                continue;
            }
            let provider_cards: Vec<&ModelCard> = self
                .cards
                .iter()
                .filter(|card| card.provider == provider.id)
                .collect();
            let model_ids: Vec<String> =
                provider_cards.iter().map(|card| card.id.clone()).collect();
            out.extend(provider_entries(provider, &provider_cards, &model_ids, allow));
        }
        out
    }

    /// The bundled card for a provider and exact model id.
    pub fn card(&self, provider: &str, id: &str) -> Option<&ModelCard> {
        let provider = canonical_pi_provider_id(provider);
        self.cards
            .iter()
            .find(|card| card.provider == provider && card.id == id)
    }

    /// The first bundled card of a provider.
    pub fn first_card(&self, provider: &str) -> Option<&ModelCard> {
        let provider = canonical_pi_provider_id(provider);
        self.cards.iter().find(|card| card.provider == provider)
    }

    /// Whether the registry names this model the provider's recommended one.
    pub fn is_recommended(&self, provider: &str, id: &str) -> bool {
        is_recommended(provider, id)
    }

    /// Whether a bundled or live model is hidden from pickers (C9/C10).
    pub fn hidden(&self, provider: &str, id: &str) -> bool {
        let provider = canonical_pi_provider_id(provider);
        let key = format!("{provider}:{id}");
        self.hidden_keys.contains(&key) || !serves_agents(provider, id, None, None)
    }

    /// Entries pickers may offer: hidden ones stay only when saved.
    pub fn offered(
        &self,
        entries: &[ModelCatalogEntry],
        saved: &HashSet<String>,
    ) -> Vec<ModelCatalogEntry> {
        entries
            .iter()
            .filter(|entry| {
                !self.hidden(&entry.provider, &entry.id)
                    || saved.contains(&format!("{}:{}", entry.provider, entry.id))
            })
            .cloned()
            .collect()
    }

    /// Whether Rakazo credits can price this model. With approved credit
    /// offerings configured the answer comes from them instead.
    pub fn credits_can_price(
        &self,
        provider: &str,
        id: &str,
        approved_offerings: Option<&ApprovedOfferings<'_>>,
    ) -> bool {
        let provider = canonical_pi_provider_id(provider);
        match approved_offerings {
            Some(approved) => approved(provider, id),
            None => self.priced_keys.contains(&format!("{provider}:{id}")),
        }
    }

    /// The pinned public models-list URL of a catalog provider, if any.
    pub fn probe_base_url(&self, provider: &str) -> Option<&str> {
        self.probe_base_urls
            .get(canonical_pi_provider_id(provider))
            .map(String::as_str)
    }

    /// Whether `url` is one a provider's cards themselves use.
    pub fn is_catalog_base_url(&self, provider: &str, url: &str) -> bool {
        match self.base_urls.get(canonical_pi_provider_id(provider)) {
            Some(urls) => urls.contains(&trim_base_url(url)),
            None => false,
        }
    }

    /// Closest listed sibling of a model the cards do not list.
    pub fn sibling(&self, provider: &str, id: &str) -> Option<Sibling> {
        resolve_sibling(&self.cards, provider, id)
    }

    /// The catalog entry of a live (unlisted) model id, when one can be built.
    pub fn live_entry(
        &self,
        provider: &str,
        id: &str,
        settings: &ModelSettings,
    ) -> Option<ModelCatalogEntry> {
        let provider = canonical_pi_provider_id(provider).to_owned();
        let base = self
            .entries(&ProviderAllowlist::unrestricted())
            .into_iter()
            .find(|entry| entry.provider == provider)?;
        let sibling = self.sibling(&provider, id)?;
        let mut card = sibling.card;
        if let Some(images) = settings.images {
            card.input = input_modalities(images);
        }
        let settings_reasoning = settings.reasoning;
        if let Some(reasoning) = settings_reasoning
            && reasoning != card.reasoning
        {
            card.reasoning = reasoning;
        }
        let thinking_levels = if settings_reasoning == Some(true) {
            supported_thinking_levels(&card)
        } else {
            vec![ThinkingLevel::Off]
        };
        let mut entry = base;
        entry.id = id.to_owned();
        entry.recommended = Some(is_recommended(&provider, id));
        entry.label = catalog_model_label(id, None, &[]);
        entry.live = Some(true);
        entry.reasoning = Some(card.reasoning);
        entry.thinking_levels = Some(thinking_levels);
        entry.images = Some(card.input.contains(&InputKind::Image));
        entry.context_window = Some(card.context_window);
        entry.max_tokens = Some(card.max_tokens);
        Some(entry)
    }

    /// Entries the given provider credentials can actually call.
    pub fn available_for(
        &self,
        allow: &ProviderAllowlist,
        auth_by_provider: &HashMap<String, CatalogAuthKind>,
        auth_by_model: &HashMap<String, HashMap<String, CatalogAuthKind>>,
    ) -> Vec<ModelCatalogEntry> {
        self.entries(allow)
            .into_iter()
            .filter(|entry| {
                let kind = auth_by_model
                    .get(&entry.provider)
                    .and_then(|by_model| by_model.get(&entry.id))
                    .or_else(|| auth_by_provider.get(&entry.provider))
                    .copied()
                    .unwrap_or(CatalogAuthKind::Disconnected);
                catalog_model_available_for_auth(&entry.provider, &entry.id, kind, entry.auth)
            })
            .collect()
    }
}

/// Whether an agent run can use this model (bundled prices or id alone).
pub fn serves_agents(
    provider: &str,
    id: &str,
    cost_input: Option<f64>,
    cost_output: Option<f64>,
) -> bool {
    let provider = canonical_pi_provider_id(provider);
    if id.ends_with(":batch") {
        return false;
    }
    // OpenCode's free tier only answers its own app; the registry prices
    // those models at zero.
    if provider == "opencode"
        && cost_input == Some(0.0)
        && cost_output == Some(0.0)
    {
        return false;
    }
    match provider_facts(provider) {
        Some(facts) => !facts.unserved_models.contains(&id),
        None => true,
    }
}

/// Whether the registry names this model the provider's recommended one.
pub fn is_recommended(provider: &str, id: &str) -> bool {
    provider_facts(provider).and_then(|facts| facts.recommended_model) == Some(id)
}

/// ChatGPT subscription sign-in cannot call Codex Spark; a key still can.
pub fn catalog_model_available_for_auth(
    provider: &str,
    model_id: &str,
    auth_kind: CatalogAuthKind,
    provider_auth: Option<ModelCatalogAuth>,
) -> bool {
    if provider != "openai-codex" {
        return true;
    }
    let uses_subscription = auth_kind == CatalogAuthKind::Oauth
        || (auth_kind == CatalogAuthKind::Disconnected
            && matches!(provider_auth, Some(ModelCatalogAuth::Oauth | ModelCatalogAuth::Both)));
    if !uses_subscription {
        return true;
    }
    model_id != "gpt-5.3-codex-spark"
}

/// Whether `id` looks like a chat model id endpoints list (C30).
pub fn is_chat_model_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 1024 || !id.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return false;
    }
    let lower = id.to_ascii_lowercase();
    const WORDS: [&str; 24] = [
        "embed", "whisper", "transcrib", "audio", "realtime", "dall-e", "gpt-image", "imagen",
        "moderation", "rerank", "stable-diffusion", "image", "text-to-speech", "speech-to-text",
        "davinci", "babbage", "turbo-instruct", "computer-use", "flux", "sora", "veo", "video",
        "ocr", "tts",
    ];
    for word in WORDS {
        if contains_blocked_word(&lower, word) {
            return false;
        }
    }
    true
}

fn contains_blocked_word(lower: &str, word: &str) -> bool {
    let is_word_char = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    if word == "tts" {
        // (?:^|[-/_])tts(?:[-/_]|$)
        let mut start = 0;
        while let Some(found) = lower[start..].find(word) {
            let index = start + found;
            let before_ok = index == 0
                || matches!(lower.as_bytes()[index - 1], b'-' | b'/' | b'_');
            let after = index + word.len();
            let after_ok = after == lower.len()
                || matches!(lower.as_bytes()[after], b'-' | b'/' | b'_');
            if before_ok && after_ok {
                return true;
            }
            start = index + 1;
        }
        return false;
    }
    if matches!(word, "flux" | "sora" | "veo" | "ocr") {
        // \bword\b with ASCII word boundaries.
        let mut start = 0;
        while let Some(found) = lower[start..].find(word) {
            let index = start + found;
            let before_ok = index == 0
                || !is_word_char(lower[..index].chars().next_back().unwrap_or(' '));
            let after = index + word.len();
            let after_ok = after == lower.len()
                || !is_word_char(lower[after..].chars().next().unwrap_or(' '));
            if before_ok && after_ok {
                return true;
            }
            start = index + 1;
        }
        return false;
    }
    lower.contains(word)
}

fn resolve_sibling(cards: &[ModelCard], provider: &str, id: &str) -> Option<Sibling> {
    if !is_chat_model_id(id) || decision_model(provider, id).is_some() {
        return None;
    }
    let provider = canonical_pi_provider_id(provider);
    let siblings: Vec<&ModelCard> = cards
        .iter()
        .filter(|card| {
            card.provider == provider
                && matches!(
                    card.api,
                    ModelApi::OpenAiCompletions
                        | ModelApi::OpenAiResponses
                        | ModelApi::OpenAiCodexResponses
                )
        })
        .collect();
    let mut urls: HashSet<&str> = HashSet::new();
    for sibling in &siblings {
        urls.insert(&sibling.base_url);
    }
    if urls.len() != 1 || siblings.is_empty() {
        return None;
    }
    let url = reqwest::Url::parse(&siblings[0].base_url).ok()?;
    if url.scheme() != "https"
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().contains('{')
        || url.as_str().contains('}')
    {
        return None;
    }
    let prefix_length = |other: &str| -> usize {
        let mut n = 0;
        while n < id.len() && n < other.len() && id.as_bytes()[n] == other.as_bytes()[n] {
            n += 1;
        }
        n
    };
    let mut best: Option<&ModelCard> = None;
    let mut best_length = 0usize;
    for sibling in &siblings {
        let length = prefix_length(&sibling.id);
        if best.is_none() || length > best_length {
            best = Some(sibling);
            best_length = length;
        }
    }
    let sibling = best?;
    fn family_of(value: &str) -> &str {
        let bytes = value.as_bytes();
        // Trailing -YYYY-MM-DD comes off whole.
        if bytes.len() >= 11
            && bytes[bytes.len() - 11] == b'-'
            && is_date_suffix(&value[bytes.len() - 10..])
        {
            return &value[..bytes.len() - 11];
        }
        let Some(dash) = value.rfind('-') else {
            return value;
        };
        let suffix = &value[dash + 1..];
        if is_digit_suffix(suffix) || suffix == "latest" {
            &value[..dash]
        } else {
            value
        }
    }
    let same_family = family_of(id) == family_of(&sibling.id);
    let mut card = sibling.clone();
    card.id = id.to_owned();
    card.name = id.to_owned();
    card.reasoning = same_family && sibling.reasoning;
    card.input = if same_family {
        sibling.input.clone()
    } else {
        vec![InputKind::Text]
    };
    if same_family {
        card.context_window = sibling.context_window;
        card.max_tokens = sibling.max_tokens;
    } else {
        card.context_window = DEFAULT_MODEL_CONTEXT_WINDOW;
        card.max_tokens = sibling.max_tokens.min(32_768);
    }
    Some(Sibling { card, same_family })
}

fn is_date_suffix(suffix: &str) -> bool {
    // \d{4}-\d{2}-\d{2}
    let bytes = suffix.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes.iter().enumerate().all(|(index, byte)| {
            index == 4 || index == 7 || byte.is_ascii_digit()
        })
}

fn trim_base_url(url: &str) -> String {
    url.trim().trim_end_matches('/').to_owned()
}

/// Wire protocols whose registry base URL also serves the models list.
fn pinned_probe_base_url(provider_id: &str, cards: &[&ModelCard]) -> Option<String> {
    if provider_id == OPENAI_COMPATIBLE_PROVIDER_ID || provider_id == LOCAL_PROVIDER_ID {
        return None;
    }
    let mut urls: HashSet<String> = HashSet::new();
    for card in cards {
        if !matches!(card.api, ModelApi::OpenAiCompletions | ModelApi::OpenAiResponses) {
            continue;
        }
        if card.base_url.is_empty() {
            continue;
        }
        let trimmed = card.base_url.trim_end_matches('/');
        // Account-scoped templates such as {CLOUDFLARE_ACCOUNT_ID} are not probe URLs.
        if trimmed.contains('{') || trimmed.contains('}') {
            return None;
        }
        let url = reqwest::Url::parse(trimmed).ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
            return None;
        }
        urls.insert(trimmed.to_owned());
    }
    if urls.len() == 1 {
        urls.into_iter().next()
    } else {
        None
    }
}

fn provider_entries(
    provider: &ProviderInfo,
    cards: &[&ModelCard],
    model_ids: &[String],
    allow: &ProviderAllowlist,
) -> Vec<ModelCatalogEntry> {
    let facts = provider_facts(&provider.id);
    let provider_name = facts
        .and_then(|facts| facts.display_name)
        .unwrap_or(&provider.name)
        .to_owned();
    let api_key = provider.api_key;
    // The sign-in of provider `openai` is not counted (C15).
    let oauth_auth = if provider.id == "openai" {
        None
    } else {
        provider.oauth.as_ref()
    };
    let oauth = oauth_auth.is_some();
    let auth = match (api_key, oauth) {
        (true, true) => ModelCatalogAuth::Both,
        (false, true) => ModelCatalogAuth::Oauth,
        _ => ModelCatalogAuth::ApiKey,
    };
    let sign_in = facts.and_then(|facts| facts.sign_in.as_ref());
    let oauth_label = sign_in
        .map(|meta| meta.login_label.clone())
        .or_else(|| oauth_auth.and_then(|auth| auth.login_label.clone()))
        .or_else(|| oauth_auth.map(|auth| auth.name.clone()));
    let subscription = oauth_auth.is_some_and(|auth| auth.is_subscription);
    let billing = catalog_billing(&provider.id, &provider_name, facts, api_key, oauth);
    let routing_fields: Option<Vec<ModelRoutingField>> = facts
        .and_then(|facts| facts.routing_fields.map(|fields| fields.to_vec()))
        .or_else(|| cloudflare_routing_fields(&provider.id));
    let probe = provider.id != OPENAI_COMPATIBLE_PROVIDER_ID
        && pinned_probe_base_url(&provider.id, cards).is_some();
    let is_compatible = provider.id == OPENAI_COMPATIBLE_PROVIDER_ID;

    cards
        .iter()
        .map(|card| {
            ModelCatalogEntry {
                protocol: None,
                recommended: Some(is_recommended(&provider.id, &card.id)),
                credential_ids: None,
                managed: None,
                credit_offering_id: None,
                offering_label: None,
                provider: provider.id.clone(),
                provider_name: Some(provider_name.clone()),
                subscription_name: facts.and_then(|facts| facts.subscription_name.map(str::to_owned)),
                subscription_name_id: facts
                    .and_then(|facts| facts.subscription_name_id.map(str::to_owned)),
                id: card.id.clone(),
                label: catalog_model_label(
                    &card.id,
                    if card.name.is_empty() { None } else { Some(&card.name) },
                    model_ids,
                ),
                billing: billing.clone(),
                auth: Some(auth),
                oauth_label: oauth_label.clone(),
                auth_hint: if is_compatible {
                    Some("Custom server".to_owned())
                } else {
                    sign_in.map(|meta| meta.hint.clone())
                },
                subscription: Some(subscription),
                sign_in: sign_in.map(|meta| meta.mode),
                sign_in_setup: sign_in.and_then(|meta| meta.setup.clone()),
                cli_setup: None,
                reasoning: Some(card.reasoning),
                thinking_levels: Some(supported_thinking_levels(card)),
                default_capabilities: None,
                images: if is_compatible {
                    None
                } else {
                    Some(card.input.contains(&InputKind::Image))
                },
                context_window: if is_compatible {
                    None
                } else {
                    Some(card.context_window)
                },
                max_tokens: if is_compatible {
                    None
                } else {
                    Some(card.max_tokens)
                },
                placeholder: if is_compatible { Some(true) } else { None },
                catalog_probe: if probe { Some(true) } else { None },
                routing_fields: routing_fields.clone(),
                data_retention_control: if facts.is_some_and(|facts| facts.data_retention_control) {
                    Some(true)
                } else {
                    None
                },
                endpoint_presets: if is_compatible {
                    Some(compatible_endpoint_presets_for(allow))
                } else {
                    None
                },
                live: None,
            }
        })
        .collect()
}

fn catalog_billing(
    provider_id: &str,
    name: &str,
    facts: Option<&super::registry::ProviderFacts>,
    api_key: bool,
    oauth: bool,
) -> String {
    if let Some(billing) = facts.and_then(|facts| facts.sign_in.as_ref()).map(|meta| meta.billing.clone()) {
        return billing;
    }
    if provider_id == LOCAL_PROVIDER_ID {
        return "Runs on infrastructure configured by the server operator. No model charges from Rakazo."
            .to_owned();
    }
    if provider_id == OPENAI_COMPATIBLE_PROVIDER_ID {
        return "Runs on a URL you control. Rakazo does not pay for model usage.".to_owned();
    }
    if oauth && !api_key {
        return format!(
            "{name} subscription login is not in the Rakazo UI yet. Skip if this deployment already has credentials."
        );
    }
    if api_key {
        return format!("Uses your {name} API key. Rakazo does not pay for model usage.");
    }
    format!("Uses your {name} key. Rakazo does not pay for model usage.")
}

/// Routing ids each connection supplies, for the Cloudflare providers the
/// registry table does not spell out.
fn cloudflare_routing_fields(provider: &str) -> Option<Vec<ModelRoutingField>> {
    match provider {
        "cloudflare-ai-gateway" => {
            Some(vec![ModelRoutingField::AccountId, ModelRoutingField::GatewayId])
        }
        "cloudflare-workers-ai" => Some(vec![ModelRoutingField::AccountId]),
        _ => None,
    }
}

/// The `PI_DEFAULT_MODEL` roster entry, when it names an unlisted
/// OpenRouter model.
fn pi_defaults_entry(env: &CatalogEnv, cards: &[ModelCard]) -> Option<ModelCatalogEntry> {
    let model_id = env.pi_default_model.as_deref().map(str::trim).filter(|v| !v.is_empty())?;
    let provider = env
        .pi_default_provider
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("openrouter");
    if provider != "openrouter" {
        return None;
    }
    if cards
        .iter()
        .any(|card| card.provider == "openrouter" && card.id == model_id)
    {
        return None;
    }
    let data_retention = provider_facts("openrouter")
        .is_some_and(|facts| facts.data_retention_control);
    Some(ModelCatalogEntry {
        protocol: None,
        recommended: None,
        credential_ids: None,
        managed: None,
        credit_offering_id: None,
        offering_label: None,
        provider: "openrouter".to_owned(),
        provider_name: Some("OpenRouter".to_owned()),
        subscription_name: None,
        subscription_name_id: None,
        label: catalog_model_label(model_id, None, &[]),
        id: model_id.to_owned(),
        billing: format!("Configured via PI_DEFAULT_MODEL ({model_id})."),
        auth: Some(ModelCatalogAuth::ApiKey),
        oauth_label: None,
        auth_hint: None,
        subscription: Some(false),
        sign_in: None,
        sign_in_setup: None,
        cli_setup: None,
        reasoning: Some(true),
        thinking_levels: Some(vec![
            ThinkingLevel::Off,
            ThinkingLevel::Minimal,
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ]),
        default_capabilities: None,
        images: None,
        context_window: Some(DEFAULT_MODEL_CONTEXT_WINDOW),
        max_tokens: None,
        placeholder: None,
        catalog_probe: None,
        routing_fields: None,
        data_retention_control: if data_retention { Some(true) } else { None },
        endpoint_presets: None,
        live: Some(true),
    })
}

/// Cards of the synthetic `openai-compatible` provider: the `custom`
/// placeholder plus one card per declared vision model id.
fn openai_compatible_cards(env: &CatalogEnv) -> Vec<ModelCard> {
    const BASE_URL: &str = "http://127.0.0.1:1/v1";
    let vision_ids = declared_model_ids(env.openai_compatible_vision_models.as_deref());
    let make_card = |id: &str, name: &str, accepts_images: bool| ModelCard {
        id: id.to_owned(),
        name: name.to_owned(),
        api: ModelApi::OpenAiCompletions,
        provider: OPENAI_COMPATIBLE_PROVIDER_ID.to_owned(),
        base_url: BASE_URL.to_owned(),
        reasoning: false,
        input: input_modalities(accepts_images),
        cost: ModelCost::default(),
        context_window: DEFAULT_MODEL_CONTEXT_WINDOW,
        max_tokens: 4_096,
        thinking_level_map: BTreeMap::from([("off".to_owned(), Some("none".to_owned()))]),
        compat: serde_json::Map::new(),
        headers: BTreeMap::new(),
        prompt_cache: None,
        input_limits: None,
    };
    let mut cards = vec![make_card(
        "custom",
        "Custom model id",
        vision_ids.contains("custom"),
    )];
    for id in &vision_ids {
        if id != "custom" {
            cards.push(make_card(id, id, true));
        }
    }
    cards
}
