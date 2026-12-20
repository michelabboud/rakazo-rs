//! One HTTP executor for every platform send (MSG-5 step 1): no
//! redirects, bodies read up to 1 MiB, errors reduced to a fixed
//! string. A request URL can carry a credential (Telegram's Bot API
//! address contains the bot token), so failures never embed the
//! URL, the underlying reqwest error, or any response text: the
//! executor answers `Err("provider request failed")` and the caller
//! classifies from the status and the platform's short error code.
//!
//! Retry-after readings follow TS (P3): a positive number of
//! seconds, capped at [`MAX_RETRY_AFTER_MS`]; anything else is
//! ignored and the normal backoff applies.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use serde_json::Value;

use crate::messaging_rest::RequestSpec;

/// TS `MAX_RETRY_AFTER_MS` (`@rakazo/core` retry-policy): no
/// provider wait is honored past five minutes (P3).
pub const MAX_RETRY_AFTER_MS: i64 = 5 * 60_000;

/// Slack and Sendblue bound their own sends at the shared send
/// timeout (P2); the others run to the queue's 60-second bound.
pub const BOUNDED_SEND_TIMEOUT: Duration = Duration::from_secs(10);
pub const DEFAULT_SEND_TIMEOUT: Duration = Duration::from_secs(60);

/// Response bodies are read up to this many bytes (MSG-5 step 1).
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// One executed response, reduced to what classification needs.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub retry_after: Option<Duration>,
    pub body: Value,
}

/// A multipart form request (file uploads).
#[derive(Debug, Clone)]
pub struct MultipartRequest {
    pub provider: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub text_fields: Vec<(String, String)>,
    pub file_field: String,
    pub file_name: String,
    pub file_mime: String,
    pub file_bytes: Vec<u8>,
}

/// A raw-byte request (Slack's upload URL takes the file bytes
/// directly, octet-stream).
#[derive(Debug, Clone)]
pub struct RawRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// One boxed executor future.
pub type HttpFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Executes provider requests. Production is
/// [`ReqwestPlatformHttp`]; tests record requests and script
/// answers at this seam (and at a real loopback server).
pub trait PlatformHttp: Send + Sync {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>>;
    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>>;
    fn execute_raw<'a>(
        &'a self,
        request: &'a RawRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>>;
}

/// The production executor: one client, redirects disabled.
pub struct ReqwestPlatformHttp {
    client: reqwest::Client,
}

impl ReqwestPlatformHttp {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

impl Default for ReqwestPlatformHttp {
    fn default() -> Self {
        Self::new()
    }
}

const REQUEST_FAILED: &str = "provider request failed";

async fn finish_response(resp: reqwest::Response) -> Result<RawResponse, String> {
    let status = resp.status().as_u16();
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after);
    let mut resp = resp;
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                bytes.extend_from_slice(&chunk);
                if bytes.len() >= MAX_RESPONSE_BYTES {
                    bytes.truncate(MAX_RESPONSE_BYTES);
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => return Err(REQUEST_FAILED.to_owned()),
        }
    }
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    Ok(RawResponse {
        status,
        retry_after,
        body,
    })
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    // IMF-fixdate HTTP-date form of Retry-After.
    let when = chrono::DateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok()?;
    let delta = when.with_timezone(&chrono::Utc) - chrono::Utc::now();
    delta.to_std().ok()
}

/// P3: a positive wait in milliseconds, capped; zero or absent
/// waits read as no wait.
pub fn capped_retry_after(wait: Option<Duration>) -> Option<i64> {
    let ms = wait?.as_millis();
    if ms == 0 {
        return None;
    }
    Some((ms as i64).min(MAX_RETRY_AFTER_MS))
}

/// P3 for platform-reported seconds (Telegram's
/// `parameters.retry_after`): positive finite seconds only.
pub fn capped_retry_after_seconds(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return None;
    }
    Some(((seconds * 1000.0) as i64).min(MAX_RETRY_AFTER_MS))
}

impl PlatformHttp for ReqwestPlatformHttp {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let spec = spec.clone();
        Box::pin(async move {
            let method = match spec.method.to_ascii_uppercase().as_str() {
                "GET" => reqwest::Method::GET,
                "PUT" => reqwest::Method::PUT,
                "PATCH" => reqwest::Method::PATCH,
                "DELETE" => reqwest::Method::DELETE,
                _ => reqwest::Method::POST,
            };
            let mut req = client.request(method, &spec.url).timeout(timeout);
            for (name, value) in &spec.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .json(&spec.body)
                .send()
                .await
                .map_err(|_| REQUEST_FAILED.to_owned())?;
            finish_response(resp).await
        })
    }

    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let request = request.clone();
        Box::pin(async move {
            let mut form = reqwest::multipart::Form::new();
            for (name, value) in &request.text_fields {
                form = form.text(name.clone(), value.clone());
            }
            let file = reqwest::multipart::Part::bytes(request.file_bytes.clone())
                .file_name(request.file_name.clone())
                .mime_str(&request.file_mime)
                .map_err(|_| REQUEST_FAILED.to_owned())?;
            form = form.part(request.file_field.clone(), file);
            let mut req = client.post(&request.url).timeout(timeout);
            for (name, value) in &request.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .multipart(form)
                .send()
                .await
                .map_err(|_| REQUEST_FAILED.to_owned())?;
            finish_response(resp).await
        })
    }

    fn execute_raw<'a>(
        &'a self,
        request: &'a RawRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let request = request.clone();
        Box::pin(async move {
            let method = match request.method.to_ascii_uppercase().as_str() {
                "GET" => reqwest::Method::GET,
                "PUT" => reqwest::Method::PUT,
                _ => reqwest::Method::POST,
            };
            let mut req = client.request(method, &request.url).timeout(timeout);
            for (name, value) in &request.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .body(request.body)
                .send()
                .await
                .map_err(|_| REQUEST_FAILED.to_owned())?;
            finish_response(resp).await
        })
    }
}
