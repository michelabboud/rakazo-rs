//! Model cards: one provider model's wire shape, limits and prices.
//!
//! TS source: the pi-ai `Model` objects serialized into
//! `data/catalog.json` (package `@earendil-works/pi-ai` 1.7.0), the
//! compatibility corrections in `runtime/pi/models/pi-model-compat.ts`,
//! and the level/price rules of pi-ai `models.js` plus
//! `runtime/pi/usage/pi-usage.ts` (`maximumModelCallCost`).

use std::collections::BTreeMap;
use std::fmt;

use rakazo_contracts::ids::ThinkingLevel;
use serde::de::{Error as DeError, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

/// Wire protocol of a model card. Unknown protocols stay readable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ModelApi {
    AnthropicMessages,
    AzureOpenAiResponses,
    BedrockConverseStream,
    GoogleGenerativeAi,
    GoogleVertex,
    MistralConversations,
    OpenAiCodexResponses,
    OpenAiCompletions,
    OpenAiResponses,
    PiMessages,
    Other(String),
}

impl ModelApi {
    pub fn as_str(&self) -> &str {
        match self {
            ModelApi::AnthropicMessages => "anthropic-messages",
            ModelApi::AzureOpenAiResponses => "azure-openai-responses",
            ModelApi::BedrockConverseStream => "bedrock-converse-stream",
            ModelApi::GoogleGenerativeAi => "google-generative-ai",
            ModelApi::GoogleVertex => "google-vertex",
            ModelApi::MistralConversations => "mistral-conversations",
            ModelApi::OpenAiCodexResponses => "openai-codex-responses",
            ModelApi::OpenAiCompletions => "openai-completions",
            ModelApi::OpenAiResponses => "openai-responses",
            ModelApi::PiMessages => "pi-messages",
            ModelApi::Other(other) => other,
        }
    }

    pub fn from_wire(value: &str) -> ModelApi {
        match value {
            "anthropic-messages" => ModelApi::AnthropicMessages,
            "azure-openai-responses" => ModelApi::AzureOpenAiResponses,
            "bedrock-converse-stream" => ModelApi::BedrockConverseStream,
            "google-generative-ai" => ModelApi::GoogleGenerativeAi,
            "google-vertex" => ModelApi::GoogleVertex,
            "mistral-conversations" => ModelApi::MistralConversations,
            "openai-codex-responses" => ModelApi::OpenAiCodexResponses,
            "openai-completions" => ModelApi::OpenAiCompletions,
            "openai-responses" => ModelApi::OpenAiResponses,
            "pi-messages" => ModelApi::PiMessages,
            other => ModelApi::Other(other.to_owned()),
        }
    }
}

impl fmt::Display for ModelApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ModelApi {
    fn deserialize<D>(deserializer: D) -> Result<ModelApi, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ApiVisitor;
        impl Visitor<'_> for ApiVisitor {
            type Value = ModelApi;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a protocol string")
            }
            fn visit_str<E>(self, value: &str) -> Result<ModelApi, E>
            where
                E: DeError,
            {
                Ok(ModelApi::from_wire(value))
            }
        }
        deserializer.deserialize_str(ApiVisitor)
    }
}

/// One input modality a model accepts. Unknown words stay readable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InputKind {
    Text,
    Image,
    Other(String),
}

impl InputKind {
    pub fn as_str(&self) -> &str {
        match self {
            InputKind::Text => "text",
            InputKind::Image => "image",
            InputKind::Other(other) => other,
        }
    }

    pub fn from_wire(value: &str) -> InputKind {
        match value {
            "text" => InputKind::Text,
            "image" => InputKind::Image,
            other => InputKind::Other(other.to_owned()),
        }
    }
}

impl<'de> Deserialize<'de> for InputKind {
    fn deserialize<D>(deserializer: D) -> Result<InputKind, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct KindVisitor;
        impl Visitor<'_> for KindVisitor {
            type Value = InputKind;
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("an input modality string")
            }
            fn visit_str<E>(self, value: &str) -> Result<InputKind, E>
            where
                E: DeError,
            {
                Ok(InputKind::from_wire(value))
            }
        }
        deserializer.deserialize_str(KindVisitor)
    }
}

/// A price tier above an input-token threshold (USD per million tokens).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCostTier {
    pub input_tokens_above: i64,
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
}

