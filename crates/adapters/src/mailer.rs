//! TS sources: ~/projects/rakazo/packages/adapter-kit/src/notifications.ts
//! (`TransactionalEmail`), interfaces.ts (`TransactionalEmailProvider`,
//! `EmailRecipientRejectedError`), ~/projects/rakazo/packages/adapters/src/
//! email/email-provider.ts (`configuredEmailProvider`,
//! `configuredBotEmailProvider`, `emailProviderConfigFromEnv`),
//! email/email-emulator.ts (`EmailEmulator`), providers/email/resend/
//! resend-email.ts, providers/email/smtp/smtp-email.ts, and
//! ~/projects/rakazo/apps/api/src/email/email.ts (`apiEmail` guards).
//!
//! Wave 8 slice: the `EmailProvider` trait (also exported as `Mailer`),
//! `EMAIL_PROVIDER` selection (`resend` | `smtp` | `none`, with the TS
//! fallback to SMTP when only `SMTP_URL` is set), the pure Resend HTTP
//! request builder plus its live reqwest delivery (retry / idempotency /
//! recipient-rejected semantics mirror resend-email.ts), exact SMTP
//! settings parsing (TLS guards and timeout injection mirror
//! `secureSmtpUrl`), and the `EmulatorEmail` recording twin blocked in
//! production. Live SMTP delivery uses Lettre with required TLS and
//! retries safe failures before or during delivery. `ConsoleEmailProvider` is the dev default sink wired by the
//! API auth routes when no provider is configured; it logs subject and
//! recipient only, never body content (codes and tokens stay out of logs).

use std::{
    collections::BTreeMap,
    fmt,
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use chrono::{DateTime, Utc};
use lettre::{
    Message,
    message::{
        Mailbox, MultiPart, SinglePart,
        header::{HeaderName, HeaderValue},
    },
    transport::smtp::{
        Error as SmtpError,
        authentication::{Credentials, DEFAULT_MECHANISMS},
        client::{AsyncSmtpConnection, Tls, TlsParameters},
        commands::{Data, Mail, Rcpt},
        extension::{ClientId, Extension, MailBodyParameter, MailParameter},
        response::Severity,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    net::TcpStream,
    sync::{RwLock, watch},
    time::{timeout, timeout_at},
};

use crate::types::{AdapterDescriptor, BoxFuture};

// Billing uses the timezone database declared in the adapters manifest.
// Keep the exposure here until the API can declare its own dependency.
#[doc(hidden)]
pub mod billing_time {
    pub use jiff::{Span, Timestamp, tz::TimeZone};
}

// ---------------------------------------------------------------------------
// Message shape (adapter-kit notifications.ts)
// ---------------------------------------------------------------------------

/// Product-authored transactional email (TS `TransactionalEmail`).
/// `to` holds every recipient; the Resend builder emits a bare string for
/// one recipient and an array otherwise, exactly as the TS payload does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionalEmail {
    pub to: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cc: Vec<String>,
    #[serde(default, rename = "replyTo", skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub subject: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
}

impl TransactionalEmail {
    pub fn new(to: impl Into<String>, subject: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            to: vec![to.into()],
            from: None,
            cc: Vec::new(),
            reply_to: None,
            subject: subject.into(),
            text: text.into(),
            html: None,
            headers: BTreeMap::new(),
        }
    }
}

/// Capabilities carried by every transactional-email descriptor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionalEmailCapabilities {
    pub transactional: bool,
}

/// TS `AdapterDescriptor<{ transactional: boolean }>` for email providers.
pub type EmailProviderDescriptor = AdapterDescriptor<TransactionalEmailCapabilities>;

fn email_descriptor(id: &str) -> EmailProviderDescriptor {
    AdapterDescriptor {
        id: id.to_string(),
        contract_version: "1".to_string(),
        adapter_version: "0.1.0".to_string(),
        capabilities: TransactionalEmailCapabilities {
            transactional: true,
        },
    }
}

// ---------------------------------------------------------------------------
// Errors (adapter-kit `EmailRecipientRejectedError` and friends)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmailError {
    /// The provider permanently refused a recipient address; callers log
    /// at warn level (TS `emailErrorLogger` in apps/api email.ts).
    RecipientRejected(String),
    /// The provider is draining and no longer accepts deliveries.
    ShuttingDown(String),
    /// Missing or unsafe provider configuration (e.g. no `EMAIL_FROM`).
    Config(String),
    /// The delivery transport failed.
    Transport(String),
    /// The single delivery deadline (requests, bodies, retry waits) passed.
    TimedOut,
    /// The emulator was asked to run in production (TS guard pattern).
    BlockedInProduction(String),
    /// `EmulatorEmail` failure injected with `fail_next_sends`.
    EmulatedFailure,
}

impl EmailError {
    /// Mirrors the TS `instanceof EmailRecipientRejectedError` branch.
    pub fn is_recipient_rejected(&self) -> bool {
        matches!(self, EmailError::RecipientRejected(_))
    }
}

impl fmt::Display for EmailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmailError::RecipientRejected(message)
            | EmailError::ShuttingDown(message)
            | EmailError::Config(message)
            | EmailError::Transport(message)
            | EmailError::BlockedInProduction(message) => f.write_str(message),
            EmailError::TimedOut => f.write_str("Resend email delivery timed out"),
            EmailError::EmulatedFailure => f.write_str("Emulated email delivery failure"),
        }
    }
}

impl std::error::Error for EmailError {}

pub type EmailResult<T> = Result<T, EmailError>;

// ---------------------------------------------------------------------------
// Provider trait (adapter-kit `TransactionalEmailProvider`)
// ---------------------------------------------------------------------------

/// Outbound account and security email. Product code owns content;
/// providers own delivery.
pub trait EmailProvider: Send + Sync {
    fn describe(&self) -> EmailProviderDescriptor;
    fn send<'a>(&'a self, message: TransactionalEmail) -> BoxFuture<'a, Result<(), EmailError>>;
    /// Wait for accepted in-flight deliveries before graceful shutdown.
    fn drain<'a>(&'a self) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async { Ok(()) })
    }
}

/// The mailer role under the name the API wiring uses.
pub use self::EmailProvider as Mailer;

/// Shared, cloneable mailer handle handed to route state.
pub type SharedMailer = Arc<dyn EmailProvider>;

// ---------------------------------------------------------------------------
// Configuration and selection (email/email-provider.ts, apps/api env.ts)
// ---------------------------------------------------------------------------

/// The `EMAIL_*` and `SMTP_URL` settings, trimmed, blank values unset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EmailProviderConfig {
    pub provider: Option<String>,
    pub api_key: Option<String>,
    pub from: Option<String>,
    pub reply_to: Option<String>,
    pub smtp_url: Option<String>,
}

