//! TS source: ~/projects/rakazo/packages/adapters/src/memory/memory-providers.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/memory/memory-provider-descriptor.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/memory/*/*-memory.ts (5 descriptors)
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/memory/*/*-client.ts (HTTP shapes)
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/memory/*/*-memory-provider.ts
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/memory.ts (SemanticMemory* types)
//! TS source: ~/projects/rakazo/packages/adapter-kit/src/interfaces.ts (`SemanticMemoryProvider`)
//! TS source: ~/projects/rakazo/packages/contracts/src/models/provider-settings.ts
//!   (`ProviderSettingsField` / `MemoryProviderDescriptor`)
//! Template adapted: ~/projects/paperclip-rs/crates/paperclip-adapters/src/vendor/pi.rs
//!   (typed vendor config parsed before spawn; emulator twin first).
//! Template adapted: ~/projects/hermes-agent-rs/crates/hermes-llm/src/fake.rs
//!   (scripted fake shipped before the live provider path). TS spec wins on conflict.
//!
//! The five semantic memory providers (supermemory, serenity, honcho,
//! hindsight, mnemoverse): Settings descriptors, credential targets,
//! and recall/save/purge HTTP request builders. Live request execution
//! (reqwest send, local-service pinning, `prepare` probes) is not ported
//! yet — [`create_memory_provider`] validates settings offline and then
//! fails closed; the emulator twin ([`FakeSemanticMemoryProvider`])
//! works today and is what tests use. No network is touched here.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::types::{AdapterContext, AdapterDescriptor};

/// TS `MEMORY_SECRET_MIN_LENGTH`: every provider turns a shorter key down.
pub const MEMORY_SECRET_MIN_LENGTH: usize = 8;

/// Saved settings as strings (TS `Record<string, string>`): a toggle is
/// `"true"`/`"false"`, a list is comma-separated names.
pub type MemorySettings = HashMap<String, String>;

fn setting<'a>(settings: &'a MemorySettings, key: &str) -> &'a str {
    settings.get(key).map(String::as_str).unwrap_or("")
}

/// Binds stored cleanup work to the saved connection and endpoint, never
/// to credential plaintext: sha256 hex of the JSON `[version, baseUrl]`
/// pair (TS `memoryConnectionIdentity`).
pub fn memory_connection_identity(
    connection_version: Option<&str>,
    base_url: &str,
) -> Option<String> {
    let version = connection_version?;
    let payload = serde_json::to_string(&[version, base_url]).ok()?;
    let digest = Sha256::digest(payload.as_bytes());
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

/// "Self-hosted (https://memory.example.test)" (TS `selfHostedLabel`).
pub fn self_hosted_label(settings: &MemorySettings) -> String {
    format!("Self-hosted ({})", setting(settings, "baseUrl"))
}

/// Cloud, or the self-hosted server's base URL with trailing slashes
/// trimmed (TS `serviceTarget`).
pub fn service_target(settings: &MemorySettings, default_mode: Option<&str>) -> String {
    let mode = settings.get("mode").map(String::as_str).or(default_mode);
    if mode == Some("cloud") {
        return "cloud".to_string();
    }
    let base = setting(settings, "baseUrl").trim().trim_end_matches('/');
    format!("{} {}", mode.unwrap_or(""), base)
}

/// `endpointTrust === "public"` is public; anything else is private
/// (TS `localServiceTrust`).
pub fn local_service_trust(settings: &MemorySettings) -> &'static str {
    if setting(settings, "endpointTrust") == "public" {
        "public"
    } else {
        "private"
    }
}

/// Whether a self-hosted endpoint needs the operator's private-endpoint
/// approval: fails closed for any mode other than absent/`cloud`
/// (TS `supermemory`/`honcho`/`hindsight` variants share this shape;
/// supermemory additionally requires exactly `mode === "local"`).
pub fn requires_private_endpoint(settings: &MemorySettings, fail_closed: bool) -> bool {
    let mode = settings.get("mode").map(String::as_str);
    if fail_closed {
        if mode.is_none() || mode == Some("cloud") {
            return false;
        }
        return mode != Some("local") || local_service_trust(settings) == "private";
    }
    mode == Some("local") && local_service_trust(settings) == "private"
}

/// TS `DurableMemoryScope`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DurableMemoryScope {
    Isolated,
    Shared,
}

/// TS `SemanticMemoryCapabilities`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticMemoryCapabilities {
    pub recall: bool,
    pub save: bool,
    #[serde(rename = "purgeHistory")]
    pub purge_history: bool,
    #[serde(rename = "sharedScope")]
    pub shared_scope: bool,
    #[serde(
        rename = "recallEachRun",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub recall_each_run: Option<bool>,
    #[serde(
        rename = "recallOnRequestOnly",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub recall_on_request_only: Option<bool>,
    #[serde(
        rename = "purgesByThread",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub purges_by_thread: Option<bool>,
}

/// TS `SemanticMemoryResult`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SemanticMemoryResult {
    pub memory: String,
    pub score: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<bool>,
}

/// TS `SemanticMemoryResponse<T>`: every failure comes back as a value.
#[derive(Clone, Debug, PartialEq)]
pub enum SemanticMemoryResponse<T> {
    Ok(T),
    Err {
        error: String,
        /// The provider refused the operator's account: no retry helps.
        account_refused: bool,
    },
}

impl<T> SemanticMemoryResponse<T> {
    pub fn ok(value: T) -> Self {
        SemanticMemoryResponse::Ok(value)
    }
    pub fn err(error: impl Into<String>) -> Self {
        SemanticMemoryResponse::Err {
            error: error.into(),
            account_refused: false,
        }
    }
    pub fn is_ok(&self) -> bool {
        matches!(self, SemanticMemoryResponse::Ok(_))
    }
}

/// TS `SemanticMemoryRecallRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemoryRecallRequest {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_external: Option<bool>,
    pub scope: DurableMemoryScope,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_generation: Option<i64>,
    pub limit: i64,
}

/// Where a save lands (TS `SemanticMemorySaveRequest["source"]`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SemanticMemorySaveSource {
    Durable,
    History { generation: i64 },
}

/// TS `SemanticMemorySaveRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemorySaveRequest {
    pub content: String,
    pub scope: DurableMemoryScope,
    pub bot_id: String,
    pub source: SemanticMemorySaveSource,
}

/// TS `SemanticMemoryPurgeHistoryRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemoryPurgeHistoryRequest {
    pub bot_id: String,
    pub thread_id: String,
    pub generations: Vec<i64>,
}

/// TS `SemanticMemoryForgetRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemoryForgetRequest {
    pub id: String,
    pub scope: DurableMemoryScope,
    pub bot_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
}

/// The forgotten fact's receipt (TS `forget` response value).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticMemoryForgetResult {
    pub id: String,
    pub expired: bool,
    pub reason: Option<String>,
}

/// TS `SemanticMemoryConversationTurn["role"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SemanticMemoryTurnRole {
    User,
    Assistant,
}

/// TS `SemanticMemoryConversationTurn`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticMemoryConversationTurn {
    pub role: SemanticMemoryTurnRole,
    pub content: String,
    /// ISO 8601.
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker: Option<String>,
}

/// TS `SemanticMemoryConversationRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemoryConversationRequest {
    pub bot_id: String,
    pub bot_name: String,
    pub user_name: String,
    pub conversation: SemanticMemoryConversationKind,
    pub scope: DurableMemoryScope,
    pub thread_id: String,
    pub generation: i64,
    pub run_id: String,
    pub turns: Vec<SemanticMemoryConversationTurn>,
}

/// TS `SemanticMemoryConversationRequest["conversation"]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SemanticMemoryConversationKind {
    Direct,
    Group,
}

/// TS `SemanticMemoryReflectRequest`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticMemoryReflectRequest {
    pub query: String,
    pub bot_id: String,
    pub scope: DurableMemoryScope,
}

/// Optional semantic memory (TS `SemanticMemoryProvider` in adapter-kit
/// `interfaces.ts`). Durable Markdown memory stays with `MemoryStore`.
#[allow(async_fn_in_trait)]
pub trait SemanticMemoryProvider: Send + Sync {
    /// Opaque version that changes with endpoint or credentials.
    fn connection_identity(&self) -> Option<String> {
        None
    }
    fn describe(&self) -> AdapterDescriptor<SemanticMemoryCapabilities>;
    async fn recall(
        &self,
        request: &SemanticMemoryRecallRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<Vec<SemanticMemoryResult>>;
    async fn save(
        &self,
        request: &SemanticMemorySaveRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<()>;
    async fn purge_history(
        &self,
        request: &SemanticMemoryPurgeHistoryRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<()>;
    /// Durable forget. Providers without a forget verb keep `None` (TS omits it).
    async fn forget(
        &self,
        _request: &SemanticMemoryForgetRequest,
        _context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<SemanticMemoryForgetResult>> {
        None
    }
    /// Learn from one finished turn; `pending` is an opaque token while
    /// the provider is still storing it (TS `retainConversation`).
    async fn retain_conversation(
        &self,
        _request: &SemanticMemoryConversationRequest,
        _context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<Option<String>>> {
        None
    }
    async fn retained_conversation_settled(
        &self,
        _pending: &str,
        _context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<bool>> {
        None
    }
    /// Answer a question by reasoning over the bot's memory (TS `reflect`).
    async fn reflect(
        &self,
        _request: &SemanticMemoryReflectRequest,
        _context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<String>> {
        None
    }
}

/// TS `ProviderSettingsField.kind`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemorySettingsFieldKind {
    #[default]
    Text,
    Secret,
    Url,
    Select,
    Toggle,
    List,
}

/// TS `ProviderSettingsField["options"][number]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySettingsFieldOption {
    pub value: String,
    pub label: String,
}

/// TS `ProviderSettingsField["visibleWhen"]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySettingsVisibleWhen {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub equals: Option<String>,
}

/// TS `ProviderSettingsField["checks"][number]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySettingsCheck {
    pub pattern: String,
    pub message: String,
}

/// One field of a provider's settings form (TS `ProviderSettingsField`,
/// contracts `provider-settings.ts`). Public metadata only; every value
/// is a string.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySettingsField {
    pub key: String,
    pub label: String,
    pub kind: MemorySettingsFieldKind,
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<MemorySettingsFieldOption>>,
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
    pub visible_when: Option<MemorySettingsVisibleWhen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_length: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_length: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checks: Option<Vec<MemorySettingsCheck>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes_secrets: Option<bool>,
}

/// TS `MemoryProviderDefinition`: everything the factory, Settings and
/// tests read about one provider. The TS async `classifySettings` /
/// `revalidate` / `prepare` hooks (DNS trust + live probes) are not
/// ported; [`prepare_memory_connection`] validates offline instead.
#[derive(Clone)]
pub struct MemoryProviderDefinition {
    pub id: &'static str,
    pub display_name: &'static str,
    pub fields: Vec<MemorySettingsField>,
    /// Saved settings no field edits; an edit keeps their stored values.
    pub kept_settings: Vec<&'static str>,
    /// One line naming a saved connection (TS `connectionLabel`).
    pub connection_label: fn(&MemorySettings) -> String,
    /// Everything the stored credentials can reach (TS `credentialTarget`).
    pub credential_target: fn(&MemorySettings) -> String,
    pub requires_private_endpoint: fn(&MemorySettings) -> bool,
}

impl MemoryProviderDefinition {
    /// The public descriptor Settings renders (TS `MemoryProviderDescriptor`).
    pub fn descriptor(&self) -> MemoryProviderDescriptorView {
        MemoryProviderDescriptorView {
            id: self.id.to_string(),
            display_name: self.display_name.to_string(),
            fields: self.fields.clone(),
        }
    }
}

/// TS `MemoryProviderDescriptor` (contracts `provider-settings.ts`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryProviderDescriptorView {
    pub id: String,
    pub display_name: String,
    pub fields: Vec<MemorySettingsField>,
}

fn fld(
    key: &str,
    label: &str,
    kind: MemorySettingsFieldKind,
    required: bool,
) -> MemorySettingsField {
    MemorySettingsField {
        key: key.to_string(),
        label: label.to_string(),
        kind,
        required,
        ..MemorySettingsField::default()
    }
}

fn opt(value: &str, label: &str) -> MemorySettingsFieldOption {
    MemorySettingsFieldOption {
        value: value.to_string(),
        label: label.to_string(),
    }
}

/// The connection-mode pair every cloud/local provider shares
/// (TS `connectionModeFields`).
pub fn connection_mode_fields() -> Vec<MemorySettingsField> {
    vec![
        MemorySettingsField {
            kind: MemorySettingsFieldKind::Select,
            default_value: Some("cloud".to_string()),
            advanced: Some(true),
            scopes_secrets: Some(true),
            options: Some(vec![opt("cloud", "Cloud"), opt("local", "Self-hosted")]),
            ..fld("mode", "Connection", MemorySettingsFieldKind::Select, true)
        },
        MemorySettingsField {
            kind: MemorySettingsFieldKind::Url,
            placeholder: Some("https://…".to_string()),
            advanced: Some(true),
            scopes_secrets: Some(true),
            visible_when: Some(MemorySettingsVisibleWhen {
                key: "mode".to_string(),
                equals: Some("local".to_string()),
            }),
            ..fld("baseUrl", "Base URL", MemorySettingsFieldKind::Url, true)
        },
    ]
}

/// One outbound HTTP request, fully built but not sent (the TS client
/// functions build the same shapes before `memoryHttpRequest`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HttpRequestShape {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<serde_json::Value>,
}