/// Prices of a model card (USD per million tokens), with context tiers.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    #[serde(default)]
    pub image_output: Option<f64>,
    #[serde(default)]
    pub tiers: Vec<ModelCostTier>,
}

/// Token counts of one call, split the way providers bill them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenCounts {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    /// The one-hour part of `cache_write`.
    pub cache_write_1h: u64,
    /// Image output tokens, when the provider reports them separately.
    pub image_output: Option<u64>,
}

/// The priced parts of one call (USD).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostParts {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub total: f64,
}

/// Price one call: the tier with the highest `inputTokensAbove` below
/// input + cache read + cache write wins; one-hour cache writes cost
/// twice the tier's input rate (pi-ai `calculateCost`).
pub fn calculate_cost(cost: &ModelCost, usage: &TokenCounts) -> CostParts {
    let input_tokens =
        usage.input as f64 + usage.cache_read as f64 + usage.cache_write as f64;
    let (mut input_rate, mut output_rate, mut cache_read_rate, mut cache_write_rate) =
        (cost.input, cost.output, cost.cache_read, cost.cache_write);
    let mut matched_threshold: i64 = -1;
    for tier in &cost.tiers {
        if input_tokens > tier.input_tokens_above as f64
            && tier.input_tokens_above > matched_threshold
        {
            input_rate = tier.input;
            output_rate = tier.output;
            cache_read_rate = tier.cache_read;
            cache_write_rate = tier.cache_write;
            matched_threshold = tier.input_tokens_above;
        }
    }
    let long_write = usage.cache_write_1h as f64;
    let short_write = usage.cache_write as f64 - long_write;
    // Image models price image tokens at `imageOutput` (the base rate).
    let image_tokens = match cost.image_output {
        None => 0.0,
        Some(_) => (usage.output as f64).min(usage.image_output.unwrap_or(usage.output) as f64),
    };
    let input = input_rate / 1_000_000.0 * usage.input as f64;
    let output = (output_rate * (usage.output as f64 - image_tokens)
        + cost.image_output.unwrap_or(0.0) * image_tokens)
        / 1_000_000.0;
    let cache_read = cache_read_rate / 1_000_000.0 * usage.cache_read as f64;
    let cache_write =
        (cache_write_rate * short_write + input_rate * 2.0 * long_write) / 1_000_000.0;
    CostParts {
        input,
        output,
        cache_read,
        cache_write,
        total: input + output + cache_read + cache_write,
    }
}

/// Highest possible price of one call over the base price and every tier.
/// `None` when any rate is negative or not finite, or no rate is above 0
/// (TS `maximumModelCallCost`).
pub fn maximum_call_cost(
    cost: &ModelCost,
    input_tokens: u64,
    output_tokens: u64,
    one_hour_cache_write: bool,
) -> Option<f64> {
    let rates_of = |input: f64, output: f64, cache_read: f64, cache_write: f64| {
        [input, output, cache_read, cache_write]
    };
    let mut tiers: Vec<[f64; 4]> = vec![rates_of(
        cost.input,
        cost.output,
        cost.cache_read,
        cost.cache_write,
    )];
    for tier in &cost.tiers {
        tiers.push(rates_of(
            tier.input,
            tier.output,
            tier.cache_read,
            tier.cache_write,
        ));
    }
    let write_multiplier = if one_hour_cache_write { 2.0 } else { 1.0 };
    if !tiers
        .iter()
        .all(|rates| rates.iter().all(|rate| rate.is_finite() && *rate >= 0.0))
        || !tiers.iter().any(|rates| rates.iter().any(|rate| *rate > 0.0))
    {
        return None;
    }
    let input_rate = tiers
        .iter()
        .flat_map(|rates| [rates[0], rates[2], rates[3] * write_multiplier])
        .fold(f64::NEG_INFINITY, f64::max);
    let output_rate = tiers.iter().map(|rates| rates[1]).fold(f64::NEG_INFINITY, f64::max);
    Some(
        (input_tokens as f64 * input_rate + output_tokens as f64 * output_rate) / 1_000_000.0,
    )
}

/// All extended thinking levels, thinnest first (pi-ai order).
pub const EXTENDED_THINKING_LEVELS: [ThinkingLevel; 7] = [
    ThinkingLevel::Off,
    ThinkingLevel::Minimal,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
    ThinkingLevel::Xhigh,
    ThinkingLevel::Max,
];