fn env_value(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

impl EmailProviderConfig {
    /// TS `emailProviderConfigFromEnv`. Each setting is named in full so
    /// the deployment's environment allowlist check can find it.
    pub fn from_env<F: Fn(&str) -> Option<String>>(get: F) -> Self {
        Self {
            provider: env_value(get("EMAIL_PROVIDER")),
            api_key: env_value(get("EMAIL_API_KEY")),
            from: env_value(get("EMAIL_FROM")),
            reply_to: env_value(get("EMAIL_REPLY_TO")),
            smtp_url: env_value(get("SMTP_URL")),
        }
    }

    pub fn from_process_env() -> Self {
        Self::from_env(|key| std::env::var(key).ok())
    }
}

/// The configured outbound email provider; `None` when none is configured
/// (TS `configuredEmailProvider`). Existing SMTP deployments keep working
/// when no provider is selected explicitly: a lone `SMTP_URL` means SMTP.
pub fn configured_email_provider(
    config: &EmailProviderConfig,
) -> Result<Option<SharedMailer>, EmailError> {
    let provider = config.provider.clone().unwrap_or_else(|| {
        if config.smtp_url.is_some() {
            "smtp".to_string()
        } else {
            "none".to_string()
        }
    });
    match provider.as_str() {
        "none" => Ok(None),
        "smtp" => Ok(Some(Arc::new(SmtpEmailProvider::new(SmtpEmailConfig {
            url: config.smtp_url.clone().unwrap_or_default(),
            from: config.from.clone().unwrap_or_default(),
            reply_to: config.reply_to.clone(),
        })?))),
        "resend" => Ok(Some(Arc::new(ResendEmailProvider::new(
            ResendEmailConfig {
                api_key: config.api_key.clone().unwrap_or_default(),
                from: config.from.clone().unwrap_or_default(),
                reply_to: config.reply_to.clone(),
            },
        )?))),
        _ => Err(EmailError::Config(
            "EMAIL_PROVIDER must be none, smtp, or resend".to_string(),
        )),
    }
}

/// Bot mail has its own SMTP connection and never falls back to
/// account-email credentials (TS `configuredBotEmailProvider`).
pub fn configured_bot_email_provider(
    smtp_url: Option<&str>,
    domain: Option<&str>,
) -> Result<Option<SharedMailer>, EmailError> {
    let Some(smtp_url) = smtp_url.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let Some(domain) = domain.map(str::trim).filter(|v| !v.is_empty()) else {
        return Err(EmailError::Config(
            "BOT_EMAIL_SMTP_URL requires INBOUND_EMAIL_DOMAIN".to_string(),
        ));
    };
    let provider = SmtpEmailProvider::new(SmtpEmailConfig {
        url: smtp_url.to_string(),
        from: format!("bot@{domain}"),
        reply_to: None,
    })
    .map_err(|cause| {
        EmailError::Config(format!(
            "BOT_EMAIL_SMTP_URL could not be configured: {cause}"
        ))
    })?;
    Ok(Some(Arc::new(provider)))
}

// ---------------------------------------------------------------------------
// Resend (providers/email/resend/resend-email.ts)
// ---------------------------------------------------------------------------

pub const RESEND_API_URL: &str = "https://api.resend.com/emails";
pub const RESEND_MAX_RESPONSE_BYTES: usize = 4_096;
pub const RESEND_DEFAULT_RETRY_DELAYS_MS: &[u64] = &[250, 1_000];
pub const RESEND_DEFAULT_TIMEOUT_MS: u64 = 10_000;

#[derive(Clone, PartialEq, Eq)]
pub struct ResendEmailConfig {
    pub api_key: String,
    pub from: String,
    pub reply_to: Option<String>,
}

impl fmt::Debug for ResendEmailConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResendEmailConfig")
            .field("api_key", &"<redacted>")
            .field("from", &self.from)
            .field("reply_to", &self.reply_to)
            .finish()
    }
}

/// One fully built Resend HTTP request, not yet sent (pure builder shape).
#[derive(Clone, PartialEq, Eq)]
pub struct ResendHttpRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
}

impl fmt::Debug for ResendHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&String, String)> = self
            .headers
            .iter()
            .map(|(name, value)| {
                let shown = if name.eq_ignore_ascii_case("authorization") {
                    "<redacted>".to_string()
                } else {
                    value.clone()
                };
                (name, shown)
            })
            .collect();
        f.debug_struct("ResendHttpRequest")
            .field("url", &self.url)
            .field("method", &self.method)
            .field("headers", &headers)
            .field("body", &self.body)
            .finish()
    }
}

/// Build the Resend POST for one delivery. Mirrors the TS body assembly:
/// the message's own `from`/`replyTo`/`cc` win over the configured ones,
/// `reply_to` and `cc` appear only when set, and the remaining fields
/// (`to`, `subject`, `text`, optional `html`/`headers`) pass through.
pub fn resend_http_request(
    config: &ResendEmailConfig,
    message: &TransactionalEmail,
    idempotency_key: &str,
) -> ResendHttpRequest {
    let from = message.from.clone().unwrap_or_else(|| config.from.clone());
    let reply = message.reply_to.clone().or_else(|| config.reply_to.clone());
    let to = if message.to.len() == 1 {
        serde_json::Value::String(message.to[0].clone())
    } else {
        serde_json::Value::Array(
            message
                .to
                .iter()
                .map(|address| serde_json::Value::String(address.clone()))
                .collect(),
        )
    };
    let mut body = serde_json::Map::new();
    body.insert("from".to_string(), serde_json::Value::String(from));
    if let Some(reply) = reply {
        body.insert("reply_to".to_string(), serde_json::Value::String(reply));
    }
    if !message.cc.is_empty() {
        body.insert(
            "cc".to_string(),
            serde_json::Value::Array(
                message
                    .cc
                    .iter()
                    .map(|address| serde_json::Value::String(address.clone()))
                    .collect(),
            ),
        );
    }
    body.insert("to".to_string(), to);
    body.insert(
        "subject".to_string(),
        serde_json::Value::String(message.subject.clone()),
    );
    body.insert(
        "text".to_string(),
        serde_json::Value::String(message.text.clone()),
    );
    if let Some(html) = &message.html {
        body.insert("html".to_string(), serde_json::Value::String(html.clone()));
    }
    if !message.headers.is_empty() {
        body.insert(
            "headers".to_string(),
            serde_json::to_value(&message.headers).unwrap_or(serde_json::Value::Null),
        );
    }
    ResendHttpRequest {
        url: RESEND_API_URL.to_string(),
        method: "POST".to_string(),
        headers: vec![
            (
                "authorization".to_string(),
                format!("Bearer {}", config.api_key),
            ),
            ("content-type".to_string(), "application/json".to_string()),
            ("idempotency-key".to_string(), idempotency_key.to_string()),
        ],
        body: serde_json::Value::Object(body),
    }
}

static IDEMPOTENCY_COUNTER: AtomicU64 = AtomicU64::new(0);

/// A fresh UUID-shaped idempotency key (TS `randomUUID()` per delivery;
/// retries of one delivery reuse the same key).
pub fn generate_idempotency_key() -> String {
    let counter = IDEMPOTENCY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{counter}:{nanos}", std::process::id()));
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// Sanitized Resend error detail (TS `errorDetail`): the error name and
/// message without addresses, which can quote a recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResendErrorDetail {
    pub detail: String,
    pub recipient_rejected: bool,
}

fn sanitize_addresses(text: &str) -> String {
    // Mirrors the TS /\S+@\S+/g replacement, left to right.
    let mut out = String::with_capacity(text.len());
    let mut word = String::new();
    let flush = |word: &mut String, out: &mut String| {
        if word.contains('@') && word.split('@').all(|part| !part.is_empty()) {
            out.push_str("<address>");
        } else {
            out.push_str(word);
        }
        word.clear();
    };
    for ch in text.chars() {
        if ch.is_whitespace() {
            flush(&mut word, &mut out);
            out.push(ch);
        } else {
            word.push(ch);
        }
    }
    flush(&mut word, &mut out);
    out
}

/// Pure error-detail extraction from a parsed Resend error body.
pub fn resend_error_detail(status: u16, body: &serde_json::Value) -> ResendErrorDetail {
    let Some(object) = body.as_object() else {
        return ResendErrorDetail {
            detail: String::new(),
            recipient_rejected: false,
        };
    };
    let name = object
        .get("name")
        .and_then(serde_json::Value::as_str)
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 64
                && name.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
        .unwrap_or("");
    let text = object
        .get("message")
        .and_then(serde_json::Value::as_str)
        .map(|message| {
            sanitize_addresses(message)
                .chars()
                .take(200)
                .collect::<String>()
        })
        .unwrap_or_default();
    let parts: Vec<&str> = [name, text.as_str()]
        .iter()
        .copied()
        .filter(|p| !p.is_empty())
        .collect();
    let detail = if parts.is_empty() {
        String::new()
    } else {
        format!(": {}", parts.join(": "))
    };
    ResendErrorDetail {
        detail,
        recipient_rejected: status < 500
            && name == "validation_error"
            && (text.contains("`to`") || text.contains("`cc`")),
    }
}

/// Parse a `Retry-After` header (delta-seconds or HTTP-date) against
/// `now_unix`; mirrors `@rakazo/core` `parseRetryAfter` behavior the
/// Resend adapter relies on. Invalid values yield `None`.
pub fn parse_retry_after_at(value: &str, now_unix: i64) -> Option<Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    let parsed = DateTime::parse_from_rfc2822(value)
        .map(|dt| dt.timestamp())
        .ok()
        .or_else(|| {
            chrono::NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT")
                .ok()
                .map(|naive| naive.and_utc().timestamp())
        })?;
    Some(Duration::from_secs((parsed - now_unix).max(0) as u64))
}

pub fn parse_retry_after(value: &str) -> Option<Duration> {
    parse_retry_after_at(value, Utc::now().timestamp())
}

/// Live Resend provider (TS `ResendEmailProvider`). One deadline covers
/// requests, response bodies, and retry waits; retries of one delivery
/// reuse one idempotency key so a lost response cannot double-send.
pub struct ResendEmailProvider {
    config: ResendEmailConfig,
    retry_delays_ms: Vec<u64>,
    timeout_ms: u64,
    client: reqwest::Client,
    accepting: AtomicBool,
    in_flight: AtomicI64,
}

