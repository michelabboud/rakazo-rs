//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/messaging-platforms.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/messaging/messaging-platform-descriptor.ts
//! TS source: ~/projects/rakazo/packages/adapters/src/providers/messaging/*/*.ts (per-provider cells below)
//! Sister templates (adapted, TS wins on conflict):
//! - hermes-agent-rs crates/hermes-slack (Slack signing/post shapes, fake transport)
//! - nod-agents-rs crates/nod-providers telegram.rs / whatsapp.rs (secret-token
//!   webhook + hub challenge verification shapes)
//! - hermes-agent-rs hermes-llm fake split (emulator twin before any live path)
//!
//! Descriptor registry for all 9 messaging platforms in TS mount order, env
//! bindings with the same env-var names, mount gating/validation mirroring
//! `messagingPlatformsFromEnv`, pure request builders and status parsers, and
//! in-memory emulator twins. No live send exists in this module: builders
//! produce [`RequestSpec`] values and [`FakeMessagingApi`] executes them
//! offline. Markdown splitting uses the plain splitter with each platform's
//! measure (the TS AST-aware `splitMarkdown` is deferred; text is never
//! re-serialized, so parts stay verbatim within the same limits).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// TS `MESSAGING_SEND_TIMEOUT_MS`: bounds one vendor send (`messaging-platform-descriptor.ts`).
pub const MESSAGING_SEND_TIMEOUT_MS: u64 = 10_000;
/// Slack `markdown_text` limit (slack-messaging.ts).
pub const SLACK_MARKDOWN_LIMIT: usize = 12_000;
/// Lark post limit in request bytes, room below the 30 KB vendor cap (lark-messaging.ts).
pub const LARK_POST_BYTE_LIMIT: usize = 28_000;
/// Telegram text cap in UTF-16 units (telegram-messaging.ts).
pub const TELEGRAM_TEXT_LIMIT: usize = 4_096;
pub const TELEGRAM_PHOTO_MAX_BYTES: u64 = 10_000_000;
pub const TELEGRAM_UPLOAD_MAX_BYTES: u64 = 50_000_000;
pub const TELEGRAM_PHOTO_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/// WhatsApp text limit (whatsapp-messaging.ts splitMarkdown limit).
pub const WHATSAPP_TEXT_LIMIT: usize = 4_096;
/// Linq SMS-safe reply budgets (linq-helpers.ts).
pub const LINQ_GSM7_LIMIT: usize = 1_500;
pub const LINQ_UCS2_LIMIT: usize = 670;
/// Linq WhatsApp text limit and 24 h customer window (linq-whatsapp-adapter.ts).
pub const LINQ_WHATSAPP_TEXT_LIMIT: usize = 4_096;
pub const LINQ_WHATSAPP_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;
/// Contracts `ATTACHMENT_MAX_BYTES` default behind WhatsApp's env reader.
pub const WHATSAPP_DEFAULT_MEDIA_MAX_BYTES: u64 = 10 * 1024 * 1024;
/// How long a looked-up Slack channel name is reused (slack-messaging.ts).
pub const SLACK_CHANNEL_NAME_TTL_MS: u64 = 60 * 60_000;

pub const WEBHOOK_PATH_PREFIX: &str = "/api/v1/messaging/webhook";

/// Mount/build validation failures, wording mirroring the TS throws.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum MessagingRestError {
    #[error("{0}")]
    Message(String),
    #[error("Invalid {provider} thread ID: {id}")]
    InvalidThreadId { provider: String, id: String },
}

impl MessagingRestError {
    pub fn new(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

pub type MessagingRestResult<T> = Result<T, MessagingRestError>;

/// TS `MessagingReceipt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Receipt {
    Typing,
    Reaction,
}

/// TS `MessagingCapabilities` (adapter-kit messaging.ts). Absent TS optionals
/// read as false; `receipt: null` reads as [`Receipt`] = None.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessagingCapabilities {
    pub direct: bool,
    pub groups: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<Receipt>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub files: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reply_only: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub broadcast_reply: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub message_links: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_own_message: bool,
}

impl MessagingCapabilities {
    pub const fn new(direct: bool, groups: bool, receipt: Option<Receipt>) -> Self {
        Self {
            direct,
            groups,
            receipt,
            files: false,
            reply_only: false,
            broadcast_reply: false,
            message_links: false,
            delete_own_message: false,
        }
    }
}

/// How a platform's outbound splitter measures one part (TS `MessageLimit.sent`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitKind {
    /// Declared limits but the part goes whole when short; splitter applies past the limit.
    PlainUtf16(usize),
    /// Markdown split per platform (MSG-25 `splitMarkdown`).
    Markdown(crate::messaging_format::FormatPlatform),
    LinqSms,
}

/// TS `MessagingOutbound` as declarative data (the `split` fn is [`split_outbound_body`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutboundSpec {
    pub markdown: bool,
    pub split: Option<SplitKind>,
    pub attachment_limit_bytes: Option<u64>,
    pub photo_max_bytes: Option<u64>,
    pub photo_types: &'static [&'static str],
    pub window_ms: Option<u64>,
}

impl OutboundSpec {
    pub const fn markdown(split: Option<SplitKind>) -> Self {
        Self {
            markdown: true,
            split,
            attachment_limit_bytes: None,
            photo_max_bytes: None,
            photo_types: &[],
            window_ms: None,
        }
    }
    pub const fn plain(split: Option<SplitKind>) -> Self {
        Self {
            markdown: false,
            split,
            attachment_limit_bytes: None,
            photo_max_bytes: None,
            photo_types: &[],
            window_ms: None,
        }
    }
}

/// One env binding: a single trimmed variable, or a reader gathering many
/// (TS `MessagingEnvBinding`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvBinding {
    Var { name: &'static str, required: bool },
    Reader(EnvReaderKind),
}

/// Readers that do not map to one variable (telegram bots, photon projects,
/// WhatsApp media size from `MAX_UPLOAD_SIZE_MB`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvReaderKind {
    TelegramBots,
    PhotonProjects,
    UploadSizeBytes,
}

/// How a platform's webhook is verified, named so the surface can route
/// verification without branching on provider ids. `SdkVerified` platforms
/// delegate verification to their vendor Chat SDK adapter in TS (the secret
/// still ships in the resolved config); the pure validators in this module
/// cover every shape TS spells out itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebhookShape {
    /// Slack `v0=HMAC-SHA256(signing_secret, "v0:<ts>:<body>")` in `x-slack-signature`.
    SlackSigningSecret,
    /// `x-telegram-bot-api-secret-token` header equals the secret token.
    TelegramSecretToken,
    /// `hub.mode`/`hub.verify_token` challenge, plus optional `x-hub-signature-256`.
    WhatsAppHubChallenge,
    /// Payload `header.token` equals the verification token (unsigned posts refused).
    LarkVerificationToken,
    /// Static `sb-signing-secret` header equals the signing secret.
    SendblueStaticSecret,
    /// Standard Webhooks (`webhook-id`/`-timestamp`/`-signature`, 5 min tolerance).
    LinqWhatsAppStandardWebhooks,
    /// Linq SMS: verified inside `@linqapp/chat-sdk-adapter` with the signing secret.
    LinqSdkSigningSecret,
    /// Photon: signed webhooks with the webhook secret, or the outbound gRPC stream.
    PhotonWebhookSecret,
    /// Teams: Bot Framework single-tenant app credentials.
    TeamsBotFramework,
}

/// Extra mounts beyond the default (TS `MessagingPlatformDefinition.named`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamedShape {
    None,
    TelegramBots,
    PhotonProjects,
}

/// One platform definition: env bindings, capabilities, outbound facts and
/// webhook shape (TS `MessagingPlatformDefinition` as data).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PlatformDescriptor {
    pub id: &'static str,
    pub env: &'static [(&'static str, EnvBinding)],
    pub capabilities: MessagingCapabilities,
    pub outbound: Option<OutboundSpec>,
    pub webhook: WebhookShape,
    pub named: NamedShape,
}

impl PlatformDescriptor {
    pub const fn var(
        option: &'static str,
        name: &'static str,
        required: bool,
    ) -> (&'static str, EnvBinding) {
        (option, EnvBinding::Var { name, required })
    }
    pub fn required_options(&self) -> Vec<&'static str> {
        self.env
            .iter()
            .filter_map(|(option, binding)| match binding {
                EnvBinding::Var { required: true, .. } => Some(*option),
                _ => None,
            })
            .collect()
    }
    pub fn webhook_path(&self) -> String {
        format!("{WEBHOOK_PATH_PREFIX}/{}", self.id)
    }
}

const fn caps(direct: bool, groups: bool, receipt: Option<Receipt>) -> MessagingCapabilities {
    MessagingCapabilities::new(direct, groups, receipt)
}

pub const SENDBLUE_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "sendblue",
    env: &[
        PlatformDescriptor::var("sendblueApiKeyId", "SENDBLUE_API_KEY_ID", true),
        PlatformDescriptor::var("sendblueApiSecret", "SENDBLUE_API_SECRET", true),
        PlatformDescriptor::var("sendblueSigningSecret", "SENDBLUE_SIGNING_SECRET", true),
        PlatformDescriptor::var("sendbluePhoneNumber", "SENDBLUE_PHONE_NUMBER", true),
    ],
    capabilities: caps(true, true, Some(Receipt::Typing)),
    outbound: None,
    webhook: WebhookShape::SendblueStaticSecret,
    named: NamedShape::None,
};

pub const SLACK_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "slack",
    env: &[
        PlatformDescriptor::var("slackBotToken", "SLACK_BOT_TOKEN", true),
        PlatformDescriptor::var("slackSigningSecret", "SLACK_SIGNING_SECRET", true),
    ],
    capabilities: MessagingCapabilities {
        broadcast_reply: true,
        message_links: true,
        delete_own_message: true,
        ..caps(true, true, Some(Receipt::Reaction))
    },
    outbound: Some(OutboundSpec::markdown(Some(SplitKind::Markdown(
        crate::messaging_format::FormatPlatform::Slack,
    )))),
    webhook: WebhookShape::SlackSigningSecret,
    named: NamedShape::None,
};

pub const TEAMS_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "teams",
    env: &[
        PlatformDescriptor::var("teamsAppId", "TEAMS_APP_ID", true),
        PlatformDescriptor::var("teamsAppPassword", "TEAMS_APP_PASSWORD", true),
        PlatformDescriptor::var("teamsAppTenantId", "TEAMS_APP_TENANT_ID", true),
    ],
    capabilities: caps(true, false, Some(Receipt::Typing)),
    outbound: None,
    webhook: WebhookShape::TeamsBotFramework,
    named: NamedShape::None,
};

pub const WHATSAPP_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "whatsapp",
    env: &[
        PlatformDescriptor::var("whatsappAccessToken", "WHATSAPP_ACCESS_TOKEN", true),
        PlatformDescriptor::var("whatsappPhoneNumberId", "WHATSAPP_PHONE_NUMBER_ID", true),
        PlatformDescriptor::var("whatsappAppSecret", "WHATSAPP_APP_SECRET", true),
        PlatformDescriptor::var("whatsappVerifyToken", "WHATSAPP_VERIFY_TOKEN", true),
        PlatformDescriptor::var("whatsappApiUrl", "WHATSAPP_API_URL", false),
        PlatformDescriptor::var("whatsappBotUsername", "WHATSAPP_BOT_USERNAME", false),
        (
            "whatsappMediaMaxBytes",
            EnvBinding::Reader(EnvReaderKind::UploadSizeBytes),
        ),
    ],
    capabilities: MessagingCapabilities {
        files: true,
        ..caps(true, false, None)
    },
    outbound: Some(OutboundSpec::markdown(Some(SplitKind::Markdown(
        crate::messaging_format::FormatPlatform::WhatsApp,
    )))),
    webhook: WebhookShape::WhatsAppHubChallenge,
    named: NamedShape::None,
};

pub const TELEGRAM_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "telegram",
    env: &[
        PlatformDescriptor::var("telegramBotToken", "TELEGRAM_BOT_TOKEN", true),
        PlatformDescriptor::var(
            "telegramWebhookSecret",
            "TELEGRAM_WEBHOOK_SECRET_TOKEN",
            true,
        ),
        PlatformDescriptor::var("telegramGroups", "TELEGRAM_GROUPS", false),
        (
            "telegramBots",
            EnvBinding::Reader(EnvReaderKind::TelegramBots),
        ),
    ],
    capabilities: MessagingCapabilities {
        files: true,
        ..caps(true, true, None)
    },
    outbound: Some(OutboundSpec {
        attachment_limit_bytes: Some(TELEGRAM_UPLOAD_MAX_BYTES),
        photo_max_bytes: Some(TELEGRAM_PHOTO_MAX_BYTES),
        photo_types: &TELEGRAM_PHOTO_TYPES,
        ..OutboundSpec::markdown(Some(SplitKind::Markdown(
            crate::messaging_format::FormatPlatform::Telegram,
        )))
    }),
    webhook: WebhookShape::TelegramSecretToken,
    named: NamedShape::TelegramBots,
};

pub const LARK_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "lark",
    env: &[
        PlatformDescriptor::var("larkAppId", "LARK_APP_ID", true),
        PlatformDescriptor::var("larkAppSecret", "LARK_APP_SECRET", true),
        PlatformDescriptor::var("larkVerificationToken", "LARK_VERIFICATION_TOKEN", true),
        PlatformDescriptor::var("larkEncryptKey", "LARK_ENCRYPT_KEY", false),
        PlatformDescriptor::var("larkDomain", "LARK_DOMAIN", false),
    ],
    capabilities: caps(true, false, None),
    outbound: Some(OutboundSpec::markdown(Some(SplitKind::Markdown(
        crate::messaging_format::FormatPlatform::Lark,
    )))),
    webhook: WebhookShape::LarkVerificationToken,
    named: NamedShape::None,
};

pub const LINQ_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "linq",
    env: &[
        PlatformDescriptor::var("linqApiKey", "LINQ_API_KEY", true),
        PlatformDescriptor::var("linqSigningSecret", "LINQ_SIGNING_SECRET", true),
        PlatformDescriptor::var("linqPhoneNumber", "LINQ_PHONE_NUMBER", true),
        PlatformDescriptor::var("linqApiUrl", "LINQ_API_URL", false),
    ],
    capabilities: MessagingCapabilities {
        reply_only: true,
        ..caps(true, false, Some(Receipt::Typing))
    },
    outbound: Some(OutboundSpec::plain(Some(SplitKind::LinqSms))),
    webhook: WebhookShape::LinqSdkSigningSecret,
    named: NamedShape::None,
};

pub const LINQ_WHATSAPP_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "linq-whatsapp",
    env: &[
        PlatformDescriptor::var("linqWhatsappApiKey", "LINQ_WHATSAPP_API_KEY", true),
        PlatformDescriptor::var(
            "linqWhatsappSigningSecret",
            "LINQ_WHATSAPP_SIGNING_SECRET",
            true,
        ),
        PlatformDescriptor::var(
            "linqWhatsappPhoneNumber",
            "LINQ_WHATSAPP_PHONE_NUMBER",
            true,
        ),
        PlatformDescriptor::var(
            "linqWhatsappAllowedMarkets",
            "LINQ_WHATSAPP_ALLOWED_MARKETS",
            true,
        ),
        PlatformDescriptor::var(
            "linqWhatsappAllowedRecipients",
            "LINQ_WHATSAPP_ALLOWED_RECIPIENTS",
            false,
        ),
        PlatformDescriptor::var(
            "linqWhatsappPreviousSigningSecret",
            "LINQ_WHATSAPP_PREVIOUS_SIGNING_SECRET",
            false,
        ),
        PlatformDescriptor::var("linqWhatsappApiUrl", "LINQ_WHATSAPP_API_URL", false),
    ],
    capabilities: MessagingCapabilities {
        reply_only: true,
        ..caps(true, false, None)
    },
    outbound: Some(OutboundSpec {
        window_ms: Some(LINQ_WHATSAPP_WINDOW_MS),
        ..OutboundSpec::plain(Some(SplitKind::PlainUtf16(LINQ_WHATSAPP_TEXT_LIMIT)))
    }),
    webhook: WebhookShape::LinqWhatsAppStandardWebhooks,
    named: NamedShape::None,
};

pub const PHOTON_DESCRIPTOR: PlatformDescriptor = PlatformDescriptor {
    id: "photon",
    env: &[
        PlatformDescriptor::var("photonProjectId", "PHOTON_PROJECT_ID", true),
        PlatformDescriptor::var("photonProjectSecret", "PHOTON_PROJECT_SECRET", true),
        PlatformDescriptor::var("photonWebhookSecret", "PHOTON_WEBHOOK_SECRET", false),
        (
            "photonProjects",
            EnvBinding::Reader(EnvReaderKind::PhotonProjects),
        ),
    ],
    capabilities: caps(true, false, Some(Receipt::Typing)),
    outbound: Some(OutboundSpec::markdown(None)),
    webhook: WebhookShape::PhotonWebhookSecret,
    named: NamedShape::PhotonProjects,
};

/// Every messaging platform, in the TS mount order (`messagingPlatforms`).
pub const PLATFORM_DESCRIPTORS: [PlatformDescriptor; 9] = [
    SENDBLUE_DESCRIPTOR,
    SLACK_DESCRIPTOR,
    TEAMS_DESCRIPTOR,
    WHATSAPP_DESCRIPTOR,
    TELEGRAM_DESCRIPTOR,
    LARK_DESCRIPTOR,
    LINQ_DESCRIPTOR,
    LINQ_WHATSAPP_DESCRIPTOR,
    PHOTON_DESCRIPTOR,
];

pub fn descriptor(id: &str) -> Option<&'static PlatformDescriptor> {
    PLATFORM_DESCRIPTORS.iter().find(|d| d.id == id)
}

// ---- small pure helpers (sha2 is already a crate dependency) ----

