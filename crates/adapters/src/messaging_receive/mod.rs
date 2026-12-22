//! Receiving chat webhooks (TS `chat-sdk-surface.ts`
//! frame plus the Slack and Telegram decoders): verify
//! the signature over the raw bytes, decode the platform
//! payload into inbound events, and hand them to a sink.
//! What an event does (direct, group, team chat) is the
//! sink's business; this module only routes by shape.
//! The router in the API binary owns provider resolution
//! (unknown/paused before the body is read) and the
//! body-size frame.

pub mod albums;
pub mod files;
pub mod lark;
pub mod links;
pub mod linq;
pub mod linq_whatsapp;
pub mod photon;
pub mod sendblue;
pub mod slack;
pub mod teams;
pub mod teams_text;
pub mod telegram;
pub mod whatsapp;

use std::collections::BTreeMap;

use crate::messaging_twa::{
    MessagingInboundEvent, MessagingInboundMessage, MessagingOutboundStatus,
};
use crate::object_storage::BoxFuture;

pub use albums::{AlbumCollector, AlbumKey, AlbumPart};

/// Which decoder a mounted platform uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlatformFamily {
    Slack,
    Telegram,
    WhatsApp,
    Sendblue,
    Linq,
    LinqWhatsApp,
    Lark,
    Teams,
    Photon,
    /// A configured platform with no decoder: nothing is
    /// verified or stored.
    Other,
}

/// One mounted platform's receiving facts (TS
/// `MessagingPlatform` minus the adapter).
#[derive(Clone, Debug)]
pub struct PlatformConfig {
    /// Rakazo provider id ("telegram-work" for a named bot).
    pub provider: String,
    /// The adapter's native thread-id prefix ("telegram"
    /// for every Telegram bot).
    pub adapter_name: String,
    pub family: PlatformFamily,
    /// Group and supergroup chats are accepted (Telegram
    /// `TELEGRAM_GROUPS`; Slack always).
    pub groups_enabled: bool,
    /// Slack OAuth installations: events are scoped to
    /// the workspace's installation.
    pub workspace_mode: bool,
    /// Slack signing secret (own app and installations
    /// share it).
    pub signing_secret: Option<String>,
    /// Telegram webhook secret token.
    pub webhook_secret: Option<String>,
    /// Bot token for platform API lookups (channel and
    /// user names).
    pub bot_token: Option<String>,
    /// Telegram bot username without `@` (mention checks).
    pub bot_username: Option<String>,
    /// Telegram bot user id (departure checks).
    pub bot_user_id: Option<String>,
    /// Slack bot user id (own-message drops, mention checks).
    pub bot_id: Option<String>,
    /// Descriptor options beyond the fields above, by
    /// option name (MSG-9: app secrets, phone numbers,
    /// base URLs, verification tokens, encrypt key).
    pub options: std::collections::BTreeMap<String, String>,
}

/// A webhook refused before any event existed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refused {
    pub status: u16,
    pub text: String,
}

impl Refused {
    pub fn invalid_webhook() -> Self {
        Self {
            status: 401,
            text: "Invalid webhook".into(),
        }
    }

    pub fn failed() -> Self {
        Self {
            status: 500,
            text: "Inbound processing failed".into(),
        }
    }
}

/// What decoding one webhook body decided (plan step 1).
pub enum Decoded {
    Refused(Refused),
    /// Slack `url_verification`: answer this JSON.
    Challenge(serde_json::Value),
    Events(Vec<MessagingInboundEvent>),
    /// Slack `app_uninstalled`: the installation leaves.
    Uninstalled {
        workspace_id: String,
    },
    /// Accepted and dropped (the bot's own message, a
    /// system notice, an unknown workspace).
    Ignore,
    /// Accepted with no content (Photon's 204 for events
    /// that are not messages).
    NoContent,
}

/// A sink failure (TS: the inbound handler threw). The
/// webhook answers 500 so the platform retries in full.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct SinkFailure(pub String);

impl From<crate::messaging_twa::MessagingError> for SinkFailure {
    fn from(error: crate::messaging_twa::MessagingError) -> Self {
        SinkFailure(error.to_string())
    }
}

/// Where decoded events go, split by what they start
/// (TS `handleInbound` routing).
pub trait InboundSink: Send + Sync {
    fn direct<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>>;
    fn group<'a>(
        &'a self,
        event: MessagingInboundMessage,
    ) -> BoxFuture<'a, Result<(), SinkFailure>>;
    /// Team chat: the channel's bot is resolved by the
    /// router (W14) and passed in.
    fn team_chat<'a>(
        &'a self,
        event: MessagingInboundMessage,
        bot_id: String,
    ) -> BoxFuture<'a, Result<(), SinkFailure>>;
    /// Delivery-status events (MSG-9 platforms; Slack and
    /// Telegram report none).
    fn status<'a>(
        &'a self,
        event: MessagingOutboundStatus,
    ) -> BoxFuture<'a, Result<(), SinkFailure>>;
}