impl HttpRequestShape {
    fn new(
        method: &str,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<serde_json::Value>,
    ) -> Self {
        Self {
            method: method.to_string(),
            url,
            headers,
            body,
        }
    }
}

fn bearer(api_key: &str) -> Vec<(String, String)> {
    if api_key.is_empty() {
        Vec::new()
    } else {
        vec![("Authorization".to_string(), format!("Bearer {api_key}"))]
    }
}

/// Join a service base URL and an absolute path, keeping any path
/// prefix in the base (TS `requestUrl`).
fn join_url(base_url: &str, path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), path)
}

/// `encodeURIComponent`: unreserved bytes pass through, every other
/// byte of the UTF-8 encoding becomes `%XX`.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// First `max` chars (`sliceWellFormed` on BMP text; chars never split
/// a surrogate pair because Rust strings are scalar-valued).
fn slice_chars(value: &str, max: usize) -> String {
    value.chars().take(max).collect()
}

/// Truncate to at most `max_bytes` UTF-8 bytes on a char boundary
/// (TS `truncateUtf8`).
fn truncate_utf8(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn sha256_hex(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// TS `SUPERMEMORY_CLOUD_BASE_URL`.
pub const SUPERMEMORY_CLOUD_BASE_URL: &str = "https://api.supermemory.ai";
/// TS `MAX_RECALLED_MEMORIES`.
pub const SUPERMEMORY_MAX_RECALLED: i64 = 5;
/// TS `MIN_RECALL_SIMILARITY`.
pub const SUPERMEMORY_MIN_SIMILARITY: f64 = 0.6;
/// TS `MAX_MEMORY_CONTENT_CHARS` (supermemory-client.ts).
pub const SUPERMEMORY_MAX_CONTENT_CHARS: usize = 10_000;
/// TS `SUPERMEMORY_DELETE_FORBIDDEN_ERROR`.
pub const SUPERMEMORY_DELETE_FORBIDDEN_ERROR: &str =
    "Supermemory needs an owner or admin API key to delete memory from cleared conversations.";

/// Supermemory connection (TS `SupermemoryConnectionConfig`, minus the
/// local-service pinning fields the live transport owns).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupermemoryConfig {
    pub base_url: String,
    pub api_key: String,
}

/// Durable container tags for one recall/save (TS `durableContainerTags`):
/// the Space container predates the rename and stays `rakazo:workspace:`.
pub fn supermemory_durable_container_tags(
    scope: DurableMemoryScope,
    bot_id: &str,
    space_id: &str,
) -> Vec<String> {
    let isolated = format!("rakazo:{bot_id}");
    match scope {
        DurableMemoryScope::Shared => {
            vec![format!("rakazo:workspace:{space_id}"), isolated]
        }
        DurableMemoryScope::Isolated => vec![isolated],
    }
}

/// History container for one chat generation (TS `historyContainerTag`).
pub fn supermemory_history_container_tag(bot_id: &str, generation: i64) -> String {
    format!("rakazo:{bot_id}:history:{generation}")
}

/// Recall containers: durable tags plus the history tag when the caller
/// names a generation (TS `recallContainerTags`).
pub fn supermemory_recall_container_tags(
    scope: DurableMemoryScope,
    bot_id: &str,
    space_id: &str,
    history_generation: Option<i64>,
) -> Vec<String> {
    let mut tags = supermemory_durable_container_tags(scope, bot_id, space_id);
    if let Some(generation) = history_generation {
        tags.push(supermemory_history_container_tag(bot_id, generation));
    }
    tags
}

fn supermemory_ns_path(container_tag: &str, suffix: &str) -> String {
    format!("/ns/{}{}", encode_uri_component(container_tag), suffix)
}

/// TS `boundedRecallLimit`: clamp to 1..=5.
pub fn supermemory_bounded_limit(limit: i64) -> i64 {
    limit.clamp(1, SUPERMEMORY_MAX_RECALLED)
}

/// Recall shapes: one search per container
/// (`POST /ns/{tag}/search`, TS `searchSupermemory`).
pub fn supermemory_search_shapes(
    config: &SupermemoryConfig,
    query: &str,
    container_tags: &[String],
    limit: i64,
) -> Vec<HttpRequestShape> {
    container_tags
        .iter()
        .map(|tag| {
            HttpRequestShape::new(
                "POST",
                join_url(&config.base_url, &supermemory_ns_path(tag, "/search")),
                bearer(&config.api_key),
                Some(serde_json::json!({
                    "query": query,
                    "searchMode": "memories",
                    "threshold": SUPERMEMORY_MIN_SIMILARITY,
                    "limit": supermemory_bounded_limit(limit),
                })),
            )
        })
        .collect()
}

/// Save shapes: one document write per container
/// (`POST /ns/{tag}/document`, TS `saveSupermemoryMemory`). Content is
/// trimmed and sliced to 10,000 chars; blank content is the TS skip error.
pub fn supermemory_save_shapes(
    config: &SupermemoryConfig,
    content: &str,
    container_tags: &[String],
) -> Result<Vec<HttpRequestShape>, String> {
    let memory = slice_chars(content.trim(), SUPERMEMORY_MAX_CONTENT_CHARS);
    if memory.is_empty() {
        return Err("Supermemory save skipped: memory content is empty.".to_string());
    }
    Ok(container_tags
        .iter()
        .map(|tag| {
            HttpRequestShape::new(
                "POST",
                join_url(&config.base_url, &supermemory_ns_path(tag, "/document")),
                bearer(&config.api_key),
                Some(serde_json::json!({
                    "content": memory,
                    "dreaming": "instant",
                })),
            )
        })
        .collect())
}

/// Purge shapes: delete each generation's history container once
/// (TS `purgeHistory` dedups generations, then `DELETE /ns/{tag}`).
pub fn supermemory_purge_shapes(
    config: &SupermemoryConfig,
    bot_id: &str,
    generations: &[i64],
) -> Vec<HttpRequestShape> {
    let mut seen: Vec<i64> = Vec::new();
    let mut shapes = Vec::new();
    for generation in generations {
        if seen.contains(generation) {
            continue;
        }
        seen.push(*generation);
        shapes.push(HttpRequestShape::new(
            "DELETE",
            join_url(
                &config.base_url,
                &supermemory_ns_path(&supermemory_history_container_tag(bot_id, *generation), ""),
            ),
            bearer(&config.api_key),
            None,
        ));
    }
    shapes
}

/// Forget shape (`DELETE /ns/{tag}/memories` with `{ids}`, TS
/// `forgetSupermemoryMemories`): ids live only inside their namespace.
pub fn supermemory_forget_shape(
    config: &SupermemoryConfig,
    container_tag: &str,
    ids: &[String],
) -> HttpRequestShape {
    HttpRequestShape::new(
        "DELETE",
        join_url(
            &config.base_url,
            &supermemory_ns_path(container_tag, "/memories"),
        ),
        bearer(&config.api_key),
        Some(serde_json::json!({ "ids": ids })),
    )
}

/// Connection probe shape (`GET /namespaces?limit=1`, TS `probeSupermemory`).
pub fn supermemory_probe_shape(config: &SupermemoryConfig) -> HttpRequestShape {
    HttpRequestShape::new(
        "GET",
        join_url(&config.base_url, "/namespaces?limit=1"),
        bearer(&config.api_key),
        None,
    )
}

/// TS `HONCHO_CLOUD_BASE_URL`.
pub const HONCHO_CLOUD_BASE_URL: &str = "https://api.honcho.dev";
/// TS `SHARED_PEER_ID` (`rakazo-shared` after `honchoResourceId`).
pub const HONCHO_SHARED_PEER_ID: &str = "rakazo-shared";
/// TS `UNRESERVED_HONCHO_PEER_PATTERN` for the settings form.
pub const UNRESERVED_HONCHO_PEER_PATTERN: &str = "^(?!rakazo-shared$)(?!bot-)";

/// Honcho connection (TS `HonchoConnectionConfig`, minus local pinning).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HonchoConfig {
    pub base_url: String,
    pub api_key: String,
    /// TS `reasoningLevel` setting; default `low`.
    pub reasoning_level: String,
}

impl HonchoConfig {
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            reasoning_level: "low".to_string(),
        }
    }
}

/// TS `honchoResourceId`: anything outside `[A-Za-z0-9_-]` becomes `_`,
/// capped at 512 chars.
pub fn honcho_resource_id(value: &str) -> String {
    let replaced: String = value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    replaced.chars().take(512).collect()
}

/// TS `honchoWorkspaceId`: the configured workspace, else one per Space.
pub fn honcho_workspace_id(settings: &MemorySettings, space_id: &str) -> String {
    let configured = setting(settings, "workspaceId").trim();
    if configured.is_empty() {
        honcho_resource_id(&format!("rakazo-{space_id}"))
    } else {
        honcho_resource_id(configured)
    }
}

/// TS `honchoBotPeerId`.
pub fn honcho_bot_peer_id(bot_id: &str) -> String {
    honcho_resource_id(&format!("bot-{bot_id}"))
}

/// Peers recall may read (TS `recallObservers`): the shared peer first
/// when the scope is shared, then the bot's own peer.
pub fn honcho_recall_observers(scope: DurableMemoryScope, bot_id: &str) -> Vec<String> {
    let bot = honcho_bot_peer_id(bot_id);
    match scope {
        DurableMemoryScope::Shared => vec![HONCHO_SHARED_PEER_ID.to_string(), bot],
        DurableMemoryScope::Isolated => vec![bot],
    }
}

fn honcho_workspace_path(workspace_id: &str) -> String {
    format!("/v3/workspaces/{}", encode_uri_component(workspace_id))
}

/// Conclusions-query shape (TS `queryHonchoConclusions`): the query is
/// embedded, so it shares the conclusion byte cap; `top_k` clamps 1..=100.
pub fn honcho_conclusions_query_shape(
    config: &HonchoConfig,
    workspace_id: &str,
    query: &str,
    observer_id: &str,
    observed_id: &str,
    top_k: i64,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!("{}/conclusions/query", honcho_workspace_path(workspace_id)),
        ),
        bearer(&config.api_key),
        Some(serde_json::json!({
            "query": truncate_utf8(query, 8_192),
            "top_k": top_k.clamp(1, 100),
            "filters": { "observer_id": observer_id, "observed_id": observed_id },
        })),
    )
}