/// TS `clean`: trimmed, blank unset.
pub fn clean_env(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

pub fn as_record(value: &Value) -> Option<&serde_json::Map<String, Value>> {
    value.as_object()
}

pub fn string_field<'a>(record: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    record
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn sha256_hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// HMAC-SHA256 over the crate's sha2 dependency (no hmac crate in this crate).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let ipad: Vec<u8> = block
        .iter()
        .map(|b| b ^ 0x36)
        .chain(message.iter().copied())
        .collect();
    let inner = Sha256::digest(&ipad);
    let opad: Vec<u8> = block
        .iter()
        .map(|b| b ^ 0x5c)
        .chain(inner.iter().copied())
        .collect();
    Sha256::digest(&opad).into()
}

/// Constant-time equality for secrets/signatures of equal length.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let n = chunk.len();
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        out.push(B64_ALPHABET[(b[0] >> 2) as usize] as char);
        out.push(B64_ALPHABET[(((b[0] & 3) << 4) | (b[1] >> 4)) as usize] as char);
        out.push(if n > 1 {
            B64_ALPHABET[(((b[1] & 15) << 2) | (b[2] >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if n > 2 {
            B64_ALPHABET[(b[2] & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Standard-alphabet base64 decode; `None` on malformed input (TS Buffer tolerance is not ported).
pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(text.len());
    for c in text.bytes() {
        if c == b'=' {
            break;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        let mut acc: u32 = 0;
        for (i, v) in chunk.iter().enumerate() {
            acc |= (*v as u32) << (18 - 6 * i);
        }
        match chunk.len() {
            4 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]),
            3 => out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8]),
            2 => out.push((acc >> 16) as u8),
            _ => {}
        }
    }
    Some(out)
}

pub fn base64url_encode(data: &[u8]) -> String {
    base64_encode(data)
        .replace('+', "-")
        .replace('/', "_")
        .trim_end_matches('=')
        .to_owned()
}

pub fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let swapped: String = text
        .chars()
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    let mut padded = swapped;
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    base64_decode(&padded)
}

// ---- phone normalization (linq-helpers.ts / linq-whatsapp-eligibility.ts) ----

fn is_e164_digits(digits: &str) -> bool {
    digits.len() >= 8
        && digits.len() <= 15
        && digits.as_bytes().first().is_some_and(|b| *b != b'0')
        && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Linq strict E.164: display separators stripped, leading `+` required by the pattern.
pub fn normalize_e164(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let compact: String = if let Some(rest) = trimmed.strip_prefix('+') {
        format!(
            "+{}",
            rest.chars()
                .filter(|c| !matches!(c, ' ' | '(' | ')' | '.' | '-'))
                .collect::<String>()
        )
    } else {
        trimmed
            .chars()
            .filter(|c| !matches!(c, ' ' | '(' | ')' | '.' | '-'))
            .collect()
    };
    let digits = compact.strip_prefix('+')?;
    is_e164_digits(digits).then_some(compact)
}

/// Linq WhatsApp sending-line E.164: `+` is mandatory before separator stripping.
pub fn normalize_whatsapp_e164(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    let rest = trimmed.strip_prefix('+')?;
    let compact = format!(
        "+{}",
        rest.chars()
            .filter(|c| !matches!(c, ' ' | '(' | ')' | '.' | '-'))
            .collect::<String>()
    );
    is_e164_digits(&compact[1..]).then_some(compact)
}

/// WhatsApp `phone_number` customer values become canonical digits-only form.
pub fn normalize_whatsapp_phone_digits(value: Option<&str>) -> Option<String> {
    let trimmed = value?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let without_plus = trimmed.strip_prefix('+').unwrap_or(trimmed);
    let digits: String = without_plus
        .chars()
        .filter(|c| !matches!(c, ' ' | '(' | ')' | '.' | '-'))
        .collect();
    is_e164_digits(&digits).then_some(digits)
}

// ---- text splitting (plain-text-split.ts port; char-boundary safe) ----

pub fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

const GSM7_BASIC: &str = "@£$¥èéùìòÇ\nØø\rÅåΔ_ΦΓΛΩΠΨΣΘΞÆæßÉ !\"#¤%&'()*+,-./0123456789:;<=>?¡ABCDEFGHIJKLMNOPQRSTUVWXYZÄÖÑÜ§¿abcdefghijklmnopqrstuvwxyzäöñüà^{}\\[~]|€";

pub fn is_gsm7_text(text: &str) -> bool {
    text.chars().all(|c| GSM7_BASIC.contains(c))
}

/// GSM-7 septets: extension-table chars (`\x5e\x7b\x7d\x5c\x5b\x7e\x5d\x7c€`) count double.
pub fn gsm7_septet_len(text: &str) -> usize {
    text.chars()
        .map(|c| {
            if matches!(c, '^' | '{' | '}' | '\\' | '[' | '~' | ']' | '|' | '€') {
                2
            } else {
                1
            }
        })
        .sum()
}

fn is_combining_start(c: char) -> bool {
    matches!(c as u32, 0x0300..=0x036F | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0xFE20..=0xFE2F)
}

/// TS `splitPlainText`: verbatim chunks within `limit` measured units, preferring a
/// separator break in the second half of the longest fitting prefix.
pub fn split_plain_text(body: &str, limit: usize, measure: &dyn Fn(&str) -> usize) -> Vec<String> {
    if body.trim().is_empty() {
        return Vec::new();
    }
    if measure(body) <= limit {
        return vec![body.to_owned()];
    }
    let separators = ["\r\n\r\n", "\n\n", "\r\n", "\n", " "];
    let mut parts = Vec::new();
    let mut remaining = body;
    while measure(remaining) > limit {
        let mut max_cut = 0usize;
        let mut units = 0usize;
        for (idx, ch) in remaining.char_indices() {
            let seg = &remaining[idx..idx + ch.len_utf8()];
            let seg_units = measure(seg);
            if units + seg_units > limit {
                break;
            }
            units += seg_units;
            max_cut = idx + ch.len_utf8();
        }
        if max_cut == 0 {
            max_cut = remaining.chars().next().map(char::len_utf8).unwrap_or(0);
        }
        let window = &remaining[..max_cut];
        let min_break = max_cut / 2;
        let mut safe: Option<(usize, usize)> = None;
        'outer: for sep in separators {
            let mut search_from = window.len().saturating_sub(sep.len());
            loop {
                let limit =
                    window.floor_char_boundary(search_from.saturating_add(1).min(window.len()));
                let Some(idx) = window[..limit].rfind(sep) else {
                    break;
                };
                if idx < min_break || idx == 0 {
                    break;
                }
                let next = remaining[idx + sep.len()..].chars().next();
                let half_crlf = sep == "\n"
                    && remaining.as_bytes().get(idx.wrapping_sub(1)) == Some(&b'\r')
                    && idx > 0;
                if !half_crlf && !next.is_some_and(is_combining_start) {
                    safe = Some((idx, sep.len()));
                    break 'outer;
                }
                if idx == 0 {
                    break;
                }
                search_from = idx - 1;
            }
        }
        let (chunk_end, skip) = safe.unwrap_or((max_cut, 0));
        let chunk = &remaining[..chunk_end];
        if !chunk.trim().is_empty() {
            parts.push(chunk.to_owned());
        }
        remaining = &remaining[chunk_end..][skip.min(remaining.len() - chunk_end)..];
        if remaining.is_empty() {
            break;
        }
    }
    if !remaining.trim().is_empty() {
        parts.push(remaining.to_owned());
    }
    parts
}

/// TS `splitOutboundBody`: blank bodies vanish; no splitter sends whole.
pub fn split_outbound_body(outbound: Option<&OutboundSpec>, body: &str) -> Vec<String> {
    if body.trim().is_empty() {
        return Vec::new();
    }
    let Some(spec) = outbound else {
        return vec![body.to_owned()];
    };
    let Some(kind) = spec.split else {
        return vec![body.to_owned()];
    };
    match kind {
        SplitKind::PlainUtf16(limit) => split_plain_text(body, limit, &utf16_len),
        SplitKind::Markdown(platform) => crate::messaging_format::split_markdown(body, platform),
        SplitKind::LinqSms => split_linq_reply(body),
    }
}

/// Linq SMS splitter: GSM-7 septet budget for GSM text, UCS-2 budget otherwise.
pub fn split_linq_reply(body: &str) -> Vec<String> {
    if is_gsm7_text(body) {
        split_plain_text(body, LINQ_GSM7_LIMIT, &gsm7_septet_len)
    } else {
        split_plain_text(body, LINQ_UCS2_LIMIT, &utf16_len)
    }
}

/// Lark rich-text post `content` (lark post-content.ts): whole body as one md block.
pub fn lark_post_content(markdown: &str) -> String {
    json!({ "zh_cn": { "content": [[{ "tag": "md", "text": markdown }]] } }).to_string()
}

/// Lark domains (lark thread-id.ts). Default Feishu; anything but feishu/lark fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LarkDomain {
    Feishu,
    Lark,
}

impl LarkDomain {
    pub fn base_url(&self) -> &'static str {
        match self {
            Self::Feishu => "https://open.feishu.cn",
            Self::Lark => "https://open.larksuite.com",
        }
    }
}

pub fn lark_domain(setting: Option<&str>) -> MessagingRestResult<LarkDomain> {
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("feishu") => Ok(LarkDomain::Feishu),
        Some("lark") => Ok(LarkDomain::Lark),
        Some(_) => Err(MessagingRestError::new(
            "LARK_DOMAIN must be feishu or lark",
        )),
    }
}

/// `TELEGRAM_GROUPS`: unset/blank/on/true/1 keep groups; off/false/0 disable; else fail.
pub fn telegram_groups_enabled(setting: Option<&str>) -> MessagingRestResult<bool> {
    match setting.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("") | Some("on") | Some("true") | Some("1") => Ok(true),
        Some("off") | Some("false") | Some("0") => Ok(false),
        Some(_) => Err(MessagingRestError::new("TELEGRAM_GROUPS must be on or off")),
    }
}

/// One extra named Telegram bot (TELEGRAM_BOT_TOKEN_<NAME> + secret pair).
/// `Debug` redacts both secrets (MSG-1 Access): credentials must
/// never reach logs or test output through formatting.
#[derive(Clone, PartialEq, Eq)]
pub struct TelegramBotCredentials {
    pub name: String,
    pub bot_token: String,
    pub webhook_secret: String,
}

impl std::fmt::Debug for TelegramBotCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TelegramBotCredentials")
            .field("name", &self.name)
            .field("bot_token", &"<redacted>")
            .field("webhook_secret", &"<redacted>")
            .finish()
    }
}

/// Extra Telegram bots from the source map; a name without a secret stays off.
/// `<NAME>` is `[A-Z0-9]+` and becomes provider `telegram-<name>`.
pub fn telegram_bots_from_env(env: &BTreeMap<String, String>) -> Vec<TelegramBotCredentials> {
    let mut bots = Vec::new();
    for (key, value) in env {
        let Some(suffix) = key.strip_prefix("TELEGRAM_BOT_TOKEN_") else {
            continue;
        };
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            continue;
        }
        let (Some(bot_token), Some(webhook_secret)) = (
            clean_env(Some(value)),
            clean_env(
                env.get(&format!("TELEGRAM_WEBHOOK_SECRET_TOKEN_{suffix}"))
                    .map(String::as_str),
            ),
        ) else {
            continue;
        };
        bots.push(TelegramBotCredentials {
            name: suffix.to_ascii_lowercase(),
            bot_token,
            webhook_secret,
        });
    }
    bots.sort_by(|a, b| a.name.cmp(&b.name));
    bots
}

/// One extra Photon project (PHOTON_PROJECT_ID_<NAME> + secret pair).
/// `Debug` redacts both secrets (MSG-1 Access).
#[derive(Clone, PartialEq, Eq)]
pub struct PhotonProjectCredentials {
    pub name: String,
    pub project_id: String,
    pub project_secret: String,
    pub webhook_secret: Option<String>,
}

impl std::fmt::Debug for PhotonProjectCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhotonProjectCredentials")
            .field("name", &self.name)
            .field("project_id", &self.project_id)
            .field("project_secret", &"<redacted>")
            .field(
                "webhook_secret",
                &self.webhook_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Extra Photon projects from the source map; `<NAME>` becomes provider `photon-<name>`.
pub fn photon_projects_from_env(env: &BTreeMap<String, String>) -> Vec<PhotonProjectCredentials> {
    let mut projects = Vec::new();
    for (key, value) in env {
        let Some(suffix) = key.strip_prefix("PHOTON_PROJECT_ID_") else {
            continue;
        };
        if suffix.is_empty()
            || !suffix
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            continue;
        }
        let (Some(project_id), Some(project_secret)) = (
            clean_env(Some(value)),
            clean_env(
                env.get(&format!("PHOTON_PROJECT_SECRET_{suffix}"))
                    .map(String::as_str),
            ),
        ) else {
            continue;
        };
        projects.push(PhotonProjectCredentials {
            name: suffix.to_ascii_lowercase(),
            project_id,
            project_secret,
            webhook_secret: clean_env(
                env.get(&format!("PHOTON_WEBHOOK_SECRET_{suffix}"))
                    .map(String::as_str),
            ),
        });
    }
    projects.sort_by(|a, b| a.name.cmp(&b.name));
    projects
}

/// WhatsApp media size reader (`uploadSizeFromEnv`, core attachments.ts).
pub fn upload_size_from_env(source: &dyn Fn(&str) -> Option<String>) -> MessagingRestResult<u64> {
    let Some(value) = clean_env(source("MAX_UPLOAD_SIZE_MB").as_deref()) else {
        return Ok(WHATSAPP_DEFAULT_MEDIA_MAX_BYTES);
    };
    let valid = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && value
            .parse::<u64>()
            .is_ok_and(|mb| mb > 0 && mb <= (u64::MAX / (2 * 1024 * 1024)));
    if !valid {
        return Err(MessagingRestError::new(
            "MAX_UPLOAD_SIZE_MB must be a positive integer number of MiB within the safe byte range",
        ));
    }
    Ok(value.parse::<u64>().expect("validated digits") * 1024 * 1024)
}

// ---- Linq WhatsApp eligibility (linq-whatsapp-eligibility.ts) ----

pub const EEA_MARKETS: [&str; 30] = [
    "AT", "BE", "BG", "HR", "CY", "CZ", "DK", "EE", "FI", "FR", "DE", "GR", "HU", "IS", "IE", "IT",
    "LV", "LI", "LT", "LU", "MT", "NL", "NO", "PL", "PT", "RO", "SK", "SI", "ES", "SE",
];

const PERMITTED_CALLING_CODES: [(&str, &str); 31] = [
    ("351", "PT"),
    ("352", "LU"),
    ("353", "IE"),
    ("354", "IS"),
    ("356", "MT"),
    ("357", "CY"),
    ("358", "FI"),
    ("359", "BG"),
    ("370", "LT"),
    ("371", "LV"),
    ("372", "EE"),
    ("385", "HR"),
    ("386", "SI"),
    ("420", "CZ"),
    ("421", "SK"),
    ("423", "LI"),
    ("30", "GR"),
    ("31", "NL"),
    ("32", "BE"),
    ("33", "FR"),
    ("34", "ES"),
    ("36", "HU"),
    ("39", "IT"),
    ("40", "RO"),
    ("43", "AT"),
    ("45", "DK"),
    ("46", "SE"),
    ("47", "NO"),
    ("48", "PL"),
    ("90", "TR"),
    ("55", "BR"),
];

/// Parses `allowedMarkets` (string or list): `EEA` shorthand plus BR/TR/EEA codes,
/// rejecting anything outside Meta's permitted markets.
pub fn parse_whatsapp_allowed_markets(input: &[String]) -> MessagingRestResult<Vec<String>> {
    let mut tokens: Vec<String> = Vec::new();
    for entry in input {
        for token in entry.split(|c: char| c.is_whitespace() || c == ',') {
            if !token.is_empty() {
                tokens.push(token.to_owned());
            }
        }
    }
    let mut result = BTreeSet::new();
    for raw in &tokens {
        let token = raw.trim().to_ascii_uppercase();
        if token.is_empty() {
            continue;
        }
        if token == "EEA" {
            result.extend(EEA_MARKETS.iter().map(|m| m.to_string()));
            continue;
        }
        if !EEA_MARKETS.contains(&token.as_str()) && token != "BR" && token != "TR" {
            return Err(MessagingRestError::new(format!(
                "WhatsApp market \"{token}\" is not eligible for general-purpose AI assistants (permitted: EEA, BR, TR)"
            )));
        }
        result.insert(token);
    }
    if result.is_empty() {
        return Err(MessagingRestError::new(
            "At least one permitted WhatsApp market (EEA, BR, or TR) must be configured",
        ));
    }
    Ok(result.into_iter().collect())
}

/// Parses optional pilot `allowedRecipients` into canonical digits-only values.
pub fn parse_whatsapp_allowed_recipients(input: &[String]) -> MessagingRestResult<Vec<String>> {
    let mut result = BTreeSet::new();
    for entry in input {
        for token in entry.split(|c: char| c.is_whitespace() || c == ',') {
            let token = token.trim();
            if token.is_empty() {
                continue;
            }
            let Some(digits) = normalize_whatsapp_phone_digits(Some(token)) else {
                return Err(MessagingRestError::new(format!(
                    "Invalid WhatsApp allowed recipient phone number: \"{token}\""
                )));
            };
            result.insert(digits);
        }
    }
    Ok(result.into_iter().collect())
}

/// Meta-permitted market for a customer number, or None (incl. the Vatican +39 06 698 carve-out).
pub fn infer_permitted_whatsapp_market(customer: &str) -> Option<&'static str> {
    let digits = normalize_whatsapp_phone_digits(Some(customer))?;
    if digits.starts_with("3906698") {
        return None;
    }
    PERMITTED_CALLING_CODES
        .iter()
        .find(|(prefix, _)| digits.starts_with(prefix))
        .map(|(_, market)| *market)
}

