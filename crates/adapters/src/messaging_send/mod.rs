//! `PlatformSender` (MSG-5): turns "thread, text, optional file"
//! into the platform's requests for Slack, Telegram, WhatsApp and
//! Sendblue, resolving credentials through `MessagingRegistry`
//! (MSG-1) on every call. The outbound queue owns retries: every
//! request here is sent exactly once (P2), and failures classify
//! into the TS `MessagingSendError` shape — permanent only where
//! the platform's own rules say so (P4), paused for a paused
//! deployment connection (P1), never carrying a token, address or
//! request URL in the message.
//!
//! Linq WhatsApp text sends ride along through their existing REST
//! builder so the live queue path does not regress; MSG-6 replaces
//! that compat path with the full Linq sender. Markdown shaping
//! and structural splitting stay MSG-25.

pub mod http;
pub mod lark;
pub mod linq;
pub mod linq_whatsapp;
pub mod photon;
pub mod sendblue;
pub mod slack;
pub mod teams;
pub mod telegram;
pub mod whatsapp;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use chrono::{DateTime, Utc};
use serde_json::Value;

use rakazo_core::messaging_connections::MessagingInstallationRecord;

use crate::messaging_registry::{
    MessagingRegistry, RegistryError, ResolvedPlatform, ResolvedThread,
};
use crate::messaging_rest::{MountedPlatform, PlatformConfig, Receipt};

pub use http::{MultipartRequest, PlatformHttp, RawRequest, RawResponse, ReqwestPlatformHttp};

/// A file for a send (TS `MessagingOutboundAttachment`).
#[derive(Debug, Clone)]
pub struct SendFile {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// A provider's acceptance (TS `MessagingSendResult`): the
/// platform's message id, or empty when it gives none (P8).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SentMessage {
    pub handle: String,
    pub transport: Option<String>,
}

/// Why a send did not go out (TS `MessagingSendError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendError {
    pub permanent: bool,
    /// The provider connection is paused: hold pending sends until
    /// re-enabled (the deployment surface's paused verdict).
    pub paused: bool,
    pub retry_after_ms: Option<i64>,
    pub message: String,
}