/// Save shape (TS `createHonchoConclusions`): conclusions with observer
/// and observed peer ids.
pub fn honcho_create_conclusions_shape(
    config: &HonchoConfig,
    workspace_id: &str,
    conclusions: &[HonchoConclusion],
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!("{}/conclusions", honcho_workspace_path(workspace_id)),
        ),
        bearer(&config.api_key),
        Some(serde_json::json!({
            "conclusions": conclusions.iter().map(|c| serde_json::json!({
                "content": c.content,
                "observer_id": c.observer_id,
                "observed_id": c.observed_id,
            })).collect::<Vec<_>>(),
        })),
    )
}

/// One conclusion to save (TS `HonchoConclusion`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HonchoConclusion {
    pub content: String,
    pub observer_id: String,
    pub observed_id: String,
}

/// Peer-chat shape (TS `honchoPeerChat`, the dialectic recall path):
/// `POST /v3/workspaces/{ws}/peers/{peer}/chat`, non-streaming.
pub fn honcho_peer_chat_shape(
    config: &HonchoConfig,
    workspace_id: &str,
    peer_id: &str,
    target: Option<&str>,
    query: &str,
) -> HttpRequestShape {
    let mut body = serde_json::json!({
        "query": query,
        "reasoning_level": config.reasoning_level,
        "stream": false,
    });
    if let Some(target) = target {
        body["target"] = serde_json::Value::String(target.to_string());
    }
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!(
                "{}/peers/{}/chat",
                honcho_workspace_path(workspace_id),
                encode_uri_component(peer_id)
            ),
        ),
        bearer(&config.api_key),
        Some(body),
    )
}

/// Forget shape (TS `deleteHonchoConclusion`):
/// `DELETE /v3/workspaces/{ws}/conclusions/{id}`; already-missing is ok.
pub fn honcho_delete_conclusion_shape(
    config: &HonchoConfig,
    workspace_id: &str,
    conclusion_id: &str,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "DELETE",
        join_url(
            &config.base_url,
            &format!(
                "{}/conclusions/{}",
                honcho_workspace_path(workspace_id),
                encode_uri_component(conclusion_id)
            ),
        ),
        bearer(&config.api_key),
        None,
    )
}

/// TS `HINDSIGHT_CLOUD_BASE_URL`.
pub const HINDSIGHT_CLOUD_BASE_URL: &str = "https://api.hindsight.vectorize.io";

/// Hindsight connection (TS `HindsightConnectionConfig`, minus pinning).
/// A self-hosted server runs without authentication by default, so the
/// key is optional.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HindsightConfig {
    pub base_url: String,
    pub api_key: Option<String>,
}

fn hindsight_bank_path(bank: &str) -> String {
    format!("/v1/default/banks/{}", encode_uri_component(bank))
}

/// Recall shape (TS `recallHindsight`): `POST .../banks/{bank}/memories/recall`.
/// The provider builds the body (`{query, budget, ...}`); passed through here.
pub fn hindsight_recall_shape(
    config: &HindsightConfig,
    bank: &str,
    body: serde_json::Value,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!("{}/memories/recall", hindsight_bank_path(bank)),
        ),
        bearer(config.api_key.as_deref().unwrap_or("")),
        Some(body),
    )
}

/// Retain shape (TS `retainHindsight`): `POST .../banks/{bank}/memories`;
/// the bank is created on its first write.
pub fn hindsight_retain_shape(
    config: &HindsightConfig,
    bank: &str,
    body: serde_json::Value,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!("{}/memories", hindsight_bank_path(bank)),
        ),
        bearer(config.api_key.as_deref().unwrap_or("")),
        Some(body),
    )
}

/// Reflect shape (TS `reflectHindsight`): `POST .../banks/{bank}/reflect`.
pub fn hindsight_reflect_shape(
    config: &HindsightConfig,
    bank: &str,
    body: serde_json::Value,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        join_url(
            &config.base_url,
            &format!("{}/reflect", hindsight_bank_path(bank)),
        ),
        bearer(config.api_key.as_deref().unwrap_or("")),
        Some(body),
    )
}

/// Purge verb (TS `deleteHindsightDocument`): `DELETE .../documents/{id}`;
/// a missing document or bank succeeds. Purge-by-thread in the provider
/// lists document ids by tag first (`listHindsightDocumentIdsByTag`).
pub fn hindsight_delete_document_shape(
    config: &HindsightConfig,
    bank: &str,
    document_id: &str,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "DELETE",
        join_url(
            &config.base_url,
            &format!(
                "{}/documents/{}",
                hindsight_bank_path(bank),
                encode_uri_component(document_id)
            ),
        ),
        bearer(config.api_key.as_deref().unwrap_or("")),
        None,
    )
}

/// Document-list shape for purge (TS `listHindsightDocumentIdsByTag`):
/// one page of ids carrying `tag`, strict all-tags match.
pub fn hindsight_list_documents_by_tag_shape(
    config: &HindsightConfig,
    bank: &str,
    tag: &str,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "GET",
        join_url(
            &config.base_url,
            &format!(
                "{}/documents?tags={}&tags_match=all_strict&limit=100",
                hindsight_bank_path(bank),
                encode_uri_component(tag)
            ),
        ),
        bearer(config.api_key.as_deref().unwrap_or("")),
        None,
    )
}

/// TS `parseRecallBanks` companion for the credential target: the
/// comma-separated recall banks, order irrelevant (sorted by callers).
pub fn parse_recall_banks(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|bank| !bank.is_empty())
        .map(str::to_string)
        .collect()
}

/// TS `MNEMOVERSE_BASE_URL` (hosted only; no self-hosted mode).
pub const MNEMOVERSE_BASE_URL: &str = "https://core.mnemoverse.com/api/v1";
/// TS `MAX_MEMORY_CONTENT_CHARS` (mnemoverse-client.ts).
pub const MNEMOVERSE_MAX_CONTENT_CHARS: usize = 10_000;
/// TS `MAX_QUERY_CHARS`.
pub const MNEMOVERSE_MAX_QUERY_CHARS: usize = 5_000;
/// TS `MAX_RECALL_LIMIT`.
pub const MNEMOVERSE_MAX_RECALL_LIMIT: i64 = 20;
/// TS `domainName` cap.
pub const MNEMOVERSE_MAX_DOMAIN_CHARS: usize = 100;

/// Mnemoverse connection (TS `MnemoverseConnectionConfig`): the key
/// travels as `X-Api-Key`, not a bearer token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MnemoverseConfig {
    pub api_key: String,
}

fn mnemoverse_headers(api_key: &str) -> Vec<(String, String)> {
    vec![("X-Api-Key".to_string(), api_key.to_string())]
}

/// TS `boundedLimit`: non-finite falls back to 5, else clamp 1..=20.
pub fn mnemoverse_bounded_limit(limit: f64) -> i64 {
    if limit.is_finite() {
        (limit.floor() as i64).clamp(1, MNEMOVERSE_MAX_RECALL_LIMIT)
    } else {
        5
    }
}

/// A namespace this build owns, kept within Mnemoverse's domain length:
/// overlong ids hash to `prefix + sha256(id)` (TS `domainName`).
pub fn mnemoverse_domain_name(prefix: &str, id: &str) -> String {
    let name = format!("{prefix}{id}");
    if name.chars().count() <= MNEMOVERSE_MAX_DOMAIN_CHARS {
        name
    } else {
        format!("{prefix}{}", sha256_hex(id))
    }
}

pub fn mnemoverse_isolated_domain(bot_id: &str) -> String {
    mnemoverse_domain_name("rakazo:bot:", bot_id)
}

pub fn mnemoverse_shared_domain(space_id: &str) -> String {
    mnemoverse_domain_name("rakazo:space:", space_id)
}

/// Where a save goes: the Space domain when shared (TS `saveDomain`).
pub fn mnemoverse_save_domain(scope: DurableMemoryScope, bot_id: &str, space_id: &str) -> String {
    match scope {
        DurableMemoryScope::Shared => mnemoverse_shared_domain(space_id),
        DurableMemoryScope::Isolated => mnemoverse_isolated_domain(bot_id),
    }
}

/// Everything a bot may read or forget (TS `recallDomains`).
pub fn mnemoverse_recall_domains(
    scope: DurableMemoryScope,
    bot_id: &str,
    space_id: &str,
) -> Vec<String> {
    let isolated = mnemoverse_isolated_domain(bot_id);
    match scope {
        DurableMemoryScope::Shared => vec![mnemoverse_shared_domain(space_id), isolated],
        DurableMemoryScope::Isolated => vec![isolated],
    }
}

/// Recall shape (TS `readMnemoverse`): `POST /memory/read`.
pub fn mnemoverse_recall_shape(
    config: &MnemoverseConfig,
    query: &str,
    domain: &str,
    limit: f64,
) -> HttpRequestShape {
    HttpRequestShape::new(
        "POST",
        format!("{MNEMOVERSE_BASE_URL}/memory/read"),
        mnemoverse_headers(&config.api_key),
        Some(serde_json::json!({
            "query": slice_chars(query, MNEMOVERSE_MAX_QUERY_CHARS),
            "domain": domain,
            "top_k": mnemoverse_bounded_limit(limit),
        })),
    )
}

/// Save shape (TS `writeMnemoverse`): `POST /memory/write`. Blank or
/// overlong content is the client's skip error, verbatim.
pub fn mnemoverse_save_shape(
    config: &MnemoverseConfig,
    content: &str,
    domain: &str,
) -> Result<HttpRequestShape, String> {
    let memory = content.trim();
    if memory.is_empty() {
        return Err("Mnemoverse save skipped: memory content is empty.".to_string());
    }
    if memory.chars().count() > MNEMOVERSE_MAX_CONTENT_CHARS {
        return Err(format!(
            "Mnemoverse save skipped: memory content is longer than {MNEMOVERSE_MAX_CONTENT_CHARS} characters. Save a shorter fact."
        ));
    }
    Ok(HttpRequestShape::new(
        "POST",
        format!("{MNEMOVERSE_BASE_URL}/memory/write"),
        mnemoverse_headers(&config.api_key),
        Some(serde_json::json!({ "content": memory, "domain": domain })),
    ))
}

/// Atom lookup shape (TS `getMnemoverseAtomDomain`):
/// `GET /memory/atoms/{id}`; 404 means gone.
pub fn mnemoverse_get_atom_shape(config: &MnemoverseConfig, atom_id: &str) -> HttpRequestShape {
    HttpRequestShape::new(
        "GET",
        format!(
            "{MNEMOVERSE_BASE_URL}/memory/atoms/{}",
            encode_uri_component(atom_id)
        ),
        mnemoverse_headers(&config.api_key),
        None,
    )
}

/// Forget shape (TS `deleteMnemoverseAtom`): `DELETE /memory/atoms/{id}`;
/// deleting an already-gone atom succeeds.
pub fn mnemoverse_delete_atom_shape(config: &MnemoverseConfig, atom_id: &str) -> HttpRequestShape {
    HttpRequestShape::new(
        "DELETE",
        format!(
            "{MNEMOVERSE_BASE_URL}/memory/atoms/{}",
            encode_uri_component(atom_id)
        ),
        mnemoverse_headers(&config.api_key),
        None,
    )
}

/// TS `MAX_SERENITY_FACT_BYTES`.
pub const SERENITY_MAX_FACT_BYTES: usize = 4096;
/// TS `MAX_SERENITY_PROVENANCE_CHARS`.
pub const SERENITY_MAX_PROVENANCE_CHARS: usize = 500;
/// TS `MAX_SERENITY_RECALL_LIMIT` (internal recall tool limit).
pub const SERENITY_MAX_RECALL_LIMIT: i64 = 100;

