//! Services that make images and videos (PAG-15): the trait,
//! the four services (fal, OpenAI, OpenRouter, fake), their
//! prices, and the deployment's configured one.
//!
//! TS roots: `packages/adapters/src/media/*` and
//! `packages/adapters/src/providers/media/*`. Errors carry a
//! code only (`Media generation: <code>`); nothing a service
//! says is in them. A stop by the caller is `Aborted`, its own
//! value, never a code. Providers never repeat a start — it
//! may already be paid (PAG-15 trap).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_BYTES;

pub mod factory;
pub mod fake;
pub mod fal;
pub mod images_api;
pub mod openai;
pub mod openrouter;
pub mod openrouter_models;

use crate::safe_http::{SafeHttpOptions, SafeHttpRequest, SystemResolver, fetch_safe_http_request};

/// The image formats a generated image may arrive in.
pub const GENERATED_IMAGE_MIME_TYPES: [&str; 3] = ["image/png", "image/jpeg", "image/webp"];

/// What a generation from a model with no listed price is
/// assumed to cost, in micros (TS `UNKNOWN_MODEL_PRICES`).
pub const UNKNOWN_IMAGE_MICROS: i64 = 200_000;
pub const UNKNOWN_VIDEO_MICROS: i64 = 800_000;

/// The caller's stop signal (TS `AbortSignal`): checked before
/// every request and during waits.
#[derive(Clone, Debug, Default)]
pub struct MediaSignal {
    cancelled: Arc<AtomicBool>,
}

impl MediaSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn check(&self) -> Result<(), MediaError> {
        if self.is_cancelled() {
            Err(MediaError::Aborted)
        } else {
            Ok(())
        }
    }

    /// Sleep unless cancelled first.
    pub async fn sleep(&self, duration: Duration) -> Result<(), MediaError> {
        let mut elapsed = Duration::ZERO;
        while elapsed < duration {
            self.check()?;
            let step = Duration::from_millis(50).min(duration - elapsed);
            tokio::time::sleep(step).await;
            elapsed += step;
        }
        self.check()
    }
}

/// A provider failure's code and text (TS `MediaGenerationError`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaError {
    /// The caller stopped the call; never a provider code.
    Aborted,
    Code(&'static str),
}

impl MediaError {
    pub fn provider_failure() -> Self {
        MediaError::Code("provider_failure")
    }
}

impl std::fmt::Display for MediaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MediaError::Aborted => write!(f, "Media generation aborted"),
            MediaError::Code(code) => write!(f, "Media generation: {code}"),
        }
    }
}

impl std::error::Error for MediaError {}

/// What a service can do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub images: bool,
    pub video: bool,
    pub offline: bool,
    pub image_edits: bool,
}

/// Per-generation prices in micros.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Prices {
    pub image_micros: i64,
    pub video_micros: i64,
}

/// Whether each price is a listed one (known) or the unknown
/// model's assumption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListedPrices {
    pub image: bool,
    pub video: bool,
}

/// One made file.
#[derive(Clone, Debug)]
pub struct Output {
    pub bytes: Vec<u8>,
    pub mime: &'static str,
    /// The service's own cost report, when it gives one. `0` is
    /// a real cost, not "unknown" (PAG-15 trap).
    pub cost_micros: Option<i64>,
}

/// A picture handed to a service for editing.
#[derive(Clone, Debug)]
pub struct SourceImage {
    pub bytes: Vec<u8>,
    pub mime_type: String,
}

/// One video job's state (TS `MediaVideoJob`).
#[derive(Clone, Debug)]
pub enum VideoJob {
    Queued {
        id: String,
        progress: Option<f64>,
    },
    Running {
        id: String,
        progress: Option<f64>,
    },
    Failed {
        id: String,
    },
    Completed {
        id: String,
        output: Output,
    },
}

impl VideoJob {
    pub fn id(&self) -> &str {
        match self {
            VideoJob::Queued { id, .. }
            | VideoJob::Running { id, .. }
            | VideoJob::Failed { id }
            | VideoJob::Completed { id, .. } => id,
        }
    }

    pub fn progress(&self) -> Option<f64> {
        match self {
            VideoJob::Queued { progress, .. } | VideoJob::Running { progress, .. } => *progress,
            _ => None,
        }
    }
}