impl SendError {
    pub fn permanent(message: impl Into<String>) -> Self {
        Self {
            permanent: true,
            paused: false,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    pub fn transient(message: impl Into<String>) -> Self {
        Self {
            permanent: false,
            paused: false,
            retry_after_ms: None,
            message: message.into(),
        }
    }

    pub fn paused(provider: &str) -> Self {
        Self {
            permanent: false,
            paused: true,
            retry_after_ms: None,
            message: format!("Messaging provider {provider} is paused"),
        }
    }

    fn transient_retry(message: impl Into<String>, retry_after_ms: Option<i64>) -> Self {
        Self {
            permanent: false,
            paused: false,
            retry_after_ms,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SendError {}

/// One send (TS `MessagingSendRequest` plus the identity address
/// address-addressed providers need). `space_id` scopes Slack
/// workspace installations to the caller (P1); the queue passes
/// none (the trusted lookup).
pub struct SendRequest<'a> {
    pub thread_id: &'a str,
    pub body: &'a str,
    pub address: Option<&'a str>,
    pub file: Option<&'a SendFile>,
    pub broadcast: bool,
    pub space_id: Option<&'a str>,
    pub idempotency_key: Option<&'a str>,
}

/// One recent message (P15): the stored handle, author address,
/// body text and send time when the platform reports one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryMessage {
    pub handle: String,
    pub author: String,
    pub body: String,
    pub sent_at_ms: Option<i64>,
}

/// Tenant-token cache state (MSG-6 L9 in `lark.rs`).
pub(super) struct LarkTokenState {
    pub(super) token: Option<String>,
    pub(super) expires_at: Option<Instant>,
}

/// Teams application-token cache state (MSG-30).
pub(super) struct TeamsTokenState {
    pub(super) app_id: Option<String>,
    pub(super) token: Option<String>,
    pub(super) expires_at: Option<Instant>,
}

/// Per-channel Slack name cache state (P16 in `slack.rs`).
pub(super) struct SlackNameState {
    pub(super) name: Option<String>,
    pub(super) expires_at: Option<Instant>,
}

/// Sends to chat platforms over registry-resolved credentials.
/// Constructible in the API and the worker alike.
pub struct PlatformSender {
    registry: Arc<MessagingRegistry>,
    http: Arc<dyn PlatformHttp>,
    slack_names: Mutex<HashMap<String, Arc<tokio::sync::Mutex<SlackNameState>>>>,
    lark_token_state: tokio::sync::Mutex<LarkTokenState>,
    teams_token_state: tokio::sync::Mutex<TeamsTokenState>,
    lark_direct_chats: Mutex<HashSet<String>>,
    clock: Arc<dyn Fn() -> Instant + Send + Sync>,
}

impl PlatformSender {
    pub fn new(registry: Arc<MessagingRegistry>, http: Arc<dyn PlatformHttp>) -> Self {
        Self {
            registry,
            http,
            slack_names: Mutex::new(HashMap::new()),
            lark_token_state: tokio::sync::Mutex::new(LarkTokenState {
                token: None,
                expires_at: None,
            }),
            teams_token_state: tokio::sync::Mutex::new(TeamsTokenState {
                app_id: None,
                token: None,
                expires_at: None,
            }),
            lark_direct_chats: Mutex::new(HashSet::new()),
            clock: Arc::new(Instant::now),
        }
    }

    /// Test seam: inject the clock the Slack channel-name cache reads.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> Instant + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    pub fn registry(&self) -> &MessagingRegistry {
        &self.registry
    }

    pub(super) fn http(&self) -> &dyn PlatformHttp {
        self.http.as_ref()
    }

    pub(super) fn now(&self) -> Instant {
        (self.clock)()
    }

    pub(super) fn slack_name_state(
        &self,
        channel: &str,
    ) -> Arc<tokio::sync::Mutex<SlackNameState>> {
        let mut names = self.slack_names.lock().expect("slack name cache mutex");
        names
            .entry(channel.to_owned())
            .or_insert_with(|| {
                Arc::new(tokio::sync::Mutex::new(SlackNameState {
                    name: None,
                    expires_at: None,
                }))
            })
            .clone()
    }

    /// Sends one thread message (P1–P9). Exactly one vendor request
    /// per step; the queue owns retries.
    pub async fn send(&self, request: &SendRequest<'_>) -> Result<SentMessage, SendError> {
        let resolved = self
            .registry
            .resolve_thread(request.thread_id, request.space_id)
            .await
            .map_err(map_registry_error)?;
        let mount = resolved.mount.as_ref();
        let provider = mount.provider.as_str();

        // The surface's attachment gate runs before any request (P5).
        if let Some(file) = request.file
            && let Some(limit) = mount.outbound.and_then(|spec| spec.attachment_limit_bytes)
            && file.data.len() as u64 > limit
        {
            return Err(SendError::permanent(
                "File is larger than the platform accepts",
            ));
        }
        if request.broadcast {
            if request.file.is_some() {
                return Err(SendError::permanent(
                    "Broadcast replies do not support file attachments",
                ));
            }
            if provider != "slack" {
                return Err(SendError::permanent(
                    "Platform does not support broadcasting thread replies",
                ));
            }
        }

        match provider {
            "slack" => {
                self.slack_send(&resolved, request.body, request.file, request.broadcast)
                    .await
            }
            _ if mount.adapter_name == "telegram" => {
                self.telegram_send(&resolved, request.body, request.file)
                    .await
            }
            "whatsapp" => {
                self.whatsapp_send(&resolved, request.body, request.address, request.file)
                    .await
            }
            "sendblue" => {
                self.sendblue_send(&resolved, request.body, request.address, request.file)
                    .await
            }
            "linq" => {
                self.linq_send(
                    &resolved,
                    request.body,
                    request.file,
                    request.idempotency_key,
                )
                .await
            }
            "linq-whatsapp" => {
                self.linq_whatsapp_send(&resolved, request.body, request.idempotency_key)
                    .await
            }
            "lark" => {
                self.lark_send(&resolved, request.body, request.idempotency_key)
                    .await
            }
            "teams" => self.teams_send(&resolved, request.body, request.file).await,
            _ if mount.adapter_name == "imessage" => {
                self.photon_send(&resolved, request.body, request.file)
                    .await
            }
            _ => Err(SendError::transient(format!(
                "provider {provider} has no live send path"
            ))),
        }
    }

    /// Opens (or constructs) the direct thread id for an address
    /// (P10). Slack workspace addresses carry their workspace.
    pub async fn open_direct_thread(
        &self,
        provider: &str,
        address: &str,
        space_id: Option<&str>,
    ) -> Result<String, SendError> {
        match self
            .registry
            .platform(provider)
            .await
            .map_err(map_registry_error)?
        {
            ResolvedPlatform::Paused(_) => Err(SendError::paused(provider)),
            ResolvedPlatform::Unknown => Err(SendError::transient(format!(
                "Unknown messaging provider: {provider}"
            ))),
            ResolvedPlatform::SlackWorkspace(_) => {
                self.slack_open_workspace_direct(address, space_id).await
            }
            ResolvedPlatform::Mounted(mount) => {
                self.open_direct_mounted(&mount, provider, address).await
            }
        }
    }

    async fn open_direct_mounted(
        &self,
        mount: &MountedPlatform,
        provider: &str,
        address: &str,
    ) -> Result<String, SendError> {
        match (&mount.config, mount.adapter_name.as_str()) {
            (PlatformConfig::Slack { .. }, _) => self.slack_open_dm(mount, address).await,
            (_, "telegram") => Ok(format!("{provider}:{address}")),
            (
                PlatformConfig::Whatsapp {
                    phone_number_id, ..
                },
                _,
            ) => Ok(format!("whatsapp:{phone_number_id}:{address}")),
            (PlatformConfig::Sendblue { phone_number, .. }, _) => Ok(
                crate::messaging_rest::encode_sendblue_thread_id(phone_number, Some(address), None),
            ),
            (PlatformConfig::Linq { .. }, _) => Ok(crate::messaging_rest::encode_linq_thread_id(
                "",
                Some(address),
            )),
            (PlatformConfig::LinqWhatsApp { .. }, _) => Err(SendError::permanent(
                "Linq WhatsApp is reply-only; wait for an inbound customer message before sending.",
            )),
            (PlatformConfig::Lark { .. }, _) => self.lark_open_direct(mount, address).await,
            (PlatformConfig::Teams { .. }, _) => self.teams_open_direct(mount, address).await,
            (PlatformConfig::Photon { .. }, _) => self.photon_open_direct(mount, address).await,
            _ => Err(SendError::transient(format!(
                "Unknown messaging provider: {provider}"
            ))),
        }
    }

    /// Shows a receipt for a taken message (P11). Never fails the
    /// caller: every failure is swallowed.
    pub async fn acknowledge(&self, thread_id: &str, handle: &str, space_id: Option<&str>) {
        let Ok(resolved) = self.registry.resolve_thread(thread_id, space_id).await else {
            return;
        };
        let mount = resolved.mount.as_ref();
        match mount.capabilities.receipt {
            None => {}
            Some(Receipt::Typing) => {
                let _ = self.typing_receipt(&resolved).await;
            }
            Some(Receipt::Reaction) => {
                let _ = self.slack_reaction(&resolved, handle).await;
            }
        }
    }

    async fn typing_receipt(&self, resolved: &ResolvedThread) -> Result<(), SendError> {
        match resolved.mount.provider.as_str() {
            "linq" => self.linq_typing(resolved).await,
            "telegram" => self.telegram_typing(resolved).await,
            "sendblue" => self.sendblue_typing(resolved).await,
            "teams" => self.teams_typing(resolved).await,
            provider if provider == "photon" || provider.starts_with("photon-") => {
                self.photon_typing(resolved).await
            }
            _ => Ok(()),
        }
    }

    /// Deletes an own message (P12). Slack only; other platforms
    /// answer "not supported" (`false`).
    pub async fn delete_message(
        &self,
        thread_id: &str,
        handle: &str,
        space_id: Option<&str>,
    ) -> Result<bool, SendError> {
        let resolved = self
            .registry
            .resolve_thread(thread_id, space_id)
            .await
            .map_err(map_registry_error)?;
        if resolved.mount.provider != "slack" || !resolved.mount.capabilities.delete_own_message {
            return Ok(false);
        }
        self.slack_delete(&resolved, handle).await?;
        Ok(true)
    }

    /// Links to a message (P13). Slack only; malformed ids and
    /// gone messages answer `None`.
    pub async fn message_link(
        &self,
        thread_id: &str,
        handle: &str,
        space_id: Option<&str>,
    ) -> Result<Option<String>, SendError> {
        let resolved = self
            .registry
            .resolve_thread(thread_id, space_id)
            .await
            .map_err(map_registry_error)?;
        if resolved.mount.provider != "slack" || !resolved.mount.capabilities.message_links {
            return Ok(None);
        }
        self.slack_message_link(&resolved, handle).await
    }

    /// Recent messages before `before` handle (P15), oldest first.
    /// Slack is implemented; other platforms answer empty.
    pub async fn fetch_history(
        &self,
        thread_id: &str,
        before: &str,
        limit: usize,
        space_id: Option<&str>,
    ) -> Result<Vec<HistoryMessage>, SendError> {
        let resolved = self
            .registry
            .resolve_thread(thread_id, space_id)
            .await
            .map_err(map_registry_error)?;
        if resolved.mount.provider != "slack" {
            return Ok(Vec::new());
        }
        self.slack_history(&resolved, before, limit).await
    }

    /// The Slack channel name for a thread (P16): cached one hour,
    /// none for direct chats, failures not cached.
    pub async fn slack_channel_name(
        &self,
        thread_id: &str,
        space_id: Option<&str>,
    ) -> Result<Option<String>, SendError> {
        let resolved = self
            .registry
            .resolve_thread(thread_id, space_id)
            .await
            .map_err(map_registry_error)?;
        if resolved.mount.provider != "slack" {
            return Ok(None);
        }
        self.slack_fetch_channel_name(&resolved).await
    }

    /// Whether a direct send may be queued (R20 via the registry).
    pub async fn can_send_direct(
        &self,
        provider: &str,
        address: &str,
        last_inbound_at: Option<DateTime<Utc>>,
    ) -> bool {
        self.registry
            .can_send_direct(provider, address, last_inbound_at)
            .await
    }
}

/// Percent-encodes a URL path segment (chat ids ride paths):
/// unreserved bytes pass, everything else is `%XX`.
pub(super) fn pct_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Registry failures onto send errors (P1): paused stays paused,
/// workspace refusal is the permanent TS failure, malformed thread
/// ids cannot be fixed by retrying.
pub(super) fn map_registry_error(error: RegistryError) -> SendError {
    match error {
        RegistryError::Paused { provider } => SendError::paused(&provider),
        RegistryError::WorkspaceUnavailable => {
            SendError::permanent("Messaging workspace unavailable")
        }
        RegistryError::InvalidThread(message) => SendError::permanent(message),
        RegistryError::UnknownProvider { provider } => {
            SendError::transient(format!("unknown messaging provider {provider}"))
        }
        RegistryError::Unavailable => SendError::transient("messaging registry unavailable"),
        RegistryError::InvalidConfig(message) => SendError::transient(message),
    }
}

/// The native thread suffix after `<adapter>:` (R17 output).
pub(super) fn suffix(native_thread_id: &str) -> &str {
    match native_thread_id.split_once(':') {
        Some((_, rest)) => rest,
        None => native_thread_id,
    }
}

/// P14: a stored handle may carry its workspace (`<workspaceId>:<ts>`);
/// remove the matching prefix, refuse another workspace's. Handles
/// returned by a send carry none and pass unchanged.
pub(super) fn unscope_handle<'a>(
    installation: &MessagingInstallationRecord,
    handle: &'a str,
) -> Result<&'a str, SendError> {
    if !handle.contains(':') {
        return Ok(handle);
    }
    let prefix = format!("{}:", installation.workspace_id);
    handle
        .strip_prefix(&prefix)
        .ok_or_else(|| SendError::permanent("Messaging handle belongs to another workspace"))
}

/// Generic acceptance for adapters without an envelope code: 5xx,
/// 408 and 429 retry (429 honors the wait); everything else below
/// 400 accepts; other 4xx retry under the TS taxonomy (P4) unless
/// the platform module says permanent.
pub(super) fn generic_classify(resp: &http::RawResponse) -> Result<Value, SendError> {
    let status = resp.status;
    if (200..300).contains(&status) {
        return Ok(resp.body.clone());
    }
    if status == 429 || status == 408 || status >= 500 {
        return Err(SendError::transient_retry(
            format!("provider transient HTTP {status}"),
            http::capped_retry_after(resp.retry_after),
        ));
    }
    Err(SendError::transient(format!(
        "provider refused send: HTTP {status}"
    )))
}

/// Slack-token mounts read their bot token here; anything else is a
/// configuration fault the caller retries (never a panic).
pub(super) fn slack_token(mount: &MountedPlatform) -> Result<String, SendError> {
    match &mount.config {
        PlatformConfig::Slack { bot_token, .. } => Ok(bot_token.clone()),
        _ => Err(SendError::transient("provider configuration unavailable")),
    }
}
