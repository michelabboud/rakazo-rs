//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/pi-runtime.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/pi-runtime-errors.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/runtime/pi/pi-runtime-models.ts
//! (`resolveRuntimeModel` key/base-url rules), `.../models/pi-local-provider.ts`
//! (`RAKAZO_LOCAL_MODELS_URL` validation, placeholder `local` key), `.../usage/pi-usage.ts`
//! (cache-inclusive prompt counts), `~/projects/rakazo/packages/core/src/runs/run-error.ts`
//! (`normalizeRunError` kind signals; wire kinds from crates/contracts `RUN_ERROR_KINDS`).
//! Sister templates: paperclip-rs `crates/paperclip-adapters/src/vendor/pi.rs`
//! (config-error-before-spawn shape, terminal-message error rule, usage
//! accumulation with snake/camel fallbacks, error truncation) and
//! hermes-agent-rs `crates/hermes-llm` (`sse.rs` accumulator, `fake.rs`
//! emulator-first rule). Paperclip's Pi is a CLI subprocess adapter; Rakazo's
//! Pi runtime is the HTTP OpenAI-compatible path, so request/stream shapes
//! follow the TS spec and hermes-llm, while config/usage/error discipline
//! follows pi.rs. TS wins on conflict.
//!
//! `PiAgentRuntime` drives an OpenAI-compatible `POST /chat/completions`
//! response loop into [`AgentRuntimeEvent`]s: content deltas become `text`,
//! reasoning deltas become the `thinking` lifecycle, accumulated tool calls
//! become `tool` events at finish and — when the request carries an
//! `execute_tool` hook — are executed in provider order, their correlated
//! results appended for the next response (review H5). Usage is emitted per
//! response; the loop ends on a tool-free response, the wrap-up budget, or
//! abort. Without an execute hook the first tool response ends the run
//! (events only), matching the pre-loop behavior. Live calls happen only
//! against the configured endpoint; tests use a local TCP stub (offline).

use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::sync::{Arc, Mutex};

use futures_channel::mpsc;
use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::agent_runtime::{
    AgentRunModel, AgentRunRequest, AgentRuntime, AgentRuntimeCapabilities, AgentRuntimeError,
    AgentRuntimeEvent, AgentSteeringMessage, AgentToolCompletion, AgentUsage, YieldedAnswer,
};
use crate::pi_sse::{SseAccumulator, SseChunk};
use crate::types::{AbortSignal, AdapterDescriptor, BoxFuture, PartialAdapterContext};

/// TS `LOCAL_PROVIDER_ID` (pi-local-provider-id.ts).
pub const LOCAL_PROVIDER_ID: &str = "local";
/// TS `OPENAI_COMPATIBLE_PROVIDER_ID` (contracts).
pub const OPENAI_COMPATIBLE_PROVIDER_ID: &str = "openai-compatible";

/// TS `WRAP_UP_PROMPT` (continuation.prompt.ts `automated(...)`): steered
/// once when the run's tool-call budget is used up.
const WRAP_UP_PROMPT: &str = "[Automated message from Rakazo, not from the user] You have used all the tool calls this task allows. Do not call more tools. Reply now with your result: what you found or did, and what is still unfinished.";
/// TS `WRAP_UP_STOPPED_NOTE` (pi-runtime-tools.ts): terminal text when the
/// model calls tools again after the wrap-up steer.
const WRAP_UP_STOPPED_NOTE: &str = "I stopped here because this task used all its tool calls.";
/// Absolute guard when no wrap-up budget is configured: the loop can never
/// spin on provider tool calls forever.
const MAX_TOOL_CALLS_HARD: u64 = 100;

/// TS pi-runtime-fallback.ts bounds self-recovery across a run.
const MAX_OUTPUT_RECOVERIES: u8 = 3;
const CONTINUATION_ANCHOR_CHARS: usize = 80;
const RETRY_TOOL_CALL: &str = "[Automated message from Rakazo, not from the user] Your previous tool call hit the output limit and did not run. Issue the complete call again.";

pub const MODEL_OUTPUT_LIMIT_ERROR: &str =
    "The model hit its output limit before writing a response. Increase the model's output token limit or ask for a shorter answer.";
pub const MODEL_OUTPUT_CUT_ERROR: &str =
    "The model hit its output limit before finishing its reply. Increase the model's output token limit or ask for a shorter answer.";
pub const MODEL_BASE_URL_ERROR: &str =
    "Set a valid HTTP or HTTPS base URL without credentials on the model connection.";
pub const LOCAL_MODEL_BASE_URL_ERROR: &str =
    "Set RAKAZO_LOCAL_MODELS_URL to an HTTP or HTTPS URL without credentials.";
pub const MODEL_KEY_MISSING_ERROR: &str =
    "Configure the model provider API key in Settings or on the server, then retry.";
pub const LOCAL_MODEL_LIMIT_ERROR: &str =
    "Set RAKAZO_LOCAL_CONTEXT_WINDOW and RAKAZO_LOCAL_MAX_TOKENS to positive integers.";
pub const MODEL_CONNECTION_ERROR: &str = "Check the model provider connection, then retry.";
pub const MODEL_PROVIDER_ERROR: &str =
    "The model provider could not finish the response. Retry or choose another model.";

/// Typed configuration failure, raised before any request is sent
/// (paperclip pi.rs `AdapterError::Config` discipline). The stream surface
/// carries its message as [`AgentRuntimeError::Failed`], mirroring the TS
/// throw; programmatic callers can match on this type via
/// [`PiRuntimeConfig::resolve`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum PiConfigError {
    /// No key from the model config or the provider's env var.
    #[error("no API key for provider {provider}: set {env} or connect the model in Settings")]
    MissingKey {
        /// Canonical provider id.
        provider: String,
        /// Env var that would supply the key.
        env: String,
    },
    /// Base URL missing or not an absolute credential-free HTTP(S) URL.
    #[error("{0}")]
    InvalidBaseUrl(String),
}

/// A resolved model connection for the OpenAI-compatible wire shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiRuntimeConfig {
    /// Canonical provider id (`scripted` resolves to `openrouter`, TS models:102).
    pub provider: String,
    /// Model id sent as `model`.
    pub model_id: String,
    /// Normalized base URL ending in `/v1`.
    pub base_url: String,
    /// Bearer key; the placeholder `local` for keyless servers (TS local provider).
    pub api_key: String,
    /// Extra headers from the model config.
    pub headers: HashMap<String, String>,
}

/// Env var supplying each named provider's key (TS `resolveRuntimeModel`:
/// only OpenRouter falls back to env in TS; the named-provider env shapes
/// below extend that rule per provider, as the assignment specifies).
fn env_key_for(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("OPENROUTER_API_KEY"),
        "anthropic" => Some("ANTHROPIC_API_KEY"),
        "deepseek" => Some("DEEPSEEK_API_KEY"),
        "openai" => Some("OPENAI_API_KEY"),
        LOCAL_PROVIDER_ID => Some("RAKAZO_LOCAL_MODELS_API_KEY"),
        _ => None,
    }
}

/// Default OpenAI-compatible base URL per provider; `None` for providers
/// that must carry an explicit `baseUrl` (openai-compatible custom endpoints).
fn default_base_url(provider: &str) -> Option<&'static str> {
    match provider {
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "anthropic" => Some("https://api.anthropic.com/v1"),
        "deepseek" => Some("https://api.deepseek.com/v1"),
        "openai" => Some("https://api.openai.com/v1"),
        _ => None,
    }
}

/// TS `normalizeOpenAiCompatibleBaseUrl` core: trim, require absolute
/// HTTP(S) without credentials (pi-local-provider.ts:42-59 messages),
/// strip trailing slashes, ensure a trailing `/v1`.
fn normalize_base_url(raw: &str) -> Result<String, PiConfigError> {
    let value = raw.trim();
    let invalid = || {
        PiConfigError::InvalidBaseUrl(
            "RAKAZO_LOCAL_MODELS_URL must be an absolute HTTP(S) URL".to_string(),
        )
    };
    let rest = value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let url = reqwest::Url::parse(value).map_err(|_| invalid())?;
    if url.host().is_none() || rest.is_empty() || rest.starts_with('/')
        || url.query().is_some() || url.fragment().is_some()
    {
        return Err(invalid());
    }
    if rest.split('/').next().is_some_and(|authority| authority.contains('@'))
        || !url.username().is_empty() || url.password().is_some()
    {
        return Err(PiConfigError::InvalidBaseUrl(
            "RAKAZO_LOCAL_MODELS_URL must not contain credentials; set RAKAZO_LOCAL_MODELS_API_KEY instead"
                .to_string(),
        ));
    }
    let trimmed = value.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/v1"))
    }
}

impl PiRuntimeConfig {
    /// Resolve key + base URL from the run's model config and `env`
    /// (name → value), mirroring TS `resolveRuntimeModel` + local provider:
    /// explicit `apiKey` wins; openai-compatible and local servers are
    /// keyless-tolerant (`local` placeholder); named providers fall back
    /// to their env key; explicit `baseUrl` wins over the provider default
    /// (local: `RAKAZO_LOCAL_MODELS_URL`, default `http://127.0.0.1:11434/v1`).
    pub fn resolve(
        model: &AgentRunModel,
        env: &HashMap<String, String>,
    ) -> Result<Self, PiConfigError> {
        let provider = if model.provider == "scripted" {
            "openrouter".to_string()
        } else {
            model.provider.clone()
        };
        let model_id = model.id.clone();
        let env_value = |name: &str| {
            env.get(name)
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };

        let base_url = if let Some(explicit) = model
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            normalize_base_url(explicit)?
        } else if provider == LOCAL_PROVIDER_ID {
            let raw = env_value("RAKAZO_LOCAL_MODELS_URL")
                .unwrap_or_else(|| "http://127.0.0.1:11434/v1".to_string());
            normalize_base_url(&raw)?
        } else if let Some(default) = default_base_url(&provider) {
            default.to_string()
        } else {
            return Err(PiConfigError::InvalidBaseUrl(MODEL_BASE_URL_ERROR.to_owned()));
        };

        let api_key = if let Some(key) = model
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            key.to_string()
        } else if provider == OPENAI_COMPATIBLE_PROVIDER_ID || provider == LOCAL_PROVIDER_ID {
            // Keyless-compatible servers: TS sends the placeholder `local`.
            env_value("RAKAZO_LOCAL_MODELS_API_KEY")
                .filter(|_| provider == LOCAL_PROVIDER_ID)
                .unwrap_or_else(|| "local".to_string())
        } else if let Some(env_name) = env_key_for(&provider) {
            match env_value(env_name) {
                Some(key) => key,
                None => {
                    return Err(PiConfigError::MissingKey {
                        provider: provider.clone(),
                        env: env_name.to_string(),
                    });
                }
            }
        } else {
            return Err(PiConfigError::MissingKey {
                provider: provider.clone(),
                env: format!(
                    "{}_API_KEY",
                    provider.to_ascii_uppercase().replace('-', "_")
                ),
            });
        };

        Ok(Self {
            provider,
            model_id,
            base_url,
            api_key,
            headers: model.headers.clone(),
        })
    }

    /// `POST {base_url}/chat/completions` endpoint.
    pub fn completions_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }
}