/// Stage-2 eligibility: phone_number kind, permitted+enabled market, pilot allowlist.
pub fn is_whatsapp_recipient_eligible(
    customer: &str,
    customer_kind: Option<&str>,
    allowed_markets: &BTreeSet<String>,
    allowed_recipients: Option<&BTreeSet<String>>,
) -> bool {
    if customer_kind != Some("phone_number") {
        return false;
    }
    let Some(digits) = normalize_whatsapp_phone_digits(Some(customer)) else {
        return false;
    };
    let Some(market) = infer_permitted_whatsapp_market(&digits) else {
        return false;
    };
    if !allowed_markets.contains(market) {
        return false;
    }
    allowed_recipients.is_none_or(|allowed| allowed.contains(&digits))
}

// ---- webhook verification shapes ----

/// Standard Webhooks replay tolerance (linq-whatsapp-webhook.ts).
pub const STANDARD_WEBHOOK_TOLERANCE_SECONDS: i64 = 300;

/// Decodes a Standard Webhooks secret (`whsec_<base64>` or raw base64), or None if malformed.
pub fn decode_standard_webhook_secret(secret: &str) -> Option<Vec<u8>> {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return None;
    }
    let body = trimmed.strip_prefix("whsec_").unwrap_or(trimmed);
    if body.is_empty()
        || body.len() % 4 == 1
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'=')
    {
        return None;
    }
    base64_decode(body).filter(|d| !d.is_empty())
}

/// Builds the `webhook-signature` header value (`v1,<base64>`) for one secret.
pub fn standard_webhook_signature(
    secret: &str,
    webhook_id: &str,
    timestamp: &str,
    raw_body: &str,
) -> Option<String> {
    let key = decode_standard_webhook_secret(secret)?;
    let signed = format!("{webhook_id}.{timestamp}.{raw_body}");
    Some(format!(
        "v1,{}",
        base64_encode(&hmac_sha256(&key, signed.as_bytes()))
    ))
}

/// Header lookup by lowercase name (callers pass a normalized map).
pub fn header_get<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .get(name)
        .map(|v| v.trim())
        .filter(|v| !v.is_empty())
}

/// Verifies a Standard Webhooks request against any active secret (rotation-safe).
pub fn verify_standard_webhooks(
    headers: &BTreeMap<String, String>,
    raw_body: &str,
    secrets: &[String],
    now_ms: i64,
) -> bool {
    let (Some(webhook_id), Some(timestamp), Some(signature)) = (
        header_get(headers, "webhook-id"),
        header_get(headers, "webhook-timestamp"),
        header_get(headers, "webhook-signature"),
    ) else {
        return false;
    };
    let Ok(timestamp_sec) = timestamp.parse::<i64>() else {
        return false;
    };
    if (now_ms / 1000 - timestamp_sec).abs() > STANDARD_WEBHOOK_TOLERANCE_SECONDS {
        return false;
    }
    let keys: Vec<Vec<u8>> = secrets
        .iter()
        .filter_map(|s| decode_standard_webhook_secret(s))
        .collect();
    if keys.is_empty() {
        return false;
    }
    let signed = format!("{webhook_id}.{timestamp}.{raw_body}");
    let expected: Vec<[u8; 32]> = keys
        .iter()
        .map(|k| hmac_sha256(k, signed.as_bytes()))
        .collect();
    signature.split_whitespace().any(|token| {
        let Some((version, sig)) = token.split_once(',') else {
            return false;
        };
        if version != "v1" || sig.is_empty() {
            return false;
        }
        let Some(provided) = base64_decode(sig) else {
            return false;
        };
        expected.iter().any(|e| constant_time_eq(&provided, e))
    })
}

/// Slack request signature (`v0=...`) for a signing secret, timestamp and body.
pub fn slack_signature(signing_secret: &str, timestamp: &str, raw_body: &str) -> String {
    let signed = format!("v0:{timestamp}:{raw_body}");
    let hex: String = hmac_sha256(signing_secret.as_bytes(), signed.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("v0={hex}")
}

/// Verifies Slack's `x-slack-signature` against `x-slack-request-timestamp` + raw body.
pub fn verify_slack_webhook(
    headers: &BTreeMap<String, String>,
    raw_body: &str,
    signing_secret: &str,
) -> bool {
    let (Some(timestamp), Some(signature)) = (
        header_get(headers, "x-slack-request-timestamp"),
        header_get(headers, "x-slack-signature"),
    ) else {
        return false;
    };
    constant_time_eq(
        signature.as_bytes(),
        slack_signature(signing_secret, timestamp, raw_body).as_bytes(),
    )
}

/// Verifies Telegram's secret-token header (constant-time; blank never matches).
pub fn verify_telegram_webhook(headers: &BTreeMap<String, String>, secret_token: &str) -> bool {
    if secret_token.trim().is_empty() {
        return false;
    }
    header_get(headers, "x-telegram-bot-api-secret-token").is_some_and(|presented| {
        constant_time_eq(presented.as_bytes(), secret_token.trim().as_bytes())
    })
}

/// WhatsApp verification challenge: echoes `hub.challenge` only for a subscribe
/// request carrying the configured verify token (nod whatsapp.rs shape).
pub fn whatsapp_verify_challenge(
    query: &BTreeMap<String, String>,
    expected_token: &str,
) -> Option<String> {
    if query.get("hub.mode").map(String::as_str) != Some("subscribe") {
        return None;
    }
    let presented = query.get("hub.verify_token")?;
    if !constant_time_eq(presented.as_bytes(), expected_token.as_bytes()) {
        return None;
    }
    Some(query.get("hub.challenge").cloned().unwrap_or_default())
}

/// Meta `x-hub-signature-256` value (`sha256=<hmac hex>`) for an app secret + body.
pub fn whatsapp_hub_signature(app_secret: &str, raw_body: &str) -> String {
    let hex: String = hmac_sha256(app_secret.as_bytes(), raw_body.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("sha256={hex}")
}

pub fn verify_whatsapp_hub_signature(
    headers: &BTreeMap<String, String>,
    raw_body: &str,
    app_secret: &str,
) -> bool {
    header_get(headers, "x-hub-signature-256").is_some_and(|presented| {
        constant_time_eq(
            presented.as_bytes(),
            whatsapp_hub_signature(app_secret, raw_body).as_bytes(),
        )
    })
}

/// Sendblue static-secret header (`sb-signing-secret`, see sendblue-emulator.ts).
pub fn verify_sendblue_webhook(headers: &BTreeMap<String, String>, signing_secret: &str) -> bool {
    if signing_secret.trim().is_empty() {
        return false;
    }
    header_get(headers, "sb-signing-secret").is_some_and(|presented| {
        constant_time_eq(presented.as_bytes(), signing_secret.trim().as_bytes())
    })
}

/// Lark verification token: payload `header.token` must equal it (unsigned posts refused).
pub fn verify_lark_webhook(payload: &Value, verification_token: &str) -> bool {
    if verification_token.trim().is_empty() {
        return false;
    }
    let Some(header) = as_record(payload)
        .and_then(|r| r.get("header"))
        .and_then(as_record)
    else {
        return false;
    };
    string_field(header, "token") == Some(verification_token.trim())
}

// ---- environment + mounting (messaging-platforms.ts) ----

/// Parsed platform credentials (TS `MessagingEnvironmentValues`). String
/// options are keyed by TS option name and hold cleaned values only.
/// `Debug` redacts every option value (MSG-1 Access): the map is
/// mostly secrets, so only its keys are ever printed.
#[derive(Clone, Default, PartialEq)]
pub struct MessagingEnvironment {
    pub api_url: Option<String>,
    /// Ingress public origin supplied by the caller, else `api_url` (TS fallback).
    pub inbound_origin: Option<String>,
    pub values: BTreeMap<String, String>,
    pub telegram_bots: Vec<TelegramBotCredentials>,
    pub photon_projects: Vec<PhotonProjectCredentials>,
    pub whatsapp_media_max_bytes: u64,
}

impl std::fmt::Debug for MessagingEnvironment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessagingEnvironment")
            .field("api_url", &self.api_url)
            .field("inbound_origin", &self.inbound_origin)
            .field("value_keys", &self.values.keys().collect::<Vec<_>>())
            .field("telegram_bots", &self.telegram_bots)
            .field("photon_projects", &self.photon_projects)
            .field("whatsapp_media_max_bytes", &self.whatsapp_media_max_bytes)
            .finish()
    }
}

impl MessagingEnvironment {
    /// TS `messagingEnvFromProcess` over a source getter (tests pass a map).
    pub fn from_source(
        source: &dyn Fn(&str) -> Option<String>,
        inbound_origin: Option<String>,
    ) -> MessagingRestResult<Self> {
        // Named readers scan suffixed keys a name-only getter cannot see;
        // `from_map` fills them, the getter path leaves them empty.
        let api_url = clean_env(source("API_URL").as_deref());
        let mut values = BTreeMap::new();
        for descriptor in &PLATFORM_DESCRIPTORS {
            for (option, binding) in descriptor.env {
                match binding {
                    EnvBinding::Var { name, .. } => {
                        if let Some(value) = clean_env(source(name).as_deref()) {
                            values.insert(option.to_string(), value);
                        }
                    }
                    EnvBinding::Reader(_) => {}
                }
            }
        }
        Ok(Self {
            inbound_origin: clean_env(inbound_origin.as_deref()).or_else(|| api_url.clone()),
            api_url,
            values,
            telegram_bots: Vec::new(),
            photon_projects: Vec::new(),
            whatsapp_media_max_bytes: upload_size_from_env(source)?,
        })
    }

    /// Map-backed constructor used by composition roots holding an env snapshot.
    pub fn from_map(
        source: &BTreeMap<String, String>,
        inbound_origin: Option<String>,
    ) -> MessagingRestResult<Self> {
        let mut env = Self::from_source(&|name| source.get(name).cloned(), inbound_origin)?;
        env.telegram_bots = telegram_bots_from_env(source);
        env.photon_projects = photon_projects_from_env(source);
        Ok(env)
    }

    pub fn get(&self, option: &str) -> Option<&str> {
        self.values.get(option).map(String::as_str)
    }

    fn has_required(&self, descriptor: &PlatformDescriptor) -> bool {
        descriptor
            .required_options()
            .iter()
            .all(|o| self.get(o).is_some())
    }
}

/// Test/emulator seams mirroring TS `MessagingMountOptions` transport overrides.
#[derive(Clone, Debug, Default)]
pub struct MessagingMountOptions {
    /// True only in the one process that registers the inbound sink.
    pub poll_inbound_messages: bool,
    pub sendblue_base_url: Option<String>,
    pub linq_base_url: Option<String>,
    pub linq_whatsapp_base_url: Option<String>,
    /// Bot API origin for the Telegram `getMe` link-address lookup;
    /// production leaves this unset (the fixed Telegram origin).
    pub telegram_base_url: Option<String>,
    /// Teams bot-token endpoint override (tests/emulator);
    /// production leaves this unset (the Bot Framework tenant).
    pub teams_token_url: Option<String>,
}

/// Telegram adapter mode (TS: auto long-polls only for the inbound owner).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TelegramMode {
    Auto,
    Webhook,
}

impl TelegramMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Webhook => "webhook",
        }
    }
}

/// Resolved per-platform configuration (the mount-time half of each TS definition).
/// `Debug` redacts every credential field (MSG-1 Access): only
/// displayable facts (line numbers, flags, origins) ever print.
/// Public addresses are not secrets and stay visible, matching
/// `MountedPlatform.address`.
#[derive(Clone, PartialEq)]
pub enum PlatformConfig {
    Sendblue {
        api_key_id: String,
        api_secret: String,
        signing_secret: String,
        phone_number: String,
        status_callback_url: Option<String>,
        base_url: Option<String>,
    },
    Slack {
        bot_token: String,
        signing_secret: String,
    },
    Teams {
        app_id: String,
        app_password: String,
        app_tenant_id: String,
        app_type: &'static str,
        token_url: Option<String>,
    },
    Whatsapp {
        access_token: String,
        phone_number_id: String,
        app_secret: String,
        verify_token: String,
        api_url: Option<String>,
        bot_username: String,
        media_max_bytes: u64,
    },
    Telegram {
        bot_token: String,
        webhook_secret: String,
        groups: bool,
        mode: TelegramMode,
    },
    Lark {
        app_id: String,
        app_secret: String,
        verification_token: String,
        encrypt_key: String,
        domain: LarkDomain,
    },
    Linq {
        api_key: String,
        signing_secret: String,
        phone_number: String,
        base_url: Option<String>,
    },
    LinqWhatsApp {
        api_key: String,
        signing_secrets: Vec<String>,
        phone_number: String,
        allowed_markets: Vec<String>,
        allowed_recipients: Option<Vec<String>>,
        base_url: Option<String>,
    },
    Photon {
        project_id: String,
        project_secret: String,
        webhook_secret: Option<String>,
        poll_inbound_messages: bool,
    },
}

impl std::fmt::Debug for PlatformConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let redacted = "<redacted>";
        match self {
            Self::Sendblue {
                phone_number,
                status_callback_url,
                base_url,
                ..
            } => f
                .debug_struct("Sendblue")
                .field("api_key_id", &redacted)
                .field("api_secret", &redacted)
                .field("signing_secret", &redacted)
                .field("phone_number", phone_number)
                .field("status_callback_url", status_callback_url)
                .field("base_url", base_url)
                .finish(),
            Self::Slack { .. } => f
                .debug_struct("Slack")
                .field("bot_token", &redacted)
                .field("signing_secret", &redacted)
                .finish(),
            Self::Teams {
                app_type,
                token_url,
                ..
            } => f
                .debug_struct("Teams")
                .field("app_id", &redacted)
                .field("app_password", &redacted)
                .field("app_tenant_id", &redacted)
                .field("app_type", app_type)
                .field("token_url", token_url)
                .finish(),
            Self::Whatsapp {
                bot_username,
                media_max_bytes,
                api_url,
                ..
            } => f
                .debug_struct("Whatsapp")
                .field("access_token", &redacted)
                .field("phone_number_id", &redacted)
                .field("app_secret", &redacted)
                .field("verify_token", &redacted)
                .field("api_url", api_url)
                .field("bot_username", bot_username)
                .field("media_max_bytes", media_max_bytes)
                .finish(),
            Self::Telegram { groups, mode, .. } => f
                .debug_struct("Telegram")
                .field("bot_token", &redacted)
                .field("webhook_secret", &redacted)
                .field("groups", groups)
                .field("mode", mode)
                .finish(),
            Self::Lark { domain, .. } => f
                .debug_struct("Lark")
                .field("app_id", &redacted)
                .field("app_secret", &redacted)
                .field("verification_token", &redacted)
                .field("encrypt_key", &redacted)
                .field("domain", domain)
                .finish(),
            Self::Linq {
                phone_number,
                base_url,
                ..
            } => f
                .debug_struct("Linq")
                .field("api_key", &redacted)
                .field("signing_secret", &redacted)
                .field("phone_number", phone_number)
                .field("base_url", base_url)
                .finish(),
            Self::LinqWhatsApp {
                phone_number,
                allowed_markets,
                base_url,
                signing_secrets,
                allowed_recipients,
                ..
            } => f
                .debug_struct("LinqWhatsApp")
                .field("api_key", &redacted)
                .field(
                    "signing_secrets",
                    &signing_secrets.iter().map(|_| redacted).collect::<Vec<_>>(),
                )
                .field("phone_number", phone_number)
                .field("allowed_markets", allowed_markets)
                .field(
                    "allowed_recipients",
                    &allowed_recipients.as_ref().map(|_| "<redacted>"),
                )
                .field("base_url", base_url)
                .finish(),
            Self::Photon {
                poll_inbound_messages,
                webhook_secret,
                ..
            } => f
                .debug_struct("Photon")
                .field("project_id", &redacted)
                .field("project_secret", &redacted)
                .field(
                    "webhook_secret",
                    &webhook_secret.as_ref().map(|_| "<redacted>"),
                )
                .field("poll_inbound_messages", poll_inbound_messages)
                .finish(),
        }
    }
}

/// One mounted platform (TS `MessagingPlatform` descriptor half; `adapter`
/// stays with the surface/chat-sdk scope, no live client is built here).
#[derive(Clone, Debug, PartialEq)]
pub struct MountedPlatform {
    pub provider: String,
    /// Vendor adapter name when it differs from `provider` (photon-* -> "imessage",
    /// telegram-* -> "telegram"); equals `provider` otherwise.
    pub adapter_name: String,
    pub capabilities: MessagingCapabilities,
    pub outbound: Option<OutboundSpec>,
    pub address: Option<String>,
    pub config: PlatformConfig,
    pub webhook: WebhookShape,
}

impl MountedPlatform {
    pub fn webhook_path(&self) -> String {
        format!("{WEBHOOK_PATH_PREFIX}/{}", self.provider)
    }
}

fn required<'a>(env: &'a MessagingEnvironment, option: &'a str) -> &'a str {
    env.get(option).expect("mount gated on required option")
}

fn https_base_url(provider: &str, base_url: &str) -> MessagingRestResult<String> {
    let valid = base_url.starts_with("https://")
        && base_url
            .split('/')
            .nth(2)
            .is_some_and(|host| !host.is_empty());
    if !valid {
        return Err(MessagingRestError::new(format!(
            "{provider} baseUrl must use https://"
        )));
    }
    Ok(base_url.trim_end_matches('/').to_owned())
}