/// Serenity connection (TS `SerenityConnectionConfig`, minus the MCP
/// transport fields): `endpoint` is the normalized `/mcp` URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SerenityConfig {
    pub endpoint: String,
    pub token: String,
    pub brain_label: String,
    pub allow_writes: bool,
}

/// Normalize a Serenity endpoint to its `/mcp` route: trailing slashes
/// trimmed, `/mcp` appended unless already the last segment. Returns
/// the trimmed input unchanged when it does not parse as http(s) —
/// callers surface that as an error where TS throws (TS
/// `parseSerenityEndpoint` / `normalizeSerenityEndpoint`).
pub fn normalize_serenity_endpoint(endpoint: &str) -> Result<String, String> {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return Err("Serenity endpoint is required.".to_string());
    }
    let (scheme, rest) = trimmed
        .split_once("://")
        .ok_or_else(|| format!("Invalid Serenity endpoint: {trimmed}"))?;
    if scheme != "http" && scheme != "https" {
        return Err(format!("Invalid Serenity endpoint: {trimmed}"));
    }
    // No credentials, query, or fragment (TS `parseSerenityEndpoint`):
    // `@` only counts as userinfo inside the authority segment.
    let authority = rest.split('/').next().unwrap_or("");
    if rest.is_empty() || rest.contains('?') || rest.contains('#') || authority.contains('@') {
        return Err(format!("Invalid Serenity endpoint: {trimmed}"));
    }
    let clean = trimmed.trim_end_matches('/');
    if clean.ends_with("/mcp") {
        Ok(clean.to_string())
    } else {
        Ok(format!("{clean}/mcp"))
    }
}

/// TS `sanitizeSerenityBrainLabel`: slugify the lowercased label, cap
/// at 55 chars, suffix an 8-hex sha256 of the lowercased original.
pub fn sanitize_serenity_brain_label(label: &str) -> String {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    let mut slug = String::new();
    let mut last_dash = true; // trims leading separators like the TS replace+trim
    for c in lower.chars() {
        if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
            slug.push(c);
            last_dash = c == '-';
        } else if !last_dash {
            slug.push('-');
            last_dash = true;
        }
    }
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        return String::new();
    }
    let digest = sha256_hex(&lower);
    format!(
        "{}-{}",
        slug.chars().take(55).collect::<String>(),
        &digest[..8]
    )
}

/// TS `serenityBotEntity` (`type/slug` entity refs).
pub fn serenity_bot_entity(bot_id: &str, brain_label: &str) -> String {
    let label = sanitize_serenity_brain_label(brain_label);
    if label.is_empty() {
        format!("rakazo-bot/{bot_id}")
    } else {
        format!("rakazo-bot/{label}--{bot_id}")
    }
}

/// TS `serenitySpaceEntity`.
pub fn serenity_space_entity(space_id: &str, brain_label: &str) -> String {
    let label = sanitize_serenity_brain_label(brain_label);
    if label.is_empty() {
        format!("rakazo-space/{space_id}")
    } else {
        format!("rakazo-space/{label}--{space_id}")
    }
}

/// Entities recall may read (TS `recallEntities`).
pub fn serenity_recall_entities(
    scope: DurableMemoryScope,
    bot_id: &str,
    space_id: &str,
    brain_label: &str,
) -> Vec<String> {
    let bot = serenity_bot_entity(bot_id, brain_label);
    match scope {
        DurableMemoryScope::Shared => {
            vec![serenity_space_entity(space_id, brain_label), bot]
        }
        DurableMemoryScope::Isolated => vec![bot],
    }
}

/// Where a save goes: written once to the Space when shared
/// (TS `saveEntity`).
pub fn serenity_save_entity(
    scope: DurableMemoryScope,
    bot_id: &str,
    space_id: &str,
    brain_label: &str,
) -> String {
    match scope {
        DurableMemoryScope::Shared => serenity_space_entity(space_id, brain_label),
        DurableMemoryScope::Isolated => serenity_bot_entity(bot_id, brain_label),
    }
}

/// Same run + entity + fact replays on retry (TS `rememberOperationKey`).
pub fn serenity_remember_operation_key(run_scope: &str, entity: &str, fact: &str) -> String {
    let digest = sha256_hex(&format!("{run_scope}\n{entity}\n{}", fact.trim()));
    format!("rakazo:{}", &digest[..48])
}

fn serenity_mcp_shape(
    config: &SerenityConfig,
    tool: &str,
    arguments: serde_json::Value,
) -> HttpRequestShape {
    let mut headers = bearer(&config.token);
    headers.push(("Content-Type".to_string(), "application/json".to_string()));
    HttpRequestShape::new(
        "POST",
        config.endpoint.clone(),
        headers,
        Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": tool, "arguments": arguments },
        })),
    )
}

/// Recall shape (TS `recallSerenity`): MCP `tools/call` `recall` for one
/// entity, at the internal 100-fact limit.
pub fn serenity_recall_shape(config: &SerenityConfig, entity: &str) -> HttpRequestShape {
    serenity_mcp_shape(
        config,
        "recall",
        serde_json::json!({ "limit": SERENITY_MAX_RECALL_LIMIT, "entity": entity }),
    )
}

/// Save shape (TS `rememberSerenity`): MCP `remember` with fact,
/// provenance, entity and the replay operation key. Blank fact or
/// provenance, or an overlong fact, is the client's error, verbatim.
pub fn serenity_remember_shape(
    config: &SerenityConfig,
    fact: &str,
    provenance: &str,
    entity: Option<&str>,
    operation_key: Option<&str>,
) -> Result<HttpRequestShape, String> {
    let trimmed_fact = fact.trim();
    if trimmed_fact.is_empty() {
        return Err("fact is required".to_string());
    }
    if trimmed_fact.len() > SERENITY_MAX_FACT_BYTES {
        return Err(format!(
            "fact exceeds {SERENITY_MAX_FACT_BYTES} bytes; save a shorter fact"
        ));
    }
    let trimmed_provenance: String = provenance
        .trim()
        .chars()
        .take(SERENITY_MAX_PROVENANCE_CHARS)
        .collect();
    if trimmed_provenance.is_empty() {
        return Err("provenance is required".to_string());
    }
    let mut arguments = serde_json::json!({
        "fact": trimmed_fact,
        "provenance": trimmed_provenance,
    });
    if let Some(entity) = entity {
        arguments["entity"] = serde_json::Value::String(entity.to_string());
    }
    if let Some(key) = operation_key {
        arguments["operation_key"] = serde_json::Value::String(key.to_string());
    }
    Ok(serenity_mcp_shape(config, "remember", arguments))
}

/// Forget shape (TS `forgetSerenity`): MCP `forget` with the fact id and
/// an optional trimmed reason.
pub fn serenity_forget_shape(
    config: &SerenityConfig,
    fact_id: &str,
    reason: Option<&str>,
) -> HttpRequestShape {
    let mut arguments = serde_json::json!({ "id": fact_id });
    if let Some(reason) = reason.map(str::trim).filter(|r| !r.is_empty()) {
        arguments["reason"] = serde_json::Value::String(reason.to_string());
    }
    serenity_mcp_shape(config, "forget", arguments)
}

/// Hosts that need private-endpoint approval without DNS: literal
/// private/loopback/link-local IPs, `localhost`, and plain http
/// (TS `serenityEndpointRequiresPrivateEndpoint`; the TS DNS trust
/// classification itself is async and not ported).
fn serenity_endpoint_requires_private(endpoint: &str) -> bool {
    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };
    if scheme == "http" {
        return true;
    }
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = host.strip_prefix('[').unwrap_or(host);
    let host = host.split(']').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    if host == "localhost" || host.ends_with(".local") {
        return true;
    }
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            v6.is_unique_local()
                || v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
        }
    })
}

fn serenity_requires_private(settings: &MemorySettings) -> bool {
    if setting(settings, "endpointTrust") == "private" {
        return true;
    }
    let endpoint = setting(settings, "endpoint").trim();
    if endpoint.is_empty() {
        return false;
    }
    normalize_serenity_endpoint(endpoint)
        .map(|normalized| serenity_endpoint_requires_private(&normalized))
        .unwrap_or(false)
}

fn serenity_connection_label(settings: &MemorySettings) -> String {
    let label = setting(settings, "brainLabel").trim();
    let endpoint = settings
        .get("endpoint")
        .map(String::as_str)
        .unwrap_or("Serenity");
    let mode = if setting(settings, "allowWrites") == "true" {
        "read/write"
    } else {
        "recall only"
    };
    format!(
        "{}, {}",
        if label.is_empty() { endpoint } else { label },
        mode
    )
}

fn serenity_credential_target(settings: &MemorySettings) -> String {
    let endpoint = setting(settings, "endpoint").trim();
    normalize_serenity_endpoint(endpoint).unwrap_or_else(|_| endpoint.to_string())
}

fn honcho_connection_label(settings: &MemorySettings) -> String {
    let workspace = setting(settings, "workspaceId");
    if setting(settings, "mode") == "local" {
        let mut parts = vec![self_hosted_label(settings)];
        if !workspace.is_empty() {
            parts.push(workspace.to_string());
        }
        parts.join(", ")
    } else if !workspace.is_empty() {
        format!("Honcho Cloud ({workspace})")
    } else {
        "Honcho Cloud".to_string()
    }
}

fn honcho_credential_target(settings: &MemorySettings) -> String {
    serde_json::to_string(&[
        service_target(settings, Some("cloud")),
        setting(settings, "workspaceId").trim().to_string(),
        setting(settings, "userPeerId").trim().to_string(),
    ])
    .unwrap_or_default()
}

fn hindsight_credential_target(settings: &MemorySettings) -> String {
    // The key can read other banks, so the banks recalled are part of what it reaches.
    let mut banks = parse_recall_banks(setting(settings, "recallBanks"));
    banks.sort();
    serde_json::to_string(&serde_json::json!([
        service_target(settings, Some("cloud")),
        banks,
    ]))
    .unwrap_or_default()
}

fn supermemory_connection_label(settings: &MemorySettings) -> String {
    if setting(settings, "mode") == "cloud" {
        "Supermemory Cloud".to_string()
    } else {
        self_hosted_label(settings)
    }
}

fn hindsight_connection_label(settings: &MemorySettings) -> String {
    if setting(settings, "mode") == "local" {
        self_hosted_label(settings)
    } else {
        "Hindsight Cloud".to_string()
    }
}

const RESOURCE_ID_PATTERN: &str = "^[A-Za-z0-9_-]{1,512}$";
const RESOURCE_ID_MESSAGE: &str = "Use up to 512 letters, digits, _ or -.";

fn resource_id_check() -> MemorySettingsCheck {
    MemorySettingsCheck {
        pattern: RESOURCE_ID_PATTERN.to_string(),
        message: RESOURCE_ID_MESSAGE.to_string(),
    }
}

/// Every memory provider this build has, in TS `memoryProviders` order:
/// supermemory, serenity, honcho, hindsight, mnemoverse.
pub fn memory_provider_definitions() -> Vec<MemoryProviderDefinition> {
    vec![
        supermemory_definition(),
        serenity_definition(),
        honcho_definition(),
        hindsight_definition(),
        mnemoverse_definition(),
    ]
}

/// Provider ids in TS declaration order.
pub const MEMORY_PROVIDER_IDS: [&str; 5] = [
    "supermemory",
    "serenity",
    "honcho",
    "hindsight",
    "mnemoverse",
];

/// TS `knownMemoryProvider`: the definition for `id`, when this build
/// has one (outside adapters a provider id is an opaque string).
pub fn known_memory_provider(id: &str) -> Option<MemoryProviderDefinition> {
    memory_provider_definitions()
        .into_iter()
        .find(|definition| definition.id == id)
}

