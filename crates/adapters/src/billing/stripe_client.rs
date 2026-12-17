//! Stripe REST transport (BIL-6, H1–H9): headers, form
//! encoding, idempotency keys, bounded retries, and the
//! error mapping. TS source:
//! `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`
//! (`request`, `encodeStripeForm`, `shouldRetry`,
//! `retryDelayMs`). The HTTP layer sits behind
//! [`HttpTransport`] so tests drive the in-process stand-in
//! (`tests/support/stripe_emulator.rs`) instead of a socket.
//!
//! Open point (plan): the host is fixed and not chosen by a
//! user, so a plain client without redirects is used
//! instead of `safe_http`.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::Value;

use super::BillingError;

/// The API version the field paths depend on; sent exactly
/// (BIL-6 trap).
pub const STRIPE_API_VERSION: &str = "2026-09-30.endive";
/// Room for a 100-item list page with expanded objects.
pub const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const MAX_RETRIES: u32 = 2;
const MAX_RETRY_DELAY_MS: f64 = 5_000.0;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HttpMethod {
    Get,
    Post,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Post => "POST",
            HttpMethod::Delete => "DELETE",
        }
    }
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The body could not be read to the end (TS
    /// `readBoundedJsonResponse` failing): the JSON is
    /// treated as unreadable, not as a transport failure.
    pub unreadable: bool,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpTransportError(pub String);

impl fmt::Display for HttpTransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HttpTransportError {}

/// The wire under the Stripe client. Production uses
/// [`ReqwestTransport`]; tests use the emulator.
pub trait HttpTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpTransportError>> + Send + 'a>>;
}

/// The production transport: a redirect is an error, 30 s
/// per attempt, bodies read only up to the size cap.
pub struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(ATTEMPT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().is_empty() {
                    attempt.follow()
                } else {
                    attempt.error("stripe redirect refused")
                }
            }))
            .build()
            .expect("reqwest client builds");
        ReqwestTransport { client }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpTransport for ReqwestTransport {
    fn send<'a>(
        &'a self,
        request: HttpRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpResponse, HttpTransportError>> + Send + 'a>> {
        Box::pin(async move {
            let method = match request.method {
                HttpMethod::Get => reqwest::Method::GET,
                HttpMethod::Post => reqwest::Method::POST,
                HttpMethod::Delete => reqwest::Method::DELETE,
            };
            let mut builder = self.client.request(method, &request.url);
            for (name, value) in &request.headers {
                builder = builder.header(name.as_str(), value.as_str());
            }
            if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }
            let response = builder
                .send()
                .await
                .map_err(|error| HttpTransportError(error.to_string()))?;
            let status = response.status().as_u16();
            let headers: Vec<(String, String)> = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_owned(),
                        value.to_str().unwrap_or_default().to_owned(),
                    )
                })
                .collect();
            // An oversized declared body is never read (H6).
            let declared = response.content_length();
            if declared.is_some_and(|len| len as usize > MAX_RESPONSE_BYTES) {
                return Ok(HttpResponse {
                    status,
                    headers,
                    body: Vec::new(),
                    unreadable: true,
                });
            }
            let mut stream = response.bytes_stream();
            let mut body: Vec<u8> = Vec::new();
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => {
                        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                            return Ok(HttpResponse {
                                status,
                                headers,
                                body: Vec::new(),
                                unreadable: true,
                            });
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Err(_) => {
                        return Ok(HttpResponse {
                            status,
                            headers,
                            body: Vec::new(),
                            unreadable: true,
                        });
                    }
                }
            }
            Ok(HttpResponse {
                status,
                headers,
                body,
                unreadable: false,
            })
        })
    }
}

/// How the client waits between retries (injected so tests
/// record delays instead of sleeping).
pub type Sleeper =
    Arc<dyn Fn(Duration) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

fn default_sleeper() -> Sleeper {
    Arc::new(|delay| Box::pin(tokio::time::sleep(delay)))
}

/// Stripe REST client with credentials kept inside
/// (H1–H8). `Debug` never prints the secret key.
pub struct StripeClient {
    secret_key: String,
    api_base: String,
    transport: Arc<dyn HttpTransport>,
    sleep: Sleeper,
}

impl fmt::Debug for StripeClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StripeClient")
            .field("secret_key", &"[redacted]")
            .field("api_base", &self.api_base)
            .finish()
    }
}

impl StripeClient {
    pub fn new(
        secret_key: String,
        api_base: Option<String>,
        transport: Option<Arc<dyn HttpTransport>>,
        sleep: Option<Sleeper>,
    ) -> Self {
        StripeClient {
            secret_key,
            api_base: api_base.unwrap_or_else(|| "https://api.stripe.com".to_owned()),
            transport: transport
                .unwrap_or_else(|| Arc::new(ReqwestTransport::new()) as Arc<dyn HttpTransport>),
            sleep: sleep.unwrap_or_else(default_sleeper),
        }
    }

