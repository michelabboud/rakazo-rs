//! TS source: ~/projects/rakazo/packages/adapter-kit/src/messaging.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/messaging/telegram/telegram-messaging.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/messaging/whatsapp/whatsapp-messaging.ts
//! Sister template: ~/projects/nod-agents-rs/crates/nod-providers/src/telegram.rs (`secret_matches`, `utf16_len`)
//! Sister template: ~/projects/nod-agents-rs/crates/nod-providers/src/whatsapp.rs (`verify_challenge`, `signature_valid`, `thread_id`)
//!
//! Rust twin of the adapter-kit `MessagingSurface` shapes for two channels:
//! Telegram and WhatsApp (TWA). The TS originals own the wire contract and
//! win on any conflict; the nod templates supply the verification and
//! parsing patterns. Everything here is pure and offline: webhook
//! verification, inbound normalization to [`MessagingInboundMessage`], and
//! outbound payload builders. No provider is called from this module; the
//! emulator twins ([`EmulatorTelegramSurface`],
//! [`EmulatorWhatsAppSurface`]) record sends so tests and demos never touch
//! the network. Env names are unchanged from TS (`TELEGRAM_BOT_TOKEN`,
//! `TELEGRAM_WEBHOOK_SECRET_TOKEN`, `WHATSAPP_APP_SECRET`, …).

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Header Telegram sets on webhook posts (TS `@chat-adapter/telegram`).
pub const TELEGRAM_SECRET_HEADER: &str = "x-telegram-bot-api-secret-token";
/// Header Meta sets on WhatsApp webhook posts.
pub const WHATSAPP_SIGNATURE_HEADER: &str = "x-hub-signature-256";
/// Telegram text cap in UTF-16 units (TS `TELEGRAM_TEXT_LIMIT`).
pub const TELEGRAM_TEXT_LIMIT: usize = 4096;
/// Telegram photo cap (TS `TELEGRAM_PHOTO_MAX_BYTES`).
pub const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10_000_000;
/// Telegram upload cap (TS `TELEGRAM_UPLOAD_MAX_BYTES`).
pub const TELEGRAM_UPLOAD_MAX_BYTES: u64 = 50_000_000;
/// WhatsApp text cap (TS `whatsappOutbound` split limit).
pub const WHATSAPP_TEXT_LIMIT: usize = 4096;
/// WhatsApp customer-service window: 24 h in milliseconds (TS provider).
pub const WHATSAPP_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;
/// Meta error for a message outside the 24-hour window (TS 131047).
pub const WHATSAPP_REENGAGEMENT_REQUIRED: i64 = 131_047;

/// TS `MessagingReceipt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessagingReceipt {
    Typing,
    Reaction,
}

/// TS `MessagingCapabilities`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingCapabilities {
    pub direct: bool,
    pub groups: bool,
    pub receipt: Option<MessagingReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_only: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broadcast_reply: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_links: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_own_message: Option<bool>,
}

/// TS `MessagingOutbound` (the `split` callback becomes [`split_utf16`]
/// applied at [`MessagingOutbound::text_limit`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingOutbound {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<bool>,
    /// Largest single text payload, in UTF-16 units.
    pub text_limit: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_limit_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_ms: Option<i64>,
}

/// TS `MessagingPlatformDescriptor`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingPlatformDescriptor {
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outbound: Option<MessagingOutbound>,
    pub capabilities: MessagingCapabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
}

/// TS `MessagingSendRequest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagingSendRequest {
    pub thread_id: String,
    pub body: String,
    /// Stable key so retries of the same logical send dedupe upstream.
    pub idempotency_key: Option<String>,
    pub attachment: Option<MessagingOutboundAttachment>,
    pub broadcast_to_channel: Option<bool>,
}

/// TS `MessagingOutboundAttachment`: a file already read from the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessagingOutboundAttachment {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// TS `MessagingSendResult`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingSendResult {
    pub handle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
}

/// TS `TeamChatMessageKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TeamChatMessageKind {
    Direct,
    Mention,
    Ambient,
}

/// TS `MessagingInboundMessage` (attachments carry no fetch closure here;
/// bytes are fetched by the caller with platform credentials).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MessagingInboundMessage {
    #[serde(rename = "type")]
    pub message_type: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    pub handle: String,
    /// Provider-reported timestamp, epoch seconds (TS `sentAt` Date).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_at_secs: Option<i64>,
    pub thread_id: String,
    pub is_direct: bool,
    pub from: String,
    pub from_label: Option<String>,
    pub channel_name: Option<String>,
    #[serde(default)]
    pub participants: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departures: Option<Departures>,
    pub content: String,
    pub media_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions_bot: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<TeamChatMessageKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_thread_id: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_is_bot: Option<bool>,
    /// When the platform reported this group's roster, epoch
    /// seconds (TS `rosterAt`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster_at_secs: Option<i64>,
    /// The roster time at millisecond precision when the
    /// platform reports it that way (Sendblue `date_sent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roster_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<MessagingInboundAttachment>,
    /// Team-room workspace (TS `workspaceId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    /// Installation scope for workspace-mode platforms (TS
    /// `installationId`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_id: Option<String>,
    /// The conversation's key inside its workspace (TS
    /// `conversationKey`); scoped by the installation id
    /// once scoped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_space_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installation_bot_id: Option<String>,
}

/// One inbound attachment's metadata (TS
/// `MessagingInboundAttachment`; its fetch thunk becomes
/// `reference`, the platform locator the downloader in
/// `messaging_receive::files` resolves with the bot's
/// credentials: a Telegram file id or a Slack private URL).
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct MessagingInboundAttachment {
    pub name: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// TS `departures` on `MessagingInboundMessage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Departures {
    pub addresses: Vec<String>,
    pub bot_left: bool,
}

/// TS `MessagingOutboundStatus`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingOutboundStatus {
    #[serde(rename = "type")]
    pub status_type: String,
    pub provider: String,
    pub handle: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

/// TS `MessagingInboundEvent`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)] // Mirrors the TS union shape; the message stays inline.
pub enum MessagingInboundEvent {
    Message(MessagingInboundMessage),
    Status(MessagingOutboundStatus),
}

/// Surface failures. Live sending stays disabled in this module, so the
/// only send error is [`MessagingError::LiveDisabled`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MessagingError {
    #[error("live messaging send is not enabled; use payload builders or an emulator twin")]
    LiveDisabled,
    #[error("missing required messaging configuration: {0}")]
    MissingConfig(&'static str),
    #[error("invalid messaging configuration: {0}")]
    InvalidConfig(String),
}