/// Run-error kind wire strings, mirroring crates/contracts `RUN_ERROR_KINDS`
/// (order: key, credit, spending, rate, auth, access, model, context, output).
/// This type re-declares the strings because `rakazo-adapters` does not depend
/// on `rakazo-contracts`; values must stay identical.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PiRunErrorKind {
    Key,
    Credit,
    Spending,
    Rate,
    Auth,
    Access,
    Model,
    Context,
    Output,
}

impl PiRunErrorKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Key => "key",
            Self::Credit => "credit",
            Self::Spending => "spending",
            Self::Rate => "rate",
            Self::Auth => "auth",
            Self::Access => "access",
            Self::Model => "model",
            Self::Context => "context",
            Self::Output => "output",
        }
    }

    pub const ALL: [Self; 9] = [
        Self::Key, Self::Credit, Self::Spending, Self::Rate, Self::Auth,
        Self::Access, Self::Model, Self::Context, Self::Output,
    ];

    /// Fixed wording safe to show or store, regardless of the provider response.
    pub fn user_message(self) -> &'static str {
        match self {
            Self::Key | Self::Auth => "Update the model provider API key in Settings, then retry.",
            Self::Credit => "Add credits or update billing on the model provider, then retry.",
            Self::Spending => "Raise the model spending limit or choose a different connection.",
            Self::Rate => "Wait for the model provider's rate limit to reset, then retry.",
            Self::Access => "Check the model provider permissions or choose a different connection.",
            Self::Model => "Choose a model that is available on this connection, then retry.",
            Self::Context => "Shorten the request or choose a model with a larger context window.",
            Self::Output => "Increase the model's output token limit or ask for a shorter answer.",
        }
    }
}

/// Transient diagnostics for classifying a provider failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PiFailure {
    /// Provider diagnostic used for classification.
    pub message: String,
    /// HTTP status when the provider reported one.
    pub status: Option<u16>,
    /// Kind signal, when the failure classifies.
    pub kind: Option<PiRunErrorKind>,
}

impl PiFailure {
    /// The fixed message that can leave the runtime.
    pub fn stream_text(&self) -> String {
        self.message_for(self.classified_kind())
    }

    fn classified_kind(&self) -> Option<PiRunErrorKind> {
        self.kind.or_else(|| classify_failure(self.status, &self.message))
    }

    fn message_for(&self, kind: Option<PiRunErrorKind>) -> String {
        match (kind, self.status) {
            (Some(kind), _) => kind.user_message().into(),
            (None, Some(status)) => format!("The model provider returned HTTP {status}."),
            (None, None) => MODEL_PROVIDER_ERROR.into(),
        }
    }
}

fn transport_stage(error: &reqwest::Error, reading_body: bool) -> Option<&'static str> {
    if error.is_timeout() {
        return Some("timeout");
    }
    if reading_body || error.is_body() || error.is_decode() {
        return Some("body");
    }
    if error.is_dns() {
        return Some("dns");
    }
    if error.is_connect() {
        let mut source = error.source();
        while let Some(cause) = source {
            // Rustls reports handshake protocol failures and early EOF as I/O errors.
            if let Some(error) = cause.downcast_ref::<io::Error>() {
                if matches!(error.kind(), io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) {
                    return Some("tls");
                }
                if let Some(inner) = error.get_ref() {
                    source = Some(inner);
                    continue;
                }
            }
            source = cause.source();
        }
        return Some("connect");
    }
    (!error.is_builder() && !error.is_redirect()).then_some("response_headers")
}

/// Classify by status + message signals, porting the signal order of TS
/// `normalizeRunError`: output-limit/context shapes first, then rate,
/// credit/quota, auth, model-unavailable; HTTP status breaks ties.
pub fn classify_failure(status: Option<u16>, message: &str) -> Option<PiRunErrorKind> {
    let lower = message.to_ascii_lowercase();
    let has = |needle: &str| lower.contains(needle);
    if has("cut off by max") || has("max_completion_tokens") || has("max_output_tokens") {
        return Some(PiRunErrorKind::Output);
    }
    if has("context_length_exceeded")
        || has("context length")
        || has("context window")
        || has("maximum context")
        || has("prompt is too long")
        || has("too many tokens")
        || has("request too large")
    {
        return Some(PiRunErrorKind::Context);
    }
    if has("openrouter_key_limit") || has("key_limit") {
        return Some(PiRunErrorKind::Key);
    }
    if status == Some(402)
        || has("insufficient_quota")
        || has("insufficient quota")
        || has("no credits")
        || has("out of credits")
        || has("credit balance")
    {
        return Some(PiRunErrorKind::Credit);
    }
    if status == Some(429) || has("rate_limit") || has("rate limit") || has("too many requests") {
        return Some(PiRunErrorKind::Rate);
    }
    if has("billing") {
        return Some(PiRunErrorKind::Credit);
    }
    if status == Some(401) || status == Some(403) {
        return Some(PiRunErrorKind::Auth);
    }
    if has("invalid api key") || has("incorrect api key") || has("unauthorized") {
        return Some(PiRunErrorKind::Auth);
    }
    if status == Some(404) || has("model not found") || has("does not exist") && has("model") {
        return Some(PiRunErrorKind::Model);
    }
    if has("model unavailable") || has("model_not_found") || has("unknown model") {
        return Some(PiRunErrorKind::Model);
    }
    if has("content_filter") || has("content filter") {
        return Some(PiRunErrorKind::Output);
    }
    None
}

/// TS `sanitizeSensitiveText` core (pi-runtime-errors.ts:90-103): known
/// secret values first, then `sk-…` tokens and `Bearer …` credentials.
/// JWT redaction and the `api_key=` family are left to the caller-side
/// secret list (they arrive with the full TS port).
pub fn sanitize_provider_text(message: &str, secrets: &[String]) -> String {
    let mut out = message.to_string();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "[redacted]");
        }
    }
    // Bearer credentials (case-insensitive scheme, TS regex equivalent).
    let lower = out.to_ascii_lowercase();
    let mut rebuilt = String::with_capacity(out.len());
    let mut cursor = 0;
    while let Some(at) = lower[cursor..].find("bearer ") {
        let start = cursor + at;
        let token_start = start + "bearer ".len();
        let token_end = out[token_start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | '&'))
            .map(|i| token_start + i)
            .unwrap_or(out.len());
        rebuilt.push_str(&out[cursor..token_start]);
        rebuilt.push_str("[redacted]");
        cursor = token_end;
    }
    rebuilt.push_str(&out[cursor..]);
    // sk- / sk-or-v1- tokens: token chars are [A-Za-z0-9_-].
    let mut result = String::with_capacity(rebuilt.len());
    let bytes = rebuilt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if rebuilt[i..].starts_with("sk-") {
            let mut end = i + 3;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > i + 3 {
                result.push_str("[redacted]");
                i = end;
                continue;
            }
        }
        // Advance one UTF-8 char.
        let ch_len = rebuilt[i..].chars().next().map(char::len_utf8).unwrap_or(1);
        result.push_str(&rebuilt[i..i + ch_len]);
        i += ch_len;
    }
    result
}

/// Truncate an error excerpt (paperclip pi.rs `truncate_error` pattern):
/// cap at 500 chars on a char boundary.
fn truncate_error(message: &str) -> String {
    if message.chars().count() <= 500 {
        message.to_string()
    } else {
        let cut: String = message.chars().take(500).collect();
        format!("{cut}…")
    }
}

fn token_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|v| *v >= 0).map(|v| v as u64))
}

fn usage_field(usage: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| usage.get(*k)).and_then(token_u64)
}

/// Map a raw OpenAI-compatible usage object to [`AgentUsage`], following
/// pi-usage.ts: prompt counts are cache-inclusive, so `inputTokens` is the
/// prompt count minus itemized cache reads/writes (floored at 0, paperclip
/// pi.rs `record_usage` fallback-key discipline); reasoning tokens ride in
/// `completion_tokens_details.reasoning_tokens`; a numeric `cost` is the
/// provider-reported USD cost. Absent fields stay `None` (unknown, not zero).
fn map_usage(raw: &Value) -> AgentUsage {
    let cache_read = usage_field(raw, &["cache_read_input_tokens", "cacheReadTokens"])
        .or_else(|| {
            raw.get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(token_u64)
        })
        .or_else(|| {
            raw.get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(token_u64)
        })
        .or_else(|| usage_field(raw, &["prompt_cache_hit_tokens", "cached_tokens"]));
    let cache_write = usage_field(raw, &["cache_creation_input_tokens", "cacheWriteTokens"])
        .or_else(|| {
            raw.get("prompt_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(token_u64)
        })
        .or_else(|| {
            raw.get("input_tokens_details")
                .and_then(|d| d.get("cache_write_tokens"))
                .and_then(token_u64)
        });
    let raw_input = usage_field(raw, &["prompt_tokens", "input_tokens", "input"]);
    let input_tokens = raw_input.map(|v| {
        v.saturating_sub(cache_read.unwrap_or(0))
            .saturating_sub(cache_write.unwrap_or(0))
    });
    let output_tokens = usage_field(raw, &["completion_tokens", "output_tokens", "output"]);
    let reasoning_tokens = raw
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(token_u64)
        .or_else(|| usage_field(raw, &["reasoning_tokens", "reasoningTokens"]));
    let total_tokens = usage_field(raw, &["total_tokens", "totalTokens"]).or_else(|| {
        match (input_tokens, output_tokens, cache_read, cache_write) {
            (Some(i), Some(o), Some(r), Some(w)) => Some(i + o + r + w),
            _ => None,
        }
    });
    let cost_usd = raw
        .get("cost")
        .and_then(Value::as_f64)
        .filter(|c| c.is_finite() && *c >= 0.0);
    AgentUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens,
        total_tokens,
        cost_usd,
        cost_source: cost_usd.map(|_| "provider-reported".to_string()),
        usage_source: Some("provider-reported".to_string()),
        ..AgentUsage::default()
    }
}

/// One accumulated tool call from streamed deltas.
#[derive(Default)]
struct PendingToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

/// Live Pi runtime (`AGENT_RUNTIME=pi` in TS deployments). Holds the HTTP
/// client, the process env snapshot used for key resolution, and the
/// per-run abort registry (same shape as `ScriptedAgentRuntime`).
#[derive(Clone)]
pub struct PiAgentRuntime {
    client: reqwest::Client,
    env: Arc<HashMap<String, String>>,
    running: Arc<Mutex<HashMap<String, AbortSignal>>>,
}

impl PiAgentRuntime {
    /// Runtime reading provider keys from the process environment.
    pub fn new() -> Self {
        Self::with_env(std::env::vars().collect())
    }