    /// One Stripe call (H1–H7): form-encoded body, one
    /// idempotency key per POST call (fixed when the caller
    /// gives one), at most two retries with the H4/H5 rules.
    /// A connection error or timeout is not retried.
    pub async fn request(
        &self,
        method: HttpMethod,
        path: &str,
        params: Option<&Value>,
        fixed_idempotency_key: Option<&str>,
    ) -> Result<Value, BillingError> {
        let body = params.map(encode_stripe_form);
        // One key per call: retries replay the first
        // outcome, a later call starts fresh.
        let idempotency_key = match method {
            HttpMethod::Post => Some(
                fixed_idempotency_key
                    .map(str::to_owned)
                    .unwrap_or_else(uuid_v4),
            ),
            _ => None,
        };
        let mut attempt: u32 = 0;
        loop {
            let mut headers = vec![
                (
                    "Authorization".to_owned(),
                    format!("Bearer {}", self.secret_key),
                ),
                ("Stripe-Version".to_owned(), STRIPE_API_VERSION.to_owned()),
                ("Accept".to_owned(), "application/json".to_owned()),
            ];
            if body.is_some() {
                headers.push((
                    "Content-Type".to_owned(),
                    "application/x-www-form-urlencoded".to_owned(),
                ));
            }
            if let Some(key) = &idempotency_key {
                headers.push(("Idempotency-Key".to_owned(), key.clone()));
            }
            let request = HttpRequest {
                method,
                url: format!("{}{path}", self.api_base),
                headers,
                body: body.clone(),
            };
            let response = match self.transport.send(request).await {
                Ok(response) => response,
                Err(error) => {
                    return Err(BillingError::Transport(
                        error.0.replace(&self.secret_key, "[redacted]"),
                    ));
                }
            };
            let json = bounded_json(&response);
            if (200..300).contains(&response.status) {
                return match json {
                    Some(value) => Ok(value),
                    None => Err(BillingError::invalid_response()),
                };
            }
            if attempt < MAX_RETRIES && should_retry(&response) {
                (self.sleep)(retry_delay(&response, attempt)).await;
                attempt += 1;
                continue;
            }
            return Err(map_error_response(&response, json.as_ref(), &self.secret_key));
        }
    }
}

fn bounded_json(response: &HttpResponse) -> Option<Value> {
    if response.unreadable || response.body.len() > MAX_RESPONSE_BYTES {
        return None;
    }
    if let Some(declared) = response
        .header("content-length")
        .and_then(|value| value.parse::<usize>().ok())
        && declared > MAX_RESPONSE_BYTES
    {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

/// Stripe's explicit hint wins; otherwise lock conflicts,
/// rate limits, and 5xx are transient (H4).
fn should_retry(response: &HttpResponse) -> bool {
    match response.header("stripe-should-retry") {
        Some("true") => true,
        Some("false") => false,
        _ => response.status == 409 || response.status == 429 || response.status >= 500,
    }
}

/// `retry-after` seconds when above 0, else 500 ms ×
/// 2^attempt, at most 5 s (H5).
fn retry_delay(response: &HttpResponse, attempt: u32) -> Duration {
    let retry_after = response
        .header("retry-after")
        .and_then(|value| value.parse::<f64>().ok());
    let delay_ms = match retry_after {
        Some(seconds) if seconds > 0.0 => seconds * 1000.0,
        _ => 500.0 * 2f64.powi(attempt as i32),
    };
    Duration::from_millis(delay_ms.min(MAX_RETRY_DELAY_MS) as u64)
}

fn map_error_response(
    response: &HttpResponse,
    json: Option<&Value>,
    secret_key: &str,
) -> BillingError {
    let error = json.and_then(|value| value.get("error"));
    let code = error.and_then(|e| e.get("code")).and_then(Value::as_str);
    let param = error.and_then(|e| e.get("param")).and_then(Value::as_str);
    if code == Some("resource_missing") && param == Some("customer") {
        return BillingError::CustomerNotFound;
    }
    let error_type = error
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let message = error
        .and_then(|e| e.get("message"))
        .and_then(Value::as_str)
        .map(|text| text.replace(secret_key, "[redacted]"));
    let text = match &message {
        Some(message) if !message.is_empty() => {
            format!("Stripe request failed ({}): {message}", response.status)
        }
        _ => format!("Stripe request failed ({})", response.status),
    };
    BillingError::Request {
        message: text,
        error_type,
        status: response.status,
    }
}

/// Stripe's bracketed form encoding (H2): `a[b][0][c]=…`,
/// arrays by index, null and missing values left out,
/// booleans and numbers as text, `URLSearchParams` bytes.
pub fn encode_stripe_form(params: &Value) -> String {
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Value::Object(object) = params {
        for (key, value) in object {
            append_form(&mut pairs, key, value);
        }
    }
    pairs
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                encode_form_component(key),
                encode_form_component(value)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn append_form(pairs: &mut Vec<(String, String)>, key: &str, value: &Value) {
    match value {
        Value::Null => {}
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                append_form(pairs, &format!("{key}[{index}]"), item);
            }
        }
        Value::Object(object) => {
            for (child, child_value) in object {
                append_form(pairs, &format!("{key}[{child}]"), child_value);
            }
        }
        Value::Bool(flag) => pairs.push((key.to_owned(), flag.to_string())),
        Value::Number(number) => pairs.push((key.to_owned(), number.to_string())),
        Value::String(text) => pairs.push((key.to_owned(), text.clone())),
    }
}

/// `application/x-www-form-urlencoded` percent-encoding as
/// `URLSearchParams.toString()` produces it.
fn encode_form_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// JS `encodeURIComponent` for one path segment.
pub fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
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

fn uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = u128::from(std::process::id());
        bytes = (nanos ^ (pid << 64)).to_be_bytes();
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}