fn mount_sendblue(env: &MessagingEnvironment, options: &MessagingMountOptions) -> MountedPlatform {
    let phone_number = required(env, "sendbluePhoneNumber").to_owned();
    let status_callback_url = env
        .inbound_origin
        .as_deref()
        .filter(|origin| origin.starts_with("https://"))
        .map(|origin| {
            format!(
                "{}/api/v1/messaging/webhook/sendblue",
                origin.trim_end_matches('/')
            )
        });
    MountedPlatform {
        provider: "sendblue".into(),
        adapter_name: "sendblue".into(),
        capabilities: SENDBLUE_DESCRIPTOR.capabilities,
        outbound: None,
        address: Some(phone_number.clone()),
        config: PlatformConfig::Sendblue {
            api_key_id: required(env, "sendblueApiKeyId").into(),
            api_secret: required(env, "sendblueApiSecret").into(),
            signing_secret: required(env, "sendblueSigningSecret").into(),
            phone_number,
            status_callback_url,
            base_url: options.sendblue_base_url.clone(),
        },
        webhook: SENDBLUE_DESCRIPTOR.webhook,
    }
}

fn mount_slack(env: &MessagingEnvironment) -> MountedPlatform {
    MountedPlatform {
        provider: "slack".into(),
        adapter_name: "slack".into(),
        capabilities: SLACK_DESCRIPTOR.capabilities,
        outbound: SLACK_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Slack {
            bot_token: required(env, "slackBotToken").into(),
            signing_secret: required(env, "slackSigningSecret").into(),
        },
        webhook: SLACK_DESCRIPTOR.webhook,
    }
}

fn mount_teams(env: &MessagingEnvironment, options: &MessagingMountOptions) -> MountedPlatform {
    MountedPlatform {
        provider: "teams".into(),
        adapter_name: "teams".into(),
        capabilities: TEAMS_DESCRIPTOR.capabilities,
        outbound: None,
        address: None,
        config: PlatformConfig::Teams {
            app_id: required(env, "teamsAppId").into(),
            app_password: required(env, "teamsAppPassword").into(),
            app_tenant_id: required(env, "teamsAppTenantId").into(),
            app_type: "SingleTenant",
            token_url: options.teams_token_url.clone(),
        },
        webhook: TEAMS_DESCRIPTOR.webhook,
    }
}

fn mount_whatsapp(env: &MessagingEnvironment) -> MountedPlatform {
    MountedPlatform {
        provider: "whatsapp".into(),
        adapter_name: "whatsapp".into(),
        capabilities: WHATSAPP_DESCRIPTOR.capabilities,
        outbound: WHATSAPP_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Whatsapp {
            access_token: required(env, "whatsappAccessToken").into(),
            phone_number_id: required(env, "whatsappPhoneNumberId").into(),
            app_secret: required(env, "whatsappAppSecret").into(),
            verify_token: required(env, "whatsappVerifyToken").into(),
            api_url: env.get("whatsappApiUrl").map(str::to_owned),
            bot_username: env
                .get("whatsappBotUsername")
                .map(str::to_owned)
                .unwrap_or_else(|| "whatsapp-bot".into()),
            media_max_bytes: env.whatsapp_media_max_bytes,
        },
        webhook: WHATSAPP_DESCRIPTOR.webhook,
    }
}

fn telegram_platform(
    provider: String,
    bot_token: String,
    webhook_secret: String,
    groups: bool,
    poll_inbound: bool,
) -> MountedPlatform {
    MountedPlatform {
        provider: provider.clone(),
        adapter_name: if provider == "telegram" {
            provider.clone()
        } else {
            "telegram".into()
        },
        // TELEGRAM_GROUPS=off resolves groups=false at mount, as in TS.
        capabilities: MessagingCapabilities {
            groups,
            ..TELEGRAM_DESCRIPTOR.capabilities
        },
        outbound: TELEGRAM_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Telegram {
            bot_token,
            webhook_secret,
            groups,
            mode: if poll_inbound {
                TelegramMode::Auto
            } else {
                TelegramMode::Webhook
            },
        },
        webhook: TELEGRAM_DESCRIPTOR.webhook,
    }
}

fn mount_lark(env: &MessagingEnvironment) -> MessagingRestResult<MountedPlatform> {
    Ok(MountedPlatform {
        provider: "lark".into(),
        adapter_name: "lark".into(),
        capabilities: LARK_DESCRIPTOR.capabilities,
        outbound: LARK_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Lark {
            app_id: required(env, "larkAppId").into(),
            app_secret: required(env, "larkAppSecret").into(),
            verification_token: required(env, "larkVerificationToken").into(),
            encrypt_key: env.get("larkEncryptKey").unwrap_or("").into(),
            domain: lark_domain(env.get("larkDomain"))?,
        },
        webhook: LARK_DESCRIPTOR.webhook,
    })
}

fn mount_linq(
    provider: &str,
    api_key: String,
    signing_secret: String,
    phone_raw: &str,
    base_url: Option<String>,
    options_base: &Option<String>,
) -> MessagingRestResult<MountedPlatform> {
    let phone_number = normalize_e164(Some(phone_raw)).ok_or_else(|| {
        MessagingRestError::new(format!(
            "{provider} phoneNumber must be a valid E.164 phone number"
        ))
    })?;
    let base_url = options_base
        .clone()
        .or(base_url)
        .map(|u| https_base_url("Linq", &u))
        .transpose()?;
    Ok(MountedPlatform {
        provider: provider.into(),
        adapter_name: provider.into(),
        capabilities: LINQ_DESCRIPTOR.capabilities,
        outbound: LINQ_DESCRIPTOR.outbound,
        address: Some(phone_number.clone()),
        config: PlatformConfig::Linq {
            api_key,
            signing_secret,
            phone_number,
            base_url,
        },
        webhook: LINQ_DESCRIPTOR.webhook,
    })
}

fn mount_linq_whatsapp(
    env: &MessagingEnvironment,
    options: &MessagingMountOptions,
) -> MessagingRestResult<MountedPlatform> {
    let phone_number =
        normalize_whatsapp_e164(env.get("linqWhatsappPhoneNumber")).ok_or_else(|| {
            MessagingRestError::new("LINQ_WHATSAPP_PHONE_NUMBER must be a valid E.164 phone number")
        })?;
    let allowed_markets =
        parse_whatsapp_allowed_markets(&[required(env, "linqWhatsappAllowedMarkets").to_owned()])?;
    let allowed_recipients = env
        .get("linqWhatsappAllowedRecipients")
        .map(|v| parse_whatsapp_allowed_recipients(&[v.to_owned()]))
        .transpose()?;
    let mut signing_secrets = vec![required(env, "linqWhatsappSigningSecret").to_owned()];
    if let Some(previous) = env.get("linqWhatsappPreviousSigningSecret") {
        signing_secrets.push(previous.to_owned());
    }
    if signing_secrets
        .iter()
        .any(|s| decode_standard_webhook_secret(s).is_none())
    {
        return Err(MessagingRestError::new(
            "Linq WhatsApp signing secrets must be valid Standard Webhooks base64 secrets",
        ));
    }
    let base_url = options
        .linq_whatsapp_base_url
        .clone()
        .or_else(|| env.get("linqWhatsappApiUrl").map(str::to_owned))
        .map(|u| https_base_url("Linq WhatsApp", &u))
        .transpose()?;
    Ok(MountedPlatform {
        provider: "linq-whatsapp".into(),
        adapter_name: "linq-whatsapp".into(),
        capabilities: LINQ_WHATSAPP_DESCRIPTOR.capabilities,
        outbound: LINQ_WHATSAPP_DESCRIPTOR.outbound,
        address: Some(phone_number.clone()),
        config: PlatformConfig::LinqWhatsApp {
            api_key: required(env, "linqWhatsappApiKey").into(),
            signing_secrets,
            phone_number,
            allowed_markets,
            allowed_recipients,
            base_url,
        },
        webhook: LINQ_WHATSAPP_DESCRIPTOR.webhook,
    })
}

fn photon_platform(
    provider: String,
    project_id: String,
    project_secret: String,
    webhook_secret: Option<String>,
    poll_inbound: bool,
) -> MountedPlatform {
    // V8: without a webhook secret the project has no inbound
    // path here (the gRPC stream is not built); say so once at
    // mount, naming only the provider.
    if webhook_secret.is_none() {
        tracing::warn!(
            provider = %provider,
            "photon project has no webhook secret; PHOTON_WEBHOOK_SECRET is needed for inbound messages"
        );
    }
    MountedPlatform {
        provider: provider.clone(),
        adapter_name: "imessage".into(),
        capabilities: PHOTON_DESCRIPTOR.capabilities,
        outbound: PHOTON_DESCRIPTOR.outbound,
        address: None,
        config: PlatformConfig::Photon {
            project_id,
            project_secret,
            webhook_secret,
            poll_inbound_messages: poll_inbound,
        },
        webhook: PHOTON_DESCRIPTOR.webhook,
    }
}

/// TS `messagingPlatformsFromEnv`: default mount when every required setting
/// is present, plus named mounts; validation failures abort the whole mount.
pub fn messaging_platforms_from_env(
    env: &MessagingEnvironment,
    options: &MessagingMountOptions,
) -> MessagingRestResult<Vec<MountedPlatform>> {
    let mut platforms = Vec::new();
    // sendblue
    if env.has_required(&SENDBLUE_DESCRIPTOR) {
        platforms.push(mount_sendblue(env, options));
    }
    // slack
    if env.has_required(&SLACK_DESCRIPTOR) {
        platforms.push(mount_slack(env));
    }
    // teams
    if env.has_required(&TEAMS_DESCRIPTOR) {
        platforms.push(mount_teams(env, options));
    }
    // whatsapp
    if env.has_required(&WHATSAPP_DESCRIPTOR) {
        platforms.push(mount_whatsapp(env));
    }
    // telegram (+ named bots; duplicate tokens skipped without logging the token)
    let telegram_groups = telegram_groups_enabled(env.get("telegramGroups"))?;
    let telegram_default_mounted = env.has_required(&TELEGRAM_DESCRIPTOR);
    if telegram_default_mounted {
        platforms.push(telegram_platform(
            "telegram".into(),
            required(env, "telegramBotToken").into(),
            required(env, "telegramWebhookSecret").into(),
            telegram_groups,
            options.poll_inbound_messages,
        ));
    }
    {
        let mut tokens: BTreeSet<String> = BTreeSet::new();
        if telegram_default_mounted && let Some(token) = env.get("telegramBotToken") {
            tokens.insert(token.trim().to_owned());
        }
        for bot in &env.telegram_bots {
            let provider = format!("telegram-{}", bot.name);
            if tokens.contains(bot.bot_token.trim()) {
                tracing::warn!(provider = %provider, "skipping Telegram bot that reuses another bot's token");
                continue;
            }
            tokens.insert(bot.bot_token.trim().to_owned());
            platforms.push(telegram_platform(
                provider,
                bot.bot_token.clone(),
                bot.webhook_secret.clone(),
                telegram_groups,
                options.poll_inbound_messages,
            ));
        }
    }
    // lark
    if env.has_required(&LARK_DESCRIPTOR) {
        platforms.push(mount_lark(env)?);
    }
    // linq
    if env.has_required(&LINQ_DESCRIPTOR) {
        platforms.push(mount_linq(
            "linq",
            required(env, "linqApiKey").into(),
            required(env, "linqSigningSecret").into(),
            required(env, "linqPhoneNumber"),
            env.get("linqApiUrl").map(str::to_owned),
            &options.linq_base_url,
        )?);
    }
    // linq-whatsapp
    if env.has_required(&LINQ_WHATSAPP_DESCRIPTOR) {
        platforms.push(mount_linq_whatsapp(env, options)?);
    }
    // photon (+ named projects; duplicate project ids skipped)
    let photon_default_mounted = env.has_required(&PHOTON_DESCRIPTOR);
    if photon_default_mounted {
        platforms.push(photon_platform(
            "photon".into(),
            required(env, "photonProjectId").into(),
            required(env, "photonProjectSecret").into(),
            env.get("photonWebhookSecret").map(str::to_owned),
            options.poll_inbound_messages,
        ));
    }
    {
        let mut project_ids: BTreeSet<String> = BTreeSet::new();
        if photon_default_mounted && let Some(id) = env.get("photonProjectId") {
            project_ids.insert(id.to_owned());
        }
        for project in &env.photon_projects {
            let provider = format!("photon-{}", project.name);
            if project_ids.contains(&project.project_id) {
                tracing::warn!(provider = %provider, "skipping Photon project that reuses another provider's project");
                continue;
            }
            project_ids.insert(project.project_id.clone());
            platforms.push(photon_platform(
                provider,
                project.project_id.clone(),
                project.project_secret.clone(),
                project.webhook_secret.clone(),
                options.poll_inbound_messages,
            ));
        }
    }
    Ok(platforms)
}

/// TS `isMessagingEnabled` minus the test-runner clause (callers own that).
pub fn is_messaging_enabled(platforms: &[MountedPlatform]) -> bool {
    !platforms.is_empty()
}

/// TS `isMessagingSurfaceEnabled` open-signup gate.
pub fn is_messaging_surface_enabled(
    platforms: &[MountedPlatform],
    deployment_model_configured: bool,
    open_signup: bool,
) -> bool {
    is_messaging_enabled(platforms) && (!open_signup || deployment_model_configured)
}

// ---- outbound status events (TS MessagingOutboundStatus) ----

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundStatus {
    #[serde(rename = "type")]
    pub event_type: String,
    pub provider: String,
    pub handle: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
}

impl OutboundStatus {
    fn new(provider: &str, handle: &str, status: &str) -> Self {
        Self {
            event_type: "status".into(),
            provider: provider.into(),
            handle: handle.into(),
            status: status.into(),
            transport: None,
            error_code: None,
        }
    }
}

fn field_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    as_record(value).and_then(|r| string_field(r, key))
}

fn parse_iso_ms(value: Option<&str>) -> Option<i64> {
    let text = value?;
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

// Slack (slack-messaging.ts)
pub fn is_slack_message_ts(handle: &str) -> bool {
    let mut parts = handle.split('.');
    matches!((parts.next(), parts.next(), parts.next()), (Some(a), Some(b), None)
        if !a.is_empty() && !b.is_empty() && a.bytes().all(|c| c.is_ascii_digit()) && b.bytes().all(|c| c.is_ascii_digit()))
}

const SLACK_PERMANENT_ERRORS: [&str; 7] = [
    "channel_not_found",
    "not_in_channel",
    "is_archived",
    "invalid_auth",
    "account_inactive",
    "token_revoked",
    "cant_delete_message",
];

pub fn is_slack_permanent_error(platform_error: Option<&str>) -> bool {
    platform_error.is_some_and(|e| SLACK_PERMANENT_ERRORS.contains(&e))
}

/// Slack's per-event redelivery marker (`slack:event-delivered:<event_id>`).
pub fn slack_redelivery_keys(payload: &Value) -> Vec<String> {
    as_record(payload)
        .and_then(|r| string_field(r, "event_id"))
        .map(|id| format!("slack:event-delivered:{id}"))
        .into_iter()
        .collect()
}

/// Team-room fields pulled from a raw Slack event (enrichSlackTeamRoom).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SlackTeamRoomEnrichment {
    pub workspace_id: Option<String>,
    pub conversation_key: Option<String>,
    pub sender_is_bot: bool,
    pub reply_thread_id: Option<Option<String>>,
    pub kind: Option<&'static str>,
}

pub fn enrich_slack_team_room(
    base_is_direct: bool,
    base_mentions_bot: bool,
    raw: &Value,
) -> SlackTeamRoomEnrichment {
    let Some(root) = as_record(raw) else {
        return SlackTeamRoomEnrichment::default();
    };
    let empty = serde_json::Map::new();
    let event = root.get("event").and_then(as_record).unwrap_or(root);
    let bot_profile = event
        .get("bot_profile")
        .and_then(as_record)
        .unwrap_or(&empty);
    let mut out = SlackTeamRoomEnrichment {
        workspace_id: string_field(root, "team_id")
            .or_else(|| string_field(event, "team"))
            .or_else(|| string_field(event, "team_id"))
            .map(str::to_owned),
        conversation_key: string_field(event, "channel").map(str::to_owned),
        sender_is_bot: false,
        reply_thread_id: Some(string_field(event, "thread_ts").map(str::to_owned)),
        kind: None,
    };
    let _ = &bot_profile;
    out.sender_is_bot = string_field(event, "bot_id").is_some()
        || string_field(bot_profile, "id").is_some()
        || event.get("bot_id").is_some_and(Value::is_string)
        || event.get("subtype").and_then(Value::as_str) == Some("bot_message");
    if !base_is_direct {
        out.kind = Some(
            if string_field(event, "type") == Some("app_mention") || base_mentions_bot {
                "mention"
            } else {
                "ambient"
            },
        );
    }
    out
}

/// Slack Web API base (hermes-slack transport shape).
pub const SLACK_API_BASE: &str = "https://slack.com/api";