/// One Slack workspace installation (TS
/// `MessagingInstallation`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installation {
    pub id: String,
    pub workspace_id: String,
    pub space_id: String,
    pub bot_id: String,
    /// The workspace's bot token (credential).
    pub credential: String,
    /// The installation bot's Slack user id, learned from
    /// `auth.test` (mention and own-message checks).
    pub bot_user_id: Option<String>,
}

/// Slack workspaces by id (TS `MessagingInstallationStore`
/// subset for receiving).
pub trait SlackInstallations: Send + Sync {
    fn get<'a>(
        &'a self,
        workspace_id: &'a str,
    ) -> BoxFuture<'a, Result<Option<Installation>, SinkFailure>>;
    fn remove<'a>(&'a self, workspace_id: &'a str) -> BoxFuture<'a, Result<(), SinkFailure>>;
}

/// Platform name lookups with callers applying the
/// deadlines (W17: 1 s channel names; W19: user names).
pub trait NameLookup: Send + Sync {
    fn channel_name<'a>(
        &'a self,
        token: &'a str,
        channel_id: &'a str,
    ) -> BoxFuture<'a, Option<String>>;
    fn user_name<'a>(&'a self, token: &'a str, user_id: &'a str) -> BoxFuture<'a, Option<String>>;
}

/// Markdown parsing past this many characters in one
/// webhook stays literal (W12; TS `INBOUND_MARKDOWN_MAX_CHARS`).
pub const INBOUND_MARKDOWN_MAX_CHARS: u64 = 8_000;

/// Per-webhook cumulative markdown budget.
#[derive(Default)]
pub struct DecodeBudget {
    chars: u64,
}

impl DecodeBudget {
    /// Charges one text and answers whether it may still
    /// be link-rendered.
    pub fn charge(&mut self, text: &str) -> bool {
        self.chars += text.chars().count() as u64;
        self.chars <= INBOUND_MARKDOWN_MAX_CHARS
    }
}

/// Everything decoding needs besides the platform and
/// the body (albums are process state, shared).
pub struct DecodeCtx<'a> {
    pub albums: &'a AlbumCollector,
    pub installations: &'a dyn SlackInstallations,
    pub names: &'a dyn NameLookup,
    pub budget: DecodeBudget,
    /// Lark per-process caches (sender names, the bot's
    /// own id; TS adapter instance state).
    pub lark: &'a lark::LarkState,
    /// WhatsApp per-mount identity aliases and routes
    /// (TS adapter state; MSG-9 identity continuity).
    pub whatsapp: &'a whatsapp::WhatsAppState,
    /// Teams JWKS cache (signing keys fetched over HTTPS
    /// and kept for a limited time, MSG-30 V2).
    pub teams: &'a teams::TeamsState,
}

/// Verifies and decodes one webhook body into events.
/// Signature checks run over the raw bytes before any
/// parsing or lookup (W3).
pub async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    match platform.family {
        PlatformFamily::Slack => slack::decode(platform, headers, body, now_secs, ctx).await,
        PlatformFamily::Telegram => telegram::decode(platform, headers, body, ctx).await,
        PlatformFamily::WhatsApp => whatsapp::decode(platform, headers, body, ctx).await,
        PlatformFamily::Sendblue => sendblue::decode(platform, headers, body).await,
        PlatformFamily::Linq => linq::decode(platform, headers, body, now_secs).await,
        PlatformFamily::LinqWhatsApp => {
            linq_whatsapp::decode(platform, headers, body, now_secs).await
        }
        PlatformFamily::Lark => lark::decode(platform, headers, body, now_secs, ctx).await,
        PlatformFamily::Teams => teams::decode(platform, headers, body, now_secs, ctx).await,
        PlatformFamily::Photon => photon::decode(platform, headers, body, now_secs).await,
        PlatformFamily::Other => Decoded::Refused(Refused::failed()),
    }
}

/// The parsed JSON body, or the refusal a platform's
/// adapter answers for unparseable input.
pub(crate) fn json_body(body: &[u8], bad_json_text: &str) -> Result<serde_json::Value, Decoded> {
    serde_json::from_slice(body).map_err(|_| {
        Decoded::Refused(Refused {
            status: 400,
            text: bad_json_text.to_owned(),
        })
    })
}

/// A constant-time string compare (never the early-exit
/// `==` on a presented secret).
pub(crate) fn constant_time_eq(left: &str, right: &str) -> bool {
    crate::messaging_rest::constant_time_eq(left.as_bytes(), right.as_bytes())
}

/// An integer JSON field (Telegram ids and timestamps).
pub(crate) fn int_field(
    record: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<i64> {
    match record.get(key) {
        Some(serde_json::Value::Number(number)) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|value| value.fract() == 0.0)
                .map(|value| value as i64)
        }),
        Some(serde_json::Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    }
}