    /// Runtime with an explicit env map (tests, hermes-llm `fake.rs` twin discipline).
    pub fn with_env(env: HashMap<String, String>) -> Self {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap_or_default();
        Self {
            client,
            env: Arc::new(env),
            running: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Number of runs currently registered.
    pub fn running_count(&self) -> usize {
        self.running.lock().expect("running lock poisoned").len()
    }
}

impl Default for PiAgentRuntime {
    fn default() -> Self {
        Self::new()
    }
}

fn wire_tools(request: &AgentRunRequest) -> Value {
    Value::Array(request.tools.iter().map(|tool| {
        json!({
            "type": "function",
            "function": {
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.input_schema,
            }
        })
    }).collect())
}

/// Request body for the OpenAI-compatible streaming completions call.
fn build_body(config: &PiRuntimeConfig, messages: &[Value], tools: &Value, max_tokens: Option<u32>) -> Value {
    let mut body = json!({
        "model": config.model_id,
        "messages": Value::Array(messages.to_vec()),
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if let Some(max_tokens) = max_tokens {
        let field = if config.provider == "openai" { "max_completion_tokens" } else { "max_tokens" };
        body[field] = json!(max_tokens);
    }
    if tools.as_array().is_some_and(|tools| !tools.is_empty()) {
        body["tools"] = tools.clone();
    }
    body
}

fn reply_anchor(text: &str) -> &str {
    let text = text.trim_end();
    let start = text.char_indices().rev().nth(CONTINUATION_ANCHOR_CHARS - 1)
        .map_or(0, |(offset, _)| offset);
    &text[start..]
}

fn continuation_delta(anchor: &mut Option<&str>, held: &mut String, echoed: &mut bool, text: String) -> String {
    let Some(expected) = *anchor else {
        return text;
    };
    held.push_str(&text);
    let prefix = held.trim_start();
    if let Some(tail) = prefix.strip_prefix(expected) {
        *anchor = None;
        *echoed = true;
        tail.to_owned()
    } else if expected.starts_with(prefix) {
        String::new()
    } else {
        *anchor = None;
        std::mem::take(held)
    }
}

type Sender = mpsc::UnboundedSender<Result<AgentRuntimeEvent, AgentRuntimeError>>;

fn cleanup(
    running: &Arc<Mutex<HashMap<String, AbortSignal>>>,
    run_id: &str,
    controller: &AbortSignal,
) {
    controller.abort();
    running
        .lock()
        .expect("running lock poisoned")
        .remove(run_id);
}

/// Stream a turn, executing complete tool calls and resuming replies cut at the output limit.
#[allow(clippy::too_many_arguments)]
/// Claim durable steering into the wire transcript
/// (TOOL-10 T10-19/T10-25): user messages arrive through
/// the mid-task prompt (through `message_user` when the
/// run offers it), others labelled by origin; a `steered`
/// event follows in stream order. Images ride the
/// initial-prompt path in `pi_history`; mid-turn items
/// append their text here.
async fn claim_collect(
    claim: &crate::agent_runtime::SteeringClaim,
    seen: &mut Vec<String>,
) -> Vec<AgentSteeringMessage> {
    let items = claim(seen.clone()).await;
    for item in &items {
        seen.push(item.id.clone());
    }
    items
}

fn append_steering(
    items: &[AgentSteeringMessage],
    represented: &mut Vec<String>,
    messages: &mut Vec<Value>,
    sender: &Sender,
    prompt_speaker: Option<&str>,
    can_message_user: bool,
) {
    if items.is_empty() {
        return;
    }
    let from_run_user = items
        .iter()
        .any(|item| item.origin == Some(crate::agent_runtime::SteeringOrigin::User));
    for item in items {
        if !represented.contains(&item.message_id) {
            represented.push(item.message_id.clone());
        }
        let text = crate::pi_loop::steer::steering_text(
            &item.text,
            item.origin,
            prompt_speaker,
        );
        let rendered = if item.origin == Some(crate::agent_runtime::SteeringOrigin::User) {
            crate::pi_loop::steer::mid_task_message_prompt(&text, can_message_user)
        } else {
            crate::pi_loop::steer::mid_task_message_from_prompt(&text, item.origin)
        };
        messages.push(json!({"role": "user", "content": rendered}));
    }
    let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Steered { from_run_user }));
}

async fn claim_steering_into(
    claim: &crate::agent_runtime::SteeringClaim,
    seen: &mut Vec<String>,
    represented: &mut Vec<String>,
    messages: &mut Vec<Value>,
    sender: &Sender,
    prompt_speaker: Option<&str>,
    can_message_user: bool,
) {
    let items = claim_collect(claim, seen).await;
    append_steering(
        &items,
        represented,
        messages,
        sender,
        prompt_speaker,
        can_message_user,
    );
}

async fn run_pi(
    client: reqwest::Client,
    env: Arc<HashMap<String, String>>,
    running: Arc<Mutex<HashMap<String, AbortSignal>>>,
    request: AgentRunRequest,
    context: Option<PartialAdapterContext>,
    sender: Sender,
) {
    let controller = AbortSignal::new();
    running
        .lock()
        .expect("running lock poisoned")
        .insert(request.run_id.clone(), controller.clone());
    let signal = context
        .and_then(|partial| partial.signal)
        .unwrap_or_else(|| controller.clone());
    let aborted = || controller.is_aborted() || signal.is_aborted();

    let secrets: Vec<String> = request
        .secrets
        .iter()
        .cloned()
        .chain(request.model.api_key.iter().cloned())
        .collect();
    let provider = if request.model.provider == "scripted" { "openrouter" } else { &request.model.provider };
    let fail = |message: String, error_kind: &str, http_status: Option<u16>, connection_stage: Option<&str>| {
        tracing::warn!(
            run_id = request.run_id.as_str(), provider, model = request.model.id.as_str(),
            http_status, error_kind, connection_stage, "model request failed"
        );
        let _ = sender.unbounded_send(Err(AgentRuntimeError::Failed(message)));
        cleanup(&running, &request.run_id, &controller);
    };
    let fail_transport = |error: reqwest::Error, status: Option<u16>| {
        let stage = transport_stage(&error, status.is_some());
        let kind = if stage.is_some() { "connection" } else { "request" };
        fail(MODEL_CONNECTION_ERROR.into(), kind, status, stage);
    };
    let fail_provider = |failure: PiFailure, status| {
        let kind = failure.classified_kind();
        let class = kind.as_ref().map_or_else(
            || if failure.status.is_some() { "http" } else { "provider" },
            PiRunErrorKind::as_str,
        );
        fail(failure.message_for(kind), class, Some(status), None);
    };

    if aborted() {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }

    let config = match PiRuntimeConfig::resolve(&request.model, &env) {
        Ok(config) => config,
        Err(error) => {
            let message = match error {
                PiConfigError::MissingKey { .. } => MODEL_KEY_MISSING_ERROR,
                PiConfigError::InvalidBaseUrl(_)
                    if request.model.provider == LOCAL_PROVIDER_ID
                        && request.model.base_url.as_deref().is_none_or(|url| url.trim().is_empty()) =>
                {
                    LOCAL_MODEL_BASE_URL_ERROR
                }
                PiConfigError::InvalidBaseUrl(_) => MODEL_BASE_URL_ERROR,
            };
            let kind = if matches!(error, PiConfigError::MissingKey { .. }) { "key" } else { "configuration" };
            fail(message.into(), kind, None, None);
            return;
        }
    };
    let provider_name = config.provider.clone();
    let model_name = config.model_id.clone();
    let mut secrets = secrets;
    secrets.push(config.api_key.clone());

    let wire_tools = wire_tools(&request);
    let (mut messages, limits) =
        match crate::pi_history::initial_messages(&request, wire_tools.clone(), &env) {
            Ok(assembled) => assembled,
            Err(error) => {
                use crate::pi_history::HistoryBudgetError;
                let (message, kind) = match error {
                    HistoryBudgetError::InvalidLocalLimit => (LOCAL_MODEL_LIMIT_ERROR.into(), "configuration"),
                    HistoryBudgetError::Selection(error) => (error.to_string(), "context"),
                };
                fail(message, kind, None, None);
                return;
            }
        };
    let mut max_tokens = limits.send;
    let mut output_recoveries = 0;
    let mut continuation = None::<String>;
    let mut all_text = String::new();
    let mut tool_call_count: u64 = 0;
    let mut wrap_up_sent = false;
    let execute_tool = request.execute_tool.clone();
    let claim_steering = request.claim_steering.clone();
    let can_message_user = request.tools.iter().any(|tool| tool.name == "message_user");
    let mut seen_steering_ids: Vec<String> = Vec::new();
    let mut represented_history_ids: Vec<String> = request
        .history
        .iter()
        .filter_map(|row| row.id.clone())
        .collect();
    if let Some(source) = &request.source_message_id {
        represented_history_ids.push(source.clone());
    }
    let yield_signal = request.yield_signal.clone();
    let mut hand_back_failed = false;
    let mut restoring_sequential = false;
    if let Some(blob) = request.turn_checkpoint.clone() {
        // TS claims initial steering before restoring, then
        // holds it until the replay has landed (T10-17).
        let mut held_steering: Vec<AgentSteeringMessage> = Vec::new();
        if let Some(claim) = &claim_steering {
            held_steering = claim_collect(claim, &mut seen_steering_ids).await;
        }
        match crate::pi_loop::checkpoint::restore_turn_checkpoint(
            &blob,
            &provider_name,
            &model_name,
        ) {
            Ok(restored) => {
                restoring_sequential =
                    restored.execution_mode.as_deref() == Some("sequential");
                let tool_names: std::collections::HashSet<String> =
                    request.tools.iter().map(|tool| tool.name.clone()).collect();
                match crate::pi_loop::resume::resume_turn(
                    &restored,
                    &provider_name,
                    &model_name,
                    &request.prompt,
                    request.prompt_speaker.as_deref(),
                    request.resume_tool_result.as_ref(),
                    &request.history,
                    &held_steering,
                    &tool_names,
                    execute_tool.as_ref(),
                    request.on_checkpoint.as_ref(),
                    can_message_user,
                )
                .await
                {
                    Ok(outcome) => {
                        if let Some((tool, exec_id, effect_key, pause_args)) = outcome.pause {
                            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::ApprovalPause {
                                execution_id: exec_id,
                                tool,
                                args: pause_args,
                                effect_key,
                            }));
                            cleanup(&running, &request.run_id, &controller);
                            return;
                        }
                        if !held_steering.is_empty() {
                            let from_run_user = held_steering.iter().any(|item| {
                                item.origin
                                    == Some(crate::agent_runtime::SteeringOrigin::User)
                            });
                            let _ = sender
                                .unbounded_send(Ok(AgentRuntimeEvent::Steered { from_run_user }));
                        }
                        messages = outcome.messages;
                        tool_call_count = outcome.tool_call_count;
                        represented_history_ids = outcome.represented_history_ids;
                    }
                    Err(message) => {
                        fail(message, "checkpoint", None, None);
                        return;
                    }
                }
            }
            Err(error) => {
                fail(error.to_string(), "checkpoint", None, None);
                return;
            }
        }
    } else if let Some(claim) = &claim_steering {
        claim_steering_into(
            claim,
            &mut seen_steering_ids,
            &mut represented_history_ids,
            &mut messages,
            &sender,
            request.prompt_speaker.as_deref(),
            can_message_user,
        )
        .await;
    }