impl ResendEmailProvider {
    pub fn new(config: ResendEmailConfig) -> Result<Self, EmailError> {
        Self::with_options(
            config,
            crate::voice_providers::default_http_client(),
            RESEND_DEFAULT_RETRY_DELAYS_MS.to_vec(),
            RESEND_DEFAULT_TIMEOUT_MS,
        )
    }

    pub fn with_options(
        config: ResendEmailConfig,
        client: reqwest::Client,
        retry_delays_ms: Vec<u64>,
        timeout_ms: u64,
    ) -> Result<Self, EmailError> {
        if config.api_key.trim().is_empty() {
            return Err(EmailError::Config(
                "EMAIL_API_KEY is required for Resend".to_string(),
            ));
        }
        if config.from.trim().is_empty() {
            return Err(EmailError::Config(
                "EMAIL_FROM is required for Resend".to_string(),
            ));
        }
        Ok(Self {
            config,
            retry_delays_ms,
            timeout_ms,
            client,
            accepting: AtomicBool::new(true),
            in_flight: AtomicI64::new(0),
        })
    }

    pub fn config(&self) -> &ResendEmailConfig {
        &self.config
    }

    /// The pure request shape for one delivery under `idempotency_key`.
    pub fn request_shape(
        &self,
        message: &TransactionalEmail,
        idempotency_key: &str,
    ) -> ResendHttpRequest {
        resend_http_request(&self.config, message, idempotency_key)
    }

    async fn read_bounded(
        mut response: reqwest::Response,
        limit: usize,
        remaining: Duration,
    ) -> Result<Vec<u8>, EmailError> {
        let read = async {
            let mut body = Vec::new();
            loop {
                match response.chunk().await {
                    Ok(Some(chunk)) => {
                        body.extend_from_slice(&chunk);
                        if body.len() > limit {
                            return Err(EmailError::Transport(
                                "Resend email request failed".to_string(),
                            ));
                        }
                    }
                    Ok(None) => return Ok(body),
                    Err(_) => {
                        return Err(EmailError::Transport(
                            "Resend email request failed".to_string(),
                        ));
                    }
                }
            }
        };
        match tokio::time::timeout(remaining, read).await {
            Ok(result) => result,
            Err(_) => Err(EmailError::TimedOut),
        }
    }

    async fn deliver(&self, message: TransactionalEmail) -> Result<(), EmailError> {
        let deadline = Instant::now() + Duration::from_millis(self.timeout_ms);
        // Reuse only within this delivery: a later send gets a new email.
        let idempotency_key = generate_idempotency_key();
        let shape = self.request_shape(&message, &idempotency_key);
        let body_text = shape.body.to_string();
        let attempts = self.retry_delays_ms.len() + 1;
        let mut failure = "Resend email request failed".to_string();
        for attempt in 0..attempts {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(EmailError::TimedOut);
            }
            let mut retryable = true;
            let mut retry_after: Option<Duration> = None;
            let outcome: Result<(), EmailError> = async {
                let send_result = self
                    .client
                    .request(
                        reqwest::Method::from_bytes(shape.method.as_bytes())
                            .map_err(|_| EmailError::Transport(failure.clone()))?,
                        &shape.url,
                    )
                    .timeout(remaining)
                    .header("authorization", format!("Bearer {}", self.config.api_key))
                    .header("content-type", "application/json")
                    .header("idempotency-key", &idempotency_key)
                    .body(body_text.clone())
                    .send()
                    .await;
                let response = match send_result {
                    Ok(response) => response,
                    Err(_) => {
                        return Err(EmailError::Transport(failure.clone()));
                    }
                };
                let status = response.status().as_u16();
                if response.status().is_success() {
                    // Retryable stays true for an invalid success body.
                    let bytes = Self::read_bounded(
                        response,
                        RESEND_MAX_RESPONSE_BYTES,
                        deadline.saturating_duration_since(Instant::now()),
                    )
                    .await?;
                    let parsed: Option<serde_json::Value> = serde_json::from_slice(&bytes).ok();
                    let valid_id = parsed.as_ref().is_some_and(|value| {
                        value
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|id| !id.is_empty())
                    });
                    if valid_id {
                        return Ok(());
                    }
                    failure = "Resend returned an invalid email response".to_string();
                    return Err(EmailError::Transport(failure.clone()));
                }
                retryable = status == 429 || status >= 500;
                retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_retry_after);
                let bytes = Self::read_bounded(
                    response,
                    RESEND_MAX_RESPONSE_BYTES,
                    deadline.saturating_duration_since(Instant::now()),
                )
                .await
                .unwrap_or_default();
                let parsed: serde_json::Value =
                    serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
                let detail = resend_error_detail(status, &parsed);
                failure = format!(
                    "Resend email request failed (HTTP {status}{})",
                    detail.detail
                );
                if detail.recipient_rejected {
                    return Err(EmailError::RecipientRejected(failure.clone()));
                }
                Err(EmailError::Transport(failure.clone()))
            }
            .await;
            match outcome {
                Ok(()) => return Ok(()),
                Err(error) => {
                    if matches!(
                        error,
                        EmailError::RecipientRejected(_) | EmailError::TimedOut
                    ) {
                        return Err(error);
                    }
                    if Instant::now() >= deadline {
                        return Err(EmailError::TimedOut);
                    }
                    if !retryable || attempt + 1 >= attempts {
                        return Err(error);
                    }
                }
            }
            let delay = retry_after.unwrap_or_else(|| {
                Duration::from_millis(self.retry_delays_ms.get(attempt).copied().unwrap_or(0))
            });
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(EmailError::TimedOut);
            }
            tokio::time::sleep(delay.min(remaining)).await;
        }
        Err(EmailError::Transport(failure))
    }
}

impl EmailProvider for ResendEmailProvider {
    fn describe(&self) -> EmailProviderDescriptor {
        email_descriptor("resend")
    }

    fn send<'a>(&'a self, message: TransactionalEmail) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            if !self.accepting.load(Ordering::SeqCst) {
                return Err(EmailError::ShuttingDown(
                    "Email provider is shutting down".to_string(),
                ));
            }
            self.in_flight.fetch_add(1, Ordering::SeqCst);
            let result = self.deliver(message).await;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            result
        })
    }

    fn drain<'a>(&'a self) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            self.accepting.store(false, Ordering::SeqCst);
            while self.in_flight.load(Ordering::SeqCst) > 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// SMTP settings (providers/email/smtp/smtp-email.ts `secureSmtpUrl`)
// ---------------------------------------------------------------------------

/// Nodemailer waits up to 2 minutes to connect and 10 minutes on an idle
/// socket, and sign-up awaits the verification email; `SMTP_URL` query
/// parameters win over these defaults.
pub const SMTP_CONNECTION_TIMEOUT_MS: u64 = 10_000;
pub const SMTP_GREETING_TIMEOUT_MS: u64 = 10_000;
pub const SMTP_SOCKET_TIMEOUT_MS: u64 = 30_000;
const SMTP_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];
const SMTP_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const SMTP_QUIT_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtpEmailConfig {
    pub url: String,
    pub from: String,
    pub reply_to: Option<String>,
}

/// Parsed, secured SMTP settings: the URL handed to the transport plus
/// the pieces a live transport needs (host, credentials, timeouts).
#[derive(Clone, PartialEq, Eq)]
pub struct SmtpSettings {
    /// Secured URL (STARTTLS required for `smtp:`, timeouts injected).
    pub url: String,
    pub protocol: String,
    pub host: String,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub require_tls: bool,
    pub connection_timeout_ms: u64,
    pub greeting_timeout_ms: u64,
    pub socket_timeout_ms: u64,
}

impl fmt::Debug for SmtpSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL embeds any password userinfo; never print it verbatim.
        let shown_url = if self.password.is_some() {
            "<smtp-url with credentials redacted>".to_string()
        } else {
            self.url.clone()
        };
        f.debug_struct("SmtpSettings")
            .field("url", &shown_url)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("require_tls", &self.require_tls)
            .field("connection_timeout_ms", &self.connection_timeout_ms)
            .field("greeting_timeout_ms", &self.greeting_timeout_ms)
            .field("socket_timeout_ms", &self.socket_timeout_ms)
            .finish()
    }
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn set_query_param(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    pairs.retain(|(existing, _)| existing != key);
    pairs.push((key.to_string(), value.to_string()));
}

fn ensure_query_param(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    if !pairs.iter().any(|(existing, _)| existing == key) {
        pairs.push((key.to_string(), value.to_string()));
    }
}

fn query_param<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(existing, _)| existing == key)
        .map(|(_, value)| value.as_str())
}

fn timeout_param(pairs: &[(String, String)], key: &str, default: u64) -> u64 {
    query_param(pairs, key)
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(default)
}