/// One outbound provider call.
#[derive(Clone, Debug)]
pub struct MediaHttpRequest {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

/// A provider answer. Non-2xx statuses reach the caller (it
/// maps them); the body is already capped by the transport.
#[derive(Clone, Debug)]
pub struct MediaHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaTransportError {
    Aborted,
    TooLarge,
    Failed,
}

/// How providers reach the network. The production transport
/// follows TS: API calls go directly with redirects refused;
/// output downloads go through the SSRF-pinned fetch with no
/// credential attached (G4).
#[async_trait]
pub trait MediaTransport: Send + Sync {
    async fn send(
        &self,
        request: MediaHttpRequest,
        timeout: Duration,
        max_bytes: usize,
        signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError>;

    async fn fetch_output(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
        signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError>;
}

/// The production transport.
#[derive(Clone, Default)]
pub struct SafeMediaTransport {
    client: Option<reqwest::Client>,
}

impl SafeMediaTransport {
    pub fn new() -> Self {
        Self::default()
    }

    fn client(&self) -> Result<reqwest::Client, MediaTransportError> {
        if let Some(client) = &self.client {
            return Ok(client.clone());
        }
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| MediaTransportError::Failed)
    }
}

#[async_trait]
impl MediaTransport for SafeMediaTransport {
    async fn send(
        &self,
        request: MediaHttpRequest,
        timeout: Duration,
        max_bytes: usize,
        signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError> {
        signal.check().map_err(|_| MediaTransportError::Aborted)?;
        let client = self.client()?;
        let mut outgoing = match request.method {
            "POST" => client.post(&request.url),
            _ => client.get(&request.url),
        };
        for (name, value) in &request.headers {
            outgoing = outgoing.header(name.as_str(), value.as_str());
        }
        if let Some(body) = request.body.clone() {
            outgoing = outgoing.body(body);
        }
        let work = async {
            let response = outgoing.send().await.map_err(|_| MediaTransportError::Failed)?;
            let status = response.status().as_u16();
            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            if response
                .content_length()
                .is_some_and(|length| length > max_bytes as u64)
            {
                return Err(MediaTransportError::TooLarge);
            }
            let mut body: Vec<u8> = Vec::new();
            let mut stream = response.bytes_stream();
            while let Some(chunk) = futures_util::StreamExt::next(&mut stream).await {
                let chunk = chunk.map_err(|_| MediaTransportError::Failed)?;
                if body.len() + chunk.len() > max_bytes {
                    return Err(MediaTransportError::TooLarge);
                }
                body.extend_from_slice(&chunk);
            }
            Ok(MediaHttpResponse {
                status,
                content_type,
                body,
            })
        };
        race_signal(work, timeout, signal).await
    }

    async fn fetch_output(
        &self,
        url: &str,
        timeout: Duration,
        max_bytes: usize,
        signal: &MediaSignal,
    ) -> Result<MediaHttpResponse, MediaTransportError> {
        signal.check().map_err(|_| MediaTransportError::Aborted)?;
        let options = SafeHttpOptions {
            allowed_ports: &[443],
            timeout,
            max_response_bytes: max_bytes,
        };
        let work = async move {
            let request = SafeHttpRequest {
                method: reqwest::Method::GET,
                headers: reqwest::header::HeaderMap::new(),
                body: None,
            };
            let response = fetch_safe_http_request(url, request, options, &SystemResolver)
                .await
                .map_err(|_| MediaTransportError::Failed)?;
            if response.truncated {
                return Err(MediaTransportError::TooLarge);
            }
            Ok(MediaHttpResponse {
                status: response.status.as_u16(),
                content_type: response.content_type,
                body: response.body,
            })
        };
        race_signal(work, timeout, signal).await
    }
}

async fn race_signal<F>(
    work: F,
    timeout: Duration,
    signal: &MediaSignal,
) -> Result<MediaHttpResponse, MediaTransportError>
where
    F: std::future::Future<Output = Result<MediaHttpResponse, MediaTransportError>>,
{
    tokio::pin!(work);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            _ = &mut deadline => return Err(MediaTransportError::Failed),
            result = &mut work => return result,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {
                if signal.is_cancelled() {
                    // TS checks the caller's signal after a failure
                    // before mapping it: a stop is Aborted.
                    return Err(MediaTransportError::Aborted);
                }
            }
        }
    }
}

impl std::fmt::Debug for dyn MediaProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MediaProvider({})", self.id())
    }
}

/// A media service (PAG-15 contract).
#[async_trait]
pub trait MediaProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn prices(&self) -> Prices;
    fn prices_listed(&self) -> Option<ListedPrices>;
    /// Whether this service's image model takes pictures to
    /// edit. Default true (TS interface default).
    async fn accepts_image_edits(&self) -> bool {
        true
    }
    async fn image(
        &self,
        prompt: &str,
        images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError>;
    async fn start_video(
        &self,
        prompt: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError>;
    async fn poll_video(&self, id: &str, signal: &MediaSignal) -> Result<VideoJob, MediaError>;
}

/// G1: the prompt trimmed, 1 to 4,000 UTF-16 units.
pub fn validate_prompt(prompt: &str) -> Result<String, MediaError> {
    let trimmed = prompt.trim();
    let units: usize = trimmed.chars().map(char::len_utf16).sum();
    if units == 0 || units > 4000 {
        return Err(MediaError::Code("invalid_input"));
    }
    Ok(trimmed.to_owned())
}

/// G3: the base URL without a trailing slash; credentials,
/// query and fragment are refused.
pub fn media_base_url(raw: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(raw).map_err(|_| "Invalid media generation base URL".to_owned())?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("Invalid media generation base URL".to_owned());
    }
    let href = url.as_str();
    Ok(href.strip_suffix('/').unwrap_or(href).to_owned())
}

/// G2: status to error code.
pub fn media_http_error(status: u16) -> MediaError {
    MediaError::Code(if status == 429 {
        "rate_limit"
    } else if status == 401 || status == 403 {
        "authentication"
    } else {
        "provider_failure"
    })
}

/// Map a transport failure the TS way: the caller's stop wins,
/// then the size cap, then the sanitized provider failure.
pub fn map_transport_error(error: MediaTransportError, signal: &MediaSignal) -> MediaError {
    if signal.is_cancelled() || error == MediaTransportError::Aborted {
        return MediaError::Aborted;
    }
    match error {
        MediaTransportError::TooLarge => MediaError::Code("output_limit"),
        _ => MediaError::provider_failure(),
    }
}

/// G1: an output must be the right kind, non-empty, and at
/// most the attachment limit.
pub fn validate_generated(bytes_len: usize, mime: &str, video: bool) -> Result<(), MediaError> {
    let supported = if video {
        mime == "video/mp4"
    } else {
        GENERATED_IMAGE_MIME_TYPES.contains(&mime)
    };
    if !supported || bytes_len == 0 {
        return Err(MediaError::provider_failure());
    }
    if bytes_len > ATTACHMENT_MAX_BYTES {
        return Err(MediaError::Code("output_limit"));
    }
    Ok(())
}

/// Identify supported image formats from their headers
/// (TS `detectImageMimeType`).
pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}