/// Constant-time secret comparison (nod `secret_matches`).
pub fn secret_matches(actual: Option<&str>, expected: &str) -> bool {
    let Some(actual) = actual else { return false };
    let (actual, expected) = (actual.as_bytes(), expected.as_bytes());
    if actual.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (a, b) in actual.iter().zip(expected) {
        difference |= a ^ b;
    }
    difference == 0
}

/// JS string length in UTF-16 code units (nod `utf16_len`).
pub fn utf16_len(value: &str) -> usize {
    value.chars().map(char::len_utf16).sum()
}

/// HMAC-SHA256 (RFC 2104) over `key`/`message`, built on the `sha2` crate.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in key_block.iter().map(|b| b ^ 0x36) {
        inner.update([byte]);
    }
    inner.update(message);
    let inner_hash = inner.finalize();
    let mut outer = Sha256::new();
    for byte in key_block.iter().map(|b| b ^ 0x5c) {
        outer.update([byte]);
    }
    outer.update(inner_hash);
    outer.finalize().into()
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Splits `body` so every chunk fits `limit` UTF-16 units, never cutting a
/// surrogate pair. Empty input yields one empty chunk.
pub fn split_utf16(body: &str, limit: usize) -> Vec<String> {
    if limit == 0 {
        return vec![body.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0usize;
    for ch in body.chars() {
        let width = ch.len_utf16();
        if units > 0 && units + width > limit {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(ch);
        units += width;
    }
    chunks.push(current);
    chunks
}

/// Stable idempotency key for a logical send: the explicit key when given,
/// else the SHA-256 of `provider|thread|body` (hex).
pub fn idempotency_key(
    provider: &str,
    thread_id: &str,
    body: &str,
    explicit: Option<&str>,
) -> String {
    if let Some(key) = explicit.filter(|k| !k.trim().is_empty()) {
        return key.to_string();
    }
    let mut hasher = Sha256::new();
    hasher.update(provider.as_bytes());
    hasher.update(b"|");
    hasher.update(thread_id.as_bytes());
    hasher.update(b"|");
    hasher.update(body.as_bytes());
    hex_lower(&hasher.finalize())
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

fn as_record(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value.as_object()
}

fn string_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    map.get(key).and_then(Value::as_str).map(str::to_string)
}

fn int_field(map: &serde_json::Map<String, Value>, key: &str) -> Option<i64> {
    // Telegram/WhatsApp ids arrive as numbers or strings depending on field.
    match map.get(key) {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        Some(Value::String(s)) => s.trim().parse().ok(),
        _ => None,
    }
}

/// One messaging platform behind the chat surface (TS `MessagingPlatform`,
/// without the chat-sdk adapter: verification, normalization, and pure
/// payload building live here; transport does not).
pub trait MessagingSurface: Send + Sync {
    fn provider(&self) -> &str;
    fn descriptor(&self) -> MessagingPlatformDescriptor;
    /// Verifies a webhook POST. Headers are `(name, value)` pairs; names
    /// match case-insensitively. Fail closed on any doubt.
    fn verify_webhook(&self, headers: &[(String, String)], body: &[u8]) -> bool;
    /// Normalizes a verified webhook payload (or update) into events.
    fn normalize_inbound(&self, payload: &Value) -> Vec<MessagingInboundEvent>;
    /// Pure outbound payloads for one send request, in send order.
    fn build_payloads(&self, request: &MessagingSendRequest) -> Vec<Value>;
    /// Sends one logical message. Live surfaces return
    /// [`MessagingError::LiveDisabled`]; emulator twins record instead.
    fn send_to_thread(
        &self,
        request: &MessagingSendRequest,
    ) -> impl std::future::Future<Output = Result<MessagingSendResult, MessagingError>> + Send;
}

/// One extra Telegram bot (TS `TelegramBotCredentials`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelegramBotCredentials {
    pub name: String,
    pub bot_token: String,
    pub webhook_secret: String,
}

/// TS `telegramBotsFromEnv`: `TELEGRAM_BOT_TOKEN_<NAME>` plus
/// `TELEGRAM_WEBHOOK_SECRET_TOKEN_<NAME>`; a name with no secret is skipped.
pub fn telegram_bots_from_env(env: &HashMap<String, String>) -> Vec<TelegramBotCredentials> {
    let mut bots = Vec::new();
    for (key, value) in env {
        let Some(suffix) = key.strip_prefix("TELEGRAM_BOT_TOKEN_") else {
            continue;
        };
        if suffix.is_empty() || !suffix.chars().all(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let bot_token = value.trim();
        let webhook_secret = env
            .get(&format!("TELEGRAM_WEBHOOK_SECRET_TOKEN_{suffix}"))
            .map(|s| s.trim())
            .unwrap_or("");
        if bot_token.is_empty() || webhook_secret.is_empty() {
            continue;
        }
        bots.push(TelegramBotCredentials {
            name: suffix.to_lowercase(),
            bot_token: bot_token.to_string(),
            webhook_secret: webhook_secret.to_string(),
        });
    }
    bots.sort_by(|a, b| a.name.cmp(&b.name));
    bots
}

/// TS `telegramGroupsEnabled`: unset/blank/on/true/1 keep groups; off/false/0
/// turns them off; anything else is a startup error.
pub fn telegram_groups_enabled(setting: Option<&str>) -> Result<bool, MessagingError> {
    let value = setting.unwrap_or("").trim().to_lowercase();
    match value.as_str() {
        "" | "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        _ => Err(MessagingError::InvalidConfig(
            "TELEGRAM_GROUPS must be on or off".to_string(),
        )),
    }
}

/// TS `telegramLinkAddress`: a validated `@username`, else `None`.
pub fn telegram_link_address(username: Option<&str>) -> Option<String> {
    let name = username?.trim().trim_start_matches('@');
    let valid = name.len() >= 5
        && name.len() <= 32
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| format!("@{name}"))
}

/// Telegram surface configuration (TS `telegramPlatform` inputs).
#[derive(Clone, Debug)]
pub struct TelegramSurface {
    pub provider: String,
    pub bot_token: String,
    pub webhook_secret: String,
    pub groups_enabled: bool,
    /// Numeric bot user id, when known (departure detection).
    pub bot_user_id: Option<String>,
    /// Bot username without `@`, for mention detection.
    pub bot_username: Option<String>,
}

impl TelegramSurface {
    /// Both token and secret are required (TS): without the secret the
    /// webhook would accept unsigned posts.
    pub fn new(
        provider: impl Into<String>,
        bot_token: impl Into<String>,
        webhook_secret: impl Into<String>,
        groups_enabled: bool,
    ) -> Result<Self, MessagingError> {
        let bot_token = bot_token.into();
        let webhook_secret = webhook_secret.into();
        if bot_token.trim().is_empty() {
            return Err(MessagingError::MissingConfig("TELEGRAM_BOT_TOKEN"));
        }
        if webhook_secret.trim().is_empty() {
            return Err(MessagingError::MissingConfig(
                "TELEGRAM_WEBHOOK_SECRET_TOKEN",
            ));
        }
        Ok(Self {
            provider: provider.into(),
            bot_token,
            webhook_secret,
            groups_enabled,
            bot_user_id: None,
            bot_username: None,
        })
    }