/// Wire name of a thinking level.
pub fn thinking_level_name(level: ThinkingLevel) -> &'static str {
    match level {
        ThinkingLevel::Off => "off",
        ThinkingLevel::Minimal => "minimal",
        ThinkingLevel::Low => "low",
        ThinkingLevel::Medium => "medium",
        ThinkingLevel::High => "high",
        ThinkingLevel::Xhigh => "xhigh",
        ThinkingLevel::Max => "max",
    }
}

/// Supported thinking levels of a card: `["off"]` when it does not reason;
/// a level mapped to null is out, `xhigh` and `max` need a map entry, the
/// rest are in under their own name (pi-ai `getSupportedThinkingLevels`).
pub fn supported_thinking_levels(card: &ModelCard) -> Vec<ThinkingLevel> {
    if !card.reasoning {
        return vec![ThinkingLevel::Off];
    }
    EXTENDED_THINKING_LEVELS
        .into_iter()
        .filter(|level| {
            let mapped = card.thinking_level_map.get(thinking_level_name(*level));
            match mapped {
                Some(None) => false,
                Some(Some(_)) => true,
                None => !matches!(level, ThinkingLevel::Xhigh | ThinkingLevel::Max),
            }
        })
        .collect()
}

/// Clamp a requested level to a card: itself when supported, else the next
/// higher supported one, else the next lower one, else `off`. An unknown
/// level gives the first supported (pi-ai `clampThinkingLevel`).
pub fn clamp_thinking_level(card: &ModelCard, level: &str) -> ThinkingLevel {
    let available = supported_thinking_levels(card);
    let requested = EXTENDED_THINKING_LEVELS
        .iter()
        .position(|candidate| thinking_level_name(*candidate) == level);
    let Some(requested_index) = requested else {
        return available.first().copied().unwrap_or(ThinkingLevel::Off);
    };
    if available.contains(&EXTENDED_THINKING_LEVELS[requested_index]) {
        return EXTENDED_THINKING_LEVELS[requested_index];
    }
    for candidate in EXTENDED_THINKING_LEVELS.iter().skip(requested_index) {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    for candidate in EXTENDED_THINKING_LEVELS[..requested_index].iter().rev() {
        if available.contains(candidate) {
            return *candidate;
        }
    }
    available.first().copied().unwrap_or(ThinkingLevel::Off)
}

/// One bundled model, as the package gives it.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCard {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub api: ModelApi,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub base_url: String,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default)]
    pub input: Vec<InputKind>,
    #[serde(default)]
    pub cost: ModelCost,
    #[serde(default)]
    pub context_window: i64,
    #[serde(default)]
    pub max_tokens: i64,
    /// Three states per level: missing, null, or its effort string.
    #[serde(default)]
    pub thinking_level_map: BTreeMap<String, Option<String>>,
    #[serde(default)]
    pub compat: Map<String, Value>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub prompt_cache: Option<Value>,
    #[serde(default)]
    pub input_limits: Option<Value>,
}

impl Default for ModelApi {
    fn default() -> Self {
        ModelApi::Other(String::new())
    }
}

/// Correct the bundled cards the way Rakazo does before listing them:
/// unsendable Google thinking efforts become null, one Bedrock card loses
/// strict mode, and reasoning chat-completions models outside the
/// developer-role providers opt out of the developer role.
pub fn apply_compatibility(cards: &mut [ModelCard]) {
    const GOOGLE_EFFORTS: [&str; 4] = ["minimal", "low", "medium", "high"];
    const DEVELOPER_ROLE_PROVIDERS: [&str; 3] = ["openai", "azure", "openrouter"];
    for card in cards.iter_mut() {
        if matches!(card.api, ModelApi::GoogleGenerativeAi | ModelApi::GoogleVertex) {
            let sendable = |effort: &Option<String>| match effort {
                None => true,
                Some(value) => GOOGLE_EFFORTS
                    .iter()
                    .any(|ok| value.eq_ignore_ascii_case(ok)),
            };
            if card.thinking_level_map.values().any(|effort| !sendable(effort)) {
                for effort in card.thinking_level_map.values_mut() {
                    if !sendable(effort) {
                        *effort = None;
                    }
                }
            }
        }
        if card.provider == "amazon-bedrock"
            && card.id == "in.anthropic.claude-haiku-4-5-20251001-v1:0"
        {
            card.compat
                .insert("supportsStrictMode".to_owned(), Value::Bool(false));
        }
        if card.api == ModelApi::OpenAiCompletions
            && card.reasoning
            && !DEVELOPER_ROLE_PROVIDERS.contains(&card.provider.as_str())
            && !card.compat.contains_key("supportsDeveloperRole")
        {
            card.compat
                .insert("supportsDeveloperRole".to_owned(), Value::Bool(false));
        }
    }
}