    loop {
    if aborted() {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }
    let mut builder = client
        .post(config.completions_url())
        .bearer_auth(&config.api_key)
        .header("accept", "text/event-stream")
        .json(&build_body(&config, &messages, &wire_tools, max_tokens));
    for (name, value) in &config.headers {
        builder = builder.header(name, value);
    }
    let response = match builder.send().await {
        Ok(response) => response,
        Err(error) => {
            if aborted() {
                let _ =
                    sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
                cleanup(&running, &request.run_id, &controller);
                return;
            }
            fail_transport(error, None);
            return;
        }
    };
    let status = response.status();
    if !status.is_success() {
        let code = status.as_u16();
        // The status alone still classifies a reply whose body cannot be read.
        let body = response.text().await.unwrap_or_default();
        fail_provider(PiFailure { message: body, status: Some(code), kind: None }, code);
        return;
    }

    let mut acc = SseAccumulator::new();
    let mut stream = response.bytes_stream();
    let mut response_text = String::new();
    let mut expected_echo = continuation.as_deref();
    let mut held_echo = String::new();
    let mut echoed = false;
    let mut thinking_active = false;
    let mut tools: HashMap<u64, PendingToolCall> = HashMap::new();
    let mut tool_order: Vec<u64> = Vec::new();
    let mut usage: Option<Value> = None;
    let mut finish_reason: Option<String> = None;
    let mut stream_error: Option<String> = None;

    'outer: while let Some(chunk) = stream.next().await {
        if aborted() {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        let bytes = match chunk {
            Ok(bytes) => bytes,
            Err(error) => {
                fail_transport(error, Some(status.as_u16()));
                return;
            }
        };
        for piece in acc.push_bytes(&bytes) {
            match piece {
                SseChunk::Reasoning => {
                    if !thinking_active {
                        thinking_active = true;
                        let _ =
                            sender.unbounded_send(Ok(AgentRuntimeEvent::Thinking { active: true }));
                    }
                }
                SseChunk::Content(fragment) => {
                    if thinking_active {
                        thinking_active = false;
                        let _ = sender
                            .unbounded_send(Ok(AgentRuntimeEvent::Thinking { active: false }));
                    }
                    let text = continuation_delta(&mut expected_echo, &mut held_echo, &mut echoed, fragment);
                    if !text.is_empty() {
                        response_text.push_str(&text);
                        all_text.push_str(&text);
                        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Text { text }));
                    }
                }
                SseChunk::ToolDelta {
                    index,
                    id,
                    name,
                    arguments,
                } => {
                    if thinking_active {
                        thinking_active = false;
                        let _ = sender
                            .unbounded_send(Ok(AgentRuntimeEvent::Thinking { active: false }));
                    }
                    tools.entry(index).or_insert_with(|| {
                        tool_order.push(index);
                        PendingToolCall::default()
                    });
                    let call = tools.get_mut(&index).expect("tool slot inserted above");
                    if id.is_some() {
                        call.id = id;
                    }
                    if let Some(name) = name {
                        if call.name.is_empty() {
                            call.name = name;
                        } else {
                            call.name.push_str(&name);
                        }
                    }
                    call.arguments.push_str(&arguments);
                }
                SseChunk::Usage(raw) => usage = Some(raw),
                SseChunk::Error(message) => {
                    stream_error = Some(message);
                    break 'outer;
                }
                SseChunk::Finish(reason) => finish_reason = Some(reason),
                SseChunk::Done => break 'outer,
            }
        }
        if acc.is_done() {
            break;
        }
    }
    if stream_error.is_none() && aborted() {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }
    if let Some(message) = stream_error {
        if thinking_active {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Thinking { active: false }));
        }
        fail_provider(PiFailure { message, status: None, kind: None }, status.as_u16());
        return;
    }
    if thinking_active {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Thinking { active: false }));
    }
    if let Some(raw) = &usage {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Usage {
            accounted: None,
            provider: provider_name.clone(),
            model: model_name.clone(),
            call_id: None,
            operation_kind: request.usage_operation_kind,
            agent_id: None,
            billing: request.model.billing,
            usage: map_usage(raw),
        }));
    }
    let cut = finish_reason.as_deref() == Some("length");
    let visible = !response_text.trim().is_empty();
    let blank_continuation = continuation.is_some() && !visible && tools.is_empty()
        && !(echoed && finish_reason.as_deref() == Some("stop"));
    if cut || blank_continuation {
        let previous_cap = max_tokens;
        let widened = max_tokens.map(|cap| cap.saturating_mul(2).min(limits.recovery_ceiling));
        let can_retry = visible || !tools.is_empty() || blank_continuation || widened > max_tokens;
        if output_recoveries == MAX_OUTPUT_RECOVERIES || !can_retry {
            let message = if visible || continuation.is_some() {
                MODEL_OUTPUT_CUT_ERROR
            } else {
                MODEL_OUTPUT_LIMIT_ERROR
            };
            fail(message.into(), "output", Some(status.as_u16()), None);
            return;
        }
        output_recoveries += 1;
        if visible {
            messages.push(json!({"role": "assistant", "content": response_text}));
        }
        if !tools.is_empty() {
            messages.push(json!({"role": "user", "content": RETRY_TOOL_CALL}));
        } else if visible {
            let tail = reply_anchor(&all_text);
            let steer = format!(
                "[Automated message from Rakazo, not from the user] Your previous reply hit the output limit. It ended with {tail:?}. Repeat that ending exactly, then carry on without repeating anything else."
            );
            messages.push(json!({"role": "user", "content": steer}));
            continuation = Some(tail.to_owned());
        }
        let input = messages.iter().map(|message| crate::context::estimate_context_tokens(message, None))
            .sum::<i64>() + crate::context::estimate_context_tokens(&wire_tools, None);
        let headroom = limits.window.saturating_sub(input);
        if headroom < i64::from(limits.reserve) {
            fail(MODEL_OUTPUT_CUT_ERROR.into(), "output", Some(status.as_u16()), None);
            return;
        }
        max_tokens = widened.map(|cap| cap.min(u32::try_from(headroom).unwrap_or(u32::MAX)));
        if !visible && tools.is_empty() && !blank_continuation && max_tokens <= previous_cap {
            fail(MODEL_OUTPUT_LIMIT_ERROR.into(), "output", Some(status.as_u16()), None);
            return;
        }
        continue;
    }
    continuation = None;
    max_tokens = limits.send;

    for (seq, index) in tool_order.iter().enumerate() {
        let call = tools.get(index).expect("tool slot recorded above");
        let args = serde_json::from_str::<Value>(&call.arguments)
            .unwrap_or_else(|_| Value::String(call.arguments.clone()));
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Tool {
            name: call.name.clone(),
            args,
            execution_id: format!("{}:{}:{}", request.run_id, call.name, seq),
            via_use_tool: None,
            response: Some(0),
        }));
    }
    if tools.is_empty() {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(if all_text.is_empty() {
            None
        } else {
            Some(all_text.clone())
        })));
        cleanup(&running, &request.run_id, &controller);
        return;
    }
    let Some(execute_tool) = &execute_tool else {
        // No execution hook wired: report the calls and finish with the
        // accumulated text, exactly as the single-response slice did.
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(if all_text.is_empty() {
            None
        } else {
            Some(all_text.clone())
        })));
        cleanup(&running, &request.run_id, &controller);
        return;
    };
    if wrap_up_sent {
        // The model called tools again after the wrap-up steer: end the
        // loop with the TS stopped note appended to the streamed text.
        let done_text = if all_text.trim().is_empty() {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Text {
                text: WRAP_UP_STOPPED_NOTE.to_string(),
            }));
            WRAP_UP_STOPPED_NOTE.to_string()
        } else {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Text {
                text: format!("\n\n{WRAP_UP_STOPPED_NOTE}"),
            }));
            format!("{all_text}\n\n{WRAP_UP_STOPPED_NOTE}")
        };
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some(done_text))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }

    // Execute the batch in provider order. Malformed arguments and
    // undeclared tools are recoverable error results fed back to the
    // model (TS pi-runtime catch discipline); hook failures sanitize.
    // The full assistant message (every call) exists
    // before the first execution, as in TS state: the
    // per-call checkpoint capture reads it whole.
    let mut assistant_calls: Vec<Value> = Vec::new();
    let mut batch_call_ids: Vec<String> = Vec::new();
    for (seq, index) in tool_order.iter().enumerate() {
        let call = tools.get(index).expect("tool slot recorded above");
        let execution_id = format!("{}:{}:{}", request.run_id, call.name, seq);
        let call_id = call
            .id
            .clone()
            .filter(|id| !id.is_empty())
            .unwrap_or_else(|| execution_id.clone());
        batch_call_ids.push(call_id.clone());
        assistant_calls.push(json!({
            "id": call_id,
            "type": "function",
            "function": { "name": call.name, "arguments": call.arguments },
        }));
    }
    let mut tool_messages: Vec<Value> = Vec::new();
    let mut pause_info: Option<(String, String, String, Value)> = None;
    let mut ask_info: Option<crate::tools_executor::AskInfo> = None;
    let mut takeover_info: Option<crate::tools_executor::TakeoverInfo> = None;
    let mut batch_executed = 0usize;
    let mut finished_pi: std::collections::HashMap<String, Value> = std::collections::HashMap::new();
    let mut tool_errors: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    for (seq, index) in tool_order.iter().enumerate() {
        let call = tools.get(index).expect("tool slot recorded above");
        let execution_id = format!("{}:{}:{}", request.run_id, call.name, seq);
        let call_id = batch_call_ids[seq].clone();
        let started = std::time::Instant::now();
        let declared = request.tools.iter().any(|tool| tool.name == call.name);
        let parsed = serde_json::from_str::<Value>(&call.arguments);
        let (content, result_value, error_value): (String, Option<Value>, Option<Value>) =
            match (declared, parsed) {
                (false, _) => {
                    let message = format!("Tool '{}' is not available in this run.", call.name);
                    (message.clone(), None, Some(json!(message)))
                }
                (true, Err(error)) => {
                    let message = truncate_error(&sanitize_provider_text(
                        &format!("Invalid arguments for tool '{}': {error}", call.name),
                        &secrets,
                    ));
                    (message.clone(), None, Some(json!(message)))
                }
                (true, Ok(args)) => {
                    let pause_args = args.clone();
                    // Cheap per-call capture (T10-9): the
                    // callback serializes only when this
                    // call's pause actually persists.
                    if let Some(on_checkpoint) = &request.on_checkpoint {
                        let mut snapshot = messages.clone();
                        snapshot.push(json!({
                            "role": "assistant",
                            "content": if response_text.is_empty() { Value::Null } else { json!(response_text) },
                            "tool_calls": assistant_calls,
                        }));
                        let pi_messages = crate::pi_loop::convert::wire_to_pi_messages(
                            &snapshot,
                            &tool_errors,
                        );
                        let checkpoint = crate::pi_loop::resume::build_turn_checkpoint(
                            &crate::pi_loop::resume::BuildCheckpoint {
                                sent_context: None,
                                state_messages: &pi_messages,
                                restoring_calls: restoring_sequential,
                                tool_execution_modes: &HashMap::new(),
                                pending_tool_call_id: &call_id,
                                tool_call_count,
                                computer_mode: None,
                                backup_model: None,
                                provider: &provider_name,
                                model_id: &model_name,
                                system_prompt: &request.instructions,
                                represented_history_ids: &represented_history_ids,
                                found_connector_tools: None,
                            },
                        );
                        let finished = finished_pi.clone();
                        let pending = call_id.clone();
                        let serializer: Arc<dyn Fn() -> String + Send + Sync> =
                            Arc::new(move || {
                                crate::pi_loop::resume::serialize_captured_turn_checkpoint(
                                    &checkpoint,
                                    &pending,
                                    &finished,
                                )
                            });
                        on_checkpoint(serializer, call_id.clone()).await;
                    }
                    batch_executed += 1;
                    match execute_tool(call.name.clone(), args, execution_id.clone(), None, None)
                        .await
                    {
                        Ok(value) => {
                            // TS terminating pause result: the turn ends
                            // here; dispatch suspends the run for approval.
                            if let Some((tool, exec_id, effect_key)) =
                                crate::tools_executor::approval_pause_from_result(&value)
                            {
                                pause_info = Some((tool, exec_id, effect_key, pause_args));
                            }
                            if let Some(ask) =
                                crate::tools_executor::ask_info_from_result(&value)
                            {
                                ask_info = Some(ask);
                            }
                            if let Some(takeover) =
                                crate::tools_executor::takeover_info_from_result(&value)
                            {
                                takeover_info = Some(takeover);
                            }
                            let text = match &value {
                                Value::String(text) => text.clone(),
                                Value::Null => String::new(),
                                other => other.to_string(),
                            };
                            (text, Some(value), None)
                        }
                        Err(error) => {
                            let message =
                                truncate_error(&sanitize_provider_text(&error, &secrets));
                            (message.clone(), None, Some(json!(message)))
                        }
                    }
                }
            };
        let is_error = error_value.is_some();
        if let Some(on_completed) = &request.on_tool_completed {
            on_completed(AgentToolCompletion {
                name: call.name.clone(),
                execution_id: execution_id.clone(),
                duration_ms: started.elapsed().as_millis() as u64,
                result: result_value,
                error: error_value,
                paused: pause_info.is_some() || ask_info.is_some() || takeover_info.is_some(),
            })
            .await;
        }
        tool_errors.insert(call_id.clone(), is_error);
        if crate::pi_loop::resume::should_record_finished_tool_call(
            pause_info.is_some() || ask_info.is_some() || takeover_info.is_some(),
            is_error,
            Some(started.elapsed().as_millis() as f64),
            aborted(),
        ) {
            finished_pi.insert(
                call_id.clone(),
                json!({
                    "role": "toolResult",
                    "toolCallId": call_id,
                    "toolName": call.name,
                    "content": [{"type": "text", "text": content}],
                    "isError": is_error,
                }),
            );
        }
        if let Some((tool, exec_id, effect_key, pause_args)) = pause_info.take() {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::ApprovalPause {
                execution_id: exec_id,
                tool,
                args: pause_args,
                effect_key,
            }));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        if let Some(ask) = ask_info.take() {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Ask {
                execution_id: Some(ask.execution_id),
                text: ask.question,
                detail: ask.detail,
                actions: Some(
                    ask.actions
                        .into_iter()
                        .map(|(id, label)| crate::agent_runtime::ScriptedAskAction { id, label })
                        .collect(),
                ),
            }));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        if let Some(takeover) = takeover_info.take() {
            let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Takeover {
                reason: takeover.reason,
                execution_id: Some(takeover.execution_id),
            }));
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        tool_messages.push(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": content,
        }));
        tool_call_count += 1;
    }
    messages.push(json!({
        "role": "assistant",
        "content": if response_text.is_empty() { Value::Null } else { json!(response_text) },
        "tool_calls": assistant_calls,
    }));
    messages.extend(tool_messages);

    if let Some(limit) = request.wrap_up_after_tool_calls
        && tool_call_count >= limit
        && !wrap_up_sent
    {
        wrap_up_sent = true;
        messages.push(json!({ "role": "user", "content": WRAP_UP_PROMPT }));
    }
    if tool_call_count >= MAX_TOOL_CALLS_HARD {
        let note = format!(
            "I stopped after reaching the limit of {MAX_TOOL_CALLS_HARD} tool calls in this turn. Send another message to continue."
        );
        let done_text = if all_text.trim().is_empty() {
            note.clone()
        } else {
            format!("{all_text}\n\n{note}")
        };
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some(done_text))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }
    if aborted() {
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::done(Some("stopped".to_string()))));
        cleanup(&running, &request.run_id, &controller);
        return;
    }
    // Hand-back between steps (T10-28): a stopping
    // process offers the saved turn once; refused or
    // failed, the turn goes on and never retries.
    if !hand_back_failed
        && batch_executed > 0
        && !aborted()
        && yield_signal
            .as_ref()
            .is_some_and(|signal| signal.is_aborted())
    {
        let pi_messages =
            crate::pi_loop::convert::wire_to_pi_messages(&messages, &tool_errors);
        let checkpoint = crate::pi_loop::resume::build_turn_checkpoint(
            &crate::pi_loop::resume::BuildCheckpoint {
                sent_context: None,
                state_messages: &pi_messages,
                restoring_calls: restoring_sequential,
                tool_execution_modes: &HashMap::new(),
                pending_tool_call_id: "",
                tool_call_count,
                computer_mode: None,
                backup_model: None,
                provider: &provider_name,
                model_id: &model_name,
                system_prompt: &request.instructions,
                represented_history_ids: &represented_history_ids,
                found_connector_tools: None,
            },
        );
        let (answer_tx, mut answer_rx) = tokio::sync::oneshot::channel::<bool>();
        let answer_tx = std::sync::Mutex::new(Some(answer_tx));
        let _ = sender.unbounded_send(Ok(AgentRuntimeEvent::Yielded {
            checkpoint: crate::pi_loop::checkpoint::serialize_turn_checkpoint(&checkpoint),
            answer: YieldedAnswer(Arc::new(move |handed_back: bool| {
                if let Ok(mut slot) = answer_tx.lock()
                    && let Some(tx) = slot.take()
                {
                    let _ = tx.send(handed_back);
                }
            })),
        }));
        let handed_back = loop {
            if aborted() {
                break false;
            }
            match tokio::time::timeout(std::time::Duration::from_millis(25), &mut answer_rx)
                .await
            {
                Ok(Ok(ok)) => break ok,
                Ok(Err(_)) => break false,
                Err(_) => continue,
            }
        };
        if handed_back {
            cleanup(&running, &request.run_id, &controller);
            return;
        }
        hand_back_failed = true;
    }
    // Mid-turn steering (T10-19): claimed after a step
    // that ran tools, never when the turn is ending (the
    // pause/cap/abort exits above already returned).
    if let Some(claim) = &claim_steering {
        claim_steering_into(
            claim,
            &mut seen_steering_ids,
            &mut represented_history_ids,
            &mut messages,
            &sender,
            request.prompt_speaker.as_deref(),
            can_message_user,
        )
        .await;
    }
    }
}