fn supermemory_definition() -> MemoryProviderDefinition {
    let mut fields = vec![
        MemorySettingsField {
            placeholder: Some("sm_…".to_string()),
            min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
            visible_when: Some(MemorySettingsVisibleWhen {
                key: "mode".to_string(),
                equals: Some("cloud".to_string()),
            }),
            ..fld(
                "apiKey",
                "Organization API key",
                MemorySettingsFieldKind::Secret,
                true,
            )
        },
        MemorySettingsField {
            placeholder: Some("sm_…".to_string()),
            min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
            visible_when: Some(MemorySettingsVisibleWhen {
                key: "mode".to_string(),
                equals: Some("local".to_string()),
            }),
            ..fld(
                "apiKey",
                "Instance API key",
                MemorySettingsFieldKind::Secret,
                true,
            )
        },
    ];
    fields.extend(connection_mode_fields());
    MemoryProviderDefinition {
        id: "supermemory",
        display_name: "Supermemory",
        fields,
        kept_settings: Vec::new(),
        connection_label: supermemory_connection_label,
        credential_target: |settings| service_target(settings, None),
        requires_private_endpoint: |settings| requires_private_endpoint(settings, false),
    }
}

fn serenity_definition() -> MemoryProviderDefinition {
    MemoryProviderDefinition {
        id: "serenity",
        display_name: "Serenity",
        fields: vec![
            MemorySettingsField {
                placeholder: Some("https://serenity.sire.run/mcp".to_string()),
                required_message: Some("Serenity endpoint is required.".to_string()),
                scopes_secrets: Some(true),
                ..fld(
                    "endpoint",
                    "MCP endpoint",
                    MemorySettingsFieldKind::Text,
                    true,
                )
            },
            MemorySettingsField {
                placeholder: Some("sk_live_…".to_string()),
                min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
                ..fld(
                    "token",
                    "Bearer token",
                    MemorySettingsFieldKind::Secret,
                    true,
                )
            },
            MemorySettingsField {
                placeholder: Some("personal".to_string()),
                advanced: Some(true),
                ..fld(
                    "brainLabel",
                    "Brain label",
                    MemorySettingsFieldKind::Text,
                    false,
                )
            },
            MemorySettingsField {
                default_value: Some("false".to_string()),
                advanced: Some(true),
                options: Some(vec![
                    opt("false", "Recall only"),
                    opt("true", "Recall and write"),
                ]),
                ..fld(
                    "allowWrites",
                    "Allow writing",
                    MemorySettingsFieldKind::Select,
                    true,
                )
            },
        ],
        kept_settings: Vec::new(),
        connection_label: serenity_connection_label,
        credential_target: serenity_credential_target,
        requires_private_endpoint: serenity_requires_private,
    }
}

fn honcho_api_key(mode: &str, placeholder: Option<&str>) -> MemorySettingsField {
    MemorySettingsField {
        placeholder: placeholder.map(str::to_string),
        min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
        max_length: Some(4096),
        visible_when: Some(MemorySettingsVisibleWhen {
            key: "mode".to_string(),
            equals: Some(mode.to_string()),
        }),
        ..fld("apiKey", "API key", MemorySettingsFieldKind::Secret, true)
    }
}

fn honcho_definition() -> MemoryProviderDefinition {
    let mut fields = vec![
        honcho_api_key("cloud", Some("hch-…")),
        honcho_api_key("local", None),
    ];
    fields.extend(connection_mode_fields());
    fields.push(MemorySettingsField {
        placeholder: Some("rakazo-<space>".to_string()),
        max_length: Some(512),
        checks: Some(vec![resource_id_check()]),
        advanced: Some(true),
        scopes_secrets: Some(true),
        ..fld(
            "workspaceId",
            "Workspace",
            MemorySettingsFieldKind::Text,
            false,
        )
    });
    fields.push(MemorySettingsField {
        description: Some("Recall from this peer; save to Rakazo’s own peers.".to_string()),
        max_length: Some(512),
        checks: Some(vec![
            resource_id_check(),
            MemorySettingsCheck {
                pattern: UNRESERVED_HONCHO_PEER_PATTERN.to_string(),
                message: "rakazo-shared and IDs starting with bot- are reserved for Rakazo."
                    .to_string(),
            },
        ]),
        advanced: Some(true),
        visible_when: Some(MemorySettingsVisibleWhen {
            key: "workspaceId".to_string(),
            equals: None,
        }),
        scopes_secrets: Some(true),
        ..fld(
            "userPeerId",
            "User peer",
            MemorySettingsFieldKind::Text,
            false,
        )
    });
    MemoryProviderDefinition {
        id: "honcho",
        display_name: "Honcho",
        fields,
        kept_settings: vec!["reasoningLevel"],
        connection_label: honcho_connection_label,
        credential_target: honcho_credential_target,
        requires_private_endpoint: |settings| requires_private_endpoint(settings, true),
    }
}

fn hindsight_api_key(mode: &str, required: bool) -> MemorySettingsField {
    MemorySettingsField {
        min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
        max_length: Some(4096),
        visible_when: Some(MemorySettingsVisibleWhen {
            key: "mode".to_string(),
            equals: Some(mode.to_string()),
        }),
        ..fld(
            "apiKey",
            "API key",
            MemorySettingsFieldKind::Secret,
            required,
        )
    }
}

fn memory_toggle(key: &str, label: &str, on: bool) -> MemorySettingsField {
    MemorySettingsField {
        default_value: Some(on.to_string()),
        advanced: Some(true),
        ..fld(key, label, MemorySettingsFieldKind::Toggle, true)
    }
}

fn hindsight_definition() -> MemoryProviderDefinition {
    let mut fields = vec![
        hindsight_api_key("cloud", true),
        // A self-hosted server runs without authentication by default.
        hindsight_api_key("local", false),
    ];
    fields.extend(connection_mode_fields());
    fields.push(MemorySettingsField {
        max_length: Some(2048),
        advanced: Some(true),
        scopes_secrets: Some(true),
        ..fld(
            "recallBanks",
            "Recall from banks",
            MemorySettingsFieldKind::List,
            false,
        )
    });
    fields.push(memory_toggle(
        "retainConversations",
        "Learn from conversations",
        true,
    ));
    fields.push(memory_toggle("autoRecall", "Recall automatically", true));
    fields.push(MemorySettingsField {
        default_value: Some("mid".to_string()),
        advanced: Some(true),
        options: Some(vec![
            opt("low", "Low"),
            opt("mid", "Medium"),
            opt("high", "High"),
        ]),
        ..fld(
            "recallBudget",
            "Recall depth",
            MemorySettingsFieldKind::Select,
            true,
        )
    });
    fields.push(MemorySettingsField {
        default_value: Some("false".to_string()),
        advanced: Some(true),
        options: Some(vec![
            opt("false", "Summaries"),
            opt("true", "Summaries and facts"),
        ]),
        ..fld(
            "recallFacts",
            "What to recall",
            MemorySettingsFieldKind::Select,
            true,
        )
    });
    fields.push(memory_toggle(
        "skipUnrelated",
        "Skip unrelated memories",
        false,
    ));
    MemoryProviderDefinition {
        id: "hindsight",
        display_name: "Hindsight",
        fields,
        kept_settings: Vec::new(),
        connection_label: hindsight_connection_label,
        credential_target: hindsight_credential_target,
        requires_private_endpoint: |settings| requires_private_endpoint(settings, true),
    }
}

fn mnemoverse_definition() -> MemoryProviderDefinition {
    MemoryProviderDefinition {
        id: "mnemoverse",
        display_name: "Mnemoverse",
        fields: vec![MemorySettingsField {
            placeholder: Some("mk_live_…".to_string()),
            min_length: Some(MEMORY_SECRET_MIN_LENGTH as i64),
            max_length: Some(4096),
            ..fld("apiKey", "API key", MemorySettingsFieldKind::Secret, true)
        }],
        kept_settings: Vec::new(),
        connection_label: |_| "Mnemoverse".to_string(),
        credential_target: |_| MNEMOVERSE_BASE_URL.to_string(),
        requires_private_endpoint: |_| false,
    }
}

fn required_value(values: &MemorySettings, key: &str) -> Result<String, String> {
    let value = setting(values, key).trim();
    if value.is_empty() {
        Err(format!("{key} is required"))
    } else {
        Ok(value.to_string())
    }
}

fn check_secret_len(key: &str, value: &str) -> Result<(), String> {
    if value.len() < MEMORY_SECRET_MIN_LENGTH {
        Err(format!(
            "{key} must contain at least {MEMORY_SECRET_MIN_LENGTH} characters"
        ))
    } else {
        Ok(())
    }
}

fn is_cloud_origin(base_url: &str, cloud_base: &str) -> bool {
    let origin = |url: &str| {
        let (scheme, rest) = url.split_once("://")?;
        let authority = rest.split('/').next().unwrap_or("");
        Some(format!("{scheme}://{authority}"))
    };
    origin(base_url) == origin(cloud_base)
}

/// Offline settings validation + normalization (TS `prepare*Connection`
/// minus the live probes and DNS pinning, which need the network):
/// mode must be cloud/local where applicable, secrets must clear the
/// 8-char floor, local mode needs a base URL, and supermemory local
/// mode refuses the cloud URL. Returns `(settings, credentials)` to save.
pub fn prepare_memory_connection(
    id: &str,
    settings: &MemorySettings,
    credentials: &MemorySettings,
) -> Result<(MemorySettings, MemorySettings), String> {
    match id {
        "supermemory" | "honcho" | "hindsight" => {
            let mode = setting(settings, "mode");
            if mode != "cloud" && mode != "local" {
                return Err("mode must be cloud or local".to_string());
            }
            let cloud_base = match id {
                "supermemory" => SUPERMEMORY_CLOUD_BASE_URL,
                "honcho" => HONCHO_CLOUD_BASE_URL,
                _ => HINDSIGHT_CLOUD_BASE_URL,
            };
            // Hindsight self-hosted runs without authentication by default.
            let key_required = !(id == "hindsight" && mode == "local");
            let api_key = if key_required {
                let key = required_value(credentials, "apiKey")?;
                check_secret_len("apiKey", &key)?;
                key
            } else {
                setting(credentials, "apiKey").trim().to_string()
            };
            let base_url = if mode == "cloud" {
                cloud_base.to_string()
            } else {
                let base = required_value(settings, "baseUrl")?;
                if id == "supermemory" && is_cloud_origin(&base, cloud_base) {
                    return Err("Local mode cannot use the Supermemory Cloud URL.".to_string());
                }
                base
            };
            let mut out_settings = MemorySettings::new();
            out_settings.insert("mode".to_string(), mode.to_string());
            out_settings.insert("baseUrl".to_string(), base_url);
            if mode == "local" && local_service_trust(settings) == "public" {
                out_settings.insert("endpointTrust".to_string(), "public".to_string());
            }
            let mut out_credentials = MemorySettings::new();
            if !api_key.is_empty() {
                out_credentials.insert("apiKey".to_string(), api_key);
            }
            Ok((out_settings, out_credentials))
        }
        "serenity" => {
            let endpoint_raw = required_value(settings, "endpoint")?;
            let endpoint = normalize_serenity_endpoint(&endpoint_raw)?;
            let token = required_value(credentials, "token")?;
            check_secret_len("token", &token)?;
            let mut out_settings = MemorySettings::new();
            out_settings.insert("endpoint".to_string(), endpoint);
            for key in ["brainLabel", "allowWrites", "endpointTrust"] {
                if settings.contains_key(key) {
                    out_settings.insert(key.to_string(), setting(settings, key).to_string());
                }
            }
            Ok((
                out_settings,
                MemorySettings::from([("token".to_string(), token)]),
            ))
        }
        "mnemoverse" => {
            let api_key = required_value(credentials, "apiKey")?;
            check_secret_len("apiKey", &api_key)?;
            Ok((
                MemorySettings::new(),
                MemorySettings::from([("apiKey".to_string(), api_key)]),
            ))
        }
        other => Err(format!("Unknown memory provider: {other}")),
    }
}