/// Whether `suffix` is 4 to 8 digits (a dated model variant tail).
pub(crate) fn is_digit_suffix(suffix: &str) -> bool {
    (4..=8).contains(&suffix.len()) && suffix.bytes().all(|byte| byte.is_ascii_digit())
}

/// Picker label of a model: its name (else id) with a trailing "latest"
/// mark restated as what the id really does (C16).
pub fn catalog_model_label(id: &str, name: Option<&str>, provider_model_ids: &[String]) -> String {
    let label = name.filter(|name| !name.is_empty()).unwrap_or(id);
    let Some(marker_start) = latest_marker_start(label) else {
        return label.to_owned();
    };
    let base = label[..marker_start].trim();
    if base.is_empty() {
        return label.to_owned();
    }
    if is_alias_model_id(id, provider_model_ids) {
        format!("{base} (auto-updates)")
    } else {
        base.to_owned()
    }
}

fn is_alias_model_id(id: &str, provider_model_ids: &[String]) -> bool {
    let lower = id.to_ascii_lowercase();
    if lower.ends_with("-latest") || lower.ends_with("/latest") {
        return true;
    }
    provider_model_ids.iter().any(|other| {
        other.len() > id.len() + 4
            && other.starts_with(id)
            && other.as_bytes()[id.len()] == b'-'
            && is_digit_suffix(&other[id.len() + 1..])
    })
}

/// Where a trailing "latest" mark starts, with the spaces, brackets and
/// dashes before it; `None` when the label carries no such mark.
fn latest_marker_start(label: &str) -> Option<usize> {
    let chars: Vec<char> = label.chars().collect();
    let is_space = |ch: char| ch.is_whitespace();
    let is_word = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let rtrim = |mut end: usize| -> usize {
        while end > 0 && is_space(chars[end - 1]) {
            end -= 1;
        }
        end
    };
    // Candidate positions where "latest" may end: the suffix after it is
    // spaces, an optional ")", and an optional "(...)" group, in that
    // order. Reading backwards, try the group first, then the lone ")".
    let end0 = rtrim(chars.len());
    let mut candidates: Vec<usize> = vec![end0];
    if end0 > 0 && chars[end0 - 1] == ')' {
        // Optional "(...)" group at the end (no ")" inside it).
        let mut index = end0 - 1;
        let mut group_start: Option<usize> = None;
        while index > 0 {
            index -= 1;
            if chars[index] == '(' {
                group_start = Some(index);
                break;
            }
            if chars[index] == ')' {
                break;
            }
        }
        if let Some(start) = group_start {
            let after_group = rtrim(start);
            candidates.push(after_group);
            // Optional lone ")" before the group.
            if after_group > 0 && chars[after_group - 1] == ')' {
                candidates.push(rtrim(after_group - 1));
            }
        }
        // Optional lone ")" with no group.
        candidates.push(rtrim(end0 - 1));
    }
    for end in candidates {
        if end < 6 {
            continue;
        }
        let word_start = end - 6;
        let word: String = chars[word_start..end]
            .iter()
            .collect::<String>()
            .to_ascii_lowercase();
        if word != "latest" {
            continue;
        }
        if word_start > 0 && is_word(chars[word_start - 1]) {
            continue;
        }
        let mut start = word_start;
        while start > 0
            && (is_space(chars[start - 1]) || matches!(chars[start - 1], '(' | '/' | '-'))
        {
            start -= 1;
        }
        // Byte offset of char `start`.
        let byte = label
            .char_indices()
            .nth(start)
            .map(|(index, _)| index)
            .unwrap_or(label.len());
        return Some(byte);
    }
    None
}