/// Parse and secure SMTP settings, mirroring `secureSmtpUrl` and the
/// constructor guards in smtp-email.ts, in the same order: TLS-downgrade
/// rejection, protocol check, then the `EMAIL_FROM` requirement.
pub fn parse_smtp_settings(config: &SmtpEmailConfig) -> Result<SmtpSettings, EmailError> {
    let mut parsed = reqwest::Url::parse(&config.url)
        .map_err(|_| EmailError::Config("SMTP_URL must use smtp:// or smtps://".to_string()))?;
    let protocol = format!("{}:", parsed.scheme());
    let lowered: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| (key.to_lowercase(), value.to_lowercase()))
        .collect();
    let lowered_get = |key: &str| {
        lowered
            .iter()
            .find(|(existing, _)| existing == key)
            .map(|(_, value)| value.as_str())
    };
    if lowered_get("ignoretls") == Some("true")
        || lowered_get("requiretls") == Some("false")
        || lowered_get("tls.rejectunauthorized") == Some("false")
        || (protocol == "smtps:" && lowered_get("secure") == Some("false"))
    {
        return Err(EmailError::Config(
            "SMTP_URL cannot disable TLS or certificate verification".to_string(),
        ));
    }
    if protocol != "smtp:" && protocol != "smtps:" {
        return Err(EmailError::Config(
            "SMTP_URL must use smtp:// or smtps://".to_string(),
        ));
    }
    if config.from.trim().is_empty() {
        return Err(EmailError::Config(
            "EMAIL_FROM is required when SMTP_URL is configured".to_string(),
        ));
    }
    let mut pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    if protocol == "smtp:" {
        set_query_param(&mut pairs, "requireTLS", "true");
    }
    ensure_query_param(
        &mut pairs,
        "connectionTimeout",
        &SMTP_CONNECTION_TIMEOUT_MS.to_string(),
    );
    ensure_query_param(
        &mut pairs,
        "greetingTimeout",
        &SMTP_GREETING_TIMEOUT_MS.to_string(),
    );
    ensure_query_param(
        &mut pairs,
        "socketTimeout",
        &SMTP_SOCKET_TIMEOUT_MS.to_string(),
    );
    parsed
        .query_pairs_mut()
        .clear()
        .extend_pairs(pairs.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let require_tls = protocol == "smtps:"
        || query_param(&pairs, "requireTLS")
            .is_some_and(|value| value.eq_ignore_ascii_case("true"));
    Ok(SmtpSettings {
        url: parsed.to_string(),
        protocol,
        host: parsed.host_str().unwrap_or_default().to_string(),
        port: parsed.port(),
        username: if parsed.username().is_empty() {
            None
        } else {
            Some(percent_decode(parsed.username()))
        },
        password: parsed.password().map(percent_decode),
        require_tls,
        connection_timeout_ms: timeout_param(
            &pairs,
            "connectionTimeout",
            SMTP_CONNECTION_TIMEOUT_MS,
        ),
        greeting_timeout_ms: timeout_param(&pairs, "greetingTimeout", SMTP_GREETING_TIMEOUT_MS),
        socket_timeout_ms: timeout_param(&pairs, "socketTimeout", SMTP_SOCKET_TIMEOUT_MS),
    })
}

/// Live SMTP delivery with per-attempt connections and bounded shutdown.
pub struct SmtpEmailProvider {
    config: SmtpEmailConfig,
    settings: SmtpSettings,
    tls: Tls,
    in_flight: RwLock<()>,
    drain_deadline: OnceLock<tokio::time::Instant>,
    shutdown: watch::Sender<bool>,
}

impl SmtpEmailProvider {
    pub fn new(config: SmtpEmailConfig) -> Result<Self, EmailError> {
        let settings = parse_smtp_settings(&config)?;
        if settings.host.is_empty() {
            return Err(EmailError::Config("SMTP_URL must name an SMTP host".into()));
        }
        let params = TlsParameters::new(smtp_hostname(&settings.host).to_owned())
            .map_err(|_| EmailError::Config("SMTP TLS configuration failed".into()))?;
        let tls = if settings.protocol == "smtps:" {
            Tls::Wrapper(params)
        } else {
            Tls::Required(params)
        };
        Ok(Self {
            config,
            settings,
            tls,
            in_flight: RwLock::new(()),
            drain_deadline: OnceLock::new(),
            shutdown: watch::channel(false).0,
        })
    }

    pub fn config(&self) -> &SmtpEmailConfig {
        &self.config
    }

    pub fn settings(&self) -> &SmtpSettings {
        &self.settings
    }

    fn build_message(&self, message: TransactionalEmail) -> Result<Message, EmailError> {
        let from = smtp_mailbox(message.from.as_deref().unwrap_or(&self.config.from))?;
        let mut builder = Message::builder().from(from).subject(message.subject);
        for recipient in &message.to {
            builder = builder.to(smtp_mailbox(recipient)?);
        }
        for recipient in &message.cc {
            builder = builder.cc(smtp_mailbox(recipient)?);
        }
        if let Some(reply_to) = message.reply_to.as_ref().or(self.config.reply_to.as_ref()) {
            builder = builder.reply_to(smtp_mailbox(reply_to)?);
        }
        for (name, value) in message.headers {
            let name = HeaderName::new_from_ascii(name)
                .map_err(|_| EmailError::Config("Invalid SMTP message header name".into()))?;
            builder = builder.raw_header(HeaderValue::new(name, value));
        }
        let built = match message.html {
            Some(html) => builder.multipart(MultiPart::alternative_plain_html(message.text, html)),
            None => builder.singlepart(SinglePart::plain(message.text)),
        };
        built.map_err(|_| EmailError::Config("Invalid SMTP message envelope".into()))
    }

    async fn connect(&self) -> Result<AsyncSmtpConnection, SmtpFailure> {
        let host = smtp_hostname(&self.settings.host);
        let implied_port = if self.settings.protocol == "smtps:" {
            465
        } else {
            587
        };
        let server = (host, self.settings.port.unwrap_or(implied_port));
        let connection_timeout = Duration::from_millis(self.settings.connection_timeout_ms);
        let greeting_timeout = Duration::from_millis(self.settings.greeting_timeout_ms);
        let socket_timeout = Duration::from_millis(self.settings.socket_timeout_ms);
        let hello = ClientId::default();
        let mut connection = if let Tls::Wrapper(params) = &self.tls {
            // Lettre's implicit TLS connector owns the TCP and TLS handshake.
            smtp_step(
                connection_timeout + greeting_timeout,
                "connection/greeting",
                true,
                AsyncSmtpConnection::connect_tokio1(
                    server,
                    Some(connection_timeout),
                    &hello,
                    Some(params.clone()),
                    None,
                ),
            )
            .await?
        } else {
            let stream = timeout(connection_timeout, TcpStream::connect(server))
                .await
                .map_err(|_| SmtpFailure::timeout("connection", true))?
                .map_err(|_| SmtpFailure::transport("SMTP connection failed", true))?;
            smtp_step(
                greeting_timeout,
                "greeting",
                true,
                AsyncSmtpConnection::connect_with_transport(Box::new(stream), &hello),
            )
            .await?
        };
        if let Tls::Required(params) = &self.tls {
            smtp_step(
                socket_timeout,
                "STARTTLS",
                false,
                connection.starttls(params.clone(), &hello),
            )
            .await?;
        }
        if let Some(user) = &self.settings.username {
            let credentials = Credentials::new(
                user.clone(),
                self.settings.password.clone().unwrap_or_default(),
            );
            smtp_step(
                socket_timeout,
                "authentication",
                false,
                connection.auth(DEFAULT_MECHANISMS, &credentials),
            )
            .await?;
        }
        Ok(connection)
    }