    /// Builds the default bot from `TELEGRAM_BOT_TOKEN` /
    /// `TELEGRAM_WEBHOOK_SECRET_TOKEN` / `TELEGRAM_GROUPS`.
    pub fn from_env(env: &HashMap<String, String>) -> Result<Self, MessagingError> {
        let token = env
            .get("TELEGRAM_BOT_TOKEN")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let secret = env
            .get("TELEGRAM_WEBHOOK_SECRET_TOKEN")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let groups = telegram_groups_enabled(env.get("TELEGRAM_GROUPS").map(String::as_str))?;
        Self::new("telegram", token, secret, groups)
    }

    /// TS `redeliveryKeys`: claim scope is the SHA-256 of the bot user id.
    pub fn redelivery_key(&self, payload: &Value) -> Option<String> {
        let bot_user_id = self.bot_user_id.as_deref()?;
        let update_id = as_record(payload).and_then(|m| int_field(m, "update_id"))?;
        let scope = hex_lower(&Sha256::digest(bot_user_id.as_bytes()));
        Some(format!("telegram:webhook-update:{scope}:{update_id}"))
    }
}

const TELEGRAM_PHOTO_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];

pub(crate) fn telegram_media_file_id(message: &serde_json::Map<String, Value>) -> Option<String> {
    if let Some(photos) = message.get("photo").and_then(Value::as_array)
        && let Some(last) = photos.last()
        && let Some(id) = as_record(last).and_then(|m| string_field(m, "file_id"))
    {
        return Some(id);
    }
    for key in ["document", "sticker", "voice", "audio", "video"] {
        if let Some(id) = message
            .get(key)
            .and_then(as_record)
            .and_then(|m| string_field(m, "file_id"))
        {
            return Some(id);
        }
    }
    None
}

pub(crate) fn telegram_thread_id(chat_id: i64, message: &serde_json::Map<String, Value>) -> String {
    // Forum topics are their own conversation (TS `telegramGroupThreadId`).
    if message.get("is_topic_message") == Some(&Value::Bool(true))
        && let Some(topic) = int_field(message, "message_thread_id")
    {
        return format!("telegram:{chat_id}:{topic}");
    }
    format!("telegram:{chat_id}")
}

impl MessagingSurface for TelegramSurface {
    fn provider(&self) -> &str {
        &self.provider
    }

    fn descriptor(&self) -> MessagingPlatformDescriptor {
        MessagingPlatformDescriptor {
            provider: self.provider.clone(),
            outbound: Some(MessagingOutbound {
                markdown: Some(true),
                text_limit: TELEGRAM_TEXT_LIMIT,
                attachment_limit_bytes: Some(TELEGRAM_UPLOAD_MAX_BYTES),
                window_ms: None,
            }),
            capabilities: MessagingCapabilities {
                direct: true,
                groups: self.groups_enabled,
                receipt: None,
                files: Some(true),
                reply_only: None,
                broadcast_reply: None,
                message_links: None,
                delete_own_message: None,
            },
            address: self
                .bot_username
                .as_deref()
                .and_then(|u| telegram_link_address(Some(u))),
        }
    }

    fn verify_webhook(&self, headers: &[(String, String)], _body: &[u8]) -> bool {
        // Fail closed: no configured secret means no post is accepted.
        if self.webhook_secret.trim().is_empty() {
            return false;
        }
        secret_matches(
            header_value(headers, TELEGRAM_SECRET_HEADER),
            &self.webhook_secret,
        )
    }

