//! The chat-sender port (MSG-4 step 1; TS `MessagingSurface` as the
//! outbound queue sees it): send to a thread, open a direct thread,
//! read a provider's capabilities, and ask whether it may receive
//! unsolicited direct messages. The production implementation runs
//! the present REST pair (`EnvProviderCredentials` builders +
//! `MessagingTransport`) and the deployment paused check, so the
//! working platforms keep working unchanged.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use chrono::{DateTime, Utc};
use rakazo_adapters::messaging_rest::{
    PLATFORM_DESCRIPTORS, RequestSpec, sendblue_send_media_message, sendblue_transport,
    slack_complete_upload, slack_get_upload_url, slack_open_dm, slack_post_message,
    whatsapp_media_upload_url, whatsapp_send_media,
};
use rakazo_db::messaging_outbound::SEND_TIMEOUT_MS;
use serde_json::Value;
use sqlx::PgPool;

use super::{
    EnvProviderCredentials, MessagingTransport, MultipartRequest, ProviderCredentials, RawRequest,
    SendTarget, TransportResponse, provider_of_thread_id,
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

/// Whether a deployment provider is paused (TS deployment surface
/// resolution; `messaging-{provider}` config with `enabled: false`).
pub trait PausedProbe: Send + Sync {
    fn is_paused<'a>(&'a self, provider: &'a str) -> SenderFuture<'a, bool>;
}

/// Never paused (tests and sender-only constructions).
pub struct NeverPaused;

impl PausedProbe for NeverPaused {
    fn is_paused<'a>(&'a self, _provider: &'a str) -> SenderFuture<'a, bool> {
        Box::pin(async { false })
    }
}

/// Reads the deployment pause from `integration_provider_configs`
/// (the same source the API webhook registry reads).
pub struct DeploymentPausedProbe {
    pool: PgPool,
    secret: Option<String>,
}

impl DeploymentPausedProbe {
    pub fn new(pool: PgPool, secret: Option<String>) -> Self {
        Self { pool, secret }
    }

    async fn paused(&self, provider: &str) -> bool {
        let row_id = format!("messaging-{provider}");
        let Ok(ciphertext) = sqlx::query_scalar::<_, String>(
            "SELECT ciphertext FROM integration_provider_configs WHERE id = $1",
        )
        .bind(&row_id)
        .fetch_optional(&self.pool)
        .await
        else {
            return false;
        };
        let Some(ciphertext) = ciphertext else {
            return false;
        };
        let key = match &self.secret {
            Some(key) => key.clone(),
            None => match std::env::var("BETTER_AUTH_SECRET") {
                Ok(key) if !key.trim().is_empty() => key,
                _ => return false,
            },
        };
        let plaintext = if let Some(plain) = ciphertext.strip_prefix("plain:") {
            plain.to_owned()
        } else {
            match rakazo_auth::secret_seal::open_secret(&key, &row_id, &ciphertext) {
                Ok(plain) => plain,
                Err(_) => return false,
            }
        };
        let Ok(value) = serde_json::from_str::<Value>(&plaintext) else {
            return false;
        };
        value.get("enabled").and_then(Value::as_bool) == Some(false)
    }
}

impl PausedProbe for DeploymentPausedProbe {
    fn is_paused<'a>(&'a self, provider: &'a str) -> SenderFuture<'a, bool> {
        Box::pin(async move { self.paused(provider).await })
    }
}

/// The production sender: REST builders + HTTP transport, with the
/// deployment paused verdict applied before either operation (the
/// TS deployment surface throws the paused error from both).
pub struct RestChatSender {
    creds: Arc<EnvProviderCredentials>,
    transport: Arc<dyn MessagingTransport>,
    paused: Arc<dyn PausedProbe>,
}

impl RestChatSender {
    pub fn new(
        creds: Arc<EnvProviderCredentials>,
        transport: Arc<dyn MessagingTransport>,
        paused: Arc<dyn PausedProbe>,
    ) -> Self {
        Self {
            creds,
            transport,
            paused,
        }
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

/// Executes a built request and classifies the provider's answer
/// (moved from the delivery slice): HTTP acceptance (plus
/// Slack/Telegram `ok:false` envelopes) is a send; 429 and
/// retry-after are honored; other 4xx are permanent.
/// Classifies one provider response (the shared base's readings):
/// envelope `ok:false` and HTTP statuses onto send errors. On
/// acceptance the parsed body comes back for handle extraction.
fn classify_response(resp: &TransportResponse) -> Result<Value, ChatSendError> {
    let status = resp.status;
    if (200..300).contains(&status) {
        if resp.body.get("ok").and_then(Value::as_bool) == Some(false) {
            let code = resp
                .body
                .get("error")
                .and_then(Value::as_str)
                .filter(|code| {
                    code.len() <= 64 && code.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                })
                .unwrap_or("provider_error")
                .to_owned();
            if code == "rate_limited" {
                return Err(ChatSendError {
                    permanent: false,
                    paused: false,
                    retry_after_ms: resp.retry_after.map(|d| d.as_millis() as i64),
                    message: "provider rate limited".to_owned(),
                });
            }
            return Err(ChatSendError::permanent(format!(
                "provider refused send: {code}"
            )));
        }
        return Ok(resp.body.clone());
    }
    let retry_after_ms = resp.retry_after.map(|d| d.as_millis() as i64);
    if status == 429 || status == 408 || status >= 500 {
        return Err(ChatSendError {
            permanent: false,
            paused: false,
            retry_after_ms,
            message: format!("provider transient HTTP {status}"),
        });
    }
    if (400..500).contains(&status) {
        return Err(ChatSendError::permanent(format!(
            "provider refused send: HTTP {status}"
        )));
    }
    Err(ChatSendError {
        permanent: false,
        paused: false,
        retry_after_ms,
        message: format!("provider unexpected HTTP {status}"),
    })
}

pub(super) async fn execute_spec(
    transport: &dyn MessagingTransport,
    spec: &RequestSpec,
) -> Result<SentMessage, ChatSendError> {
    let resp = transport
        .execute(spec, Duration::from_millis(SEND_TIMEOUT_MS as u64))
        .await
        .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
    let body = classify_response(&resp)?;
    let transport_name = if spec.provider == "sendblue" {
        sendblue_transport(&body).map(str::to_owned)
    } else {
        None
    };
    Ok(SentMessage {
        handle: spec.response_handle(&body).unwrap_or_default(),
        transport: transport_name,
    })
}

fn send_timeout() -> Duration {
    Duration::from_millis(SEND_TIMEOUT_MS as u64)
}

enum AttachmentDispatch {
    Sent(SentMessage),
    Error(ChatSendError),
    /// The provider's send carries no file (linq-whatsapp's adapter
    /// posts text parts only; sendblue groups carry no media):
    /// fall through to the text send with the body.
    TextOnly,
}

impl RestChatSender {
    /// Sends one file (TS `attachmentMessage` over the REST pair):
    /// a platform declaring photo limits shows a common image
    /// under that size inline; everything else uploads as a
    /// document. Over the platform's byte limit is a permanent
    /// refusal, as the TS surface answers.
    async fn send_attachment(
        &self,
        request: &SendRequest,
        attachment: &Attachment,
    ) -> AttachmentDispatch {
        let provider = request.provider.as_str();
        let descriptor = PLATFORM_DESCRIPTORS.iter().find(|d| d.id == provider);
        if let Some(limit) = descriptor
            .and_then(|d| d.outbound)
            .and_then(|o| o.attachment_limit_bytes)
            && attachment.data.len() as u64 > limit
        {
            return AttachmentDispatch::Error(ChatSendError::permanent(
                "File is larger than the platform accepts".to_owned(),
            ));
        }
        let is_photo = descriptor.and_then(|d| d.outbound).is_some_and(|o| {
            o.photo_max_bytes
                .is_some_and(|max| attachment.data.len() as u64 <= max)
                && o.photo_types.contains(&attachment.mime_type.as_str())
        });
        let result = match provider {
            "telegram" => {
                self.telegram_attachment(request, attachment, is_photo)
                    .await
            }
            "slack" => self.slack_attachment(request, attachment).await,
            "whatsapp" => {
                self.whatsapp_attachment(request, attachment, is_photo)
                    .await
            }
            "sendblue" if request.address.is_some() => {
                self.sendblue_attachment(request, attachment).await
            }
            _ => return AttachmentDispatch::TextOnly,
        };
        match result {
            Ok(sent) => AttachmentDispatch::Sent(sent),
            Err(error) => AttachmentDispatch::Error(error),
        }
    }

    async fn telegram_attachment(
        &self,
        request: &SendRequest,
        attachment: &Attachment,
        is_photo: bool,
    ) -> Result<SentMessage, ChatSendError> {
        let token = self
            .creds
            .telegram_bot_token()
            .map_err(ChatSendError::transient)?;
        let (method, field) = if is_photo {
            ("sendPhoto", "photo")
        } else {
            ("sendDocument", "document")
        };
        let mut fields = vec![(
            "chat_id".to_owned(),
            provider_suffix_owned(&request.thread_id),
        )];
        if !request.body.trim().is_empty() {
            fields.push(("caption".to_owned(), truncate_chars(&request.body, 1024)));
        }
        let resp = self
            .transport
            .execute_multipart(
                &MultipartRequest {
                    provider: "telegram".to_owned(),
                    url: format!("https://api.telegram.org/bot{token}/{method}"),
                    headers: Vec::new(),
                    text_fields: fields,
                    file_field: field.to_owned(),
                    file_name: attachment.name.clone(),
                    file_mime: attachment.mime_type.clone(),
                    file_bytes: attachment.data.clone(),
                },
                send_timeout(),
            )
            .await
            .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
        let body = classify_response(&resp)?;
        let handle = body
            .get("result")
            .and_then(|r| r.get("message_id"))
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_default();
        Ok(SentMessage {
            handle,
            transport: None,
        })
    }

    async fn slack_attachment(
        &self,
        request: &SendRequest,
        attachment: &Attachment,
    ) -> Result<SentMessage, ChatSendError> {
        let token = self
            .creds
            .slack_bot_token()
            .map_err(ChatSendError::transient)?;
        let suffix = provider_suffix_owned(&request.thread_id);
        let (channel, thread_ts) = match suffix.split_once(':') {
            Some((channel, ts)) => (channel.to_owned(), Some(ts.to_owned())),
            None => (suffix.clone(), None),
        };
        // files.getUploadURLExternal, the raw byte POST, then
        // files.completeUploadExternal (adapter uploadFiles).
        let url_spec = slack_get_upload_url(&token, &attachment.name, attachment.data.len() as u64);
        let url_resp = self
            .transport
            .execute(&url_spec, send_timeout())
            .await
            .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
        let url_body = classify_response(&url_resp)?;
        let upload_url = url_body
            .get("upload_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let file_id = url_body
            .get("file_id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if upload_url.is_empty() || file_id.is_empty() {
            return Err(ChatSendError::transient(
                "Slack files.getUploadURLExternal returned no upload URL".to_owned(),
            ));
        }
        let put_resp = self
            .transport
            .execute_raw(
                &RawRequest {
                    method: "POST".to_owned(),
                    url: upload_url,
                    headers: vec![
                        ("authorization".to_owned(), format!("Bearer {token}")),
                        (
                            "content-type".to_owned(),
                            "application/octet-stream".to_owned(),
                        ),
                    ],
                    body: attachment.data.clone(),
                },
                send_timeout(),
            )
            .await
            .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
        classify_response(&put_resp)?;
        let complete_spec = slack_complete_upload(
            &token,
            &channel,
            &file_id,
            &attachment.name,
            thread_ts.as_deref(),
        );
        let complete_resp = self
            .transport
            .execute(&complete_spec, send_timeout())
            .await
            .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
        classify_response(&complete_resp)?;
        // The adapter then posts the text separately; with no text
        // the sent id is its synthetic file id.
        if !request.body.is_empty() {
            let spec = slack_post_message(&token, &suffix, &request.body, false);
            return execute_spec(self.transport.as_ref(), &spec).await;
        }
        Ok(SentMessage {
            handle: format!("file-{}", Utc::now().timestamp_millis()),
            transport: None,
        })
    }

    async fn whatsapp_attachment(
        &self,
        request: &SendRequest,
        attachment: &Attachment,
        is_photo: bool,
    ) -> Result<SentMessage, ChatSendError> {
        let (token, api_url, phone_number_id) = self
            .creds
            .whatsapp_access()
            .map_err(ChatSendError::transient)?;
        let Some(to) = request.address.clone() else {
            return Err(ChatSendError::transient(
                "whatsapp attachment needs a recipient address".to_owned(),
            ));
        };
        let upload_resp = self
            .transport
            .execute_multipart(
                &MultipartRequest {
                    provider: "whatsapp".to_owned(),
                    url: whatsapp_media_upload_url(api_url.as_deref(), &phone_number_id),
                    headers: vec![("authorization".to_owned(), format!("Bearer {token}"))],
                    text_fields: vec![("messaging_product".to_owned(), "whatsapp".to_owned())],
                    file_field: "file".to_owned(),
                    file_name: attachment.name.clone(),
                    file_mime: attachment.mime_type.clone(),
                    file_bytes: attachment.data.clone(),
                },
                send_timeout(),
            )
            .await
            .map_err(|_| ChatSendError::transient("provider request failed".to_owned()))?;
        let upload_body = classify_response(&upload_resp)?;
        let media_id = upload_body
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if media_id.is_empty() {
            return Err(ChatSendError::transient(
                "WhatsApp API did not return a media ID for upload".to_owned(),
            ));
        }
        let media_type = if is_photo {
            "image"
        } else {
            whatsapp_media_type(&attachment.mime_type)
        };
        let caption = if media_type != "audio" && !request.body.is_empty() {
            Some(request.body.as_str())
        } else {
            None
        };
        let spec = whatsapp_send_media(
            &token,
            api_url.as_deref(),
            &phone_number_id,
            &to,
            media_type,
            &media_id,
            caption,
            Some(attachment.name.as_str()),
        );
        execute_spec(self.transport.as_ref(), &spec).await
    }

    async fn sendblue_attachment(
        &self,
        request: &SendRequest,
        attachment: &Attachment,
    ) -> Result<SentMessage, ChatSendError> {
        let (base, key_id, secret, from_number) = self
            .creds
            .sendblue_access()
            .map_err(ChatSendError::transient)?;
        let address = request.address.clone().unwrap_or_default();
        let media_url = format!(
            "data:{};base64,{}",
            attachment.mime_type,
            base64::engine::general_purpose::STANDARD.encode(&attachment.data)
        );
        let spec = sendblue_send_media_message(
            &base,
            &key_id,
            &secret,
            &address,
            &request.body,
            &media_url,
            from_number.as_deref(),
        );
        execute_spec(self.transport.as_ref(), &spec).await
    }
}

/// `:42` / `~ns:42` id forms: the provider suffix a builder expects.
fn provider_suffix_owned(id: &str) -> String {
    match id.split_once(':') {
        Some((_, rest)) => rest.to_owned(),
        None => id.to_owned(),
    }
}

fn truncate_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The WhatsApp media type for a mime type (adapter
/// `getWhatsAppMediaType`): only JPEG/PNG post as images; other
/// images ride as documents.
fn whatsapp_media_type(mime_type: &str) -> &'static str {
    let normalized = mime_type
        .to_ascii_lowercase()
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_owned();
    if normalized == "image/jpeg" || normalized == "image/png" {
        "image"
    } else if normalized == "video/mp4" || normalized == "video/3gpp" {
        "video"
    } else if normalized.starts_with("audio/") {
        "audio"
    } else {
        "document"
    }
}

impl ChatSender for RestChatSender {
    fn send<'a>(
        &'a self,
        request: SendRequest,
    ) -> SenderFuture<'a, Result<SentMessage, ChatSendError>> {
        Box::pin(async move {
            let provider = request.provider.clone();
            if self.paused.is_paused(&provider).await {
                return Err(ChatSendError::paused(&provider));
            }
            if let Some(attachment) = &request.attachment {
                match self.send_attachment(&request, attachment).await {
                    AttachmentDispatch::Sent(sent) => return Ok(sent),
                    AttachmentDispatch::Error(error) => return Err(error),
                    AttachmentDispatch::TextOnly => {}
                }
            }
            let target = match provider.as_str() {
                "whatsapp" | "sendblue" | "linq-whatsapp" => SendTarget::Dm {
                    provider: provider.clone(),
                    address: request.address.clone().unwrap_or_default(),
                    dm_thread_id: Some(request.thread_id.clone()),
                    body: request.body.clone(),
                    idempotency_key: request.idempotency_key.clone().unwrap_or_default(),
                },
                _ => SendTarget::Thread {
                    provider: provider.clone(),
                    thread_id: request.thread_id.clone(),
                    body: request.body.clone(),
                    idempotency_key: request.idempotency_key.clone().unwrap_or_default(),
                },
            };
            let spec = self.creds.spec(&target).map_err(ChatSendError::transient)?;
            execute_spec(self.transport.as_ref(), &spec).await
        })
    }

    fn open_direct_thread<'a>(
        &'a self,
        provider: &'a str,
        address: &'a str,
    ) -> SenderFuture<'a, Result<String, ChatSendError>> {
        Box::pin(async move {
            if self.paused.is_paused(provider).await {
                return Err(ChatSendError::paused(provider));
            }
            match provider {
                "slack" => {
                    let token = self
                        .creds
                        .slack_bot_token()
                        .map_err(ChatSendError::transient)?;
                    let spec = slack_open_dm(&token, address);
                    let resp = self
                        .transport
                        .execute(&spec, Duration::from_millis(SEND_TIMEOUT_MS as u64))
                        .await
                        .map_err(|_| {
                            ChatSendError::transient("provider request failed".to_owned())
                        })?;
                    if !(200..300).contains(&resp.status)
                        || resp.body.get("ok").and_then(Value::as_bool) == Some(false)
                    {
                        return Err(ChatSendError::transient(format!(
                            "slack could not open a DM: HTTP {}",
                            resp.status
                        )));
                    }
                    let channel = resp
                        .body
                        .get("channel")
                        .and_then(|c| c.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| {
                            ChatSendError::transient("slack open DM gave no channel".to_owned())
                        })?;
                    Ok(format!("slack:{channel}"))
                }
                // Address-addressed providers (telegram chat id,
                // whatsapp phone, sendblue number, linq chat) need
                // no opening call: the address is the thread.
                "telegram" | "whatsapp" | "sendblue" | "linq-whatsapp" => Ok(address.to_owned()),
                other => Err(ChatSendError::transient(format!(
                    "Unknown messaging provider: {other}"
                ))),
            }
        })
    }

    fn capabilities(&self, provider: &str) -> ProviderCapabilities {
        descriptor(provider).unwrap_or(ProviderCapabilities {
            reply_only: false,
            window_ms: None,
        })
    }
}

/// The provider of a thread id (re-exported for the delivery code).
pub fn thread_provider(thread_id: &str) -> String {
    provider_of_thread_id(thread_id)
}