    async fn send_once(&self, message: &Message, body: &[u8]) -> Result<(), SmtpFailure> {
        let mut connection = self.connect().await?;
        let deadline = Duration::from_millis(self.settings.socket_timeout_ms);
        let envelope = message.envelope();
        let international = envelope
            .from()
            .into_iter()
            .chain(envelope.to())
            .any(|address| !address.user().is_ascii() || !address.domain().is_ascii());
        let mut options = Vec::new();
        if international {
            if !connection
                .server_info()
                .supports_feature(Extension::SmtpUtfEight)
            {
                return Err(SmtpFailure::transport(
                    "SMTP server does not support SMTPUTF8",
                    false,
                ));
            }
            options.push(MailParameter::SmtpUtfEight);
        }
        if !body.is_ascii() {
            if !connection
                .server_info()
                .supports_feature(Extension::EightBitMime)
            {
                return Err(SmtpFailure::transport(
                    "SMTP server does not support 8BITMIME",
                    false,
                ));
            }
            options.push(MailParameter::Body(MailBodyParameter::EightBitMime));
        }
        let mail = smtp_step(
            deadline,
            "MAIL FROM",
            false,
            connection.command(Mail::new(envelope.from().cloned(), options)),
        )
        .await?;
        if mail.code().severity != Severity::PositiveCompletion {
            return Err(SmtpFailure::transport(
                "Unexpected SMTP MAIL FROM reply",
                false,
            ));
        }

        let mut accepted = false;
        let mut rejected = None;
        for recipient in envelope.to() {
            let response = timeout(
                deadline,
                connection.command(Rcpt::new(recipient.clone(), vec![])),
            )
            .await
            .map_err(|_| SmtpFailure::timeout("RCPT TO", false))?;
            match response {
                Ok(reply) if reply.code().severity == Severity::PositiveCompletion => {
                    accepted = true
                }
                Ok(_) => {
                    return Err(SmtpFailure::transport(
                        "Unexpected SMTP RCPT TO reply",
                        false,
                    ));
                }
                Err(err) if err.status().is_some() => rejected = Some(err),
                Err(err) => return Err(SmtpFailure::reply("RCPT TO", false, &err)),
            }
        }
        if !accepted {
            let err = rejected.expect("Lettre requires a nonempty recipient envelope");
            if let Some(code) = err.status().filter(|_| err.is_permanent()) {
                return Err(SmtpFailure {
                    error: EmailError::RecipientRejected(format!(
                        "SMTP server rejected the recipient ({code})"
                    )),
                    retryable: false,
                });
            }
            return Err(SmtpFailure::reply("RCPT TO", false, &err));
        }

        let data = smtp_step(deadline, "DATA", false, connection.command(Data)).await?;
        if data.code().severity != Severity::PositiveIntermediate {
            return Err(SmtpFailure::transport(
                "SMTP server did not accept DATA",
                false,
            ));
        }
        let reply = smtp_step(deadline, "delivery", false, connection.message(body)).await?;
        if reply.code().severity != Severity::PositiveCompletion {
            return Err(SmtpFailure::transport(
                "SMTP server did not acknowledge delivery",
                false,
            ));
        }
        // The server has accepted the message. A failed QUIT must not cause a retry.
        let _ = timeout(deadline.min(SMTP_QUIT_TIMEOUT), connection.quit()).await;
        Ok(())
    }

    async fn deliver(&self, message: TransactionalEmail) -> Result<(), EmailError> {
        let message = self.build_message(message)?;
        let body = message.formatted();
        let mut delays = SMTP_RETRY_DELAYS.into_iter();
        loop {
            match self.send_once(&message, &body).await {
                Ok(()) => return Ok(()),
                Err(failure) => match delays.next().filter(|_| failure.retryable) {
                    Some(delay) => tokio::time::sleep(delay).await,
                    None => return Err(failure.error),
                },
            }
        }
    }
}

fn smtp_hostname(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
}

fn smtp_mailbox(address: &str) -> Result<Mailbox, EmailError> {
    address
        .parse()
        .map_err(|_| EmailError::Config("Invalid SMTP message address".into()))
}

struct SmtpFailure {
    error: EmailError,
    retryable: bool,
}

impl SmtpFailure {
    fn transport(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            error: EmailError::Transport(message.into()),
            retryable,
        }
    }

    fn timeout(stage: &str, setup: bool) -> Self {
        Self::transport(format!("SMTP {stage} timed out"), setup)
    }

    fn reply(stage: &str, setup: bool, err: &SmtpError) -> Self {
        if let Some(code) = err.status() {
            return Self::transport(format!("SMTP {stage} failed ({code})"), err.is_transient());
        }
        // A network failure after DATA can mean the server got the message.
        // Never retry an ambiguous delivery or a permanent TLS/protocol failure.
        let retryable = setup && !err.is_client() && !err.is_tls() && !err.is_response();
        Self::transport(format!("SMTP {stage} failed"), retryable)
    }
}

async fn smtp_step<T>(
    deadline: Duration,
    stage: &str,
    setup: bool,
    operation: impl Future<Output = Result<T, SmtpError>>,
) -> Result<T, SmtpFailure> {
    timeout(deadline, operation)
        .await
        .map_err(|_| SmtpFailure::timeout(stage, setup))?
        .map_err(|err| SmtpFailure::reply(stage, setup, &err))
}

impl EmailProvider for SmtpEmailProvider {
    fn describe(&self) -> EmailProviderDescriptor {
        email_descriptor("smtp")
    }

    fn send<'a>(&'a self, message: TransactionalEmail) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            let accepted = self.in_flight.try_read();
            if self.drain_deadline.get().is_some() || accepted.is_err() {
                return Err(EmailError::ShuttingDown(
                    "SMTP provider is shutting down".to_string(),
                ));
            }
            let mut shutdown = self.shutdown.subscribe();
            tokio::select! {
                result = self.deliver(message) => result,
                _ = shutdown.wait_for(|stopped| *stopped) => Err(EmailError::ShuttingDown(
                    "SMTP delivery stopped during shutdown".into(),
                )),
            }
        })
    }

    fn drain<'a>(&'a self) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            let deadline = *self
                .drain_deadline
                .get_or_init(|| tokio::time::Instant::now() + SMTP_DRAIN_TIMEOUT);
            if timeout_at(deadline, self.in_flight.write()).await.is_err() {
                self.shutdown.send_replace(true);
            }
            Ok(())
        })
    }
}

// ---------------------------------------------------------------------------
// Loopback guard (contracts network-host.ts `isLocalhostOrLoopbackIp`)
// ---------------------------------------------------------------------------

/// `localhost`, 127.0.0.0/8, or `::1`: the hosts that reach this machine
/// without asking DNS (TS `isLocalhostOrLoopbackIp`).
pub fn is_localhost_or_loopback_ip(hostname: &str) -> bool {
    let host = hostname.trim().to_lowercase();
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&host);
    if host == "localhost" {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv4Addr>() {
        return ip.octets()[0] == 127;
    }
    if let Ok(ip) = host.parse::<std::net::Ipv6Addr>() {
        return ip.is_loopback();
    }
    false
}

// ---------------------------------------------------------------------------
// Emulator twin (email/email-emulator.ts + apps/api email.ts guards)
// ---------------------------------------------------------------------------

/// Deterministic, offline transactional-email emulator for tests and
/// local development. Clones share one recording, like TS references.
/// Production is banned two ways, mirroring the TS guards: the env
/// factory refuses `EMAIL_EMULATOR=true` when `NODE_ENV=production`
/// (env.ts forces the flag off there), and a production-marked emulator
/// refuses every send.
type OnSendHook = dyn Fn(&TransactionalEmail) + Send + Sync;

#[derive(Clone)]
pub struct EmulatorEmail {
    sent: Arc<Mutex<Vec<TransactionalEmail>>>,
    failures_remaining: Arc<Mutex<usize>>,
    on_send: Option<Arc<OnSendHook>>,
    production: bool,
}

impl EmulatorEmail {
    pub fn new() -> Self {
        Self {
            sent: Arc::new(Mutex::new(Vec::new())),
            failures_remaining: Arc::new(Mutex::new(0)),
            on_send: None,
            production: false,
        }
    }

    pub fn with_on_send<F>(on_send: F) -> Self
    where
        F: Fn(&TransactionalEmail) + Send + Sync + 'static,
    {
        Self {
            on_send: Some(Arc::new(on_send)),
            ..Self::new()
        }
    }

    /// Mark this emulator as running in production; every send is then
    /// banned (the production-ban guard).
    pub fn with_production(mut self, production: bool) -> Self {
        self.production = production;
        self
    }

    pub fn is_production(&self) -> bool {
        self.production
    }

    /// Snapshot of captured messages (TS `emulator.sent`).
    pub fn sent(&self) -> Vec<TransactionalEmail> {
        self.sent.lock().expect("emulator poisoned").clone()
    }

    pub fn sent_count(&self) -> usize {
        self.sent.lock().expect("emulator poisoned").len()
    }

    /// TS `failNextSends(count = 1)`.
    pub fn fail_next_sends(&self, count: usize) {
        *self.failures_remaining.lock().expect("emulator poisoned") = count;
    }
}

impl fmt::Debug for EmulatorEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmulatorEmail")
            .field("sent_count", &self.sent_count())
            .field("production", &self.production)
            .finish_non_exhaustive()
    }
}

impl Default for EmulatorEmail {
    fn default() -> Self {
        Self::new()
    }
}

impl EmailProvider for EmulatorEmail {
    fn describe(&self) -> EmailProviderDescriptor {
        email_descriptor("email-emulator")
    }