    fn normalize_inbound(&self, payload: &Value) -> Vec<MessagingInboundEvent> {
        let root = match as_record(payload) {
            Some(map) => map,
            None => return Vec::new(),
        };
        let message = root.get("message").and_then(as_record).unwrap_or(root);
        let (Some(message_id), Some(chat)) = (
            int_field(message, "message_id"),
            message.get("chat").and_then(as_record),
        ) else {
            return Vec::new();
        };
        let chat_type = string_field(chat, "type").unwrap_or_default();
        // TS never accepts channel chats; groups off leaves direct only.
        if chat_type == "channel" || (chat_type != "private" && !self.groups_enabled) {
            return Vec::new();
        }
        let chat_id = int_field(chat, "id").unwrap_or(0);
        let from = message.get("from").and_then(as_record);
        let from_id = from.and_then(|m| int_field(m, "id"));
        let sender_is_bot = from
            .and_then(|m| m.get("is_bot"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let from_label = from.and_then(|m| {
            string_field(m, "username")
                .map(|u| format!("@{u}"))
                .or_else(|| {
                    let first = string_field(m, "first_name").unwrap_or_default();
                    let last = string_field(m, "last_name").unwrap_or_default();
                    let label = format!("{first} {last}").trim().to_string();
                    (!label.is_empty()).then_some(label)
                })
        });
        let content = string_field(message, "text")
            .or_else(|| string_field(message, "caption"))
            .unwrap_or_default();
        let mentions_bot = self.bot_username.as_ref().is_some_and(|name| {
            content.contains(&format!("@{name}"))
                || message
                    .get("entities")
                    .and_then(Value::as_array)
                    .is_some_and(|entities| {
                        entities.iter().any(|e| {
                            as_record(e).is_some_and(|ent| {
                                string_field(ent, "type").as_deref() == Some("mention")
                            })
                        })
                    })
        });
        let is_direct = chat_type == "private";
        let departures = message
            .get("left_chat_member")
            .and_then(as_record)
            .and_then(|m| {
                int_field(m, "id").map(|id| {
                    let addresses = id.to_string();
                    if self.bot_user_id.as_deref() == Some(addresses.as_str()) {
                        Departures {
                            addresses: Vec::new(),
                            bot_left: true,
                        }
                    } else {
                        Departures {
                            addresses: vec![addresses],
                            bot_left: false,
                        }
                    }
                })
            });
        vec![MessagingInboundEvent::Message(MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: self.provider.clone(),
            transport: None,
            handle: message_id.to_string(),
            sent_at_secs: int_field(message, "date").filter(|d| *d > 0),
            thread_id: telegram_thread_id(chat_id, message),
            is_direct,
            from: from_id.map(|id| id.to_string()).unwrap_or_default(),
            from_label,
            channel_name: string_field(chat, "title"),
            participants: Vec::new(),
            departures,
            content,
            media_url: telegram_media_file_id(message),
            mentions_bot: mentions_bot.then_some(true),
            kind: Some(if is_direct {
                TeamChatMessageKind::Direct
            } else if mentions_bot {
                TeamChatMessageKind::Mention
            } else {
                TeamChatMessageKind::Ambient
            }),
            reply_thread_id: None,
            sender_is_bot: sender_is_bot.then_some(true),
            roster_at_secs: None,
            attachments: Vec::new(),
            ..Default::default()
        })]
    }

    fn build_payloads(&self, request: &MessagingSendRequest) -> Vec<Value> {
        let mut parts = request.thread_id.split(':');
        let _provider = parts.next();
        let chat_id = parts.next().unwrap_or("");
        let topic = parts.next();
        let chunks = split_utf16(&request.body, TELEGRAM_TEXT_LIMIT);
        let mut payloads = Vec::new();
        if let Some(attachment) = &request.attachment {
            let is_photo = TELEGRAM_PHOTO_TYPES.contains(&attachment.mime_type.as_str())
                && (attachment.data.len() as u64) <= TELEGRAM_PHOTO_MAX_BYTES;
            let (method, field) = if is_photo {
                ("sendPhoto", "photo")
            } else {
                ("sendDocument", "document")
            };
            let mut payload = json!({
                "method": method,
                "chat_id": chat_id,
                field: attachment.name,
            });
            if let Some(topic) = topic {
                payload["message_thread_id"] = json!(topic);
            }
            if !request.body.is_empty() {
                let caption: String = chunks.first().cloned().unwrap_or_default();
                payload["caption"] = json!(caption.chars().take(1024).collect::<String>());
            }
            payloads.push(payload);
            return payloads;
        }
        for chunk in chunks {
            let mut payload = json!({
                "method": "sendMessage",
                "chat_id": chat_id,
                "text": chunk,
            });
            if let Some(topic) = topic {
                payload["message_thread_id"] = json!(topic);
            }
            payloads.push(payload);
        }
        payloads
    }

    async fn send_to_thread(
        &self,
        _request: &MessagingSendRequest,
    ) -> Result<MessagingSendResult, MessagingError> {
        Err(MessagingError::LiveDisabled)
    }
}

/// GET verification handshake (nod `verify_challenge`): returns the
/// challenge to echo when `hub.mode=subscribe` and the presented
/// `hub.verify_token` matches in constant time.
pub fn whatsapp_verify_challenge(
    query: &serde_json::Map<String, Value>,
    expected_token: &str,
) -> Result<String, String> {
    let invalid = || "Invalid webhook.".to_string();
    if string_field(query, "hub.mode").as_deref() != Some("subscribe") {
        return Err(invalid());
    }
    if !secret_matches(
        query.get("hub.verify_token").and_then(Value::as_str),
        expected_token,
    ) {
        return Err(invalid());
    }
    let challenge = string_field(query, "hub.challenge").ok_or_else(invalid)?;
    if challenge.is_empty()
        || challenge.len() > 256
        || !challenge.chars().all(|c| c.is_ascii_digit())
    {
        return Err(invalid());
    }
    Ok(challenge)
}

/// `x-hub-signature-256` check (nod `signature_valid`): HMAC-SHA256 over
/// the raw body, formatted `sha256=<hex>`, compared in constant time.
pub fn whatsapp_signature_valid(
    body: &[u8],
    signature_header: Option<&str>,
    app_secret: &str,
) -> bool {
    let expected = format!(
        "sha256={}",
        hex_lower(&hmac_sha256(app_secret.as_bytes(), body))
    );
    secret_matches(signature_header, &expected)
}

/// WhatsApp surface configuration (TS `whatsappMessaging` inputs).
#[derive(Clone, Debug)]
pub struct WhatsAppSurface {
    pub access_token: String,
    pub phone_number_id: String,
    pub app_secret: String,
    pub verify_token: String,
    pub api_base_url: String,
}

impl WhatsAppSurface {
    pub fn new(
        access_token: impl Into<String>,
        phone_number_id: impl Into<String>,
        app_secret: impl Into<String>,
        verify_token: impl Into<String>,
    ) -> Result<Self, MessagingError> {
        let fields = [
            ("WHATSAPP_ACCESS_TOKEN", access_token.into()),
            ("WHATSAPP_PHONE_NUMBER_ID", phone_number_id.into()),
            ("WHATSAPP_APP_SECRET", app_secret.into()),
            ("WHATSAPP_VERIFY_TOKEN", verify_token.into()),
        ];
        for (name, value) in &fields {
            if value.trim().is_empty() {
                return Err(MessagingError::MissingConfig(match *name {
                    "WHATSAPP_ACCESS_TOKEN" => "WHATSAPP_ACCESS_TOKEN",
                    "WHATSAPP_PHONE_NUMBER_ID" => "WHATSAPP_PHONE_NUMBER_ID",
                    "WHATSAPP_APP_SECRET" => "WHATSAPP_APP_SECRET",
                    _ => "WHATSAPP_VERIFY_TOKEN",
                }));
            }
        }
        let mut values = fields.into_iter().map(|(_, v)| v);
        Ok(Self {
            access_token: values.next().unwrap_or_default(),
            phone_number_id: values.next().unwrap_or_default(),
            app_secret: values.next().unwrap_or_default(),
            verify_token: values.next().unwrap_or_default(),
            api_base_url: "https://graph.facebook.com/v21.0".to_string(),
        })
    }

    /// Builds from `WHATSAPP_ACCESS_TOKEN`, `WHATSAPP_PHONE_NUMBER_ID`,
    /// `WHATSAPP_APP_SECRET`, `WHATSAPP_VERIFY_TOKEN` (+ optional
    /// `WHATSAPP_API_URL`).
    pub fn from_env(env: &HashMap<String, String>) -> Result<Self, MessagingError> {
        let get = |key: &str| {
            env.get(key)
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let mut surface = Self::new(
            get("WHATSAPP_ACCESS_TOKEN"),
            get("WHATSAPP_PHONE_NUMBER_ID"),
            get("WHATSAPP_APP_SECRET"),
            get("WHATSAPP_VERIFY_TOKEN"),
        )?;
        let api_url = get("WHATSAPP_API_URL");
        if !api_url.is_empty() {
            surface.api_base_url = api_url;
        }
        Ok(surface)
    }

    /// Graph API messages endpoint for this phone number id.
    pub fn messages_url(&self) -> String {
        format!(
            "{}/{}/messages",
            self.api_base_url.trim_end_matches('/'),
            self.phone_number_id
        )
    }
}

impl MessagingSurface for WhatsAppSurface {
    fn provider(&self) -> &str {
        "whatsapp"
    }