impl AgentRuntime for PiAgentRuntime {
    fn describe(&self) -> AdapterDescriptor<AgentRuntimeCapabilities> {
        AdapterDescriptor {
            id: "pi".to_string(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: AgentRuntimeCapabilities {
                streaming: true,
                compaction: false,
                tools: true,
                scripted: false,
            },
        }
    }

    fn abort<'a>(&'a self, run_id: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let signal = self
                .running
                .lock()
                .expect("running lock poisoned")
                .get(run_id)
                .cloned();
            if let Some(signal) = signal {
                signal.abort();
            }
        })
    }

    fn run<'a>(
        &'a self,
        request: AgentRunRequest,
        context: Option<PartialAdapterContext>,
    ) -> crate::agent_runtime::AgentEventStream<'a> {
        let (sender, receiver) = mpsc::unbounded::<Result<AgentRuntimeEvent, AgentRuntimeError>>();
        let client = self.client.clone();
        let env = Arc::clone(&self.env);
        let running = Arc::clone(&self.running);
        tokio::spawn(async move {
            run_pi(client, env, running, request, context, sender).await;
        });
        Box::pin(receiver.map(|item| item))
    }
}

#[cfg(test)]
mod failure_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PartialAdapterContext;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(super) fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    pub(super) fn model(provider: &str, id: &str) -> AgentRunModel {
        AgentRunModel {
            provider: provider.to_string(),
            id: id.to_string(),
            ..AgentRunModel::default()
        }
    }

    pub(super) fn request(run_id: &str, model: AgentRunModel) -> AgentRunRequest {
        AgentRunRequest {
            run_id: run_id.to_string(),
            bot_id: "bot-1".to_string(),
            thread_id: "thread-1".to_string(),
            prompt: "hello".to_string(),
            instructions: "Be brief.".to_string(),
            model,
            ..AgentRunRequest::default()
        }
    }

    /// One-shot HTTP stub: captures the request head+body, replies with
    /// `response` verbatim, then closes. Returns (port, request receiver).
    pub(super) async fn stub_server(response: String) -> (u16, tokio::sync::oneshot::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read until headers + full content-length body have arrived.
            loop {
                let n = socket.read(&mut chunk).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf);
                if let Some(head_end) = text.find("\r\n\r\n") {
                    let len = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if buf.len() >= head_end + 4 + len {
                        break;
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            socket.write_all(response.as_bytes()).await.ok();
            socket.flush().await.ok();
        });
        (port, rx)
    }

    /// Sequential stub: serves each response to successive connections,
    /// capturing every request body in order.
    async fn stub_server_seq(
        responses: Vec<String>,
    ) -> (u16, tokio::sync::oneshot::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let mut captured: Vec<String> = Vec::new();
            for response in &responses {
                let (mut socket, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = socket.read(&mut chunk).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf);
                    if let Some(head_end) = text.find("\r\n\r\n") {
                        let len = text[..head_end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= head_end + 4 + len {
                            break;
                        }
                    }
                }
                captured.push(String::from_utf8_lossy(&buf).into_owned());
                socket.write_all(response.as_bytes()).await.ok();
                socket.flush().await.ok();
            }
            let _ = tx.send(captured);
        });
        (port, rx)
    }

    fn file_read_tool() -> crate::agent_runtime::ConnectorTool {
        crate::agent_runtime::ConnectorTool {
            name: "file_read".to_string(),
            previous_name: None,
            description: "Read a file".to_string(),
            input_schema: json!({ "type": "object" }),
            read_only: Some(true),
            label: None,
        }
    }

    fn tool_call_body(arguments: &str) -> String {
        format!(
            concat!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"call_1\",\"function\":{{\"name\":\"file_read\",\"arguments\":\"{}\"}}}}]}},\"finish_reason\":\"tool_calls\"}}]}}\n\n",
                "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}}}\n\n",
                "data: [DONE]\n\n",
            ),
            arguments.replace('\\', "\\\\").replace('"', "\\\"")
        )
    }

    fn text_body(text: &str) -> String {
        format!(
            concat!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":\"{}\"}},\"finish_reason\":\"stop\"}}]}}\n\n",
                "data: {{\"choices\":[],\"usage\":{{\"prompt_tokens\":11,\"completion_tokens\":5,\"total_tokens\":16}}}}\n\n",
                "data: [DONE]\n\n",
            ),
            text
        )
    }

    pub(super) fn sse_response(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    pub(super) async fn collect(
        runtime: &PiAgentRuntime,
        request: AgentRunRequest,
    ) -> Vec<Result<AgentRuntimeEvent, AgentRuntimeError>> {
        runtime.run(request, None).collect().await
    }

    #[tokio::test]
    async fn streams_text_reasoning_usage_and_done() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking…\",\"content\":\"\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":20,\"completion_tokens\":5,\"total_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":4},\"completion_tokens_details\":{\"reasoning_tokens\":2},\"cost\":0.001}}\n\n",
            "data: [DONE]\n\n",
        );
        let (port, captured) = stub_server(sse_response(body)).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        m.api_key = Some("test-key".to_string());
        let events = collect(&runtime, request("run-1", m)).await;

        let sent = captured.await.unwrap();
        assert!(
            sent.starts_with("POST /v1/chat/completions"),
            "request: {sent}"
        );
        assert!(
            sent.contains("authorization: Bearer test-key"),
            "headers: {sent}"
        );
        assert!(sent.contains("\"stream\":true"), "body: {sent}");

        assert_eq!(events.len(), 6, "events: {events:?}");
        assert_eq!(events[0], Ok(AgentRuntimeEvent::Thinking { active: true }));
        assert_eq!(events[1], Ok(AgentRuntimeEvent::Thinking { active: false }));
        assert_eq!(events[2], Ok(AgentRuntimeEvent::text("Hel")));
        assert_eq!(events[3], Ok(AgentRuntimeEvent::text("lo")));
        match &events[4] {
            Ok(AgentRuntimeEvent::Usage {
                provider,
                model,
                usage,
                ..
            }) => {
                assert_eq!(provider, OPENAI_COMPATIBLE_PROVIDER_ID);
                assert_eq!(model, "test-model");
                assert_eq!(usage.input_tokens, Some(16)); // 20 − 4 cached (pi-usage.ts)
                assert_eq!(usage.output_tokens, Some(5));
                assert_eq!(usage.cache_read_tokens, Some(4));
                assert_eq!(usage.reasoning_tokens, Some(2));
                assert_eq!(usage.total_tokens, Some(25));
                assert_eq!(usage.cost_usd, Some(0.001));
            }
            other => panic!("expected usage event, got {other:?}"),
        }
        assert_eq!(
            events[5],
            Ok(AgentRuntimeEvent::done(Some("Hello".to_string())))
        );
        assert_eq!(runtime.running_count(), 0);
    }

    #[tokio::test]
    async fn accumulates_tool_calls_across_deltas() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"file_read\",\"arguments\":\"\"}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"{\\\"path\\\":\\\"/x.txt\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":4,\"total_tokens\":13}}\n\n",
            "data: [DONE]\n\n",
        );
        let (port, _captured) = stub_server(sse_response(body)).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-2", m);
        req.tools = vec![crate::agent_runtime::ConnectorTool {
            name: "file_read".to_string(),
            previous_name: None,
            description: "Read a file".to_string(),
            input_schema: json!({ "type": "object" }),
            read_only: Some(true),
            label: None,
        }];
        let events = collect(&runtime, req).await;
        let tool = events
            .iter()
            .find_map(|e| match e {
                Ok(AgentRuntimeEvent::Tool {
                    name,
                    args,
                    execution_id,
                    ..
                }) => Some((name.clone(), args.clone(), execution_id.clone())),
                _ => None,
            })
            .expect("tool event");
        assert_eq!(tool.0, "file_read");
        assert_eq!(tool.1, json!({ "path": "/x.txt" }));
        assert_eq!(tool.2, "run-2:file_read:0");
        assert!(matches!(
            events.last(),
            Some(Ok(AgentRuntimeEvent::Done { .. }))
        ));
    }

    #[tokio::test]
    async fn tool_loop_executes_call_and_answers_with_result() {
        let responses = vec![
            sse_response(&tool_call_body("{\"path\":\"/x.txt\"}")),
            sse_response(&text_body("the file says hi")),
        ];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-loop", m);
        req.tools = vec![file_read_tool()];
        let calls: Arc<std::sync::Mutex<Vec<(String, Value, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        req.execute_tool = Some(Arc::new(move |name, args, execution_id, _meta, _observer| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                recorded
                    .lock()
                    .unwrap()
                    .push((name, args, execution_id));
                Ok(json!("file contents here"))
            })
        }));
        let completions: Arc<std::sync::Mutex<Vec<AgentToolCompletion>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let completed = Arc::clone(&completions);
        req.on_tool_completed = Some(Arc::new(move |completion| {
            let completed = Arc::clone(&completed);
            Box::pin(async move {
                completed.lock().unwrap().push(completion);
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert_eq!(bodies.len(), 2, "two provider responses");
        // Second request carries the correlated tool result + call id.
        assert!(bodies[1].contains("\"tool_call_id\":\"call_1\""), "{}", bodies[1]);
        assert!(bodies[1].contains("file contents here"), "{}", bodies[1]);
        assert!(bodies[1].contains("\"id\":\"call_1\""), "assistant call preserved: {}", bodies[1]);
        // Exactly one actual invocation, with the parsed arguments.
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "file_read");
        assert_eq!(calls[0].1, json!({ "path": "/x.txt" }));
        assert_eq!(calls[0].2, "run-loop:file_read:0");
        let completions = completions.lock().unwrap();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].result, Some(json!("file contents here")));
        assert!(completions[0].error.is_none());
        let last = events.last().unwrap();
        match last {
            Ok(AgentRuntimeEvent::Done { text }) => {
                assert_eq!(text.as_deref(), Some("the file says hi"));
            }
            other => panic!("expected done, got {other:?}"),
        }
    }

    fn saved_turn_blob(pending_id: &str, pending_name: &str, extra_calls: Vec<Value>) -> String {
        let mut parts = extra_calls;
        parts.push(json!({"type": "toolCall", "id": pending_id, "name": pending_name, "arguments": {}}));
        let checkpoint = crate::pi_loop::resume::build_turn_checkpoint(
            &crate::pi_loop::resume::BuildCheckpoint {
                sent_context: None,
                state_messages: &[json!({"role": "assistant", "content": parts, "stopReason": "toolUse"})],
                restoring_calls: false,
                tool_execution_modes: &std::collections::HashMap::new(),
                pending_tool_call_id: pending_id,
                tool_call_count: 0,
                computer_mode: None,
                backup_model: None,
                provider: "openai-compatible",
                model_id: "test-model",
                system_prompt: "Be brief.",
                represented_history_ids: &[],
                found_connector_tools: None,
            },
        );
        crate::pi_loop::checkpoint::serialize_turn_checkpoint(&checkpoint)
    }

    #[tokio::test]
    async fn resume_answers_pending_question_without_rerunning_it() {
        use crate::agent_runtime::{ConnectorTool, ResumeTextContent, ResumeToolResult};
        let (port, captured) = stub_server_seq(vec![sse_response(&text_body("the answer lands"))]).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-resume-q", m);
        req.tools = vec![ConnectorTool {
            name: "ask_user".to_owned(),
            previous_name: None,
            description: "ask".to_owned(),
            input_schema: json!({}),
            read_only: Some(true),
            label: None,
        }];
        req.turn_checkpoint = Some(saved_turn_blob("c1", "ask_user", vec![]));
        req.resume_tool_result = Some(ResumeToolResult {
            content: vec![ResumeTextContent {
                content_type: "text".to_owned(),
                text: "Blue".to_owned(),
            }],
            history_message_ids: None,
        });
        let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        req.execute_tool = Some(Arc::new(move |name, _args, _id, _m, _o| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                recorded.lock().unwrap().push(name);
                Ok(json!("should not run"))
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert!(bodies[0].contains("Blue"), "answer rides the first resumed request: {}", bodies[0]);
        assert!(calls.lock().unwrap().is_empty(), "ask_user not re-run");
        match events.last().unwrap() {
            Ok(AgentRuntimeEvent::Done { text }) => {
                assert_eq!(text.as_deref(), Some("the answer lands"));
            }
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resume_replays_pending_call_through_execute_hook() {
        let (port, captured) = stub_server_seq(vec![sse_response(&text_body("after replay"))]).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-resume-exec", m);
        req.tools = vec![file_read_tool()];
        req.turn_checkpoint = Some(saved_turn_blob("c1", "file_read", vec![]));
        let calls: Arc<std::sync::Mutex<Vec<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        req.execute_tool = Some(Arc::new(move |name, _args, execution_id, _m, _o| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                recorded.lock().unwrap().push((name, execution_id));
                Ok(json!("replayed contents"))
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            [("file_read".to_owned(), "c1".to_owned())],
            "pending call replays once under its saved id"
        );
        assert!(bodies[0].contains("replayed contents"), "{}", bodies[0]);
        match events.last().unwrap() {
            Ok(AgentRuntimeEvent::Done { text }) => {
                assert_eq!(text.as_deref(), Some("after replay"));
            }
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn yield_hands_back_checkpoint_and_ends_silently() {
        use crate::types::AbortSignal as TurnSignal;
        use futures_util::StreamExt as _;
        let responses = vec![
            sse_response(&tool_call_body("{\"path\":\"/x.txt\"}")),
            sse_response(&text_body("never reached")),
        ];
        let (port, _captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-yield", m);
        req.tools = vec![file_read_tool()];
        req.execute_tool = Some(Arc::new(move |_name, _args, _id, _m, _o| {
            Box::pin(async move { Ok(json!("file contents here")) })
        }));
        let yield_signal = TurnSignal::new();
        yield_signal.abort();
        req.yield_signal = Some(yield_signal);

        let mut stream = runtime.run(req, None);
        let mut yielded_checkpoint: Option<String> = None;
        let mut saw_done = false;
        while let Some(event) = stream.next().await {
            match event.expect("event ok") {
                AgentRuntimeEvent::Yielded { checkpoint, answer } => {
                    yielded_checkpoint = Some(checkpoint);
                    answer.0(true);
                }
                AgentRuntimeEvent::Done { .. } => saw_done = true,
                _ => {}
            }
            if yielded_checkpoint.is_some() {
                // One more poll should end the stream silently.
                match tokio::time::timeout(std::time::Duration::from_secs(5), stream.next()).await {
                    Ok(None) => break,
                    Ok(Some(Ok(AgentRuntimeEvent::Done { .. }))) => saw_done = true,
                    Ok(Some(_)) => {}
                    Err(_) => panic!("stream did not end after hand-back"),
                }
                break;
            }
        }
        let blob = yielded_checkpoint.expect("yielded event emitted");
        let saved: Value = serde_json::from_str(&blob).expect("checkpoint parses");
        assert_eq!(saved["pendingToolCallId"], serde_json::json!(""));
        assert!(!saw_done, "accepted hand-back ends the turn silently");
    }

    #[tokio::test]
    async fn capture_hook_serializes_pending_call_before_execution() {
        use crate::agent_runtime::CheckpointCallback;
        use std::sync::{Arc, Mutex as StdMutex};

        let responses = vec![sse_response(&tool_call_body(
            "{\"path\":\"/x.txt\"}",
        ))];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-capture", m);
        req.tools = vec![file_read_tool()];
        req.execute_tool = Some(Arc::new(move |name, _args, execution_id, _m, _o| {
            Box::pin(async move {
                Ok(crate::tools_executor::approval_paused_result(
                    &name,
                    &execution_id,
                    "run-capture:file_read:deadbeef",
                ))
            })
        }));
        let captured_pending: Arc<StdMutex<Option<(String, String)>>> =
            Arc::new(StdMutex::new(None));
        let sink = Arc::clone(&captured_pending);
        let on_checkpoint: CheckpointCallback = Arc::new(move |serialize, pending_id| {
            let sink = Arc::clone(&sink);
            Box::pin(async move {
                *sink.lock().unwrap() = Some((pending_id, serialize()));
            })
        });
        req.on_checkpoint = Some(on_checkpoint);

        let _events = collect(&runtime, req).await;
        let _bodies = captured.await.unwrap();
        let (pending, blob) = captured_pending
            .lock()
            .unwrap()
            .clone()
            .expect("capture invoked before execution");
        assert_eq!(pending, "call_1");
        let saved: serde_json::Value = serde_json::from_str(&blob).expect("checkpoint parses");
        assert_eq!(saved["version"], serde_json::json!(1));
        assert_eq!(saved["pendingToolCallId"], serde_json::json!("call_1"));
        assert_eq!(saved["executionMode"], serde_json::json!("parallel"));
        assert_eq!(saved["systemPrompt"], serde_json::json!("Be brief."));
        let messages = saved["messages"].as_array().expect("messages");
        let assistant = messages
            .iter()
            .find(|m| m["role"] == "assistant")
            .expect("assistant message captured");
        let call = assistant["content"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["type"] == "toolCall")
            .expect("pending call inside the assistant message");
        assert_eq!(call["id"], serde_json::json!("call_1"));
        assert_eq!(call["name"], serde_json::json!("file_read"));
        assert_eq!(call["arguments"], serde_json::json!({"path": "/x.txt"}));
    }

    #[tokio::test]
    async fn tool_loop_approval_pause_ends_turn_without_done() {
        let responses = vec![sse_response(&tool_call_body(
            "{\"path\":\"/x.txt\"}",
        ))];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-pause", m);
        req.tools = vec![file_read_tool()];
        req.execute_tool = Some(Arc::new(move |name, _args, execution_id, _m, _o| {
            Box::pin(async move {
                Ok(crate::tools_executor::approval_paused_result(
                    &name,
                    &execution_id,
                    "run-pause:file_read:deadbeef",
                ))
            })
        }));
        let completions: Arc<std::sync::Mutex<Vec<AgentToolCompletion>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let completed = Arc::clone(&completions);
        req.on_tool_completed = Some(Arc::new(move |completion| {
            let completed = Arc::clone(&completed);
            Box::pin(async move {
                completed.lock().unwrap().push(completion);
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert_eq!(bodies.len(), 1, "no second provider request after pause");
        let last = events.last().unwrap();
        match last {
            Ok(AgentRuntimeEvent::ApprovalPause {
                execution_id,
                tool,
                effect_key,
                ..
            }) => {
                assert_eq!(tool, "file_read");
                assert_eq!(execution_id, "run-pause:file_read:0");
                assert_eq!(effect_key, "run-pause:file_read:deadbeef");
            }
            other => panic!("expected approval pause, got {other:?}"),
        }
        assert!(
            !events.iter().any(|e| matches!(e, Ok(AgentRuntimeEvent::Done { .. }))),
            "pause never emits done"
        );
        let completions = completions.lock().unwrap();
        assert_eq!(completions.len(), 1);
        assert!(completions[0].paused, "completion marked paused");
    }

    #[tokio::test]
    async fn tool_loop_malformed_arguments_feed_recoverable_error() {
        let responses = vec![
            sse_response(&tool_call_body("{oops")),
            sse_response(&text_body("sorry, bad call")),
        ];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-badargs", m);
        req.tools = vec![file_read_tool()];
        let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        req.execute_tool = Some(Arc::new(move |name, _args, _id, _meta, _observer| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                recorded.lock().unwrap().push(name);
                Ok(json!("should not run"))
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert!(
            calls.lock().unwrap().is_empty(),
            "malformed arguments never execute"
        );
        assert!(
            bodies[1].contains("Invalid arguments for tool 'file_read'"),
            "recoverable error fed back: {}",
            bodies[1]
        );
        assert!(matches!(
            events.last(),
            Some(Ok(AgentRuntimeEvent::Done { .. }))
        ));
    }

    #[tokio::test]
    async fn tool_loop_wrap_up_steers_once_then_stops() {
        let responses = vec![
            sse_response(&tool_call_body("{\"path\":\"/a\"}")),
            sse_response(&tool_call_body("{\"path\":\"/b\"}")),
        ];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}"));
        let mut req = request("run-wrap", m);
        req.tools = vec![file_read_tool()];
        req.wrap_up_after_tool_calls = Some(1);
        let calls: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&calls);
        req.execute_tool = Some(Arc::new(move |name, _args, _id, _meta, _observer| {
            let recorded = Arc::clone(&recorded);
            Box::pin(async move {
                recorded.lock().unwrap().push(name);
                Ok(json!("contents"))
            })
        }));
        let events = collect(&runtime, req).await;
        let bodies = captured.await.unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1, "second batch never executes");
        assert!(
            bodies[1].contains("You have used all the tool calls this task allows"),
            "wrap-up steer sent once: {}",
            bodies[1]
        );
        match events.last() {
            Some(Ok(AgentRuntimeEvent::Done { text })) => {
                assert!(
                    text.as_deref()
                        .is_some_and(|t| t.contains(WRAP_UP_STOPPED_NOTE)),
                    "stopped note terminates: {text:?}"
                );
            }
            other => panic!("expected done, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_failure_returns_only_the_classified_message() {
        let body = "{\"error\":{\"message\":\"Incorrect API key provided: sk-secret123\"}}";
        let response = format!(
            "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let (port, _captured) = stub_server(response).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        let events = collect(&runtime, request("run-3", m)).await;
        assert_eq!(events, vec![Err(AgentRuntimeError::Failed(
            PiRunErrorKind::Auth.user_message().into(),
        ))]);
        assert_eq!(
            classify_failure(Some(401), "Incorrect API key provided"),
            Some(PiRunErrorKind::Auth)
        );
        assert_eq!(PiRunErrorKind::Auth.as_str(), "auth");
    }

    struct CompletionCase {
        provider: &'static str,
        reasoning: Option<bool>,
        limit: Option<u32>,
        window: Option<u64>,
        env: HashMap<String, String>,
        expected: Option<(&'static str, u32)>,
    }

    fn completion_cases() -> Vec<CompletionCase> {
        [
            ("openai", None, Some(123), None, Some(("max_completion_tokens", 123))),
            ("openai", None, None, None, None),
            ("openrouter", None, None, None, Some(("max_tokens", 32_768))),
            ("openrouter", Some(false), None, None, Some(("max_tokens", 4_096))),
            ("openrouter", Some(true), None, None, Some(("max_tokens", 32_768))),
            ("openrouter", Some(true), None, Some(8_000), Some(("max_tokens", 2_000))),
            ("openrouter", Some(true), Some(456), None, Some(("max_tokens", 456))),
            ("openai-compatible", None, None, None, None),
            ("openai-compatible", None, Some(789), None, Some(("max_tokens", 789))),
            ("deepseek", None, None, None, None),
            ("local", None, None, None, Some(("max_tokens", 4_096))),
            ("local", Some(true), None, None, Some(("max_tokens", 4_096))),
        ].into_iter().map(|(provider, reasoning, limit, window, expected)| CompletionCase {
            provider, reasoning, limit, window, expected, env: HashMap::new(),
        }).chain([CompletionCase {
            provider: "local", reasoning: None, limit: None, window: None, expected: Some(("max_tokens", 512)),
            env: env(&[("RAKAZO_LOCAL_CONTEXT_WINDOW", "2048"), ("RAKAZO_LOCAL_MAX_TOKENS", "600")]),
        }]).collect()
    }

    fn request_for_case(case: &CompletionCase, url: &str) -> AgentRunRequest {
        let mut m = model(case.provider, "test-model");
        m.base_url = Some(url.into());
        m.api_key = Some("fixture".into());
        m.reasoning = case.reasoning;
        m.max_tokens = case.limit;
        m.context_window = case.window;
        request("token-policy", m)
    }

    fn assert_completion_fields(body: &Value, case: &CompletionCase) {
        let fields: Vec<_> = ["max_tokens", "max_completion_tokens"].into_iter()
            .filter_map(|key| body.get(key).map(|value| (key, value.as_u64().unwrap() as u32)))
            .collect();
        assert_eq!(fields, case.expected.into_iter().collect::<Vec<_>>(), "{}", case.provider);
    }

    #[test]
    fn completion_body_uses_each_providers_token_policy() {
        for case in completion_cases() {
            let request = request_for_case(&case, "https://model.example.invalid/v1");
            let config = PiRuntimeConfig::resolve(&request.model, &case.env).unwrap();
            let tools = json!([]);
            let (messages, limits) = crate::pi_history::initial_messages(&request, tools.clone(), &case.env).unwrap();
            assert_completion_fields(&build_body(&config, &messages, &tools, limits.send), &case);
        }
    }

    #[tokio::test]
    async fn model_server_receives_provider_specific_completion_fields() {
        for case in completion_cases() {
            let reply = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";
            let (port, captured) = stub_server(sse_response(reply)).await;
            let runtime = PiAgentRuntime::with_env(case.env.clone());
            let mut request = request_for_case(&case, &format!("http://127.0.0.1:{port}/v1"));
            if case.provider == "openai" {
                request.prompt = "x".repeat(100_000);
            }
            let events = collect(&runtime, request).await;
            assert_eq!(events.last(), Some(&Ok(AgentRuntimeEvent::done(Some("ok".into())))));
            let captured = captured.await.unwrap();
            let body: Value = serde_json::from_str(captured.split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_completion_fields(&body, &case);
            if case.provider == "openai" {
                assert_eq!(body["messages"][1]["content"].as_str().unwrap().len(), 100_000);
            }
        }
    }

    #[tokio::test]
    async fn runtime_refuses_unusable_model_configuration_before_transport() {
        let runtime = PiAgentRuntime::with_env(env(&[("RAKAZO_LOCAL_MAX_TOKENS", "bad")]));
        for (provider, base_url, expected) in [
            ("local", None, LOCAL_MODEL_LIMIT_ERROR),
            ("openai-compatible", Some("http://model.invalid:bad"), MODEL_BASE_URL_ERROR),
            ("openai", None, MODEL_KEY_MISSING_ERROR),
        ] {
            let mut m = model(provider, "test-model");
            m.base_url = base_url.map(str::to_owned);
            assert_eq!(collect(&runtime, request("config-error", m)).await,
                vec![Err(AgentRuntimeError::Failed(expected.into()))]);
        }
    }

    #[tokio::test]
    async fn invalid_local_url_points_to_the_environment_setting() {
        let runtime = PiAgentRuntime::with_env(env(&[("RAKAZO_LOCAL_MODELS_URL", "bad")]));
        let events = collect(&runtime, request("local-config", model("local", "test-model"))).await;
        assert_eq!(events, vec![Err(AgentRuntimeError::Failed(LOCAL_MODEL_BASE_URL_ERROR.into()))]);
    }

    #[test]
    fn limit_continuation_strips_a_repeated_anchor_across_chunks() {
        let mut anchor = Some("the latest answer");
        let mut held = String::new();
        let mut echoed = false;
        assert_eq!(continuation_delta(&mut anchor, &mut held, &mut echoed, "the latest".into()), "");
        assert!(!echoed);
        assert_eq!(continuation_delta(&mut anchor, &mut held, &mut echoed, " answer continues".into()), " continues");
        assert!(echoed);
        assert_eq!(continuation_delta(&mut anchor, &mut held, &mut echoed, " here".into()), " here");
    }

    #[tokio::test]
    async fn length_finish_with_text_continues_the_answer() {
        let first = "data: {\"choices\":[{\"delta\":{\"content\":\"first \"},\"finish_reason\":\"length\"}]}\n\n";
        let last = "data: {\"choices\":[{\"delta\":{\"content\":\"last\"},\"finish_reason\":\"stop\"}]}\n\n";
        let (port, captured) = stub_server_seq(vec![sse_response(first), sse_response(last)]).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        let events = collect(&runtime, request("cut-reply", m)).await;
        assert_eq!(events.last(), Some(&Ok(AgentRuntimeEvent::done(Some("first last".into())))));
        let captured = captured.await.unwrap();
        let next: Value = serde_json::from_str(captured[1].split_once("\r\n\r\n").unwrap().1).unwrap();
        assert!(next["messages"].as_array().unwrap().iter().any(|message| {
            message["role"] == "assistant" && message["content"] == "first "
        }));
    }

    fn cut_answer_body() -> &'static str {
        "data: {\"choices\":[{\"delta\":{\"content\":\"Answer ends here.\"},\"finish_reason\":\"length\"}]}\n\n"
    }

    #[tokio::test]
    async fn echoed_ending_with_stop_finishes_but_blank_continuation_fails() {
        for (reply, expected) in [
            ("Answer ends here.", Ok(AgentRuntimeEvent::done(Some("Answer ends here.".into())))),
            ("", Err(AgentRuntimeError::Failed(MODEL_OUTPUT_CUT_ERROR.into()))),
        ] {
            let mut responses = vec![sse_response(cut_answer_body())];
            let count = if reply.is_empty() { MAX_OUTPUT_RECOVERIES } else { 1 };
            responses.extend(vec![sse_response(&text_body(reply)); usize::from(count)]);
            let (port, captured) = stub_server_seq(responses).await;
            let runtime = PiAgentRuntime::with_env(env(&[]));
            let mut m = model("openai-compatible", "test-model");
            m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
            let events = collect(&runtime, request("echo-stop", m)).await;
            assert_eq!(events.first(), Some(&Ok(AgentRuntimeEvent::Text { text: "Answer ends here.".into() })));
            assert_eq!(events.iter().filter(|event| matches!(event, Ok(AgentRuntimeEvent::Text { .. }))).count(), 1);
            assert_eq!(events.last(), Some(&expected));
            assert_eq!(captured.await.unwrap().len(), usize::from(count) + 1);
        }
    }

    #[tokio::test]
    async fn tool_response_ends_the_continuation_before_the_next_reply() {
        for (reply, expected) in [
            ("", "Answer ends here."),
            ("Answer ends here. Again.", "Answer ends here.Answer ends here. Again."),
        ] {
            let (port, captured) = stub_server_seq(vec![
                sse_response(cut_answer_body()),
                sse_response(&tool_call_body("{}")),
                sse_response(&text_body(reply)),
            ]).await;
            let runtime = PiAgentRuntime::with_env(env(&[]));
            let mut m = model("openai-compatible", "test-model");
            m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
            let mut request = request("echo-tool", m);
            request.tools = vec![file_read_tool()];
            request.execute_tool = Some(Arc::new(|_, _, _, _, _| Box::pin(async { Ok(json!("ready")) })));
            let events = collect(&runtime, request).await;
            assert_eq!(events.last(), Some(&Ok(AgentRuntimeEvent::done(Some(expected.into())))));
            let captured = captured.await.unwrap();
            let last: Value = serde_json::from_str(captured[2].split_once("\r\n\r\n").unwrap().1).unwrap();
            assert_eq!(last["messages"].as_array().unwrap().last().unwrap()["content"], "ready");
        }
    }

    #[tokio::test]
    async fn repeated_length_finishes_fail_without_publishing_a_completed_answer() {
        let cut = "data: {\"choices\":[{\"delta\":{\"content\":\"continued \"},\"finish_reason\":\"length\"}]}\n\n";
        let responses = vec![sse_response(cut); usize::from(MAX_OUTPUT_RECOVERIES) + 1];
        let (port, captured) = stub_server_seq(responses).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        m.max_tokens = Some(100);
        let events = collect(&runtime, request("repeated-cut", m)).await;
        assert_eq!(events.last(), Some(&Err(AgentRuntimeError::Failed(MODEL_OUTPUT_CUT_ERROR.into()))));
        assert!(!events.iter().any(|event| matches!(event, Ok(AgentRuntimeEvent::Done { .. }))));
        assert_eq!(captured.await.unwrap().len(), usize::from(MAX_OUTPUT_RECOVERIES) + 1);
    }

    #[tokio::test]
    async fn length_finish_without_text_fails_with_output_limit() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
        let (port, _captured) = stub_server(sse_response(body)).await;
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        m.base_url = Some(format!("http://127.0.0.1:{port}/v1"));
        let events = collect(&runtime, request("run-4", m)).await;
        assert_eq!(
            events,
            vec![Err(AgentRuntimeError::Failed(
                MODEL_OUTPUT_LIMIT_ERROR.to_string()
            ))]
        );
    }

    #[tokio::test]
    async fn pre_aborted_run_stops_without_request() {
        let runtime = PiAgentRuntime::with_env(env(&[]));
        let mut m = model("openai-compatible", "test-model");
        // Port 1 refuses fast; a pre-aborted run must never get there.
        m.base_url = Some("http://127.0.0.1:1/v1".to_string());
        let signal = AbortSignal::new();
        signal.abort();
        let events: Vec<_> = runtime
            .run(
                request("run-5", m),
                Some(PartialAdapterContext {
                    signal: Some(signal),
                }),
            )
            .collect()
            .await;
        assert_eq!(
            events,
            vec![Ok(AgentRuntimeEvent::done(Some("stopped".to_string())))]
        );
    }

    #[test]
    fn missing_env_key_is_typed_config_error() {
        let err = PiRuntimeConfig::resolve(&model("openrouter", "x/y"), &env(&[])).unwrap_err();
        assert_eq!(
            err,
            PiConfigError::MissingKey {
                provider: "openrouter".to_string(),
                env: "OPENROUTER_API_KEY".to_string(),
            }
        );
        let err = PiRuntimeConfig::resolve(&model("anthropic", "claude-x"), &env(&[])).unwrap_err();
        assert!(matches!(err, PiConfigError::MissingKey { env, .. } if env == "ANTHROPIC_API_KEY"));
        let err =
            PiRuntimeConfig::resolve(&model("deepseek", "deepseek-chat"), &env(&[])).unwrap_err();
        assert!(matches!(err, PiConfigError::MissingKey { env, .. } if env == "DEEPSEEK_API_KEY"));
    }

    #[test]
    fn env_and_local_resolution_shapes() {
        // Named provider env fallback + default gateway base (TS models:70-88).
        let cfg = PiRuntimeConfig::resolve(
            &model("openrouter", "vendor/model"),
            &env(&[("OPENROUTER_API_KEY", "or-key")]),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "https://openrouter.ai/api/v1");
        assert_eq!(cfg.api_key, "or-key");
        assert_eq!(
            cfg.completions_url(),
            "https://openrouter.ai/api/v1/chat/completions"
        );

        // Local server: env URL, keyless placeholder, explicit key wins later.
        let cfg = PiRuntimeConfig::resolve(
            &model("local", "llama3"),
            &env(&[("RAKAZO_LOCAL_MODELS_URL", "http://127.0.0.1:9999")]),
        )
        .unwrap();
        assert_eq!(cfg.base_url, "http://127.0.0.1:9999/v1");
        assert_eq!(cfg.api_key, "local");

        // Credentials in the local URL are rejected with the TS wording.
        let err = PiRuntimeConfig::resolve(
            &model("local", "llama3"),
            &env(&[(
                "RAKAZO_LOCAL_MODELS_URL",
                "http://user:pass@127.0.0.1:11434/v1",
            )]),
        )
        .unwrap_err();
        assert!(
            matches!(err, PiConfigError::InvalidBaseUrl(ref m) if m.contains("must not contain credentials"))
        );

        // scripted provider canonicalizes to openrouter (TS models:101-103).
        let cfg = PiRuntimeConfig::resolve(
            &model("scripted", "scripted"),
            &env(&[("OPENROUTER_API_KEY", "or-key")]),
        )
        .unwrap();
        assert_eq!(cfg.provider, "openrouter");
    }

    #[test]
    fn sanitize_redacts_bearer_and_known_secrets() {
        let secrets = vec!["hunter2".to_string()];
        let out = sanitize_provider_text(
            "Bearer abc123 failed with hunter2 and sk-or-v1-xyz",
            &secrets,
        );
        assert!(
            !out.contains("abc123") && !out.contains("hunter2") && !out.contains("sk-or-v1-xyz")
        );
        assert_eq!(out.matches("[redacted]").count(), 3);
    }

    #[test]
    fn classify_signals_match_run_error_kinds() {
        assert_eq!(
            classify_failure(Some(429), "rate limit exceeded"),
            Some(PiRunErrorKind::Rate)
        );
        assert_eq!(
            classify_failure(Some(402), "insufficient quota"),
            Some(PiRunErrorKind::Credit)
        );
        assert_eq!(
            classify_failure(Some(400), "context_length_exceeded"),
            Some(PiRunErrorKind::Context)
        );
        assert_eq!(
            classify_failure(None, "model_not_found"),
            Some(PiRunErrorKind::Model)
        );
        assert_eq!(classify_failure(Some(500), "boom"), None);
        // Every kind string is a contracts RUN_ERROR_KINDS member.
        for (kind, wire) in [
            (PiRunErrorKind::Key, "key"),
            (PiRunErrorKind::Credit, "credit"),
            (PiRunErrorKind::Spending, "spending"),
            (PiRunErrorKind::Rate, "rate"),
            (PiRunErrorKind::Auth, "auth"),
            (PiRunErrorKind::Access, "access"),
            (PiRunErrorKind::Model, "model"),
            (PiRunErrorKind::Context, "context"),
            (PiRunErrorKind::Output, "output"),
        ] {
            assert_eq!(kind.as_str(), wire);
        }
    }

    #[test]
    fn describe_reports_pi_capabilities() {
        let d = PiAgentRuntime::with_env(env(&[])).describe();
        assert_eq!(d.id, "pi");
        assert!(d.capabilities.streaming && d.capabilities.tools && !d.capabilities.scripted);
    }
}