    fn send<'a>(&'a self, message: TransactionalEmail) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            if self.production {
                return Err(EmailError::BlockedInProduction(
                    "EMAIL_EMULATOR is blocked in production".to_string(),
                ));
            }
            {
                let mut failures = self.failures_remaining.lock().expect("emulator poisoned");
                if *failures > 0 {
                    *failures -= 1;
                    return Err(EmailError::EmulatedFailure);
                }
            }
            let captured = message;
            self.sent
                .lock()
                .expect("emulator poisoned")
                .push(captured.clone());
            if let Some(on_send) = &self.on_send {
                on_send(&captured);
            }
            Ok(())
        })
    }
}

/// Build the local emulator from the environment, mirroring env.ts
/// (`EMAIL_EMULATOR=true` only outside production) and email.ts
/// (`EMAIL_EMULATOR requires API_HOST to be a loopback host`). A
/// production request is banned loudly instead of silently disabled.
pub fn email_emulator_from_env<F: Fn(&str) -> Option<String>>(
    get: F,
) -> Result<Option<EmulatorEmail>, EmailError> {
    let enabled = get("EMAIL_EMULATOR").is_some_and(|value| value.trim() == "true");
    if !enabled {
        return Ok(None);
    }
    let production = get("NODE_ENV").is_some_and(|value| value.trim() == "production");
    if production {
        return Err(EmailError::BlockedInProduction(
            "EMAIL_EMULATOR is blocked in production".to_string(),
        ));
    }
    let api_host = get("API_HOST")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    if !is_localhost_or_loopback_ip(&api_host) {
        return Err(EmailError::Config(
            "EMAIL_EMULATOR requires API_HOST to be a loopback host".to_string(),
        ));
    }
    Ok(Some(EmulatorEmail::with_on_send(|message| {
        tracing::info!(subject = %message.subject, "email emulator captured message");
    })))
}

// ---------------------------------------------------------------------------
// Dev console sink (auth-routes default when no provider is configured)
// ---------------------------------------------------------------------------

/// Dev default sink: accepts mail and logs subject plus recipients only.
/// Body content (OTP codes, reset tokens) never reaches the log.
pub struct ConsoleEmailProvider {
    accepted: AtomicUsize,
}

impl ConsoleEmailProvider {
    pub fn new() -> Self {
        Self {
            accepted: AtomicUsize::new(0),
        }
    }

    pub fn accepted_count(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }
}

impl Default for ConsoleEmailProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl EmailProvider for ConsoleEmailProvider {
    fn describe(&self) -> EmailProviderDescriptor {
        email_descriptor("console")
    }