    fn descriptor(&self) -> MessagingPlatformDescriptor {
        MessagingPlatformDescriptor {
            provider: "whatsapp".to_string(),
            outbound: Some(MessagingOutbound {
                markdown: Some(true),
                text_limit: WHATSAPP_TEXT_LIMIT,
                attachment_limit_bytes: None,
                window_ms: Some(WHATSAPP_WINDOW_MS),
            }),
            capabilities: MessagingCapabilities {
                direct: true,
                groups: false,
                receipt: None,
                files: Some(true),
                reply_only: None,
                broadcast_reply: None,
                message_links: None,
                delete_own_message: None,
            },
            address: None,
        }
    }

    fn verify_webhook(&self, headers: &[(String, String)], body: &[u8]) -> bool {
        if self.app_secret.trim().is_empty() {
            return false;
        }
        whatsapp_signature_valid(
            body,
            header_value(headers, WHATSAPP_SIGNATURE_HEADER),
            &self.app_secret,
        )
    }

    fn normalize_inbound(&self, payload: &Value) -> Vec<MessagingInboundEvent> {
        let mut events = Vec::new();
        let entries = payload
            .get("entry")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for entry in &entries {
            let changes = entry
                .get("changes")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for change in &changes {
                let Some(value) = change.get("value").and_then(as_record) else {
                    continue;
                };
                if let Some(messages) = value.get("messages").and_then(Value::as_array) {
                    for message in messages {
                        let Some(msg) = as_record(message) else {
                            continue;
                        };
                        let (Some(handle), Some(from)) =
                            (string_field(msg, "id"), string_field(msg, "from"))
                        else {
                            continue;
                        };
                        let kind = string_field(msg, "type").unwrap_or_default();
                        let body_obj = msg.get(kind.as_str()).and_then(as_record);
                        let content = body_obj
                            .and_then(|m| string_field(m, "body"))
                            .or_else(|| body_obj.and_then(|m| string_field(m, "caption")))
                            .unwrap_or_default();
                        let media_url = body_obj
                            .and_then(|m| string_field(m, "id"))
                            .filter(|_| kind != "text");
                        events.push(MessagingInboundEvent::Message(MessagingInboundMessage {
                            message_type: "message".to_string(),
                            provider: "whatsapp".to_string(),
                            transport: None,
                            handle,
                            sent_at_secs: string_field(msg, "timestamp")
                                .and_then(|t| t.trim().parse().ok()),
                            thread_id: format!("whatsapp:{from}"),
                            is_direct: true,
                            from_label: None,
                            from,
                            channel_name: None,
                            participants: Vec::new(),
                            departures: None,
                            content,
                            media_url,
                            mentions_bot: None,
                            kind: Some(TeamChatMessageKind::Direct),
                            reply_thread_id: None,
                            sender_is_bot: None,
                            roster_at_secs: None,
                            attachments: Vec::new(),
                            ..Default::default()
                        }));
                    }
                }
                // TS `parseWhatsAppStatuses`: status uppercased, id+status required.
                if let Some(statuses) = value.get("statuses").and_then(Value::as_array) {
                    for item in statuses {
                        let Some(record) = as_record(item) else {
                            continue;
                        };
                        let (Some(handle), Some(status)) = (
                            string_field(record, "id").filter(|s| !s.is_empty()),
                            string_field(record, "status").filter(|s| !s.is_empty()),
                        ) else {
                            continue;
                        };
                        events.push(MessagingInboundEvent::Status(MessagingOutboundStatus {
                            status_type: "status".to_string(),
                            provider: "whatsapp".to_string(),
                            handle,
                            status: status.to_uppercase(),
                            transport: None,
                            error_code: record
                                .get("errors")
                                .and_then(Value::as_array)
                                .and_then(|e| e.first())
                                .and_then(as_record)
                                .and_then(|e| int_field(e, "code"))
                                .map(|c| c.to_string()),
                        }));
                    }
                }
            }
        }
        events
    }

    fn build_payloads(&self, request: &MessagingSendRequest) -> Vec<Value> {
        let to = request
            .thread_id
            .strip_prefix("whatsapp:")
            .unwrap_or(&request.thread_id);
        if let Some(attachment) = &request.attachment {
            let (kind, field) = if attachment.mime_type.starts_with("image/") {
                ("image", "image")
            } else {
                ("document", "document")
            };
            let mut media = json!({ "link": attachment.name });
            if !request.body.is_empty() {
                media["caption"] = json!(request.body);
            }
            return vec![json!({
                "method": "messages",
                "messaging_product": "whatsapp",
                "to": to,
                "type": kind,
                field: media,
            })];
        }
        split_utf16(&request.body, WHATSAPP_TEXT_LIMIT)
            .into_iter()
            .map(|chunk| {
                json!({
                    "method": "messages",
                    "messaging_product": "whatsapp",
                    "to": to,
                    "type": "text",
                    "text": { "body": chunk },
                })
            })
            .collect()
    }

    async fn send_to_thread(
        &self,
        _request: &MessagingSendRequest,
    ) -> Result<MessagingSendResult, MessagingError> {
        Err(MessagingError::LiveDisabled)
    }
}

/// One send recorded by an emulator twin.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordedSend {
    pub idempotency_key: String,
    pub thread_id: String,
    pub payloads: Vec<Value>,
    pub handle: String,
}

/// Shared emulator core: records sends and dedupes retries by
/// idempotency key, returning the first handle for a repeated key.
#[derive(Default)]
pub struct EmulatorCore {
    sent: Mutex<Vec<RecordedSend>>,
    handles: Mutex<HashMap<String, String>>,
    counter: Mutex<u64>,
}

impl EmulatorCore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn recorded(&self) -> Vec<RecordedSend> {
        self.sent.lock().expect("emulator lock poisoned").clone()
    }

    fn record(
        &self,
        provider: &str,
        request: &MessagingSendRequest,
        payloads: Vec<Value>,
    ) -> MessagingSendResult {
        let key = idempotency_key(
            provider,
            &request.thread_id,
            &request.body,
            request.idempotency_key.as_deref(),
        );
        if let Some(handle) = self
            .handles
            .lock()
            .expect("emulator lock poisoned")
            .get(&key)
        {
            return MessagingSendResult {
                handle: handle.clone(),
                transport: None,
            };
        }
        let mut counter = self.counter.lock().expect("emulator lock poisoned");
        *counter += 1;
        let handle = format!("{provider}-emulated-{}", *counter);
        self.handles
            .lock()
            .expect("emulator lock poisoned")
            .insert(key.clone(), handle.clone());
        self.sent
            .lock()
            .expect("emulator lock poisoned")
            .push(RecordedSend {
                idempotency_key: key,
                thread_id: request.thread_id.clone(),
                payloads,
                handle: handle.clone(),
            });
        MessagingSendResult {
            handle,
            transport: None,
        }
    }
}

/// Emulator twin for [`TelegramSurface`]: verification, normalization,
/// and payload building delegate; sends record instead of transmitting.
pub struct EmulatorTelegramSurface {
    pub inner: TelegramSurface,
    core: EmulatorCore,
}