/// A created memory provider. The AFIT trait is not dyn-compatible, so
/// creation returns this enum (mirroring `computer_providers`).
/// Live variants land with the HTTP transport; the emulator is explicit.
#[derive(Debug)]
pub enum CreatedMemoryProvider {
    /// In-memory emulator twin ([`FakeSemanticMemoryProvider`]).
    Emulator(Arc<FakeSemanticMemoryProvider>),
}

impl SemanticMemoryProvider for CreatedMemoryProvider {
    fn describe(&self) -> AdapterDescriptor<SemanticMemoryCapabilities> {
        match self {
            CreatedMemoryProvider::Emulator(fake) => fake.describe(),
        }
    }

    async fn recall(
        &self,
        request: &SemanticMemoryRecallRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<Vec<SemanticMemoryResult>> {
        match self {
            CreatedMemoryProvider::Emulator(fake) => fake.recall(request, context).await,
        }
    }

    async fn save(
        &self,
        request: &SemanticMemorySaveRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<()> {
        match self {
            CreatedMemoryProvider::Emulator(fake) => fake.save(request, context).await,
        }
    }

    async fn purge_history(
        &self,
        request: &SemanticMemoryPurgeHistoryRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<()> {
        match self {
            CreatedMemoryProvider::Emulator(fake) => fake.purge_history(request, context).await,
        }
    }

    async fn forget(
        &self,
        request: &SemanticMemoryForgetRequest,
        context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<SemanticMemoryForgetResult>> {
        match self {
            CreatedMemoryProvider::Emulator(fake) => fake.forget(request, context).await,
        }
    }
}

/// Explicit emulator construction for a known provider id.
pub fn create_emulator_memory_provider(id: &str) -> Result<CreatedMemoryProvider, String> {
    if known_memory_provider(id).is_none() {
        return Err(format!("Unknown memory provider: {id}"));
    }
    Ok(CreatedMemoryProvider::Emulator(Arc::new(
        FakeSemanticMemoryProvider::new(id),
    )))
}

/// TS `create(settings, credentials, connectionVersion)`. Settings are
/// validated offline first; the live providers are not ported yet, so
/// creation then fails closed — use [`create_emulator_memory_provider`]
/// or the HTTP builders until the live path lands.
pub fn create_memory_provider(
    id: &str,
    settings: &MemorySettings,
    credentials: &MemorySettings,
    _connection_version: Option<&str>,
) -> Result<CreatedMemoryProvider, String> {
    prepare_memory_connection(id, settings, credentials)?;
    Err(format!(
        "Live memory provider '{id}' is not ported yet; use create_emulator_memory_provider or the HTTP builders."
    ))
}

/// Emulator twin for every semantic provider: in-memory facts keyed by
/// the supermemory container tags (shared saves land in both the Space
/// and bot containers, history saves in their generation container).
/// Recall scoring is emulator-only: full-query substring hits score 1,
/// otherwise the fraction of query terms present. Deterministic ids
/// (`fake-memory-1`, …) so tests can assert on them.
#[derive(Debug)]
pub struct FakeSemanticMemoryProvider {
    provider_id: String,
    state: Arc<Mutex<FakeState>>,
}

#[derive(Debug, Default)]
struct FakeState {
    entries: Vec<FakeEntry>,
    next_id: u64,
}

#[derive(Debug, Clone)]
struct FakeEntry {
    id: String,
    entity: String,
    memory: String,
    generation: Option<i64>,
}

impl FakeSemanticMemoryProvider {
    pub fn new(provider_id: impl Into<String>) -> Self {
        Self {
            provider_id: provider_id.into(),
            state: Arc::new(Mutex::new(FakeState::default())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().expect("fake memory lock poisoned")
    }

    fn save_entities(request: &SemanticMemorySaveRequest, context: &AdapterContext) -> Vec<String> {
        match request.source {
            SemanticMemorySaveSource::Durable => supermemory_durable_container_tags(
                request.scope,
                &request.bot_id,
                &context.space_id,
            ),
            SemanticMemorySaveSource::History { generation } => {
                vec![supermemory_history_container_tag(
                    &request.bot_id,
                    generation,
                )]
            }
        }
    }
}

impl SemanticMemoryProvider for FakeSemanticMemoryProvider {
    fn describe(&self) -> AdapterDescriptor<SemanticMemoryCapabilities> {
        AdapterDescriptor {
            id: self.provider_id.clone(),
            contract_version: "1".to_string(),
            adapter_version: "0.1.0".to_string(),
            capabilities: SemanticMemoryCapabilities {
                recall: true,
                save: true,
                purge_history: true,
                shared_scope: true,
                recall_each_run: None,
                recall_on_request_only: None,
                purges_by_thread: None,
            },
        }
    }

    async fn recall(
        &self,
        request: &SemanticMemoryRecallRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<Vec<SemanticMemoryResult>> {
        if request.query.trim().is_empty() {
            return SemanticMemoryResponse::ok(Vec::new());
        }
        let entities = supermemory_recall_container_tags(
            request.scope,
            &request.bot_id,
            &context.space_id,
            request.history_generation,
        );
        let query_lower = request.query.to_lowercase();
        let terms: Vec<String> = query_lower.split_whitespace().map(str::to_string).collect();
        let state = self.lock();
        let mut scored: Vec<(f64, &FakeEntry)> = state
            .entries
            .iter()
            .filter(|entry| entities.contains(&entry.entity))
            .filter_map(|entry| {
                let memory_lower = entry.memory.to_lowercase();
                let score = if memory_lower.contains(&query_lower) {
                    1.0
                } else if terms.is_empty() {
                    0.0
                } else {
                    let hits = terms
                        .iter()
                        .filter(|term| memory_lower.contains(term.as_str()))
                        .count();
                    hits as f64 / terms.len() as f64
                };
                (score > 0.0).then_some((score, entry))
            })
            .collect();
        // Stable sort: best score first, insertion order breaks ties.
        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        let limit = request.limit.max(0) as usize;
        let mut results: Vec<SemanticMemoryResult> = Vec::new();
        for (score, entry) in scored {
            if results.len() >= limit {
                break;
            }
            // Same fact in two containers recalls once (best score wins).
            if let Some(existing) = results.iter_mut().find(|r| r.memory == entry.memory) {
                if score > existing.score {
                    existing.score = score;
                }
                continue;
            }
            results.push(SemanticMemoryResult {
                memory: entry.memory.clone(),
                score,
                updated_at: None,
                id: Some(entry.id.clone()),
                provenance: None,
                entity: entry.generation.is_none().then(|| entry.entity.clone()),
                external: None,
            });
        }
        SemanticMemoryResponse::ok(results)
    }

    async fn save(
        &self,
        request: &SemanticMemorySaveRequest,
        context: &AdapterContext,
    ) -> SemanticMemoryResponse<()> {
        let memory = request.content.trim().to_string();
        if memory.is_empty() {
            return SemanticMemoryResponse::err(
                "FakeSemanticMemoryProvider save skipped: memory content is empty.",
            );
        }
        let generation = match request.source {
            SemanticMemorySaveSource::Durable => None,
            SemanticMemorySaveSource::History { generation } => Some(generation),
        };
        let mut state = self.lock();
        for entity in Self::save_entities(request, context) {
            state.next_id += 1;
            let id = format!("fake-memory-{}", state.next_id);
            state.entries.push(FakeEntry {
                id,
                entity,
                memory: memory.clone(),
                generation,
            });
        }
        SemanticMemoryResponse::ok(())
    }

    async fn purge_history(
        &self,
        request: &SemanticMemoryPurgeHistoryRequest,
        _context: &AdapterContext,
    ) -> SemanticMemoryResponse<()> {
        let tags: Vec<String> = request
            .generations
            .iter()
            .map(|g| supermemory_history_container_tag(&request.bot_id, *g))
            .collect();
        let mut state = self.lock();
        state.entries.retain(|entry| !tags.contains(&entry.entity));
        SemanticMemoryResponse::ok(())
    }

    async fn forget(
        &self,
        request: &SemanticMemoryForgetRequest,
        context: &AdapterContext,
    ) -> Option<SemanticMemoryResponse<SemanticMemoryForgetResult>> {
        let id = request.id.trim().to_string();
        if id.is_empty() {
            return Some(SemanticMemoryResponse::err("id is required"));
        }
        let mut state = self.lock();
        let Some(entry) = state.entries.iter().find(|e| e.id == id).cloned() else {
            return Some(SemanticMemoryResponse::err(
                "No memory with that id was found in this bot's memory.",
            ));
        };
        if let Some(entity) = request.entity.as_deref()
            && entity != entry.entity
        {
            return Some(SemanticMemoryResponse::err(
                "That memory belongs to another bot or Space.",
            ));
        }
        let durable =
            supermemory_durable_container_tags(request.scope, &request.bot_id, &context.space_id);
        let memory = entry.memory.clone();
        state.entries.retain(|e| {
            e.id != id
                && !(e.memory == memory && durable.contains(&e.entity) && e.generation.is_none())
        });
        Some(SemanticMemoryResponse::ok(SemanticMemoryForgetResult {
            id,
            expired: true,
            reason: request.reason.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(pairs: &[(&str, &str)]) -> MemorySettings {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn ctx() -> AdapterContext {
        AdapterContext::new("op-1", "space-1", "user-1")
    }

    #[test]
    fn provider_order_matches_ts_and_unknown_is_none() {
        let defs = memory_provider_definitions();
        let ids: Vec<&str> = defs.iter().map(|d| d.id).collect();
        assert_eq!(
            ids,
            [
                "supermemory",
                "serenity",
                "honcho",
                "hindsight",
                "mnemoverse"
            ]
        );
        assert_eq!(MEMORY_PROVIDER_IDS, ids.as_slice());
        assert!(known_memory_provider("honcho").is_some());
        assert!(known_memory_provider("mem0").is_none());
    }

    #[test]
    fn supermemory_descriptor_fields_match_ts() {
        let def = known_memory_provider("supermemory").unwrap();
        assert_eq!(def.display_name, "Supermemory");
        let cloud_key = &def.fields[0];
        assert_eq!(cloud_key.key, "apiKey");
        assert_eq!(cloud_key.label, "Organization API key");
        assert_eq!(cloud_key.kind, MemorySettingsFieldKind::Secret);
        assert_eq!(cloud_key.placeholder.as_deref(), Some("sm_…"));
        assert_eq!(cloud_key.min_length, Some(8));
        assert_eq!(
            cloud_key.visible_when.as_ref().unwrap().equals.as_deref(),
            Some("cloud")
        );
        assert_eq!(def.fields[1].label, "Instance API key");
        let mode = def.fields.iter().find(|f| f.key == "mode").unwrap();
        assert_eq!(mode.default_value.as_deref(), Some("cloud"));
        assert_eq!(mode.scopes_secrets, Some(true));
        let view = def.descriptor();
        let v = serde_json::to_value(&view).unwrap();
        assert_eq!(v["displayName"], "Supermemory");
        assert_eq!(v["fields"][0]["visibleWhen"]["equals"], "cloud");
        assert_eq!(v["fields"][0]["minLength"], 8);
    }

    #[test]
    fn connection_labels_and_credential_targets() {
        let sm = known_memory_provider("supermemory").unwrap();
        assert_eq!(
            (sm.connection_label)(&settings(&[("mode", "cloud")])),
            "Supermemory Cloud"
        );
        assert_eq!(
            (sm.connection_label)(&settings(&[
                ("mode", "local"),
                ("baseUrl", "https://memory.example.test/")
            ])),
            "Self-hosted (https://memory.example.test/)"
        );
        assert_eq!(
            service_target(
                &settings(&[("mode", "local"), ("baseUrl", "https://h.test///")]),
                None
            ),
            "local https://h.test"
        );
        assert_eq!(
            service_target(&settings(&[("mode", "cloud")]), None),
            "cloud"
        );

        let honcho = known_memory_provider("honcho").unwrap();
        assert_eq!(
            (honcho.connection_label)(&settings(&[("workspaceId", "ws-1")])),
            "Honcho Cloud (ws-1)"
        );
        assert_eq!(
            (honcho.credential_target)(&settings(&[
                ("mode", "cloud"),
                ("workspaceId", " ws "),
                ("userPeerId", " peer "),
            ])),
            "[\"cloud\",\"ws\",\"peer\"]"
        );
        assert_eq!(honcho.kept_settings, ["reasoningLevel"]);

        let hindsight = known_memory_provider("hindsight").unwrap();
        assert_eq!(
            (hindsight.credential_target)(&settings(&[
                ("mode", "cloud"),
                ("recallBanks", "beta, alpha")
            ])),
            "[\"cloud\",[\"alpha\",\"beta\"]]"
        );

        let serenity = known_memory_provider("serenity").unwrap();
        assert_eq!(
            (serenity.connection_label)(&settings(&[
                ("brainLabel", " mine "),
                ("allowWrites", "true")
            ])),
            "mine, read/write"
        );
        assert_eq!(
            (serenity.connection_label)(&settings(&[])),
            "Serenity, recall only"
        );
        assert_eq!(
            (serenity.credential_target)(&settings(&[("endpoint", "https://h.test")])),
            "https://h.test/mcp"
        );
        assert_eq!(
            (serenity.credential_target)(&settings(&[("endpoint", "not a url")])),
            "not a url"
        );

        let mnemo = known_memory_provider("mnemoverse").unwrap();
        assert_eq!(
            (mnemo.credential_target)(&settings(&[("apiKey", "whatever123")])),
            MNEMOVERSE_BASE_URL
        );
        assert_eq!((mnemo.connection_label)(&settings(&[])), "Mnemoverse");
    }

    #[test]
    fn requires_private_endpoint_rules() {
        let sm = known_memory_provider("supermemory").unwrap();
        assert!((sm.requires_private_endpoint)(&settings(&[(
            "mode", "local"
        )])));
        assert!(!(sm.requires_private_endpoint)(&settings(&[
            ("mode", "local"),
            ("endpointTrust", "public")
        ])));
        assert!(!(sm.requires_private_endpoint)(&settings(&[(
            "mode", "cloud"
        )])));

        let honcho = known_memory_provider("honcho").unwrap();
        // Fails closed: an unknown mode needs the operator otherwise.
        assert!((honcho.requires_private_endpoint)(&settings(&[(
            "mode", "weird"
        )])));
        assert!(!(honcho.requires_private_endpoint)(&settings(&[])));

        let serenity = known_memory_provider("serenity").unwrap();
        assert!((serenity.requires_private_endpoint)(&settings(&[(
            "endpoint",
            "http://h.test"
        )])));
        assert!(!(serenity.requires_private_endpoint)(&settings(&[(
            "endpoint",
            "https://h.test"
        )])));
        assert!((serenity.requires_private_endpoint)(&settings(&[(
            "endpointTrust",
            "private"
        )])));

        let mnemo = known_memory_provider("mnemoverse").unwrap();
        assert!(!(mnemo.requires_private_endpoint)(&settings(&[])));
    }

    #[test]
    fn connection_identity_is_sha256_of_json_pair() {
        assert_eq!(
            memory_connection_identity(Some("v1"), SUPERMEMORY_CLOUD_BASE_URL).as_deref(),
            Some("b6eb6a3d054e0e64661dfe78238d89fc5ea83273eb107a46ec171fb0684aef5f")
        );
        assert_eq!(
            memory_connection_identity(None, SUPERMEMORY_CLOUD_BASE_URL),
            None
        );
    }

    #[test]
    fn hindsight_descriptor_toggles_and_defaults() {
        let def = known_memory_provider("hindsight").unwrap();
        let by_key = |key: &str| def.fields.iter().find(|f| f.key == key).unwrap();
        assert!(by_key("apiKey").required);
        assert_eq!(
            by_key("retainConversations").kind,
            MemorySettingsFieldKind::Toggle
        );
        assert_eq!(
            by_key("retainConversations").default_value.as_deref(),
            Some("true")
        );
        assert_eq!(
            by_key("skipUnrelated").default_value.as_deref(),
            Some("false")
        );
        assert_eq!(by_key("recallBudget").default_value.as_deref(), Some("mid"));
        assert_eq!(
            by_key("recallFacts").default_value.as_deref(),
            Some("false")
        );
        assert_eq!(by_key("recallBanks").kind, MemorySettingsFieldKind::List);
        let local_key = def.fields.get(1).unwrap();
        assert!(!local_key.required);
        let v = serde_json::to_value(def.fields.iter().find(|f| f.key == "autoRecall").unwrap())
            .unwrap();
        assert_eq!(v["default"], "true");
        assert_eq!(v["kind"], "toggle");
    }

    #[test]
    fn supermemory_shapes() {
        let config = SupermemoryConfig {
            base_url: SUPERMEMORY_CLOUD_BASE_URL.to_string(),
            api_key: "sm_test_key_123".to_string(),
        };
        let tags = supermemory_recall_container_tags(
            DurableMemoryScope::Shared,
            "bot-1",
            "space-1",
            Some(7),
        );
        assert_eq!(
            tags,
            [
                "rakazo:workspace:space-1",
                "rakazo:bot-1",
                "rakazo:bot-1:history:7"
            ]
        );
        let searches = supermemory_search_shapes(&config, "tea?", &tags, 99);
        assert_eq!(searches.len(), 3);
        assert_eq!(searches[0].method, "POST");
        assert_eq!(
            searches[0].url,
            "https://api.supermemory.ai/ns/rakazo%3Aworkspace%3Aspace-1/search"
        );
        assert_eq!(searches[0].body.as_ref().unwrap()["threshold"], 0.6);
        assert_eq!(searches[0].body.as_ref().unwrap()["limit"], 5);
        assert_eq!(searches[0].body.as_ref().unwrap()["searchMode"], "memories");
        assert_eq!(
            searches[0].headers[0],
            (
                "Authorization".to_string(),
                "Bearer sm_test_key_123".to_string()
            )
        );
        assert_eq!(supermemory_bounded_limit(0), 1);

        let saves = supermemory_save_shapes(&config, "  likes tea  ", &tags[..1]).unwrap();
        assert!(saves[0].url.ends_with("/document"));
        assert_eq!(saves[0].body.as_ref().unwrap()["content"], "likes tea");
        assert_eq!(saves[0].body.as_ref().unwrap()["dreaming"], "instant");
        assert_eq!(
            supermemory_save_shapes(&config, "   ", &tags[..1]).unwrap_err(),
            "Supermemory save skipped: memory content is empty."
        );
        let long = "x".repeat(10_050);
        let sliced = supermemory_save_shapes(&config, &long, &tags[..1]).unwrap();
        assert_eq!(
            sliced[0].body.as_ref().unwrap()["content"]
                .as_str()
                .unwrap()
                .len(),
            10_000
        );

        let purges = supermemory_purge_shapes(&config, "bot-1", &[2, 2, 3]);
        assert_eq!(purges.len(), 2);
        assert_eq!(purges[0].method, "DELETE");
        assert!(purges[0].url.contains("history%3A2"));

        let probe = supermemory_probe_shape(&config);
        assert_eq!(probe.method, "GET");
        assert!(probe.url.ends_with("/namespaces?limit=1"));
    }

    #[test]
    fn honcho_shapes() {
        let config = HonchoConfig::new(HONCHO_CLOUD_BASE_URL, "hch_key_123456");
        assert_eq!(honcho_resource_id("a b/c"), "a_b_c");
        assert_eq!(
            honcho_workspace_id(&settings(&[]), "space 1"),
            "rakazo-space_1"
        );
        assert_eq!(
            honcho_workspace_id(&settings(&[("workspaceId", " ws-1 ")]), "space-1"),
            "ws-1"
        );
        assert_eq!(
            honcho_recall_observers(DurableMemoryScope::Shared, "b1"),
            ["rakazo-shared", "bot-b1"]
        );
        assert_eq!(
            honcho_recall_observers(DurableMemoryScope::Isolated, "b1"),
            ["bot-b1"]
        );

        let query = honcho_conclusions_query_shape(
            &config,
            "ws-1",
            "what tea?",
            "bot-b1",
            "rakazo-shared",
            500,
        );
        assert_eq!(
            query.url,
            "https://api.honcho.dev/v3/workspaces/ws-1/conclusions/query"
        );
        assert_eq!(query.body.as_ref().unwrap()["top_k"], 100);
        assert_eq!(
            query.body.as_ref().unwrap()["filters"]["observer_id"],
            "bot-b1"
        );

        let save = honcho_create_conclusions_shape(
            &config,
            "ws-1",
            &[HonchoConclusion {
                content: "likes tea".to_string(),
                observer_id: "bot-b1".to_string(),
                observed_id: "rakazo-shared".to_string(),
            }],
        );
        assert!(save.url.ends_with("/v3/workspaces/ws-1/conclusions"));
        assert_eq!(
            save.body.as_ref().unwrap()["conclusions"][0]["content"],
            "likes tea"
        );

        let chat = honcho_peer_chat_shape(&config, "ws-1", "bot-b1", None, "q");
        assert!(chat.body.as_ref().unwrap().get("target").is_none());
        assert_eq!(chat.body.as_ref().unwrap()["stream"], false);
        let chat_targeted =
            honcho_peer_chat_shape(&config, "ws-1", "bot-b1", Some("rakazo-shared"), "q");
        assert_eq!(
            chat_targeted.body.as_ref().unwrap()["target"],
            "rakazo-shared"
        );

        let delete = honcho_delete_conclusion_shape(&config, "ws-1", "c 1");
        assert_eq!(delete.method, "DELETE");
        assert!(delete.url.ends_with("/conclusions/c%201"));
    }

    #[test]
    fn hindsight_shapes() {
        let config = HindsightConfig {
            base_url: HINDSIGHT_CLOUD_BASE_URL.to_string(),
            api_key: Some("hs_key_123456".to_string()),
        };
        let recall = hindsight_recall_shape(
            &config,
            "bank a",
            serde_json::json!({"query": "tea", "budget": "mid"}),
        );
        assert_eq!(
            recall.url,
            "https://api.hindsight.vectorize.io/v1/default/banks/bank%20a/memories/recall"
        );
        assert_eq!(recall.body.as_ref().unwrap()["budget"], "mid");
        let retain = hindsight_retain_shape(&config, "b1", serde_json::json!({"content": "x"}));
        assert!(retain.url.ends_with("/banks/b1/memories"));
        let list = hindsight_list_documents_by_tag_shape(&config, "b1", "thread:th 1");
        assert!(list.url.contains("tags_match=all_strict&limit=100"));
        assert!(list.url.contains("tags=thread%3Ath%201"));
        let delete = hindsight_delete_document_shape(&config, "b1", "doc-1");
        assert_eq!(delete.method, "DELETE");
        assert!(delete.url.ends_with("/documents/doc-1"));
        assert_eq!(parse_recall_banks(" a, ,b ,"), ["a", "b"]);
    }

    #[test]
    fn mnemoverse_shapes_and_domains() {
        let config = MnemoverseConfig {
            api_key: "mk_live_123456".to_string(),
        };
        let recall = mnemoverse_recall_shape(&config, "tea", "rakazo:bot:b1", 99.0);
        assert_eq!(recall.url, "https://core.mnemoverse.com/api/v1/memory/read");
        assert_eq!(recall.body.as_ref().unwrap()["top_k"], 20);
        assert_eq!(
            recall.headers,
            [("X-Api-Key".to_string(), "mk_live_123456".to_string())]
        );
        assert_eq!(mnemoverse_bounded_limit(f64::NAN), 5);
        assert_eq!(mnemoverse_bounded_limit(0.0), 1);
        assert_eq!(mnemoverse_bounded_limit(3.9), 3);

        let long_id = "b".repeat(200);
        let domain = mnemoverse_isolated_domain(&long_id);
        assert!(domain.starts_with("rakazo:bot:"));
        assert!(!domain.contains(&long_id));
        assert_eq!(domain.len(), "rakazo:bot:".len() + 64);
        assert_eq!(
            mnemoverse_recall_domains(DurableMemoryScope::Isolated, "b1", "s1"),
            ["rakazo:bot:b1"]
        );
        assert_eq!(
            mnemoverse_save_domain(DurableMemoryScope::Shared, "b1", "s1"),
            "rakazo:space:s1"
        );

        assert_eq!(
            mnemoverse_save_shape(&config, "  ", "d").unwrap_err(),
            "Mnemoverse save skipped: memory content is empty."
        );
        let overlong = "x".repeat(10_001);
        assert!(
            mnemoverse_save_shape(&config, &overlong, "d")
                .unwrap_err()
                .contains("longer than 10000 characters")
        );
        let save = mnemoverse_save_shape(&config, " likes tea ", "rakazo:bot:b1").unwrap();
        assert_eq!(save.body.as_ref().unwrap()["content"], "likes tea");
        let delete = mnemoverse_delete_atom_shape(&config, "atom 1");
        assert_eq!(delete.method, "DELETE");
        assert!(delete.url.ends_with("/memory/atoms/atom%201"));
    }

    #[test]
    fn serenity_shapes_and_sanitize() {
        assert_eq!(
            normalize_serenity_endpoint("https://serenity.sire.run").unwrap(),
            "https://serenity.sire.run/mcp"
        );
        assert_eq!(
            normalize_serenity_endpoint("https://h.test/mcp/").unwrap(),
            "https://h.test/mcp"
        );
        assert!(normalize_serenity_endpoint("ftp://h.test").is_err());
        assert!(normalize_serenity_endpoint("https://u:p@h.test").is_err());
        assert!(normalize_serenity_endpoint("https://h.test/?x=1").is_err());
        assert_eq!(
            sanitize_serenity_brain_label(" Personal "),
            "personal-4a0a339b"
        );
        assert_eq!(sanitize_serenity_brain_label("!!!"), "");
        assert_eq!(serenity_bot_entity("b1", ""), "rakazo-bot/b1");
        assert_eq!(
            serenity_bot_entity("b1", "Personal"),
            "rakazo-bot/personal-4a0a339b--b1"
        );
        assert_eq!(
            serenity_save_entity(DurableMemoryScope::Shared, "b1", "s1", ""),
            "rakazo-space/s1"
        );

        let config = SerenityConfig {
            endpoint: "https://h.test/mcp".to_string(),
            token: "sk_live_123456".to_string(),
            brain_label: String::new(),
            allow_writes: true,
        };
        let recall = serenity_recall_shape(&config, "rakazo-bot/b1");
        assert_eq!(recall.body.as_ref().unwrap()["method"], "tools/call");
        assert_eq!(recall.body.as_ref().unwrap()["params"]["name"], "recall");
        assert_eq!(
            recall.body.as_ref().unwrap()["params"]["arguments"]["limit"],
            100
        );
        assert!(recall.headers.contains(&(
            "Authorization".to_string(),
            "Bearer sk_live_123456".to_string()
        )));

        assert_eq!(
            serenity_remember_shape(&config, " ", "prov", None, None).unwrap_err(),
            "fact is required"
        );
        assert_eq!(
            serenity_remember_shape(&config, "fact", " ", None, None).unwrap_err(),
            "provenance is required"
        );
        let big = "x".repeat(4097);
        assert!(
            serenity_remember_shape(&config, &big, "prov", None, None)
                .unwrap_err()
                .contains("4096 bytes")
        );
        let key = serenity_remember_operation_key("run-1", "rakazo-bot/b1", " likes tea ");
        assert!(key.starts_with("rakazo:"));
        assert_eq!(key.len(), "rakazo:".len() + 48);
        let remember = serenity_remember_shape(
            &config,
            "likes tea",
            "chat",
            Some("rakazo-bot/b1"),
            Some(&key),
        )
        .unwrap();
        assert_eq!(
            remember.body.as_ref().unwrap()["params"]["arguments"]["operation_key"],
            key
        );
        let forget = serenity_forget_shape(&config, "f1", Some("  stale "));
        assert_eq!(
            forget.body.as_ref().unwrap()["params"]["arguments"]["reason"],
            "stale"
        );
    }

    #[test]
    fn prepare_validates_offline() {
        let sm_settings = settings(&[("mode", "cloud")]);
        assert_eq!(
            prepare_memory_connection(
                "supermemory",
                &sm_settings,
                &settings(&[("apiKey", "short")])
            )
            .unwrap_err(),
            "apiKey must contain at least 8 characters"
        );
        let (saved_settings, saved_creds) = prepare_memory_connection(
            "supermemory",
            &sm_settings,
            &settings(&[("apiKey", "sm_key_123456")]),
        )
        .unwrap();
        assert_eq!(saved_settings["baseUrl"], SUPERMEMORY_CLOUD_BASE_URL);
        assert_eq!(saved_creds["apiKey"], "sm_key_123456");

        assert_eq!(
            prepare_memory_connection(
                "supermemory",
                &settings(&[("mode", "local"), ("baseUrl", SUPERMEMORY_CLOUD_BASE_URL)]),
                &settings(&[("apiKey", "sm_key_123456")])
            )
            .unwrap_err(),
            "Local mode cannot use the Supermemory Cloud URL."
        );
        assert_eq!(
            prepare_memory_connection(
                "supermemory",
                &settings(&[("mode", "weird")]),
                &settings(&[])
            )
            .unwrap_err(),
            "mode must be cloud or local"
        );

        // Hindsight self-hosted needs no key; cloud does.
        let local = settings(&[("mode", "local"), ("baseUrl", "https://h.test")]);
        assert!(prepare_memory_connection("hindsight", &local, &settings(&[])).is_ok());
        assert_eq!(
            prepare_memory_connection("hindsight", &settings(&[("mode", "cloud")]), &settings(&[]))
                .unwrap_err(),
            "apiKey is required"
        );

        let (serenity_settings, _) = prepare_memory_connection(
            "serenity",
            &settings(&[("endpoint", "https://h.test")]),
            &settings(&[("token", "sk_live_123456")]),
        )
        .unwrap();
        assert_eq!(serenity_settings["endpoint"], "https://h.test/mcp");

        assert!(
            prepare_memory_connection(
                "mnemoverse",
                &settings(&[]),
                &settings(&[("apiKey", "mk_live_123456")])
            )
            .is_ok()
        );
        assert_eq!(
            prepare_memory_connection("nope", &settings(&[]), &settings(&[])).unwrap_err(),
            "Unknown memory provider: nope"
        );

        // create validates, then fails closed (live path not ported).
        let created = create_memory_provider(
            "supermemory",
            &sm_settings,
            &settings(&[("apiKey", "sm_key_123456")]),
            None,
        );
        assert!(created.unwrap_err().contains("not ported yet"));
        let invalid = create_memory_provider(
            "supermemory",
            &sm_settings,
            &settings(&[("apiKey", "short")]),
            None,
        );
        assert!(invalid.unwrap_err().contains("at least 8"));
    }

    #[tokio::test]
    async fn emulator_save_recall_purge_forget() {
        let provider = FakeSemanticMemoryProvider::new("supermemory");
        assert_eq!(provider.describe().id, "supermemory");
        let context = ctx();

        let empty_recall = provider
            .recall(
                &SemanticMemoryRecallRequest {
                    query: "  ".to_string(),
                    include_external: None,
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    history_generation: None,
                    limit: 5,
                },
                &context,
            )
            .await;
        assert_eq!(empty_recall, SemanticMemoryResponse::ok(Vec::new()));

        let blank_save = provider
            .save(
                &SemanticMemorySaveRequest {
                    content: "  ".to_string(),
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    source: SemanticMemorySaveSource::Durable,
                },
                &context,
            )
            .await;
        assert!(!blank_save.is_ok());

        provider
            .save(
                &SemanticMemorySaveRequest {
                    content: "User likes strong tea".to_string(),
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    source: SemanticMemorySaveSource::Durable,
                },
                &context,
            )
            .await;
        provider
            .save(
                &SemanticMemorySaveRequest {
                    content: "Discussed the summary generation".to_string(),
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    source: SemanticMemorySaveSource::History { generation: 3 },
                },
                &context,
            )
            .await;

        let recall = |query: &str, generation: Option<i64>| SemanticMemoryRecallRequest {
            query: query.to_string(),
            include_external: None,
            scope: DurableMemoryScope::Shared,
            bot_id: "bot-1".to_string(),
            history_generation: generation,
            limit: 5,
        };
        let SemanticMemoryResponse::Ok(hits) =
            provider.recall(&recall("strong tea", None), &context).await
        else {
            panic!("recall ok");
        };
        assert_eq!(hits.len(), 1, "same fact in two containers recalls once");
        assert_eq!(hits[0].score, 1.0);
        assert_eq!(hits[0].entity.as_deref(), Some("rakazo:workspace:space-1"));
        let cited_id = hits[0].id.clone().unwrap();

        // History is visible only with its generation, and purge removes it.
        let SemanticMemoryResponse::Ok(history_hits) = provider
            .recall(&recall("summary generation", Some(3)), &context)
            .await
        else {
            panic!("history recall ok");
        };
        assert_eq!(history_hits.len(), 1);
        assert_eq!(history_hits[0].entity, None, "history facts are not cited");
        provider
            .purge_history(
                &SemanticMemoryPurgeHistoryRequest {
                    bot_id: "bot-1".to_string(),
                    thread_id: "thread-1".to_string(),
                    generations: vec![3],
                },
                &context,
            )
            .await;
        let SemanticMemoryResponse::Ok(after_purge) = provider
            .recall(&recall("summary generation", Some(3)), &context)
            .await
        else {
            panic!("recall ok");
        };
        assert!(after_purge.is_empty());

        // Forget with the wrong entity is refused; the cited entity works.
        let wrong = provider
            .forget(
                &SemanticMemoryForgetRequest {
                    id: cited_id.clone(),
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    reason: None,
                    entity: Some("rakazo:bot-1".to_string()),
                },
                &context,
            )
            .await
            .unwrap();
        assert!(!wrong.is_ok());
        let forgotten = provider
            .forget(
                &SemanticMemoryForgetRequest {
                    id: cited_id,
                    scope: DurableMemoryScope::Shared,
                    bot_id: "bot-1".to_string(),
                    reason: Some("stale".to_string()),
                    entity: Some("rakazo:workspace:space-1".to_string()),
                },
                &context,
            )
            .await
            .unwrap();
        let SemanticMemoryResponse::Ok(receipt) = forgotten else {
            panic!("forget ok");
        };
        assert!(receipt.expired);
        assert_eq!(receipt.reason.as_deref(), Some("stale"));
        let SemanticMemoryResponse::Ok(after_forget) =
            provider.recall(&recall("strong tea", None), &context).await
        else {
            panic!("recall ok");
        };
        assert!(after_forget.is_empty(), "all copies forgotten");
    }
}
