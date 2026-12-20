//! The chat-sender port (MSG-4; TS `MessagingSurface` as the
//! outbound queue sees it): send to a thread, open a direct thread,
//! read a provider's capabilities, and ask whether it may receive
//! unsolicited direct messages. The production implementation is a
//! thin delegation over `rakazo_adapters::messaging_send::PlatformSender`
//! (MSG-5), which resolves credentials through the MSG-1 registry —
//! environment mounts, encrypted deployment connections (paused
//! verdicts included) and Slack workspace installations — and runs
//! the vendor requests. The queue passes no space id: its lookups
//! are the trusted, unscoped ones (MSG-5 Access).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rakazo_adapters::messaging_rest::PLATFORM_DESCRIPTORS;
use rakazo_adapters::messaging_send::{
    PlatformSender, SendError, SendFile, SendRequest as SenderRequest,
};

pub type SenderFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A file for a send request (TS `MessagingOutboundAttachment`).
#[derive(Debug, Clone)]
pub struct Attachment {
    pub name: String,
    pub mime_type: String,
    pub data: Vec<u8>,
}

/// One send (TS `MessagingSendRequest` plus the identity address a
/// REST builder needs for address-addressed providers).
#[derive(Debug, Clone)]
pub struct SendRequest {
    pub provider: String,
    pub thread_id: String,
    pub address: Option<String>,
    pub body: String,
    pub idempotency_key: Option<String>,
    pub attachment: Option<Attachment>,
}

/// A provider's acceptance (TS `MessagingSendResult`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentMessage {
    pub handle: String,
    pub transport: Option<String>,
}

/// Why a send did not go out (TS `MessagingSendError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSendError {
    pub permanent: bool,
    /// The provider connection is paused: hold pending sends until
    /// re-enabled (the deployment surface's paused verdict).
    pub paused: bool,
    pub retry_after_ms: Option<i64>,
    pub message: String,
}

impl ChatSendError {
    pub fn permanent(message: String) -> Self {
        Self {
            permanent: true,
            paused: false,
            retry_after_ms: None,
            message,
        }
    }
    pub fn transient(message: String) -> Self {
        Self {
            permanent: false,
            paused: false,
            retry_after_ms: None,
            message,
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
}

impl From<SendError> for ChatSendError {
    fn from(error: SendError) -> Self {
        Self {
            permanent: error.permanent,
            paused: error.paused,
            retry_after_ms: error.retry_after_ms,
            message: error.message,
        }
    }
}

/// The delivery-relevant platform facts (TS `capabilities` +
/// `outbound.windowMs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderCapabilities {
    pub reply_only: bool,
    pub window_ms: Option<u64>,
}

/// Sends chat messages to providers (TS `MessagingSurface` subset).
pub trait ChatSender: Send + Sync {
    fn send<'a>(
        &'a self,
        request: SendRequest,
    ) -> SenderFuture<'a, Result<SentMessage, ChatSendError>>;
    fn open_direct_thread<'a>(
        &'a self,
        provider: &'a str,
        address: &'a str,
    ) -> SenderFuture<'a, Result<String, ChatSendError>>;
    fn capabilities(&self, provider: &str) -> ProviderCapabilities;
    /// Whether the provider may receive an unsolicited DM right now
    /// (TS `canSendDirect`; default: always).
    fn can_send_direct<'a>(
        &'a self,
        _provider: &'a str,
        _address: &'a str,
        _last_inbound_at: Option<DateTime<Utc>>,
    ) -> SenderFuture<'a, bool> {
        Box::pin(async { true })
    }
}

/// The production sender: the MSG-5 `PlatformSender` behind the
/// queue's port. Pause, workspace and credential resolution all
/// happen inside it, per call.
pub struct RestChatSender {
    sender: Arc<PlatformSender>,
}

impl RestChatSender {
    pub fn new(sender: Arc<PlatformSender>) -> Self {
        Self { sender }
    }
}

fn descriptor(provider: &str) -> Option<ProviderCapabilities> {
    PLATFORM_DESCRIPTORS
        .iter()
        .find(|d| d.id == provider)
        .map(|d| ProviderCapabilities {
            reply_only: d.capabilities.reply_only,
            window_ms: d.outbound.and_then(|o| o.window_ms),
        })
}

impl ChatSender for RestChatSender {
    fn send<'a>(
        &'a self,
        request: SendRequest,
    ) -> SenderFuture<'a, Result<SentMessage, ChatSendError>> {
        Box::pin(async move {
            let file = request.attachment.as_ref().map(|a| SendFile {
                name: a.name.clone(),
                mime_type: a.mime_type.clone(),
                data: a.data.clone(),
            });
            let sent = self
                .sender
                .send(&SenderRequest {
                    thread_id: &request.thread_id,
                    body: &request.body,
                    address: request.address.as_deref(),
                    file: file.as_ref(),
                    broadcast: false,
                    space_id: None,
                    idempotency_key: request.idempotency_key.as_deref(),
                })
                .await
                .map_err(ChatSendError::from)?;
            Ok(SentMessage {
                handle: sent.handle,
                transport: sent.transport,
            })
        })
    }

    fn open_direct_thread<'a>(
        &'a self,
        provider: &'a str,
        address: &'a str,
    ) -> SenderFuture<'a, Result<String, ChatSendError>> {
        Box::pin(async move {
            self.sender
                .open_direct_thread(provider, address, None)
                .await
                .map_err(ChatSendError::from)
        })
    }

    fn capabilities(&self, provider: &str) -> ProviderCapabilities {
        descriptor(provider).unwrap_or(ProviderCapabilities {
            reply_only: false,
            window_ms: None,
        })
    }

    fn can_send_direct<'a>(
        &'a self,
        provider: &'a str,
        address: &'a str,
        last_inbound_at: Option<DateTime<Utc>>,
    ) -> SenderFuture<'a, bool> {
        Box::pin(async move {
            self.sender
                .can_send_direct(provider, address, last_inbound_at)
                .await
        })
    }
}