impl EmulatorTelegramSurface {
    pub fn new(inner: TelegramSurface) -> Self {
        Self {
            inner,
            core: EmulatorCore::new(),
        }
    }

    pub fn recorded(&self) -> Vec<RecordedSend> {
        self.core.recorded()
    }
}

impl MessagingSurface for EmulatorTelegramSurface {
    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn descriptor(&self) -> MessagingPlatformDescriptor {
        self.inner.descriptor()
    }

    fn verify_webhook(&self, headers: &[(String, String)], body: &[u8]) -> bool {
        self.inner.verify_webhook(headers, body)
    }

    fn normalize_inbound(&self, payload: &Value) -> Vec<MessagingInboundEvent> {
        self.inner.normalize_inbound(payload)
    }

    fn build_payloads(&self, request: &MessagingSendRequest) -> Vec<Value> {
        self.inner.build_payloads(request)
    }

    async fn send_to_thread(
        &self,
        request: &MessagingSendRequest,
    ) -> Result<MessagingSendResult, MessagingError> {
        let payloads = self.inner.build_payloads(request);
        Ok(self.core.record(self.inner.provider(), request, payloads))
    }
}

/// Emulator twin for [`WhatsAppSurface`]: same delegation, recorded sends.
pub struct EmulatorWhatsAppSurface {
    pub inner: WhatsAppSurface,
    core: EmulatorCore,
}

impl EmulatorWhatsAppSurface {
    pub fn new(inner: WhatsAppSurface) -> Self {
        Self {
            inner,
            core: EmulatorCore::new(),
        }
    }

    pub fn recorded(&self) -> Vec<RecordedSend> {
        self.core.recorded()
    }
}

impl MessagingSurface for EmulatorWhatsAppSurface {
    fn provider(&self) -> &str {
        self.inner.provider()
    }

    fn descriptor(&self) -> MessagingPlatformDescriptor {
        self.inner.descriptor()
    }

    fn verify_webhook(&self, headers: &[(String, String)], body: &[u8]) -> bool {
        self.inner.verify_webhook(headers, body)
    }

    fn normalize_inbound(&self, payload: &Value) -> Vec<MessagingInboundEvent> {
        self.inner.normalize_inbound(payload)
    }

    fn build_payloads(&self, request: &MessagingSendRequest) -> Vec<Value> {
        self.inner.build_payloads(request)
    }