    fn send<'a>(&'a self, message: TransactionalEmail) -> BoxFuture<'a, Result<(), EmailError>> {
        Box::pin(async move {
            self.accepted.fetch_add(1, Ordering::SeqCst);
            tracing::info!(
                subject = %message.subject,
                to = ?message.to,
                "dev console email sink captured message"
            );
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpSocket},
    };

    fn resend_config() -> ResendEmailConfig {
        ResendEmailConfig {
            api_key: "fake-api-key".to_string(),
            from: "Rakazo <hello@example.test>".to_string(),
            reply_to: None,
        }
    }

    fn message() -> TransactionalEmail {
        TransactionalEmail::new("user@example.test", "Reset password", "Reset link")
    }

    #[test]
    fn resend_builder_shape_matches_ts() {
        let mut config = resend_config();
        config.reply_to = Some("founder@example.test".to_string());
        let shape = resend_http_request(&config, &message(), "key-1");
        assert_eq!(shape.url, "https://api.resend.com/emails");
        assert_eq!(shape.method, "POST");
        assert_eq!(
            shape.headers,
            vec![
                (
                    "authorization".to_string(),
                    "Bearer fake-api-key".to_string()
                ),
                ("content-type".to_string(), "application/json".to_string()),
                ("idempotency-key".to_string(), "key-1".to_string()),
            ]
        );
        assert_eq!(
            shape.body,
            json!({
                "from": "Rakazo <hello@example.test>",
                "reply_to": "founder@example.test",
                "to": "user@example.test",
                "subject": "Reset password",
                "text": "Reset link",
            })
        );
        assert!(shape.body.get("replyTo").is_none(), "camelCase never leaks");
    }

    #[test]
    fn resend_builder_message_overrides_and_copies() {
        let mut config = resend_config();
        config.reply_to = Some("founder@example.test".to_string());
        let mut msg = TransactionalEmail::new("ada@example.test", "Re: Order", "Hi");
        msg.to.push("grace@example.test".to_string());
        msg.from = Some("Scout <scout@bots.test>".to_string());
        msg.cc = vec!["team@example.test".to_string()];
        msg.reply_to = Some("scout@bots.test".to_string());
        msg.html = Some("<p>Hi</p>".to_string());
        msg.headers.insert("X-List".to_string(), "bots".to_string());
        let shape = resend_http_request(&config, &msg, "key-2");
        assert_eq!(
            shape.body,
            json!({
                "from": "Scout <scout@bots.test>",
                "reply_to": "scout@bots.test",
                "cc": ["team@example.test"],
                "to": ["ada@example.test", "grace@example.test"],
                "subject": "Re: Order",
                "text": "Hi",
                "html": "<p>Hi</p>",
                "headers": {"X-List": "bots"},
            })
        );
    }

    #[test]
    fn resend_config_validation_and_key_uniqueness() {
        let blank_key = ResendEmailConfig {
            api_key: " ".to_string(),
            ..resend_config()
        };
        assert_eq!(
            ResendEmailProvider::new(blank_key).err(),
            Some(EmailError::Config(
                "EMAIL_API_KEY is required for Resend".to_string()
            ))
        );
        let blank_from = ResendEmailConfig {
            from: " ".to_string(),
            ..resend_config()
        };
        assert_eq!(
            ResendEmailProvider::new(blank_from).err(),
            Some(EmailError::Config(
                "EMAIL_FROM is required for Resend".to_string()
            ))
        );
        let first = generate_idempotency_key();
        let second = generate_idempotency_key();
        assert_ne!(first, second);
        assert_eq!(first.len(), 36);
        assert_eq!(first.matches('-').count(), 4);
    }

    #[tokio::test]
    async fn resend_send_after_drain_is_refused_without_network() {
        let provider = ResendEmailProvider::new(resend_config()).unwrap();
        provider.drain().await.unwrap();
        let err = provider.send(message()).await.unwrap_err();
        assert_eq!(
            err,
            EmailError::ShuttingDown("Email provider is shutting down".to_string())
        );
    }

    #[test]
    fn resend_error_detail_sanitizes_recipient() {
        let body = json!({
            "statusCode": 422,
            "name": "validation_error",
            "message": "Invalid `to` field: user@example.test",
        });
        let detail = resend_error_detail(422, &body);
        assert_eq!(
            detail.detail,
            ": validation_error: Invalid `to` field: <address>"
        );
        assert!(detail.recipient_rejected);

        let from_body = json!({
            "name": "validation_error",
            "message": "Invalid `from` field.",
        });
        let detail = resend_error_detail(422, &from_body);
        assert!(!detail.recipient_rejected);
        assert_eq!(detail.detail, ": validation_error: Invalid `from` field.");

        let noisy = json!({"name": "Not-Valid!", "message": "boom ada@example.test"});
        let detail = resend_error_detail(500, &noisy);
        assert_eq!(detail.detail, ": boom <address>");
        assert!(!detail.recipient_rejected, "5xx is never a refusal");
    }

    #[test]
    fn retry_after_parses_seconds_dates_and_garbage() {
        assert_eq!(parse_retry_after_at("2", 0), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after_at("0", 0), Some(Duration::ZERO));
        assert_eq!(parse_retry_after_at("invalid", 0), None);
        let now = DateTime::parse_from_rfc2822("Thu, 22 Oct 2026 10:00:00 GMT")
            .unwrap()
            .timestamp();
        assert_eq!(
            parse_retry_after_at("Thu, 22 Oct 2026 10:00:02 GMT", now),
            Some(Duration::from_secs(2))
        );
    }

    #[test]
    fn smtp_settings_inject_tls_and_timeouts() {
        let settings = parse_smtp_settings(&SmtpEmailConfig {
            url: "smtp://user:secret@smtp.example.test:587".to_string(),
            from: "Rakazo <no-reply@example.test>".to_string(),
            reply_to: None,
        })
        .unwrap();
        assert_eq!(settings.protocol, "smtp:");
        assert_eq!(settings.host, "smtp.example.test");
        assert_eq!(settings.port, Some(587));
        assert_eq!(settings.username.as_deref(), Some("user"));
        assert_eq!(settings.password.as_deref(), Some("secret"));
        assert!(settings.require_tls);
        assert_eq!(settings.connection_timeout_ms, 10_000);
        assert_eq!(settings.greeting_timeout_ms, 10_000);
        assert_eq!(settings.socket_timeout_ms, 30_000);
        let url = reqwest::Url::parse(&settings.url).unwrap();
        let params: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert!(params.contains(&("requireTLS".to_string(), "true".to_string())));
        assert!(params.contains(&("connectionTimeout".to_string(), "10000".to_string())));
        assert!(params.contains(&("greetingTimeout".to_string(), "10000".to_string())));
        assert!(params.contains(&("socketTimeout".to_string(), "30000".to_string())));
    }

    #[test]
    fn smtp_settings_keep_configured_timeouts_and_smtps_shape() {
        let settings = parse_smtp_settings(&SmtpEmailConfig {
            url: "smtps://smtp.example.test?connectionTimeout=2000".to_string(),
            from: "a@example.test".to_string(),
            reply_to: None,
        })
        .unwrap();
        assert_eq!(settings.connection_timeout_ms, 2_000);
        assert!(settings.require_tls, "smtps is TLS by protocol");
        assert!(
            !settings.url.contains("requireTLS"),
            "no STARTTLS injection for smtps: {}",
            settings.url
        );
        assert_eq!(
            settings.url.matches("connectionTimeout").count(),
            1,
            "configured timeout is not duplicated"
        );
    }

    #[test]
    fn smtp_settings_reject_unsafe_and_incomplete_configs() {
        let cases: Vec<(&str, &str, &str)> = vec![
            (
                "https://smtp.example.test",
                "a@example.test",
                "SMTP_URL must use smtp:// or smtps://",
            ),
            (
                "smtp://smtp.example.test?ignoreTLS=true",
                "a@example.test",
                "SMTP_URL cannot disable TLS or certificate verification",
            ),
            (
                "smtps://smtp.example.test?tls.rejectUnauthorized=false",
                "a@example.test",
                "SMTP_URL cannot disable TLS or certificate verification",
            ),
            (
                "smtp://smtp.example.test",
                "",
                "EMAIL_FROM is required when SMTP_URL is configured",
            ),
            (
                "",
                "a@example.test",
                "SMTP_URL must use smtp:// or smtps://",
            ),
        ];
        for (url, from, expected) in cases {
            let err = parse_smtp_settings(&SmtpEmailConfig {
                url: url.to_string(),
                from: from.to_string(),
                reply_to: None,
            })
            .unwrap_err();
            assert_eq!(err, EmailError::Config(expected.to_string()), "url={url}");
        }
    }

    fn smtp_at(addr: std::net::SocketAddr) -> SmtpEmailProvider {
        SmtpEmailProvider::new(SmtpEmailConfig {
            url: format!("smtp://{addr}"),
            from: "Rakazo <no-reply@example.test>".into(),
            reply_to: Some("reply@example.test".into()),
        })
        .unwrap()
    }

    async fn smtp_test_sink() -> (TcpListener, SmtpEmailProvider) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut provider = smtp_at(listener.local_addr().unwrap());
        // The local protocol fixture speaks plaintext. The provider cannot
        // select this mode through SMTP_URL.
        provider.tls = Tls::None;
        (listener, provider)
    }

    async fn smtp_read(stream: &mut BufReader<TcpStream>) -> String {
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        line
    }

    async fn smtp_reply(stream: &mut BufReader<TcpStream>, line: &str) {
        stream.get_mut().write_all(line.as_bytes()).await.unwrap();
    }

    async fn smtp_greet(listener: &TcpListener) -> BufReader<TcpStream> {
        let (socket, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(socket);
        smtp_reply(&mut stream, "220 localhost test sink\r\n").await;
        assert!(smtp_read(&mut stream).await.starts_with("EHLO "));
        smtp_reply(&mut stream, "250 localhost\r\n").await;
        stream
    }

    async fn smtp_receive_to_data(stream: &mut BufReader<TcpStream>) -> String {
        assert_eq!(
            smtp_read(stream).await,
            "MAIL FROM:<no-reply@example.test>\r\n"
        );
        smtp_reply(stream, "250 sender accepted\r\n").await;
        assert_eq!(smtp_read(stream).await, "RCPT TO:<user@example.test>\r\n");
        smtp_reply(stream, "250 recipient accepted\r\n").await;
        assert_eq!(smtp_read(stream).await, "DATA\r\n");
        smtp_reply(stream, "354 end with dot\r\n").await;
        let mut body = String::new();
        loop {
            let line = smtp_read(stream).await;
            assert!(!line.is_empty(), "client closed before completing DATA");
            if line == ".\r\n" {
                return body;
            }
            body.push_str(&line);
        }
    }

    async fn smtp_accept(stream: &mut BufReader<TcpStream>) {
        smtp_reply(stream, "250 queued\r\n").await;
        assert_eq!(smtp_read(stream).await, "QUIT\r\n");
        smtp_reply(stream, "221 closing\r\n").await;
    }

    #[tokio::test]
    async fn smtp_delivers_multipart_mail_and_closes_the_connection() {
        let (listener, provider) = smtp_test_sink().await;
        let mut email = message();
        email.html = Some("<p>Reset link</p>".into());
        email
            .headers
            .insert("X-Trace-Test".into(), "example".into());
        timeout(Duration::from_secs(5), async {
            let sink = async {
                let mut stream = smtp_greet(&listener).await;
                let body = smtp_receive_to_data(&mut stream).await;
                assert!(body.contains("Subject: Reset password\r\n"), "{body:?}");
                assert!(
                    body.contains("Reply-To: reply@example.test\r\n"),
                    "{body:?}"
                );
                assert!(body.contains("X-Trace-Test: example\r\n"), "{body:?}");
                assert!(body.contains("multipart/alternative"), "{body:?}");
                assert!(body.contains("<p>Reset link</p>"), "{body:?}");
                smtp_accept(&mut stream).await;
            };
            let (sent, ()) = tokio::join!(provider.send(email), sink);
            sent.unwrap();
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn smtp_reports_permanent_recipient_refusal_without_retry() {
        let (listener, provider) = smtp_test_sink().await;
        let sink = async {
            let mut stream = smtp_greet(&listener).await;
            assert!(smtp_read(&mut stream).await.starts_with("MAIL FROM:"));
            smtp_reply(&mut stream, "250 sender accepted\r\n").await;
            assert!(smtp_read(&mut stream).await.starts_with("RCPT TO:"));
            smtp_reply(&mut stream, "550 user@example.test unavailable\r\n").await;
            assert_eq!(smtp_read(&mut stream).await, "");
        };
        let (sent, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(provider.send(message()), sink)
        })
        .await
        .unwrap();
        assert_eq!(
            sent,
            Err(EmailError::RecipientRejected(
                "SMTP server rejected the recipient (550)".into()
            ))
        );
    }

    #[tokio::test]
    async fn smtp_retries_temporary_setup_refusal() {
        let (listener, provider) = smtp_test_sink().await;
        let sink = async {
            let (mut first, _) = listener.accept().await.unwrap();
            first.write_all(b"421 try again later\r\n").await.unwrap();
            drop(first);
            let mut stream = smtp_greet(&listener).await;
            smtp_receive_to_data(&mut stream).await;
            smtp_accept(&mut stream).await;
        };
        let (sent, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(provider.send(message()), sink)
        })
        .await
        .unwrap();
        sent.unwrap();
    }

    #[tokio::test]
    async fn smtp_reports_connection_failure_as_transport_error() {
        // Reserve the port without listening so connecting always fails.
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let provider = smtp_at(socket.local_addr().unwrap());
        let result = timeout(Duration::from_secs(5), provider.send(message()))
            .await
            .unwrap();
        assert_eq!(
            result,
            Err(EmailError::Transport("SMTP connection failed".into()))
        );
    }

    #[tokio::test]
    async fn smtp_requires_starttls_before_sending_the_envelope() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let provider = smtp_at(listener.local_addr().unwrap());
        let sink = async {
            assert_eq!(smtp_read(&mut smtp_greet(&listener).await).await, "");
        };
        let (sent, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(provider.send(message()), sink)
        })
        .await
        .unwrap();
        assert_eq!(
            sent,
            Err(EmailError::Transport("SMTP STARTTLS failed".into()))
        );
    }

    #[tokio::test]
    async fn smtp_does_not_retry_after_losing_the_delivery_reply() {
        let (listener, provider) = smtp_test_sink().await;
        let sink = async {
            smtp_receive_to_data(&mut smtp_greet(&listener).await).await;
        };
        let (sent, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(provider.send(message()), sink)
        })
        .await
        .unwrap();
        assert_eq!(
            sent,
            Err(EmailError::Transport("SMTP delivery failed".into()))
        );
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn smtp_drain_bounds_in_flight_delivery_and_refuses_new_sends() {
        let (listener, provider) = smtp_test_sink().await;
        timeout(Duration::from_secs(5), async {
            let sink = async {
                let mut stream = smtp_greet(&listener).await;
                smtp_receive_to_data(&mut stream).await;
                // Leave the delivery waiting for a reply past the drain deadline.
                provider
                    .drain_deadline
                    .set(tokio::time::Instant::now() + Duration::from_millis(30))
                    .unwrap();
                let (first, second) = tokio::join!(provider.drain(), provider.drain());
                first.unwrap();
                second.unwrap();
                assert_eq!(smtp_read(&mut stream).await, "");
            };
            let (sent, ()) = tokio::join!(provider.send(message()), sink);
            assert!(matches!(sent, Err(EmailError::ShuttingDown(_))));
        })
        .await
        .unwrap();
        assert!(matches!(
            provider.send(message()).await,
            Err(EmailError::ShuttingDown(_))
        ));
    }

    #[test]
    fn provider_selection_from_config() {
        // No provider and no SMTP URL: none.
        assert!(
            configured_email_provider(&EmailProviderConfig::default())
                .unwrap()
                .is_none()
        );
        // Explicit none wins even with SMTP_URL present.
        let none_with_smtp = EmailProviderConfig {
            provider: Some("none".to_string()),
            smtp_url: Some("smtp://smtp.example.test".to_string()),
            from: Some("a@example.test".to_string()),
            ..Default::default()
        };
        assert!(
            configured_email_provider(&none_with_smtp)
                .unwrap()
                .is_none()
        );
        // Lone SMTP_URL preserves existing SMTP deployments.
        let smtp_only = EmailProviderConfig {
            smtp_url: Some("smtp://smtp.example.test".to_string()),
            from: Some("a@example.test".to_string()),
            ..Default::default()
        };
        let provider = configured_email_provider(&smtp_only).unwrap().unwrap();
        assert_eq!(provider.describe().id, "smtp");
        assert_eq!(provider.describe().contract_version, "1");
        assert!(provider.describe().capabilities.transactional);
        // Resend happy path.
        let resend = EmailProviderConfig {
            provider: Some("resend".to_string()),
            api_key: Some("re_test".to_string()),
            from: Some("a@example.test".to_string()),
            ..Default::default()
        };
        assert_eq!(
            configured_email_provider(&resend)
                .unwrap()
                .unwrap()
                .describe()
                .id,
            "resend"
        );
        // Resend without a key fails at construction like TS.
        let resend_no_key = EmailProviderConfig {
            provider: Some("resend".to_string()),
            from: Some("a@example.test".to_string()),
            ..Default::default()
        };
        assert_eq!(
            configured_email_provider(&resend_no_key)
                .err()
                .expect("resend_no_key"),
            EmailError::Config("EMAIL_API_KEY is required for Resend".to_string())
        );
        // Unknown provider names the allowed set.
        let bogus = EmailProviderConfig {
            provider: Some("mailgun".to_string()),
            ..Default::default()
        };
        assert_eq!(
            configured_email_provider(&bogus).err().expect("bogus"),
            EmailError::Config("EMAIL_PROVIDER must be none, smtp, or resend".to_string())
        );
    }

    #[test]
    fn config_from_env_trims_and_unsets_blanks() {
        let config = EmailProviderConfig::from_env(|key| match key {
            "EMAIL_PROVIDER" => Some(" resend ".to_string()),
            "EMAIL_API_KEY" => Some(" re_test ".to_string()),
            "EMAIL_FROM" => Some("a@example.test".to_string()),
            "EMAIL_REPLY_TO" => Some("   ".to_string()),
            "SMTP_URL" => Some("smtp://smtp.example.test".to_string()),
            _ => None,
        });
        assert_eq!(config.provider.as_deref(), Some("resend"));
        assert_eq!(config.api_key.as_deref(), Some("re_test"));
        assert_eq!(config.reply_to, None);
        assert_eq!(config.smtp_url.as_deref(), Some("smtp://smtp.example.test"));
    }

    #[test]
    fn bot_provider_requires_domain_only_with_smtp_url() {
        assert!(
            configured_bot_email_provider(None, Some("bots.example.test"))
                .unwrap()
                .is_none()
        );
        assert_eq!(
            configured_bot_email_provider(Some("smtps://smtp.example.test"), None)
                .err()
                .expect("bot without domain"),
            EmailError::Config("BOT_EMAIL_SMTP_URL requires INBOUND_EMAIL_DOMAIN".to_string())
        );
        let provider = configured_bot_email_provider(
            Some("smtps://smtp.example.test"),
            Some("bots.example.test"),
        )
        .unwrap()
        .unwrap();
        assert_eq!(provider.describe().id, "smtp");
    }

    #[tokio::test]
    async fn emulator_records_sends_and_injected_failures() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&seen);
        let emulator = EmulatorEmail::with_on_send(move |msg: &TransactionalEmail| {
            captured.lock().unwrap().push(msg.subject.clone());
        });
        let shared = emulator.clone();
        emulator.send(message()).await.unwrap();
        let mut second = message();
        second.subject = "Welcome".to_string();
        emulator.send(second).await.unwrap();
        assert_eq!(emulator.sent_count(), 2);
        assert_eq!(emulator.sent()[1].subject, "Welcome");
        assert_eq!(*seen.lock().unwrap(), vec!["Reset password", "Welcome"]);
        assert_eq!(shared.sent_count(), 2, "clones share the recording");
        assert_eq!(emulator.describe().id, "email-emulator");

        emulator.fail_next_sends(2);
        assert_eq!(
            emulator.send(message()).await.unwrap_err(),
            EmailError::EmulatedFailure
        );
        assert_eq!(
            emulator.send(message()).await.unwrap_err(),
            EmailError::EmulatedFailure
        );
        emulator.send(message()).await.unwrap();
        assert_eq!(emulator.sent_count(), 3, "failures are not recorded");
    }

    #[test]
    fn emulator_production_guards() {
        // env.ts: EMAIL_EMULATOR=true with NODE_ENV=production is banned.
        let err = email_emulator_from_env(|key| match key {
            "EMAIL_EMULATOR" => Some("true".to_string()),
            "NODE_ENV" => Some("production".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert_eq!(
            err,
            EmailError::BlockedInProduction("EMAIL_EMULATOR is blocked in production".to_string())
        );
        // Disabled flag stays disabled even in production.
        assert!(
            email_emulator_from_env(|key| match key {
                "NODE_ENV" => Some("production".to_string()),
                _ => None,
            })
            .unwrap()
            .is_none()
        );
        // email.ts: non-loopback API_HOST is refused.
        let err = email_emulator_from_env(|key| match key {
            "EMAIL_EMULATOR" => Some("true".to_string()),
            "API_HOST" => Some("0.0.0.0".to_string()),
            _ => None,
        })
        .unwrap_err();
        assert_eq!(
            err,
            EmailError::Config(
                "EMAIL_EMULATOR requires API_HOST to be a loopback host".to_string()
            )
        );
        // Loopback dev host enables it.
        let emulator = email_emulator_from_env(|key| match key {
            "EMAIL_EMULATOR" => Some("true".to_string()),
            _ => None,
        })
        .unwrap()
        .unwrap();
        assert!(!emulator.is_production());
    }

    #[tokio::test]
    async fn emulator_production_marked_refuses_sends() {
        let emulator = EmulatorEmail::new().with_production(true);
        let err = emulator.send(message()).await.unwrap_err();
        assert!(matches!(err, EmailError::BlockedInProduction(_)));
        assert_eq!(emulator.sent_count(), 0);
    }

    #[tokio::test]
    async fn console_sink_counts_without_recording_bodies() {
        let sink = ConsoleEmailProvider::new();
        sink.send(message()).await.unwrap();
        assert_eq!(sink.accepted_count(), 1);
        assert_eq!(sink.describe().id, "console");
    }

    #[test]
    fn loopback_host_classification() {
        for host in [
            "localhost",
            "LOCALHOST",
            "127.0.0.1",
            "127.5.0.1",
            "::1",
            "[::1]",
        ] {
            assert!(is_localhost_or_loopback_ip(host), "{host}");
        }
        for host in [
            "0.0.0.0",
            "192.168.1.1",
            "example.com",
            "localhost.example.test",
            "",
        ] {
            assert!(!is_localhost_or_loopback_ip(host), "{host}");
        }
    }
}