// Sendblue (sendblue-messaging.ts)
pub fn encode_sendblue_thread_id(
    from_number: &str,
    contact_number: Option<&str>,
    group_id: Option<&str>,
) -> String {
    let from = base64url_encode(from_number.as_bytes());
    match group_id {
        Some(group) => format!("sendblue:{from}:g:{}", base64url_encode(group.as_bytes())),
        None => format!(
            "sendblue:{from}:{}",
            base64url_encode(contact_number.unwrap_or("").as_bytes())
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendblueThreadId {
    pub from_number: String,
    pub contact_number: Option<String>,
    pub group_id: Option<String>,
}

pub fn decode_sendblue_thread_id(thread_id: &str) -> MessagingRestResult<SendblueThreadId> {
    let err = || MessagingRestError::InvalidThreadId {
        provider: "sendblue".into(),
        id: thread_id.into(),
    };
    let mut parts = thread_id.split(':');
    if parts.next() != Some("sendblue") {
        return Err(err());
    }
    let (Some(from), Some(rest)) = (parts.next(), parts.next()) else {
        return Err(err());
    };
    let from_number = base64url_decode(from)
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(err)?;
    if rest == "g" {
        let group = parts.next().ok_or_else(err)?;
        let group_id = base64url_decode(group)
            .and_then(|b| String::from_utf8(b).ok())
            .ok_or_else(err)?;
        return Ok(SendblueThreadId {
            from_number,
            contact_number: None,
            group_id: Some(group_id),
        });
    }
    let contact_number = base64url_decode(rest)
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(err)?;
    Ok(SendblueThreadId {
        from_number,
        contact_number: Some(contact_number),
        group_id: None,
    })
}

pub fn is_sendblue_dm(thread_id: &str) -> bool {
    decode_sendblue_thread_id(thread_id).is_ok_and(|t| t.group_id.is_none())
}

/// Sendblue outbound delivery webhooks (`is_outbound` + `message_handle`).
pub fn parse_sendblue_statuses(payload: &Value) -> Vec<OutboundStatus> {
    let Some(body) = as_record(payload) else {
        return Vec::new();
    };
    if body.get("is_outbound") != Some(&Value::Bool(true)) {
        return Vec::new();
    }
    let Some(handle) = string_field(body, "message_handle") else {
        return Vec::new();
    };
    vec![OutboundStatus::new(
        "sendblue",
        handle,
        string_field(body, "status").unwrap_or(""),
    )]
}

/// Roster addresses excluding our own line (sendblue-messaging.ts participants).
pub fn sendblue_participants(raw: &Value, line_number: &str) -> Vec<String> {
    let Some(list) = as_record(raw)
        .and_then(|r| r.get("participants"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    list.iter()
        .filter_map(Value::as_str)
        .filter(|entry| *entry != line_number)
        .map(str::to_owned)
        .collect()
}

/// Roster currency time = the message `date_sent` (epoch ms).
pub fn sendblue_roster_at_ms(raw: &Value) -> Option<i64> {
    parse_iso_ms(field_str(raw, "date_sent"))
}

pub fn sendblue_group_name(raw: &Value) -> Option<&str> {
    field_str(raw, "group_display_name")
}

pub fn sendblue_transport(raw: &Value) -> Option<&str> {
    match field_str(raw, "service") {
        Some(s @ ("iMessage" | "SMS" | "RCS")) => Some(s),
        _ => None,
    }
}

// Lark thread ids (lark thread-id.ts)
pub fn encode_lark_thread_id(chat_id: &str, thread_id: Option<&str>) -> String {
    let base = format!("lark:{}", base64url_encode(chat_id.as_bytes()));
    match thread_id {
        Some(thread) => format!("{base}:{}", base64url_encode(thread.as_bytes())),
        None => base,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LarkThreadId {
    pub chat_id: String,
    pub thread_id: Option<String>,
}

pub fn decode_lark_thread_id(thread_id: &str) -> MessagingRestResult<LarkThreadId> {
    let err = || {
        MessagingRestError::new(format!(
            "Invalid thread ID prefix: {}",
            thread_id.split(':').next().unwrap_or("")
        ))
    };
    let mut parts = thread_id.split(':');
    if parts.next() != Some("lark") {
        return Err(err());
    }
    let Some(chat_seg) = parts.next().filter(|s| !s.is_empty()) else {
        return Err(MessagingRestError::new("Thread ID missing chatId segment"));
    };
    let chat_id = base64url_decode(chat_seg)
        .and_then(|b| String::from_utf8(b).ok())
        .ok_or_else(|| MessagingRestError::new("Thread ID missing chatId segment"))?;
    let thread_id = parts.next().map(|seg| {
        base64url_decode(seg)
            .and_then(|b| String::from_utf8(b).ok())
            .unwrap_or_default()
    });
    Ok(LarkThreadId { chat_id, thread_id })
}

// Linq (linq-messaging.ts + linq-helpers.ts)
pub fn encode_linq_thread_id(chat_id: &str, pending_handle: Option<&str>) -> String {
    match pending_handle {
        Some(handle) => format!("linq:pending:{handle}"),
        None => format!("linq:{chat_id}"),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinqThreadId {
    pub chat_id: String,
    pub is_group: Option<bool>,
    pub pending_handle: Option<String>,
}

pub fn decode_linq_thread_id(thread_id: &str) -> MessagingRestResult<LinqThreadId> {
    let err = || MessagingRestError::InvalidThreadId {
        provider: "linq".into(),
        id: thread_id.into(),
    };
    let parts: Vec<&str> = thread_id.split(':').collect();
    if parts.first() != Some(&"linq") || parts.get(1).is_none_or(|s| s.is_empty()) {
        return Err(err());
    }
    if parts[1] == "pending" {
        let handle = thread_id
            .strip_prefix("linq:pending:")
            .filter(|s| !s.is_empty())
            .ok_or_else(err)?;
        return Ok(LinqThreadId {
            chat_id: String::new(),
            is_group: Some(false),
            pending_handle: Some(handle.to_owned()),
        });
    }
    match parts.get(2) {
        Some(&"group") => Ok(LinqThreadId {
            chat_id: parts[1].into(),
            is_group: Some(true),
            pending_handle: None,
        }),
        Some(&"dm") => Ok(LinqThreadId {
            chat_id: parts[1].into(),
            is_group: Some(false),
            pending_handle: None,
        }),
        Some(_) => Err(err()),
        None => Ok(LinqThreadId {
            chat_id: parts[1].into(),
            is_group: None,
            pending_handle: None,
        }),
    }
}

/// Deterministic Linq idempotency key clamped to 255 chars (sha256 suffix past the cap).
pub fn clamp_linq_idempotency_key(key: &str) -> String {
    if key.chars().count() <= 255 {
        return key.to_owned();
    }
    let digest = sha256_hex(key.as_bytes());
    let keep = 255 - digest.len() - 1;
    format!("{}:{}", key.chars().take(keep).collect::<String>(), digest)
}

/// Linq messages.create params: every send leaves from the configured line.
pub fn linq_create_params(line_number: &str, mut params: serde_json::Map<String, Value>) -> Value {
    params.insert("from".into(), json!(line_number));
    Value::Object(params)
}

/// HTTP 400/401/403/404/422 from Linq are permanent; 429 and 5xx retry.
pub fn is_permanent_linq_send_error(status: u16) -> bool {
    matches!(status, 400 | 401 | 403 | 404 | 422)
}

const LINQ_STATUS_EVENTS: [(&str, &str); 4] = [
    ("message.sent", "SENT"),
    ("message.delivered", "DELIVERED"),
    ("message.read", "READ"),
    ("message.failed", "FAILED"),
];

fn linq_nested_service(record: &serde_json::Map<String, Value>) -> Option<&str> {
    string_field(record, "service")
        .or_else(|| {
            record
                .get("message")
                .and_then(as_record)
                .and_then(|m| string_field(m, "service"))
        })
        .or_else(|| {
            record
                .get("sender_handle")
                .and_then(as_record)
                .and_then(|m| string_field(m, "service"))
        })
}

pub fn linq_transport(raw: &Value) -> Option<&str> {
    match as_record(raw).and_then(linq_nested_service) {
        Some(s @ ("iMessage" | "SMS" | "RCS")) => Some(s),
        _ => None,
    }
}

pub fn linq_sent_at_ms(raw: &Value) -> Option<i64> {
    let record = as_record(raw)?;
    let value = string_field(record, "sent_at")
        .or_else(|| {
            record
                .get("message")
                .and_then(as_record)
                .and_then(|m| string_field(m, "sent_at"))
        })
        .or_else(|| string_field(record, "received_at"));
    parse_iso_ms(value)
}

pub fn linq_event_owner_phone(data: &Value) -> Option<String> {
    let record = as_record(data)?;
    let chat = record.get("chat").and_then(as_record);
    let owner = chat.and_then(|c| c.get("owner_handle")).and_then(as_record);
    normalize_e164(
        owner
            .and_then(|h| string_field(h, "handle"))
            .or_else(|| {
                record
                    .get("recipient_handle")
                    .and_then(as_record)
                    .and_then(|h| string_field(h, "handle"))
            })
            .or_else(|| string_field(record, "recipient_phone")),
    )
}

pub fn linq_event_sender_phone(data: &Value) -> Option<String> {
    let record = as_record(data)?;
    normalize_e164(
        record
            .get("sender_handle")
            .and_then(as_record)
            .and_then(|h| string_field(h, "handle"))
            .or_else(|| {
                record
                    .get("from_handle")
                    .and_then(as_record)
                    .and_then(|h| string_field(h, "handle"))
            })
            .or_else(|| string_field(record, "from")),
    )
}

/// Linq delivery statuses, scoped to the configured line when reported.
pub fn parse_linq_statuses(
    payload: &Value,
    configured_line_number: Option<&str>,
) -> Vec<OutboundStatus> {
    let Some(envelope) = as_record(payload) else {
        return Vec::new();
    };
    let Some((_, status)) = string_field(envelope, "event_type")
        .and_then(|t| LINQ_STATUS_EVENTS.iter().find(|(e, _)| *e == t))
    else {
        return Vec::new();
    };
    let Some(data) = envelope.get("data").and_then(as_record) else {
        return Vec::new();
    };
    if let Some(line) = configured_line_number
        && linq_event_owner_phone(&Value::Object(data.clone())).as_deref() != Some(line)
    {
        return Vec::new();
    }
    let data_value = Value::Object(data.clone());
    let message = data.get("message").and_then(as_record);
    let Some(handle) = string_field(data, "id")
        .or_else(|| string_field(data, "message_id"))
        .or_else(|| message.and_then(|m| string_field(m, "id")))
    else {
        return Vec::new();
    };
    let mut out = OutboundStatus::new("linq", handle, status);
    out.transport = linq_transport(&data_value).map(str::to_owned);
    if *status == "FAILED" {
        let error = data.get("error").and_then(as_record);
        let code = data
            .get("code")
            .or_else(|| error.and_then(|e| e.get("code")));
        out.error_code = code
            .map(|c| match c {
                Value::Number(n) => n.to_string(),
                Value::String(s) => s.clone(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty());
    }
    vec![out]
}

// Linq WhatsApp (linq-whatsapp-adapter.ts / -webhook.ts)
pub const LINQ_WHATSAPP_DEFAULT_BASE_URL: &str = "https://whatsapp.messages.api.linqapp.com/v1";

/// Formats an outbox key to Linq WhatsApp's `Idempotency-Key` grammar (`^[!-~]{1,255}$`).
pub fn format_linq_whatsapp_idempotency_key(key: &str) -> String {
    let printable = key.chars().all(|c| ('!'..='~').contains(&c)) && !key.is_empty();
    let safe: String = if printable {
        key.to_owned()
    } else {
        let replaced: String = key
            .chars()
            .map(|c| if ('!'..='~').contains(&c) { c } else { '_' })
            .collect();
        let trimmed = replaced.trim_matches('_');
        if trimmed.is_empty() {
            "key".to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    if safe.chars().count() <= 255 {
        return safe;
    }
    let digest = sha256_hex(key.as_bytes());
    let keep = 255 - digest.len() - 1;
    format!("{}:{}", safe.chars().take(keep).collect::<String>(), digest)
}

/// REST classification (linq-whatsapp-adapter.ts `isPermanentLinqWhatsAppSendError`).
pub fn is_permanent_linq_whatsapp_send_error(status: u16, code: Option<i64>) -> bool {
    if status == 429 || status >= 500 {
        return false;
    }
    if let Some(code) = code {
        if code == 2036 || (1000..3000).contains(&code) || (4000..5000).contains(&code) {
            return true;
        }
        if (3000..4000).contains(&code) {
            return false;
        }
    }
    matches!(status, 400 | 401 | 403 | 404 | 422)
}

/// Linq WhatsApp `ErrorEnvelope` fields read off a failed response body.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LinqWhatsAppApiErrorInfo {
    pub message: String,
    pub code: Option<i64>,
    pub retry_after_seconds: Option<u64>,
    pub request_id: Option<String>,
}

pub fn parse_linq_whatsapp_api_error(
    status: u16,
    payload: &Value,
    retry_after_header_ms: Option<u64>,
) -> LinqWhatsAppApiErrorInfo {
    let _ = status;
    let envelope = as_record(payload);
    let body = envelope.and_then(|e| e.get("error")).and_then(as_record);
    let code = body.and_then(|b| b.get("code")).and_then(Value::as_i64);
    let mut info = LinqWhatsAppApiErrorInfo {
        message: body
            .and_then(|b| string_field(b, "message"))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Linq WhatsApp API error ({status})")),
        code,
        retry_after_seconds: None,
        request_id: envelope
            .and_then(|e| string_field(e, "request_id"))
            .map(str::to_owned),
    };
    let body_retry = body
        .and_then(|b| b.get("retry_after"))
        .and_then(Value::as_f64)
        .filter(|n| *n > 0.0);
    if let Some(seconds) = body_retry {
        info.retry_after_seconds = Some(seconds.ceil() as u64);
    } else if let Some(ms) = retry_after_header_ms.filter(|ms| *ms > 0) {
        info.retry_after_seconds = Some(ms.div_ceil(1000));
    }
    info
}

pub fn parse_linq_whatsapp_statuses(
    payload: &Value,
    configured_phone_number: Option<&str>,
) -> Vec<OutboundStatus> {
    let Some(envelope) = as_record(payload) else {
        return Vec::new();
    };
    let Some((_, status)) = string_field(envelope, "type")
        .and_then(|t| LINQ_STATUS_EVENTS.iter().find(|(e, _)| *e == t))
    else {
        return Vec::new();
    };
    let Some(data) = envelope.get("data").and_then(as_record) else {
        return Vec::new();
    };
    let message = data.get("message").and_then(as_record);
    if let Some(line) = configured_phone_number {
        let raw_from = message
            .and_then(|m| string_field(m, "from"))
            .or_else(|| string_field(data, "from"));
        if normalize_whatsapp_e164(raw_from).as_deref() != Some(line) {
            return Vec::new();
        }
    }
    let Some(handle) = message
        .and_then(|m| string_field(m, "id"))
        .or_else(|| string_field(data, "message_id"))
    else {
        return Vec::new();
    };
    let mut out = OutboundStatus::new("linq-whatsapp", handle, status);
    if *status == "FAILED" {
        let failure = message
            .and_then(|m| m.get("failure"))
            .and_then(as_record)
            .or_else(|| data.get("failure").and_then(as_record));
        out.error_code = failure
            .and_then(|f| string_field(f, "code"))
            .map(str::to_owned);
    }
    vec![out]
}

pub fn linq_whatsapp_sent_at_ms(raw: &Value) -> Option<i64> {
    let envelope = as_record(raw)?;
    let message = envelope
        .get("data")
        .and_then(as_record)
        .and_then(|d| d.get("message"))
        .and_then(as_record);
    parse_iso_ms(message.and_then(|m| string_field(m, "created_at")))
        .or_else(|| parse_iso_ms(string_field(envelope, "timestamp")))
}

pub fn encode_linq_whatsapp_thread_id(chat_id: &str) -> String {
    format!("linq-whatsapp:{chat_id}")
}

pub fn decode_linq_whatsapp_thread_id(thread_id: &str) -> MessagingRestResult<String> {
    thread_id
        .strip_prefix("linq-whatsapp:")
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| MessagingRestError::InvalidThreadId {
            provider: "linq-whatsapp".into(),
            id: thread_id.into(),
        })
}

// WhatsApp (whatsapp-messaging.ts)
pub const WHATSAPP_MEDIA_HOSTS: [&str; 2] = ["fbcdn.net", "fbsbx.com"];
pub const WHATSAPP_REENGAGEMENT_REQUIRED: i64 = 131_047;

/// WhatsApp async delivery statuses from `entry[].changes[].value.statuses[]`.
pub fn parse_whatsapp_statuses(payload: &Value) -> Vec<OutboundStatus> {
    let mut out = Vec::new();
    let Some(entries) = as_record(payload)
        .and_then(|r| r.get("entry"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for entry in entries {
        let Some(changes) = as_record(entry)
            .and_then(|e| e.get("changes"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for change in changes {
            let Some(statuses) = as_record(change)
                .and_then(|c| c.get("value"))
                .and_then(as_record)
                .and_then(|v| v.get("statuses"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for item in statuses {
                let Some(record) = as_record(item) else {
                    continue;
                };
                let (Some(handle), Some(status)) =
                    (string_field(record, "id"), string_field(record, "status"))
                else {
                    continue;
                };
                out.push(OutboundStatus::new(
                    "whatsapp",
                    handle,
                    &status.to_ascii_uppercase(),
                ));
            }
        }
    }
    out
}

/// Media URL trust rule: same origin as the Graph API, or a WhatsApp media host over HTTPS.
pub fn is_whatsapp_media_url(value: &str, graph_api_url: &str) -> bool {
    let Ok(url) = value.parse::<reqwest::Url>() else {
        return false;
    };
    let origin = |u: &reqwest::Url| {
        format!(
            "{}://{}:{}",
            u.scheme(),
            u.host_str().unwrap_or(""),
            u.port_or_known_default().unwrap_or(0)
        )
    };
    if let Ok(graph) = graph_api_url.parse::<reqwest::Url>()
        && origin(&url) == origin(&graph)
    {
        return true;
    }
    url.scheme() == "https"
        && url.port().is_none()
        && url.host_str().is_some_and(|host| {
            WHATSAPP_MEDIA_HOSTS
                .iter()
                .any(|h| host == *h || host.ends_with(&format!(".{h}")))
        })
}

// Telegram (telegram-messaging.ts)
pub fn is_telegram_blocked_error(error_name: &str) -> bool {
    error_name == "PermissionError"
}

/// Verified bot link address: `@` + `^[a-zA-Z][a-zA-Z0-9_]{4,31}$` after trimming.
pub fn telegram_link_address(username: Option<&str>) -> Option<String> {
    let name = username?
        .trim()
        .strip_prefix('@')
        .unwrap_or(username?.trim());
    let valid = name.len() >= 5
        && name.len() <= 32
        && name.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| format!("@{name}"))
}

pub fn telegram_channel_name(raw: &Value) -> Option<&str> {
    as_record(raw)
        .and_then(|r| r.get("chat"))
        .and_then(as_record)
        .and_then(|c| string_field(c, "title"))
}

pub fn telegram_accepts_group(raw: &Value) -> bool {
    as_record(raw)
        .and_then(|r| r.get("chat"))
        .and_then(as_record)
        .and_then(|c| c.get("type"))
        .and_then(Value::as_str)
        != Some("channel")
}

/// Forum topics keep their thread id; plain replies collapse to the group id.
pub fn telegram_group_thread_id(thread_id: &str, raw: &Value) -> String {
    if as_record(raw).is_some_and(|r| r.get("is_topic_message") == Some(&Value::Bool(true))) {
        return thread_id.to_owned();
    }
    let parts: Vec<&str> = thread_id.split(':').collect();
    if parts.len() == 3 && parts[0] == "telegram" {
        format!("{}:{}", parts[0], parts[1])
    } else {
        thread_id.to_owned()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelegramDepartures {
    pub addresses: Vec<String>,
    pub bot_left: bool,
}

pub fn telegram_departures(raw: &Value, bot_user_id: Option<&str>) -> Option<TelegramDepartures> {
    let id = as_record(raw)?
        .get("left_chat_member")
        .and_then(as_record)?
        .get("id")?;
    let id_text = match id {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        _ => return None,
    };
    Some(if bot_user_id == Some(id_text.as_str()) {
        TelegramDepartures {
            addresses: Vec::new(),
            bot_left: true,
        }
    } else {
        TelegramDepartures {
            addresses: vec![id_text],
            bot_left: false,
        }
    })
}

// ---- pure request builders (no live send in this wave) ----

/// A fully-built vendor request: the live path and the emulator consume the same value.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestSpec {
    pub provider: String,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

impl RequestSpec {
    fn new(
        provider: &str,
        method: &str,
        url: String,
        headers: Vec<(String, String)>,
        body: Value,
    ) -> Self {
        Self {
            provider: provider.into(),
            method: method.into(),
            url,
            headers,
            body,
        }
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    /// Response handle (`id`/`ts`/`message_handle`) when the vendor body carries one.
    pub fn response_handle(&self, response: &Value) -> Option<String> {
        let root = as_record(response)?;
        let borrowed = string_field(root, "message_handle")
            .or_else(|| string_field(root, "id"))
            .or_else(|| string_field(root, "ts"))
            .or_else(|| {
                root.get("messages")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .and_then(|m| field_str(m, "id"))
            })
            .or_else(|| root.get("result").and_then(|r| field_str(r, "message_id")));
        if let Some(handle) = borrowed {
            return Some(handle.to_owned());
        }
        // Telegram `result.message_id` is a JSON number; the handle is
        // its decimal string (TS adapter behavior).
        root.get("result")
            .and_then(|r| r.get("message_id"))
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
    }
}

fn bearer(token: &str) -> Vec<(String, String)> {
    vec![("authorization".into(), format!("Bearer {token}"))]
}

/// Slack `chat.postMessage` (reply_broadcast only with the broadcast flag, TS mount).
pub fn slack_post_message(
    token: &str,
    channel: &str,
    text: &str,
    broadcast_reply: bool,
) -> RequestSpec {
    let mut body = json!({ "channel": channel, "text": text });
    if broadcast_reply {
        body["reply_broadcast"] = json!(true);
    }
    RequestSpec::new(
        "slack",
        "POST",
        format!("{SLACK_API_BASE}/chat.postMessage"),
        bearer(token),
        body,
    )
}

/// Slack `conversations.open` parameters: opens (or reuses) the DM
/// channel with one user (TS adapter `openDM`).
pub fn slack_open_dm(token: &str, user_id: &str) -> RequestSpec {
    RequestSpec::new(
        "slack",
        "POST",
        format!("{SLACK_API_BASE}/conversations.open"),
        bearer(token),
        json!({ "users": user_id }),
    )
}

/// Slack `files.getUploadURLExternal` parameters (file posts).
pub fn slack_get_upload_url(token: &str, filename: &str, length: u64) -> RequestSpec {
    RequestSpec::new(
        "slack",
        "POST",
        format!("{SLACK_API_BASE}/files.getUploadURLExternal"),
        bearer(token),
        json!({ "filename": filename, "length": length }),
    )
}

/// Slack `files.completeUploadExternal` parameters (file posts).
pub fn slack_complete_upload(
    token: &str,
    channel_id: &str,
    file_id: &str,
    title: &str,
    thread_ts: Option<&str>,
) -> RequestSpec {
    let mut body = json!({
        "channel_id": channel_id,
        "files": [{ "id": file_id, "title": title }],
    });
    if let Some(thread_ts) = thread_ts {
        body["thread_ts"] = json!(thread_ts);
    }
    RequestSpec::new(
        "slack",
        "POST",
        format!("{SLACK_API_BASE}/files.completeUploadExternal"),
        bearer(token),
        body,
    )
}

/// Slack `chat.getPermalink` parameters (messageLinks capability).
pub fn slack_get_permalink(token: &str, channel: &str, message_ts: &str) -> RequestSpec {
    RequestSpec::new(
        "slack",
        "POST",
        format!("{SLACK_API_BASE}/chat.getPermalink"),
        bearer(token),
        json!({ "channel": channel, "message_ts": message_ts }),
    )
}

/// Only a well-formed Slack timestamp may reach delete (`ephemeral:` ids refused).
pub fn slack_delete_allowed(handle: &str) -> bool {
    is_slack_message_ts(handle)
}

/// Sendblue DM send (`/api/send-message`, emulator.ts body shape).
pub fn sendblue_send_message(
    base_url: &str,
    api_key_id: &str,
    api_secret: &str,
    to_number: &str,
    content: &str,
    from_number: Option<&str>,
) -> RequestSpec {
    let mut body = json!({ "number": to_number, "content": content });
    if let Some(from) = from_number {
        body["from_number"] = json!(from);
    }
    RequestSpec::new(
        "sendblue",
        "POST",
        format!("{}/api/send-message", base_url.trim_end_matches('/')),
        vec![
            ("sb-api-key-id".into(), api_key_id.into()),
            ("sb-api-secret-key".into(), api_secret.into()),
            ("content-type".into(), "application/json".into()),
        ],
        body,
    )
}

/// Sendblue DM media send (`/api/send-message` with `media_url`).
pub fn sendblue_send_media_message(
    base_url: &str,
    api_key_id: &str,
    api_secret: &str,
    to_number: &str,
    content: &str,
    media_url: &str,
    from_number: Option<&str>,
) -> RequestSpec {
    let mut body = json!({ "number": to_number, "content": content, "media_url": media_url });
    if let Some(from) = from_number {
        body["from_number"] = json!(from);
    }
    RequestSpec::new(
        "sendblue",
        "POST",
        format!("{}/api/send-message", base_url.trim_end_matches('/')),
        vec![
            ("sb-api-key-id".into(), api_key_id.into()),
            ("sb-api-secret-key".into(), api_secret.into()),
            ("content-type".into(), "application/json".into()),
        ],
        body,
    )
}

/// Sendblue group send (`/api/send-group-message`).
pub fn sendblue_send_group_message(
    base_url: &str,
    api_key_id: &str,
    api_secret: &str,
    group_id: &str,
    content: &str,
) -> RequestSpec {
    RequestSpec::new(
        "sendblue",
        "POST",
        format!("{}/api/send-group-message", base_url.trim_end_matches('/')),
        vec![
            ("sb-api-key-id".into(), api_key_id.into()),
            ("sb-api-secret-key".into(), api_secret.into()),
            ("content-type".into(), "application/json".into()),
        ],
        json!({ "group_id": group_id, "content": content }),
    )
}

/// Linq message create body: configured line in `from`, text part in `message`.
pub fn linq_send_message(
    line_number: &str,
    to_handle: &str,
    text: &str,
    idempotency_key: &str,
) -> Value {
    linq_create_params(
        line_number,
        json!({
            "to": to_handle,
            "message": text,
            "idempotency_key": clamp_linq_idempotency_key(idempotency_key),
        })
        .as_object()
        .cloned()
        .unwrap_or_default(),
    )
}

/// Linq WhatsApp text send (adapter postOnce: `{parts:[{type:"text",body}]}` + Idempotency-Key).
pub fn linq_whatsapp_post_message(
    base_url: Option<&str>,
    api_key: &str,
    chat_id: &str,
    text: &str,
    idempotency_key: Option<&str>,
) -> MessagingRestResult<RequestSpec> {
    let text = text.trim();
    if text.is_empty() {
        return Err(MessagingRestError::new(
            "Linq WhatsApp message text cannot be empty",
        ));
    }
    let base = base_url
        .unwrap_or(LINQ_WHATSAPP_DEFAULT_BASE_URL)
        .trim_end_matches('/');
    let mut headers = bearer(api_key);
    headers.push(("content-type".into(), "application/json".into()));
    if let Some(key) = idempotency_key {
        headers.push((
            "idempotency-key".into(),
            format_linq_whatsapp_idempotency_key(key),
        ));
    }
    Ok(RequestSpec::new(
        "linq-whatsapp",
        "POST",
        format!("{base}/chats/{chat_id}/messages"),
        headers,
        json!({ "parts": [{ "type": "text", "body": text }] }),
    ))
}

/// Telegram `sendMessage` Bot API body.
pub fn telegram_send_message(bot_token: &str, chat_id: &str, text: &str) -> RequestSpec {
    RequestSpec::new(
        "telegram",
        "POST",
        format!("https://api.telegram.org/bot{bot_token}/sendMessage"),
        vec![("content-type".into(), "application/json".into())],
        json!({ "chat_id": chat_id, "text": text }),
    )
}

/// WhatsApp Graph text send (`{messaging_product:"whatsapp", to, text:{body}}`).
pub fn whatsapp_send_text(
    access_token: &str,
    api_url: Option<&str>,
    phone_number_id: &str,
    to: &str,
    body_text: &str,
) -> RequestSpec {
    let base = api_url
        .unwrap_or("https://graph.facebook.com/v21.0")
        .trim_end_matches('/');
    RequestSpec::new(
        "whatsapp",
        "POST",
        format!("{base}/{phone_number_id}/messages"),
        bearer(access_token),
        json!({
            "messaging_product": "whatsapp",
            "to": to,
            "type": "text",
            "text": { "body": body_text },
        }),
    )
}

/// WhatsApp media upload URL (`POST /{phone-id}/media`, multipart).
pub fn whatsapp_media_upload_url(api_url: Option<&str>, phone_number_id: &str) -> String {
    let base = api_url
        .unwrap_or("https://graph.facebook.com/v21.0")
        .trim_end_matches('/');
    format!("{base}/{phone_number_id}/media")
}

/// WhatsApp media message send (`POST /{phone-id}/messages` with a
/// previously uploaded media id).
#[allow(clippy::too_many_arguments)]
pub fn whatsapp_send_media(
    access_token: &str,
    api_url: Option<&str>,
    phone_number_id: &str,
    to: &str,
    media_type: &str,
    media_id: &str,
    caption: Option<&str>,
    filename: Option<&str>,
) -> RequestSpec {
    let base = api_url
        .unwrap_or("https://graph.facebook.com/v21.0")
        .trim_end_matches('/');
    let mut media = json!({ "id": media_id });
    if let Some(caption) = caption {
        media["caption"] = json!(caption);
    }
    if media_type == "document"
        && let Some(filename) = filename
    {
        media["filename"] = json!(filename);
    }
    RequestSpec::new(
        "whatsapp",
        "POST",
        format!("{base}/{phone_number_id}/messages"),
        bearer(access_token),
        json!({
            "messaging_product": "whatsapp",
            "recipient_type": "individual",
            "to": to,
            "type": media_type,
            media_type: media,
        }),
    )
}

/// Lark IM post body fields (msg_type post + md content).
pub fn lark_post_message_body(chat_id: &str, markdown: &str) -> Value {
    json!({ "receive_id": chat_id, "msg_type": "post", "content": lark_post_content(markdown) })
}

// ---- emulator twins (fake before live; offline only) ----

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordedRequest {
    pub provider: String,
    pub method: String,
    pub url: String,
    pub body: Value,
}

/// In-memory fake for every REST messaging vendor: records sends, hands out
/// deterministic provider-shaped success bodies, and can fail the next N
/// sends with HTTP 500 (SendBlueEmulator `failNextSends`).
#[derive(Clone, Debug, Default)]
pub struct FakeMessagingApi {
    pub recorded: Vec<RecordedRequest>,
    fail_remaining: usize,
    counter: u64,
}

impl FakeMessagingApi {
    pub fn new() -> Self {
        Self::default()
    }

    /// Next `count` send calls fail with HTTP 500 `{status:"ERROR"}` like the TS emulator.
    pub fn fail_next_sends(&mut self, count: usize) {
        self.fail_remaining = count;
    }

    fn next_id(&mut self) -> u64 {
        self.counter += 1;
        self.counter
    }

    /// Executes one built request offline; returns (http status, vendor body).
    pub fn execute(&mut self, request: &RequestSpec) -> (u16, Value) {
        self.recorded.push(RecordedRequest {
            provider: request.provider.clone(),
            method: request.method.clone(),
            url: request.url.clone(),
            body: request.body.clone(),
        });
        if self.fail_remaining > 0
            && (request.url.contains("send-message")
                || request.url.contains("/messages")
                || request.url.contains("postMessage"))
        {
            self.fail_remaining -= 1;
            return (
                500,
                json!({ "status": "ERROR", "message": "emulated failure" }),
            );
        }
        let n = self.next_id();
        let body = match request.provider.as_str() {
            "slack" => {
                json!({ "ok": true, "ts": format!("1700000000.{n:06}"), "channel": request.body.get("channel").cloned().unwrap_or(Value::Null) })
            }
            "sendblue" => {
                json!({ "message_handle": format!("emulated-handle-{n}"), "status": "QUEUED" })
            }
            "telegram" => json!({ "ok": true, "result": { "message_id": n } }),
            "whatsapp" => {
                json!({ "messaging_product": "whatsapp", "messages": [{ "id": format!("wamid.emulated-{n}") }] })
            }
            "linq" => json!({ "id": format!("emulated-linq-{n}") }),
            "linq-whatsapp" => json!({ "id": format!("emulated-linqwa-{n}") }),
            "lark" => json!({ "code": 0, "data": { "message_id": format!("emulated-lark-{n}") } }),
            _ => json!({ "id": format!("emulated-{}-{n}", request.provider) }),
        };
        (200, body)
    }
}

/// Deterministic Sendblue boundary emulator (sendblue-emulator.ts).
#[derive(Clone, Debug)]
pub struct SendblueEmulator {
    pub signing_secret: String,
    pub phone_number: String,
    pub sent: Vec<Value>,
    pub typing_indicators: Vec<String>,
    handle_counter: u64,
    sent_clock_ms: i64,
}

impl Default for SendblueEmulator {
    fn default() -> Self {
        Self {
            signing_secret: "test-signing-secret".into(),
            phone_number: "+15550009999".into(),
            sent: Vec::new(),
            typing_indicators: Vec::new(),
            handle_counter: 0,
            sent_clock_ms: 0,
        }
    }
}

/// One inbound message handed to `build_inbound_request`.
#[derive(Clone, Debug)]
pub struct EmulatorInboundInput {
    pub from_number: String,
    pub content: String,
    pub group_id: Option<String>,
    pub group_name: Option<String>,
    pub participants: Option<Vec<String>>,
    pub handle: Option<String>,
    pub media_url: Option<String>,
    pub service: Option<&'static str>,
    pub date_sent: Option<String>,
}

impl SendblueEmulator {
    fn next_handle(&mut self) -> String {
        self.handle_counter += 1;
        format!("emulated-handle-{}", self.handle_counter)
    }

    fn next_date_sent(&mut self) -> String {
        self.sent_clock_ms += 1;
        let base = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00.000Z")
            .expect("static instant")
            .timestamp_millis()
            + self.sent_clock_ms;
        chrono::DateTime::from_timestamp_millis(base)
            .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
            .unwrap_or_default()
    }

    /// Records one emulator-API call; mirrors the TS fetch routing by path.
    pub fn handle(&mut self, method: &str, path: &str, body: &Value) -> (u16, Value) {
        let record = as_record(body).cloned().unwrap_or_default();
        match (method.to_ascii_uppercase().as_str(), path) {
            ("POST", "/api/send-message") => {
                let handle = self.next_handle();
                self.sent.push(json!({
                    "kind": "dm",
                    "to": record.get("number").cloned().unwrap_or(Value::Null),
                    "body": record.get("content").cloned().unwrap_or(Value::Null),
                    "handle": handle.clone(),
                }));
                (200, json!({ "message_handle": handle, "status": "QUEUED" }))
            }
            ("POST", "/api/send-group-message") => {
                let handle = self.next_handle();
                self.sent.push(json!({
                    "kind": "group",
                    "groupId": record.get("group_id").cloned().unwrap_or(Value::Null),
                    "body": record.get("content").cloned().unwrap_or(Value::Null),
                    "handle": handle.clone(),
                }));
                (200, json!({ "message_handle": handle, "status": "QUEUED" }))
            }
            ("POST", "/api/send-typing-indicator") => {
                match record
                    .get("number")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    Some(number) => {
                        self.typing_indicators.push(number.to_owned());
                        (200, json!({ "status": "SENT" }))
                    }
                    None => (
                        400,
                        json!({ "status": "ERROR", "message": "number is required" }),
                    ),
                }
            }
            ("POST", "/api/mark-read") => (200, json!({ "status": "OK" })),
            _ => (
                404,
                json!({ "status": "ERROR", "message": format!("unexpected request {method} {path}") }),
            ),
        }
    }

    /// Signed inbound webhook exactly as Sendblue delivers it (static secret header).
    pub fn build_inbound_request(
        &mut self,
        input: &EmulatorInboundInput,
    ) -> (BTreeMap<String, String>, Value) {
        let handle = input.handle.clone().unwrap_or_else(|| self.next_handle());
        let date_sent = input
            .date_sent
            .clone()
            .unwrap_or_else(|| self.next_date_sent());
        let mut headers = BTreeMap::new();
        headers.insert("content-type".into(), "application/json".into());
        headers.insert("sb-signing-secret".into(), self.signing_secret.clone());
        let body = json!({
            "content": input.content,
            "is_outbound": false,
            "status": "RECEIVED",
            "service": input.service.unwrap_or("iMessage"),
            "message_handle": handle,
            "from_number": input.from_number,
            "to_number": self.phone_number,
            "number": input.from_number,
            "sendblue_number": self.phone_number,
            "media_url": input.media_url.clone().unwrap_or_default(),
            "group_id": input.group_id.clone().unwrap_or_default(),
            "participants": input.participants.clone().unwrap_or_else(|| vec![input.from_number.clone(), self.phone_number.clone()]),
            "group_display_name": input.group_name,
            "date_sent": date_sent,
        });
        (headers, body)
    }

    /// Outbound delivery-status webhook (same auth header as inbound).
    pub fn build_status_request(
        &self,
        handle: &str,
        status: &str,
    ) -> (BTreeMap<String, String>, Value) {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".into(), "application/json".into());
        headers.insert("sb-signing-secret".into(), self.signing_secret.clone());
        let body = json!({
            "content": "",
            "is_outbound": true,
            "status": status,
            "service": "iMessage",
            "message_handle": handle,
            "from_number": self.phone_number,
            "to_number": "+15550001111",
            "sendblue_number": self.phone_number,
            "media_url": "",
            "group_id": "",
            "participants": [],
            "group_display_name": null,
            "date_sent": "2026-01-01T00:00:00.000Z",
        });
        (headers, body)
    }
}

/// Signed Slack webhook headers for emulator journeys.
pub fn build_slack_webhook_headers(
    signing_secret: &str,
    timestamp: &str,
    raw_body: &str,
) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert("x-slack-request-timestamp".into(), timestamp.into());
    headers.insert(
        "x-slack-signature".into(),
        slack_signature(signing_secret, timestamp, raw_body),
    );
    headers
}

/// Secret-token headers for an emulator Telegram webhook.
pub fn build_telegram_webhook_headers(secret_token: &str) -> BTreeMap<String, String> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "x-telegram-bot-api-secret-token".into(),
        secret_token.into(),
    );
    headers
}

/// Signed Standard Webhooks headers (Linq WhatsApp emulator journeys).
pub fn build_standard_webhook_headers(
    secret: &str,
    webhook_id: &str,
    timestamp: &str,
    raw_body: &str,
) -> Option<BTreeMap<String, String>> {
    let signature = standard_webhook_signature(secret, webhook_id, timestamp, raw_body)?;
    let mut headers = BTreeMap::new();
    headers.insert("webhook-id".into(), webhook_id.into());
    headers.insert("webhook-timestamp".into(), timestamp.into());
    headers.insert("webhook-signature".into(), signature);
    Some(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn mount(map: &BTreeMap<String, String>) -> MessagingRestResult<Vec<MountedPlatform>> {
        let env = MessagingEnvironment::from_map(map, None)?;
        messaging_platforms_from_env(&env, &MessagingMountOptions::default())
    }

    fn providers(map: &BTreeMap<String, String>) -> Vec<String> {
        mount(map)
            .unwrap()
            .iter()
            .map(|p| p.provider.clone())
            .collect()
    }

    const FULL: [(&str, &str); 27] = [
        ("SENDBLUE_API_KEY_ID", "sb-key-id"),
        ("SENDBLUE_API_SECRET", "sb-secret"),
        ("SENDBLUE_SIGNING_SECRET", "sb-signing"),
        ("SENDBLUE_PHONE_NUMBER", "+15550009999"),
        ("SLACK_BOT_TOKEN", "xoxb-fake"),
        ("SLACK_SIGNING_SECRET", "slack-signing"),
        ("TEAMS_APP_ID", "teams-id"),
        ("TEAMS_APP_PASSWORD", "teams-pw"),
        ("TEAMS_APP_TENANT_ID", "teams-tenant"),
        ("WHATSAPP_ACCESS_TOKEN", "wa-token"),
        ("WHATSAPP_PHONE_NUMBER_ID", "wa-phone-id"),
        ("WHATSAPP_APP_SECRET", "wa-app-secret"),
        ("WHATSAPP_VERIFY_TOKEN", "wa-verify"),
        ("TELEGRAM_BOT_TOKEN", "tg-token"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "tg-webhook-secret"),
        ("LARK_APP_ID", "cli-fake"),
        ("LARK_APP_SECRET", "lark-secret"),
        ("LARK_VERIFICATION_TOKEN", "lark-verify"),
        ("LINQ_API_KEY", "linq-key"),
        ("LINQ_SIGNING_SECRET", "linq-signing"),
        ("LINQ_PHONE_NUMBER", "+15550007777"),
        ("LINQ_WHATSAPP_API_KEY", "linqwa-key"),
        (
            "LINQ_WHATSAPP_SIGNING_SECRET",
            "dGVzdC1zaWduaW5nLXNlY3JldA==",
        ),
        ("LINQ_WHATSAPP_PHONE_NUMBER", "+33612345678"),
        ("LINQ_WHATSAPP_ALLOWED_MARKETS", "EEA"),
        ("PHOTON_PROJECT_ID", "photon-project"),
        ("PHOTON_PROJECT_SECRET", "photon-secret"),
    ];

    #[test]
    fn registry_has_nine_platforms_in_ts_mount_order() {
        let ids: Vec<&str> = PLATFORM_DESCRIPTORS.iter().map(|d| d.id).collect();
        assert_eq!(
            ids,
            [
                "sendblue",
                "slack",
                "teams",
                "whatsapp",
                "telegram",
                "lark",
                "linq",
                "linq-whatsapp",
                "photon"
            ]
        );
        assert_eq!(
            descriptor("slack").unwrap().webhook,
            WebhookShape::SlackSigningSecret
        );
        assert_eq!(descriptor("nope"), None);
    }

    #[test]
    fn env_bindings_keep_ts_names_and_required_flags() {
        let slack = descriptor("slack").unwrap();
        assert_eq!(
            slack.required_options(),
            ["slackBotToken", "slackSigningSecret"]
        );
        let lark_vars: Vec<(&str, &str, bool)> = descriptor("lark")
            .unwrap()
            .env
            .iter()
            .map(|(o, b)| match b {
                EnvBinding::Var { name, required } => (*o, *name, *required),
                EnvBinding::Reader(_) => (*o, "", false),
            })
            .collect();
        assert_eq!(
            lark_vars[2],
            ("larkVerificationToken", "LARK_VERIFICATION_TOKEN", true)
        );
        assert_eq!(lark_vars[3], ("larkEncryptKey", "LARK_ENCRYPT_KEY", false));
        assert_eq!(
            descriptor("telegram").unwrap().named,
            NamedShape::TelegramBots
        );
        assert_eq!(
            descriptor("photon").unwrap().named,
            NamedShape::PhotonProjects
        );
    }

    #[test]
    fn mounts_nothing_without_credentials_and_all_nine_with_full_env() {
        assert_eq!(providers(&BTreeMap::new()), Vec::<String>::new());
        assert_eq!(
            providers(&env_map(&FULL)),
            [
                "sendblue",
                "slack",
                "teams",
                "whatsapp",
                "telegram",
                "lark",
                "linq",
                "linq-whatsapp",
                "photon"
            ]
        );
    }

    #[test]
    fn each_required_setting_gates_its_platform() {
        for (env_name, provider) in [
            ("SLACK_SIGNING_SECRET", "slack"),
            ("TEAMS_APP_PASSWORD", "teams"),
            ("WHATSAPP_VERIFY_TOKEN", "whatsapp"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "telegram"),
            ("LARK_VERIFICATION_TOKEN", "lark"),
            ("LINQ_PHONE_NUMBER", "linq"),
            ("LINQ_WHATSAPP_ALLOWED_MARKETS", "linq-whatsapp"),
            ("PHOTON_PROJECT_SECRET", "photon"),
            ("SENDBLUE_API_SECRET", "sendblue"),
        ] {
            let mut map = env_map(&FULL);
            map.remove(env_name);
            assert!(
                !providers(&map).iter().any(|p| p == provider),
                "{provider} mounted without {env_name}"
            );
        }
    }

    #[test]
    fn capabilities_match_ts_mounts() {
        let mounted = mount(&env_map(&FULL)).unwrap();
        let by_id = |id: &str| mounted.iter().find(|p| p.provider == id).unwrap();
        assert_eq!(
            by_id("sendblue").capabilities,
            MessagingCapabilities::new(true, true, Some(Receipt::Typing))
        );
        let slack = by_id("slack").capabilities;
        assert!(slack.broadcast_reply && slack.message_links && slack.delete_own_message);
        assert_eq!(slack.receipt, Some(Receipt::Reaction));
        assert!(by_id("whatsapp").capabilities.files);
        assert!(by_id("telegram").capabilities.files && by_id("telegram").capabilities.groups);
        assert!(by_id("linq").capabilities.reply_only);
        assert!(by_id("linq-whatsapp").capabilities.reply_only);
        assert_eq!(by_id("teams").capabilities.receipt, Some(Receipt::Typing));
        assert!(!by_id("lark").capabilities.groups);
        // Addresses: phone lines only.
        assert_eq!(by_id("sendblue").address.as_deref(), Some("+15550009999"));
        assert_eq!(by_id("linq").address.as_deref(), Some("+15550007777"));
        assert_eq!(by_id("slack").address, None);
    }

    #[test]
    fn outbound_facts_match_ts() {
        assert!(descriptor("sendblue").unwrap().outbound.is_none());
        assert_eq!(
            descriptor("slack")
                .unwrap()
                .outbound
                .as_ref()
                .unwrap()
                .split,
            Some(SplitKind::Markdown(
                crate::messaging_format::FormatPlatform::Slack
            ))
        );
        let telegram = *descriptor("telegram").unwrap().outbound.as_ref().unwrap();
        assert_eq!(telegram.attachment_limit_bytes, Some(50_000_000));
        assert_eq!(telegram.photo_max_bytes, Some(10_000_000));
        assert!(telegram.markdown);
        assert_eq!(
            descriptor("photon")
                .unwrap()
                .outbound
                .as_ref()
                .unwrap()
                .split,
            None
        );
        assert!(
            descriptor("photon")
                .unwrap()
                .outbound
                .as_ref()
                .unwrap()
                .markdown
        );
        assert_eq!(
            descriptor("linq-whatsapp")
                .unwrap()
                .outbound
                .as_ref()
                .unwrap()
                .window_ms,
            Some(86_400_000)
        );
    }

    #[test]
    fn named_telegram_bots_mount_deduped_without_secret_stays_off() {
        let map = env_map(&[
            ("TELEGRAM_BOT_TOKEN", "tg-token"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "tg-secret"),
            ("TELEGRAM_BOT_TOKEN_WORK", " tg-work "),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_WORK", " work-secret "),
            ("TELEGRAM_BOT_TOKEN_NOSECRET", "tg-nosecret"),
            ("TELEGRAM_BOT_TOKEN_BAD_NAME", "tg-bad"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_BAD_NAME", "bad-secret"),
            ("TELEGRAM_BOT_TOKEN_COPY", "tg-token"),
            ("TELEGRAM_WEBHOOK_SECRET_TOKEN_COPY", "copy-secret"),
        ]);
        let mounted = mount(&map).unwrap();
        assert_eq!(
            mounted
                .iter()
                .map(|p| p.provider.as_str())
                .collect::<Vec<_>>(),
            ["telegram", "telegram-work"]
        );
        assert_eq!(mounted[1].adapter_name, "telegram");
        match &mounted[1].config {
            PlatformConfig::Telegram { mode, groups, .. } => {
                assert_eq!(*mode, TelegramMode::Webhook);
                assert!(*groups);
            }
            other => panic!("expected telegram config, got {other:?}"),
        }
    }

    #[test]
    fn named_photon_projects_mount_with_imessage_adapter_name() {
        let map = env_map(&[
            ("PHOTON_PROJECT_ID", "photon-project"),
            ("PHOTON_PROJECT_SECRET", "photon-secret"),
            ("PHOTON_PROJECT_ID_PM", " photon-pm "),
            ("PHOTON_PROJECT_SECRET_PM", " pm-secret "),
            ("PHOTON_PROJECT_ID_COPY", "photon-project"),
            ("PHOTON_PROJECT_SECRET_COPY", "copy-secret"),
        ]);
        let env = MessagingEnvironment::from_map(&map, None).unwrap();
        let mounted = messaging_platforms_from_env(
            &env,
            &MessagingMountOptions {
                poll_inbound_messages: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            mounted
                .iter()
                .map(|p| p.provider.as_str())
                .collect::<Vec<_>>(),
            ["photon", "photon-pm"]
        );
        assert!(mounted.iter().all(|p| p.adapter_name == "imessage"));
        match &mounted[1].config {
            PlatformConfig::Photon {
                project_id,
                poll_inbound_messages,
                ..
            } => {
                assert_eq!(project_id, "photon-pm");
                assert!(*poll_inbound_messages);
            }
            other => panic!("expected photon config, got {other:?}"),
        }
    }

    #[test]
    fn lark_domain_and_telegram_groups_validation() {
        assert_eq!(lark_domain(None).unwrap(), LarkDomain::Feishu);
        assert_eq!(lark_domain(Some(" Lark ")).unwrap(), LarkDomain::Lark);
        assert_eq!(
            lark_domain(Some("feishu")).unwrap().base_url(),
            "https://open.feishu.cn"
        );
        assert!(
            lark_domain(Some("custom"))
                .unwrap_err()
                .to_string()
                .contains("LARK_DOMAIN must be feishu or lark")
        );
        assert!(!telegram_groups_enabled(Some("off")).unwrap());
        assert!(telegram_groups_enabled(None).unwrap());
        assert!(telegram_groups_enabled(Some("bogus")).is_err());
        // Mount surfaces the domain error.
        let mut map = env_map(&FULL);
        map.insert("LARK_DOMAIN".into(), "bogus".into());
        assert!(mount(&map).unwrap_err().to_string().contains("LARK_DOMAIN"));
    }

    #[test]
    fn phone_normalizers_follow_ts_patterns() {
        assert_eq!(
            normalize_e164(Some("+1 (555) 000-7777")).as_deref(),
            Some("+15550007777")
        );
        assert_eq!(normalize_e164(Some("15550007777")), None);
        assert_eq!(normalize_e164(Some("+012345678")), None);
        assert_eq!(
            normalize_whatsapp_e164(Some("+33 6 12 34 56 78")).as_deref(),
            Some("+33612345678")
        );
        assert_eq!(normalize_whatsapp_e164(Some("33612345678")), None);
        assert_eq!(
            normalize_whatsapp_phone_digits(Some("+33 6 12 34 56 78")).as_deref(),
            Some("33612345678")
        );
        assert_eq!(normalize_whatsapp_phone_digits(Some("@someuser")), None);
    }

    #[test]
    fn whatsapp_market_eligibility_rules() {
        let eea = parse_whatsapp_allowed_markets(&["EEA".into()]).unwrap();
        assert_eq!(eea.len(), 30);
        assert!(eea.contains(&"FR".to_string()));
        assert!(
            parse_whatsapp_allowed_markets(&["US".into()])
                .unwrap_err()
                .to_string()
                .contains("not eligible")
        );
        assert!(parse_whatsapp_allowed_markets(&["  ".into()]).is_err());
        let markets: BTreeSet<String> = ["FR".to_string()].into_iter().collect();
        assert!(is_whatsapp_recipient_eligible(
            "33612345678",
            Some("phone_number"),
            &markets,
            None
        ));
        assert!(!is_whatsapp_recipient_eligible(
            "15550007777",
            Some("phone_number"),
            &markets,
            None
        ));
        assert!(!is_whatsapp_recipient_eligible(
            "33612345678",
            Some("username_identifier"),
            &markets,
            None
        ));
        assert!(!is_whatsapp_recipient_eligible(
            "39066981234",
            Some("phone_number"),
            &markets,
            None
        ));
        let pilot: BTreeSet<String> = ["33699999999".to_string()].into_iter().collect();
        assert!(!is_whatsapp_recipient_eligible(
            "33612345678",
            Some("phone_number"),
            &markets,
            Some(&pilot)
        ));
        assert_eq!(infer_permitted_whatsapp_market("+351912345678"), Some("PT"));
    }

    #[test]
    fn standard_webhook_verify_roundtrip_rotation_and_expiry() {
        let secret = "whsec_dGVzdC1zaWduaW5nLXNlY3JldA==";
        let previous = "whsec_b2xkZXItc2VjcmV0";
        let body = r#"{"type":"message.received"}"#;
        let headers = build_standard_webhook_headers(secret, "msg_1", "1700000000", body).unwrap();
        assert!(verify_standard_webhooks(
            &headers,
            body,
            &[secret.to_string()],
            1_700_000_000_000
        ));
        assert!(!verify_standard_webhooks(
            &headers,
            r#"{"type":"message.read"}"#,
            &[secret.to_string()],
            1_700_000_000_000
        ));
        // Rotation: signed with the previous secret still verifies.
        let old_headers =
            build_standard_webhook_headers(previous, "msg_1", "1700000000", body).unwrap();
        assert!(verify_standard_webhooks(
            &old_headers,
            body,
            &[secret.into(), previous.into()],
            1_700_000_000_000
        ));
        // Replay window: 301 s stale fails.
        assert!(!verify_standard_webhooks(
            &headers,
            body,
            &[secret.to_string()],
            1_700_000_301_000
        ));
        assert_eq!(decode_standard_webhook_secret("!!!"), None);
        assert_eq!(decode_standard_webhook_secret(""), None);
    }

    #[test]
    fn slack_telegram_sendblue_lark_verifiers() {
        let body = r#"{"event_id":"Ev1"}"#;
        let headers = build_slack_webhook_headers("slack-signing", "1700000000", body);
        assert!(verify_slack_webhook(&headers, body, "slack-signing"));
        assert!(!verify_slack_webhook(&headers, body, "wrong"));
        assert!(!verify_slack_webhook(&headers, "tampered", "slack-signing"));
        assert!(is_slack_message_ts("1700000000.000001"));
        assert!(!is_slack_message_ts("ephemeral:1700"));
        assert!(!slack_delete_allowed("C12345"));

        let tg = build_telegram_webhook_headers("tg-secret");
        assert!(verify_telegram_webhook(&tg, "tg-secret"));
        assert!(!verify_telegram_webhook(&tg, "other"));
        assert!(!verify_telegram_webhook(&tg, ""));

        let mut sb = BTreeMap::new();
        sb.insert("sb-signing-secret".into(), "sb-signing".into());
        assert!(verify_sendblue_webhook(&sb, "sb-signing"));
        assert!(!verify_sendblue_webhook(&sb, "wrong"));

        let payload = json!({ "header": { "token": "lark-verify" } });
        assert!(verify_lark_webhook(&payload, "lark-verify"));
        assert!(!verify_lark_webhook(&payload, "wrong"));
        assert!(!verify_lark_webhook(&json!({}), "lark-verify"));
    }

    #[test]
    fn whatsapp_challenge_and_hub_signature() {
        let query = env_map(&[
            ("hub.mode", "subscribe"),
            ("hub.verify_token", "wa-verify"),
            ("hub.challenge", "1158201444"),
        ]);
        assert_eq!(
            whatsapp_verify_challenge(&query, "wa-verify").as_deref(),
            Some("1158201444")
        );
        assert_eq!(whatsapp_verify_challenge(&query, "wrong"), None);
        let mut wrong_mode = query.clone();
        wrong_mode.insert("hub.mode".into(), "unsubscribe".into());
        assert_eq!(whatsapp_verify_challenge(&wrong_mode, "wa-verify"), None);
        let body = r#"{"object":"whatsapp_business_account"}"#;
        let mut headers = BTreeMap::new();
        headers.insert(
            "x-hub-signature-256".into(),
            whatsapp_hub_signature("wa-app-secret", body),
        );
        assert!(verify_whatsapp_hub_signature(
            &headers,
            body,
            "wa-app-secret"
        ));
        assert!(!verify_whatsapp_hub_signature(
            &headers,
            "tampered",
            "wa-app-secret"
        ));
    }

    #[test]
    fn thread_id_codecs_roundtrip_and_reject_garbage() {
        let direct = encode_sendblue_thread_id("+15550009999", Some("+15551234567"), None);
        let decoded = decode_sendblue_thread_id(&direct).unwrap();
        assert_eq!(decoded.from_number, "+15550009999");
        assert_eq!(decoded.contact_number.as_deref(), Some("+15551234567"));
        assert!(is_sendblue_dm(&direct));
        let group = encode_sendblue_thread_id("+15550009999", None, Some("group-1"));
        assert_eq!(
            decode_sendblue_thread_id(&group)
                .unwrap()
                .group_id
                .as_deref(),
            Some("group-1")
        );
        assert!(!is_sendblue_dm(&group));
        assert!(decode_sendblue_thread_id("sendblue:garbage").is_err());
        assert!(decode_sendblue_thread_id("other:x:y").is_err());

        let lark = encode_lark_thread_id("oc_chat", Some("th_1"));
        let decoded = decode_lark_thread_id(&lark).unwrap();
        assert_eq!(decoded.chat_id, "oc_chat");
        assert_eq!(decoded.thread_id.as_deref(), Some("th_1"));
        assert!(decode_lark_thread_id("lark:").is_err());

        assert_eq!(
            decode_linq_thread_id("linq:chat-9").unwrap().chat_id,
            "chat-9"
        );
        assert_eq!(
            decode_linq_thread_id("linq:pending:+15551234567")
                .unwrap()
                .pending_handle
                .as_deref(),
            Some("+15551234567")
        );
        assert_eq!(
            decode_linq_thread_id("linq:chat-9:group").unwrap().is_group,
            Some(true)
        );
        assert!(decode_linq_thread_id("linq:chat-9:weird").is_err());
        assert_eq!(
            decode_linq_whatsapp_thread_id("linq-whatsapp:chat-7").unwrap(),
            "chat-7"
        );
        assert!(decode_linq_whatsapp_thread_id("linq-whatsapp:").is_err());
    }

    #[test]
    fn status_parsers_scope_to_the_configured_line() {
        let sb = parse_sendblue_statuses(
            &json!({ "is_outbound": true, "message_handle": "h1", "status": "DELIVERED" }),
        );
        assert_eq!(sb.len(), 1);
        assert_eq!(sb[0].status, "DELIVERED");
        assert!(
            parse_sendblue_statuses(&json!({ "is_outbound": false, "message_handle": "h1" }))
                .is_empty()
        );

        let wa = parse_whatsapp_statuses(&json!({
            "entry": [{ "changes": [{ "value": { "statuses": [{ "id": "wamid.1", "status": "delivered" }] } }] }]
        }));
        assert_eq!(wa[0].handle, "wamid.1");
        assert_eq!(wa[0].status, "DELIVERED");

        let linq_payload = json!({
            "event_type": "message.failed",
            "data": { "id": "m9", "code": 422, "chat": { "owner_handle": { "handle": "+15550007777" } } }
        });
        let linq = parse_linq_statuses(&linq_payload, Some("+15550007777"));
        assert_eq!(linq[0].status, "FAILED");
        assert_eq!(linq[0].error_code.as_deref(), Some("422"));
        assert!(parse_linq_statuses(&linq_payload, Some("+15550008888")).is_empty());

        let wa_payload = json!({
            "type": "message.delivered",
            "data": { "message": { "id": "m2", "from": "+33612345678" } }
        });
        assert_eq!(
            parse_linq_whatsapp_statuses(&wa_payload, Some("+33612345678")).len(),
            1
        );
        assert!(parse_linq_whatsapp_statuses(&wa_payload, Some("+15550007777")).is_empty());
    }

    #[test]
    fn permanent_error_classifiers_match_ts_tables() {
        assert!(is_slack_permanent_error(Some("token_revoked")));
        assert!(!is_slack_permanent_error(Some("already_reacted")));
        assert!(is_permanent_linq_send_error(422));
        assert!(!is_permanent_linq_send_error(429));
        assert!(!is_permanent_linq_send_error(503));
        assert!(is_permanent_linq_whatsapp_send_error(400, Some(2036)));
        assert!(is_permanent_linq_whatsapp_send_error(404, Some(1042)));
        assert!(!is_permanent_linq_whatsapp_send_error(400, Some(3100)));
        assert!(!is_permanent_linq_whatsapp_send_error(429, None));
        assert!(!is_permanent_linq_whatsapp_send_error(502, Some(1042)));
        assert!(is_telegram_blocked_error("PermissionError"));
    }

    #[test]
    fn splitters_respect_each_platform_budget() {
        assert!(split_outbound_body(None, "hello").len() == 1);
        assert!(split_outbound_body(None, "  ").is_empty());
        let slack_spec = descriptor("slack").unwrap().outbound;
        let long = "word ".repeat(4_000);
        let parts = split_outbound_body(slack_spec.as_ref(), &long);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| utf16_len(p) <= SLACK_MARKDOWN_LIMIT));
        // Linq: non-GSM (emoji) falls under the 670 UCS-2 budget.
        let emoji_body = "😀".repeat(800);
        let linq_parts =
            split_outbound_body(descriptor("linq").unwrap().outbound.as_ref(), &emoji_body);
        assert!(linq_parts.len() > 1);
        assert!(linq_parts.iter().all(|p| utf16_len(p) <= LINQ_UCS2_LIMIT));
        // GSM-7: extension chars count double septets.
        assert_eq!(gsm7_septet_len("a€"), 3);
        assert!(is_gsm7_text("Hello €"));
        assert!(!is_gsm7_text("Hello 😀"));
        // Linq WhatsApp plain 4096 split.
        let wa_parts = split_plain_text(&"x".repeat(5_000), LINQ_WHATSAPP_TEXT_LIMIT, &utf16_len);
        assert_eq!(wa_parts.len(), 2);
        assert_eq!(wa_parts[0].chars().count(), 4_096);
    }

    #[test]
    fn idempotency_formatters_clamp_and_sanitize() {
        let long = "k".repeat(400);
        let clamped = clamp_linq_idempotency_key(&long);
        assert_eq!(clamped.chars().count(), 255);
        assert_eq!(clamped, clamp_linq_idempotency_key(&long));
        assert_eq!(clamp_linq_idempotency_key("short"), "short");
        let wa_key = format_linq_whatsapp_idempotency_key("has spaces and €");
        assert!(wa_key.chars().all(|c| ('!'..='~').contains(&c)));
        assert_eq!(format_linq_whatsapp_idempotency_key(""), "key");
    }

    #[test]
    fn builders_produce_ts_shaped_requests() {
        let slack = slack_post_message("xoxb", "C1", "hi", true);
        assert_eq!(slack.url, "https://slack.com/api/chat.postMessage");
        assert_eq!(slack.body["reply_broadcast"], json!(true));
        assert_eq!(slack.header("authorization"), Some("Bearer xoxb"));

        let lark_body = lark_post_message_body("oc_1", "**bold** hello");
        assert_eq!(lark_body["msg_type"], "post");
        assert_eq!(
            lark_body["content"],
            json!(r#"{"zh_cn":{"content":[[{"tag":"md","text":"**bold** hello"}]]}}"#)
        );

        let linq = linq_send_message("+15550007777", "chat-1", "hello", "outbox-1");
        assert_eq!(linq["from"], "+15550007777");

        let wa =
            linq_whatsapp_post_message(None, "key", "chat-9", "  hello  ", Some("outbox key 1"))
                .unwrap();
        assert_eq!(
            wa.url,
            "https://whatsapp.messages.api.linqapp.com/v1/chats/chat-9/messages"
        );
        assert_eq!(
            wa.body,
            json!({ "parts": [{ "type": "text", "body": "hello" }] })
        );
        assert_eq!(wa.header("idempotency-key"), Some("outbox_key_1"));
        assert!(linq_whatsapp_post_message(None, "key", "chat-9", "  ", None).is_err());

        let tg = telegram_send_message("tok", "42", "hi");
        assert_eq!(tg.body["chat_id"], "42");
    }

    #[test]
    fn fake_messaging_api_records_and_fails_like_ts_emulator() {
        let mut api = FakeMessagingApi::new();
        let req = slack_post_message("xoxb", "C1", "hi", false);
        let (status, body) = api.execute(&req);
        assert_eq!(status, 200);
        assert_eq!(
            req.response_handle(&body).as_deref(),
            Some("1700000000.000001")
        );
        api.fail_next_sends(1);
        let (status, _) = api.execute(&req);
        assert_eq!(status, 500);
        let (status, _) = api.execute(&req);
        assert_eq!(status, 200);
        assert_eq!(api.recorded.len(), 3);

        let mut emulator = SendblueEmulator::default();
        let (headers, inbound) = emulator.build_inbound_request(&EmulatorInboundInput {
            from_number: "+15550001111".into(),
            content: "link please".into(),
            group_id: None,
            group_name: None,
            participants: None,
            handle: None,
            media_url: None,
            service: None,
            date_sent: None,
        });
        assert!(verify_sendblue_webhook(
            &headers,
            &emulator.signing_secret.clone()
        ));
        assert_eq!(inbound["sendblue_number"], "+15550009999");
        assert_eq!(inbound["date_sent"], "2026-01-01T00:00:00.001Z");
        let (_, second) = emulator.build_inbound_request(&EmulatorInboundInput {
            from_number: "+15550001111".into(),
            content: "again".into(),
            group_id: None,
            group_name: None,
            participants: None,
            handle: None,
            media_url: None,
            service: None,
            date_sent: None,
        });
        assert_eq!(second["date_sent"], "2026-01-01T00:00:00.002Z");
        let (status, body) = emulator.handle(
            "POST",
            "/api/send-message",
            &json!({ "number": "+15550001111", "content": "ok" }),
        );
        assert_eq!(status, 200);
        assert_eq!(body["status"], "QUEUED");
        let (status, _) = emulator.handle("POST", "/api/send-typing-indicator", &json!({}));
        assert_eq!(status, 400);
    }

    #[test]
    fn sendblue_platform_hooks_filter_roster_and_transports() {
        let line = "+15550009999";
        let roster = json!({ "participants": ["+15551111111", line, 42, null, "+15552222222"] });
        assert_eq!(
            sendblue_participants(&roster, line),
            ["+15551111111", "+15552222222"]
        );
        assert_eq!(
            sendblue_group_name(&json!({ "group_display_name": "Family" })),
            Some("Family")
        );
        assert_eq!(
            sendblue_group_name(&json!({ "group_display_name": "" })),
            None
        );
        assert_eq!(
            sendblue_transport(&json!({ "service": "RCS" })),
            Some("RCS")
        );
        assert_eq!(sendblue_transport(&json!({ "service": "email" })), None);
        assert!(
            sendblue_roster_at_ms(&json!({ "date_sent": "2026-11-04T10:01:00.000Z" })).is_some()
        );
        assert_eq!(sendblue_roster_at_ms(&json!({ "date_sent": "nope" })), None);
        assert!(is_whatsapp_media_url(
            "https://scontent.fbcdn.net/v/x.jpg",
            "https://graph.facebook.com/v21.0"
        ));
        assert!(!is_whatsapp_media_url(
            "https://evil.example/x.jpg",
            "https://graph.facebook.com/v21.0"
        ));
        assert!(is_whatsapp_media_url(
            "https://graph.facebook.com/v21.0/media",
            "https://graph.facebook.com/v21.0"
        ));
        assert_eq!(
            telegram_link_address(Some("@rakazo_bot")),
            Some("@rakazo_bot".to_string())
        );
        assert_eq!(telegram_link_address(Some("@ab")), None);
        assert!(
            telegram_departures(&json!({ "left_chat_member": { "id": 77 } }), Some("77"))
                .unwrap()
                .bot_left
        );
        assert_eq!(
            telegram_group_thread_id("telegram:42:99", &json!({})),
            "telegram:42"
        );
        assert_eq!(
            telegram_group_thread_id("telegram:42:99", &json!({ "is_topic_message": true })),
            "telegram:42:99"
        );
    }

    #[test]
    fn slack_team_room_enrichment_reads_raw_event() {
        let raw = json!({
            "team_id": "T1",
            "event": { "type": "app_mention", "channel": "C1", "thread_ts": "1700.1", "user": "U1" }
        });
        let enriched = enrich_slack_team_room(false, false, &raw);
        assert_eq!(enriched.workspace_id.as_deref(), Some("T1"));
        assert_eq!(enriched.conversation_key.as_deref(), Some("C1"));
        assert_eq!(enriched.reply_thread_id, Some(Some("1700.1".to_string())));
        assert_eq!(enriched.kind, Some("mention"));
        assert!(!enriched.sender_is_bot);
        assert_eq!(slack_redelivery_keys(&raw), Vec::<String>::new());
        assert_eq!(
            slack_redelivery_keys(&json!({ "event_id": "Ev9" })),
            ["slack:event-delivered:Ev9"]
        );
    }

    #[test]
    fn sendblue_status_callback_only_for_https_inbound_origin() {
        let mut map = env_map(&FULL);
        map.remove("SENDBLUE_SIGNING_SECRET");
        // http inbound origin: no callback URL, platform still mounts when signed.
        let env =
            MessagingEnvironment::from_map(&map, Some("http://localhost:3100".into())).unwrap();
        let mounted =
            messaging_platforms_from_env(&env, &MessagingMountOptions::default()).unwrap();
        assert!(!mounted.iter().any(|p| p.provider == "sendblue"));
        map.insert("SENDBLUE_SIGNING_SECRET".into(), "sb-signing".into());
        let env =
            MessagingEnvironment::from_map(&map, Some("https://api.example.test".into())).unwrap();
        let mounted =
            messaging_platforms_from_env(&env, &MessagingMountOptions::default()).unwrap();
        match &mounted
            .iter()
            .find(|p| p.provider == "sendblue")
            .unwrap()
            .config
        {
            PlatformConfig::Sendblue {
                status_callback_url,
                ..
            } => {
                assert_eq!(
                    status_callback_url.as_deref(),
                    Some("https://api.example.test/api/v1/messaging/webhook/sendblue")
                );
            }
            other => panic!("expected sendblue config, got {other:?}"),
        }
    }

    #[test]
    fn invalid_linq_phone_or_base_url_aborts_mount() {
        let mut map = env_map(&FULL);
        map.insert("LINQ_PHONE_NUMBER".into(), "not-a-phone".into());
        assert!(mount(&map).unwrap_err().to_string().contains("E.164"));
        let mut map = env_map(&FULL);
        map.insert("LINQ_API_URL".into(), "http://insecure.example".into());
        assert!(mount(&map).unwrap_err().to_string().contains("https://"));
        let mut map = env_map(&FULL);
        map.insert(
            "LINQ_WHATSAPP_SIGNING_SECRET".into(),
            "not base64!!!".into(),
        );
        assert!(
            mount(&map)
                .unwrap_err()
                .to_string()
                .contains("Standard Webhooks")
        );
    }

    #[test]
    fn upload_size_reader_defaults_and_validates() {
        let get = |k: &str| {
            if k == "MAX_UPLOAD_SIZE_MB" {
                Some("25".to_string())
            } else {
                None
            }
        };
        assert_eq!(upload_size_from_env(&get).unwrap(), 25 * 1024 * 1024);
        let none = |_: &str| None;
        assert_eq!(
            upload_size_from_env(&none).unwrap(),
            WHATSAPP_DEFAULT_MEDIA_MAX_BYTES
        );
        let bad = |_: &str| Some("1.5".to_string());
        assert!(upload_size_from_env(&bad).is_err());
    }
}