    async fn send_to_thread(
        &self,
        request: &MessagingSendRequest,
    ) -> Result<MessagingSendResult, MessagingError> {
        let payloads = self.inner.build_payloads(request);
        Ok(self.core.record("whatsapp", request, payloads))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn telegram() -> TelegramSurface {
        let mut surface =
            TelegramSurface::new("telegram", "123:bot-token", "s3cret", true).unwrap();
        surface.bot_user_id = Some("999".to_string());
        surface.bot_username = Some("rakazo_bot".to_string());
        surface
    }

    fn whatsapp() -> WhatsAppSurface {
        WhatsAppSurface::new("token", "phone-id", "app-secret", "verify-me").unwrap()
    }

    fn request(thread_id: &str, body: &str) -> MessagingSendRequest {
        MessagingSendRequest {
            thread_id: thread_id.to_string(),
            body: body.to_string(),
            idempotency_key: None,
            attachment: None,
            broadcast_to_channel: None,
        }
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_and_fox_vectors() {
        // RFC 4231 test case 1: key 0x0b x20 over "Hi There".
        assert_eq!(
            hex_lower(&hmac_sha256(&[0x0bu8; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // RFC 4231 test case 2: key "Jefe".
        assert_eq!(
            hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        assert_eq!(
            hex_lower(&hmac_sha256(
                b"key",
                b"The quick brown fox jumps over the lazy dog"
            )),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn telegram_secret_header_accepts_and_rejects() {
        let surface = telegram();
        assert!(surface.verify_webhook(
            &headers(&[("X-Telegram-Bot-Api-Secret-Token", "s3cret")]),
            b"{}"
        ));
        assert!(surface.verify_webhook(
            &headers(&[("x-telegram-bot-api-secret-token", "s3cret")]),
            b"{}"
        ));
        assert!(!surface.verify_webhook(
            &headers(&[("X-Telegram-Bot-Api-Secret-Token", "wrong")]),
            b"{}"
        ));
        assert!(!surface.verify_webhook(&headers(&[]), b"{}"));
        // Fail closed when no secret is configured.
        let mut unconfigured = telegram();
        unconfigured.webhook_secret = String::new();
        assert!(
            !unconfigured
                .verify_webhook(&headers(&[("X-Telegram-Bot-Api-Secret-Token", "")]), b"{}")
        );
    }

    #[test]
    fn telegram_env_requires_token_and_secret() {
        let env: HashMap<String, String> = HashMap::new();
        assert_eq!(
            TelegramSurface::from_env(&env).unwrap_err(),
            MessagingError::MissingConfig("TELEGRAM_BOT_TOKEN")
        );
        let mut env = HashMap::from([("TELEGRAM_BOT_TOKEN".to_string(), "tok".to_string())]);
        assert_eq!(
            TelegramSurface::from_env(&env).unwrap_err(),
            MessagingError::MissingConfig("TELEGRAM_WEBHOOK_SECRET_TOKEN")
        );
        env.insert(
            "TELEGRAM_WEBHOOK_SECRET_TOKEN".to_string(),
            "sec".to_string(),
        );
        assert!(TelegramSurface::from_env(&env).unwrap().groups_enabled);
        env.insert("TELEGRAM_GROUPS".to_string(), "off".to_string());
        assert!(!TelegramSurface::from_env(&env).unwrap().groups_enabled);
        env.insert("TELEGRAM_GROUPS".to_string(), "maybe".to_string());
        assert!(matches!(
            TelegramSurface::from_env(&env),
            Err(MessagingError::InvalidConfig(_))
        ));
    }

    #[test]
    fn telegram_named_bots_from_env_skips_secretless() {
        let env: HashMap<String, String> = [
            ("TELEGRAM_BOT_TOKEN_BETA", "tok-b"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_BETA", "sec-b"),
            ("TELEGRAM_BOT_TOKEN_ALPHA", "tok-a"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_ALPHA", "sec-a"),
            ("TELEGRAM_BOT_TOKEN_NOSECRET", "tok-n"),
            ("TELEGRAM_BOT_TOKEN_HOME", "tok-h"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_HOME", "  "),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
        let bots = telegram_bots_from_env(&env);
        assert_eq!(bots.len(), 2);
        assert_eq!(bots[0].name, "alpha");
        assert_eq!(bots[0].bot_token, "tok-a");
        assert_eq!(bots[1].name, "beta");
        assert_eq!(
            telegram_link_address(Some("@rakazo_bot")).as_deref(),
            Some("@rakazo_bot")
        );
        assert_eq!(telegram_link_address(Some("ab")), None);
    }

    #[test]
    fn whatsapp_signature_accepts_known_vector_and_rejects_tampering() {
        let body = b"The quick brown fox jumps over the lazy dog";
        let good = "sha256=f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8";
        assert!(whatsapp_signature_valid(body, Some(good), "key"));
        assert!(!whatsapp_signature_valid(
            b"The quick brown fox jumps over the lazy doG",
            Some(good),
            "key"
        ));
        assert!(!whatsapp_signature_valid(
            body,
            Some("sha256=deadbeef"),
            "key"
        ));
        assert!(!whatsapp_signature_valid(body, None, "key"));
        // Surface-level: header name is case-insensitive.
        let mut surface = whatsapp();
        surface.app_secret = "key".to_string();
        assert!(surface.verify_webhook(&headers(&[("X-HUB-SIGNATURE-256", good)]), body));
        assert!(!surface.verify_webhook(&headers(&[]), body));
    }

    #[test]
    fn whatsapp_verify_challenge_handshake() {
        let query = json!({
            "hub.mode": "subscribe",
            "hub.verify_token": "verify-me",
            "hub.challenge": "1158201444"
        });
        let map = query.as_object().unwrap();
        assert_eq!(
            whatsapp_verify_challenge(map, "verify-me"),
            Ok("1158201444".to_string())
        );
        assert!(whatsapp_verify_challenge(map, "other").is_err());
        let wrong_mode = json!({
            "hub.mode": "unsubscribe",
            "hub.verify_token": "verify-me",
            "hub.challenge": "1158201444"
        });
        assert!(whatsapp_verify_challenge(wrong_mode.as_object().unwrap(), "verify-me").is_err());
        let bad_challenge = json!({
            "hub.mode": "subscribe",
            "hub.verify_token": "verify-me",
            "hub.challenge": "abc"
        });
        assert!(
            whatsapp_verify_challenge(bad_challenge.as_object().unwrap(), "verify-me").is_err()
        );
    }

    #[test]
    fn whatsapp_env_requires_all_four_secrets() {
        let mut env: HashMap<String, String> = HashMap::new();
        assert!(matches!(
            WhatsAppSurface::from_env(&env),
            Err(MessagingError::MissingConfig("WHATSAPP_ACCESS_TOKEN"))
        ));
        for key in [
            "WHATSAPP_ACCESS_TOKEN",
            "WHATSAPP_PHONE_NUMBER_ID",
            "WHATSAPP_APP_SECRET",
        ] {
            env.insert(key.to_string(), "v".to_string());
        }
        assert!(matches!(
            WhatsAppSurface::from_env(&env),
            Err(MessagingError::MissingConfig("WHATSAPP_VERIFY_TOKEN"))
        ));
        env.insert("WHATSAPP_VERIFY_TOKEN".to_string(), "v".to_string());
        assert!(WhatsAppSurface::from_env(&env).is_ok());
    }

    #[test]
    fn telegram_normalizes_dm_group_mention_and_departures() {
        let surface = telegram();
        let dm = json!({
            "update_id": 1,
            "message": {
                "message_id": 42,
                "date": 1730000000,
                "from": {"id": 555, "first_name": "Michel", "is_bot": false},
                "chat": {"id": 555, "type": "private"},
                "text": "hello bot"
            }
        });
        let events = surface.normalize_inbound(&dm);
        assert_eq!(events.len(), 1);
        let MessagingInboundEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert_eq!(msg.provider, "telegram");
        assert_eq!(msg.handle, "42");
        assert_eq!(msg.thread_id, "telegram:555");
        assert!(msg.is_direct);
        assert_eq!(msg.from, "555");
        assert_eq!(msg.from_label.as_deref(), Some("Michel"));
        assert_eq!(msg.content, "hello bot");
        assert_eq!(msg.sent_at_secs, Some(1730000000));
        assert_eq!(msg.kind, Some(TeamChatMessageKind::Direct));

        let group = json!({
            "message": {
                "message_id": 7,
                "date": 1730000001,
                "from": {"id": 555, "first_name": "Michel"},
                "chat": {"id": -1001, "type": "supergroup", "title": "Ops"},
                "text": "hey @rakazo_bot check this",
                "photo": [{"file_id": "small"}, {"file_id": "big"}]
            }
        });
        let events = surface.normalize_inbound(&group);
        let MessagingInboundEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert!(!msg.is_direct);
        assert_eq!(msg.thread_id, "telegram:-1001");
        assert_eq!(msg.channel_name.as_deref(), Some("Ops"));
        assert_eq!(msg.mentions_bot, Some(true));
        assert_eq!(msg.kind, Some(TeamChatMessageKind::Mention));
        assert_eq!(msg.media_url.as_deref(), Some("big"));

        let bot_left = json!({
            "message": {
                "message_id": 8,
                "date": 1730000002,
                "from": {"id": 555, "first_name": "Michel"},
                "chat": {"id": -1001, "type": "supergroup", "title": "Ops"},
                "left_chat_member": {"id": 999}
            }
        });
        let events = surface.normalize_inbound(&bot_left);
        let MessagingInboundEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert_eq!(
            msg.departures,
            Some(Departures {
                addresses: Vec::new(),
                bot_left: true
            })
        );

        // Channels are never accepted (TS `acceptsGroup`).
        let channel = json!({
            "message": {
                "message_id": 9,
                "from": {"id": 1},
                "chat": {"id": -5, "type": "channel"},
                "text": "post"
            }
        });
        assert!(surface.normalize_inbound(&channel).is_empty());
        // Groups off: direct still passes, group does not.
        let mut dm_only = telegram();
        dm_only.groups_enabled = false;
        assert_eq!(dm_only.normalize_inbound(&dm).len(), 1);
        assert!(dm_only.normalize_inbound(&group).is_empty());
    }

    #[test]
    fn whatsapp_normalizes_messages_and_statuses() {
        let surface = whatsapp();
        let payload = json!({
            "entry": [{
                "changes": [{
                    "value": {
                        "messages": [{
                            "id": "wamid.1",
                            "from": "4915112345678",
                            "timestamp": "1730000000",
                            "type": "text",
                            "text": {"body": "hi there"}
                        }]
                    }
                }]
            }]
        });
        let events = surface.normalize_inbound(&payload);
        assert_eq!(events.len(), 1);
        let MessagingInboundEvent::Message(msg) = &events[0] else {
            panic!("expected message");
        };
        assert_eq!(msg.provider, "whatsapp");
        assert_eq!(msg.handle, "wamid.1");
        assert_eq!(msg.thread_id, "whatsapp:4915112345678");
        assert!(msg.is_direct);
        assert_eq!(msg.from, "4915112345678");
        assert_eq!(msg.content, "hi there");
        assert_eq!(msg.sent_at_secs, Some(1730000000));

        let statuses = json!({
            "entry": [{
                "changes": [{
                    "value": {
                        "statuses": [
                            {"id": "wamid.9", "status": "delivered"},
                            {"id": "", "status": "sent"},
                            {"status": "read"}
                        ]
                    }
                }]
            }]
        });
        let events = surface.normalize_inbound(&statuses);
        assert_eq!(events.len(), 1);
        let MessagingInboundEvent::Status(status) = &events[0] else {
            panic!("expected status");
        };
        assert_eq!(status.handle, "wamid.9");
        assert_eq!(status.status, "DELIVERED");
    }

    #[test]
    fn payload_shapes_and_splitting() {
        let tg = telegram();
        let payloads = tg.build_payloads(&request("telegram:555", "hello"));
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["method"], "sendMessage");
        assert_eq!(payloads[0]["chat_id"], "555");
        assert_eq!(payloads[0]["text"], "hello");

        // Forum thread id carries the topic through.
        let payloads = tg.build_payloads(&request("telegram:-1001:77", "topic hi"));
        assert_eq!(payloads[0]["chat_id"], "-1001");
        assert_eq!(payloads[0]["message_thread_id"], "77");

        // Long body splits at the 4096 UTF-16 limit.
        let long = "a".repeat(4097);
        let payloads = tg.build_payloads(&request("telegram:555", &long));
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["text"].as_str().unwrap().len(), 4096);
        assert_eq!(payloads[1]["text"].as_str().unwrap().len(), 1);

        // Photo attachment under the photo cap sends as photo; other files
        // and oversized photos send as document.
        let mut photo_req = request("telegram:555", "pic");
        photo_req.attachment = Some(MessagingOutboundAttachment {
            name: "x.png".to_string(),
            mime_type: "image/png".to_string(),
            data: vec![1, 2, 3],
        });
        let payloads = tg.build_payloads(&photo_req);
        assert_eq!(payloads[0]["method"], "sendPhoto");
        assert_eq!(payloads[0]["photo"], "x.png");
        assert_eq!(payloads[0]["caption"], "pic");
        photo_req.attachment.as_mut().unwrap().mime_type = "application/pdf".to_string();
        let payloads = tg.build_payloads(&photo_req);
        assert_eq!(payloads[0]["method"], "sendDocument");
        assert_eq!(payloads[0]["document"], "x.png");

        let wa = whatsapp();
        let payloads = wa.build_payloads(&request("whatsapp:4915112345678", "hello"));
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0]["messaging_product"], "whatsapp");
        assert_eq!(payloads[0]["to"], "4915112345678");
        assert_eq!(payloads[0]["type"], "text");
        assert_eq!(payloads[0]["text"]["body"], "hello");
        let payloads = wa.build_payloads(&request("whatsapp:4915112345678", &long));
        assert_eq!(payloads.len(), 2);
    }

    #[test]
    fn split_utf16_never_breaks_surrogates() {
        // Each emoji is 2 UTF-16 units; "a"+emoji exactly fills limit 3.
        let chunks = split_utf16("a\u{1F600}b", 3);
        assert_eq!(chunks, vec!["a\u{1F600}".to_string(), "b".to_string()]);
        for chunk in &chunks {
            assert!(utf16_len(chunk) <= 3);
        }
        assert_eq!(split_utf16("", 5), vec![String::new()]);
    }

    #[test]
    fn idempotency_keys_explicit_wins_and_derived_is_stable() {
        assert_eq!(
            idempotency_key("telegram", "telegram:1", "hi", Some("k-1")),
            "k-1"
        );
        let a = idempotency_key("telegram", "telegram:1", "hi", None);
        assert_eq!(a, idempotency_key("telegram", "telegram:1", "hi", None));
        assert_eq!(a.len(), 64);
        assert_ne!(a, idempotency_key("telegram", "telegram:1", "bye", None));
        assert_ne!(a, idempotency_key("whatsapp", "telegram:1", "hi", None));
    }

    #[test]
    fn descriptors_match_ts_capabilities() {
        let tg = telegram().descriptor();
        assert_eq!(tg.provider, "telegram");
        assert!(tg.capabilities.direct);
        assert!(tg.capabilities.groups);
        assert_eq!(tg.capabilities.files, Some(true));
        assert_eq!(
            tg.outbound.as_ref().unwrap().text_limit,
            TELEGRAM_TEXT_LIMIT
        );
        assert_eq!(tg.address.as_deref(), Some("@rakazo_bot"));

        let wa = whatsapp().descriptor();
        assert_eq!(wa.provider, "whatsapp");
        assert!(wa.capabilities.direct);
        assert!(!wa.capabilities.groups);
        assert_eq!(
            wa.outbound.as_ref().unwrap().window_ms,
            Some(WHATSAPP_WINDOW_MS)
        );
    }

    #[tokio::test]
    async fn emulators_record_sends_and_dedupe_retries() {
        let tg = EmulatorTelegramSurface::new(telegram());
        let mut req = request("telegram:555", "hello");
        req.idempotency_key = Some("send-1".to_string());
        let first = tg.send_to_thread(&req).await.unwrap();
        let retry = tg.send_to_thread(&req).await.unwrap();
        assert_eq!(first.handle, retry.handle);
        assert_eq!(tg.recorded().len(), 1);
        assert_eq!(tg.recorded()[0].idempotency_key, "send-1");
        assert_eq!(tg.recorded()[0].payloads[0]["text"], "hello");

        // Derived keys also dedupe an identical retry.
        let plain = request("telegram:555", "same body");
        let a = tg.send_to_thread(&plain).await.unwrap();
        let b = tg.send_to_thread(&plain).await.unwrap();
        assert_eq!(a.handle, b.handle);
        assert_eq!(tg.recorded().len(), 2);

        let wa = EmulatorWhatsAppSurface::new(whatsapp());
        let sent = wa
            .send_to_thread(&request("whatsapp:4915112345678", "hi"))
            .await
            .unwrap();
        assert!(sent.handle.starts_with("whatsapp-emulated-"));
        assert_eq!(wa.recorded()[0].payloads[0]["to"], "4915112345678");
    }

    #[tokio::test]
    async fn live_surfaces_refuse_to_send() {
        assert_eq!(
            telegram().send_to_thread(&request("telegram:1", "x")).await,
            Err(MessagingError::LiveDisabled)
        );
        assert_eq!(
            whatsapp().send_to_thread(&request("whatsapp:1", "x")).await,
            Err(MessagingError::LiveDisabled)
        );
    }
}
