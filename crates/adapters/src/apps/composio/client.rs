//! Direct HTTP client for the Composio v3.1 interface
//! (CON-20): `x-api-key` header, 60 s per call, answers at
//! most 10 MB, no redirects. Two retries (0.5 s, then 1 s,
//! or `retry-after` up to 60 s) for connection errors, 408,
//! 409, 429, and 5xx — never for execute, proxy, link, or
//! create-session calls. The caller's deadline wins over
//! the 60 s limit.

use std::time::{Duration, Instant};

use serde_json::Value;

use super::errors::{ApiError, redact_text};
use crate::apps::provider::CancelSignal;

pub const DEFAULT_BASE_URL: &str = "https://backend.composio.dev";
const CALL_LIMIT: Duration = Duration::from_secs(60);
const ANSWER_LIMIT: usize = 10 * 1024 * 1024;
const RETRY_WAITS: [Duration; 2] = [Duration::from_millis(500), Duration::from_secs(1)];

#[derive(Clone)]
pub struct ComposioClient {
    base_url: String,
    api_key: Option<String>,
    http: reqwest::Client,
}

impl ComposioClient {
    pub fn new(api_key: Option<String>, base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.filter(|key| !key.trim().is_empty()),
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client builds"),
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// One call. `retry` is false for the never-retry kinds
    /// (execute, proxy, link, create session).
    #[allow(clippy::too_many_arguments)]
    pub async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        retry: bool,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<Value, ApiError> {
        let mut attempt: u32 = 0;
        loop {
            if signal.is_cancelled() {
                return Err(ApiError::new(None, "cancelled"));
            }
            match self.try_once(&method, path, query, body, signal, deadline).await {
                Ok((status, retry_after, value)) => {
                    if (200..300).contains(&status) {
                        return Ok(value);
                    }
                    let error = error_from_body(status, &value);
                    if retry && attempt < 2 && is_retryable_status(status) {
                        self.wait(retry_wait(attempt, retry_after), signal, deadline).await?;
                        attempt += 1;
                        continue;
                    }
                    return Err(error);
                }
                Err(outcome) => match outcome {
                    AttemptOutcome::Transport(error) => {
                        // No answer came back (or the caller's
                        // limit cut it): retryable, outage.
                        if retry && attempt < 2 && !signal.is_cancelled() {
                            self.wait(RETRY_WAITS[attempt as usize], signal, deadline).await?;
                            attempt += 1;
                            continue;
                        }
                        return Err(error);
                    }
                    AttemptOutcome::Cancelled => {
                        return Err(ApiError::new(None, "cancelled"));
                    }
                    AttemptOutcome::TooLarge => {
                        return Err(ApiError::new(None, "provider answer too large"));
                    }
                },
            }
        }
    }

    async fn wait(
        &self,
        duration: Duration,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<(), ApiError> {
        let started = Instant::now();
        while started.elapsed() < duration {
            if signal.is_cancelled() {
                return Err(ApiError::new(None, "cancelled"));
            }
            if deadline.is_some_and(|end| Instant::now() >= end) {
                return Err(ApiError::new(None, "deadline exceeded"));
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok(())
    }

    async fn try_once(
        &self,
        method: &reqwest::Method,
        path: &str,
        query: &[(String, String)],
        body: Option<&Value>,
        signal: &CancelSignal,
        deadline: Option<Instant>,
    ) -> Result<(u16, Option<Duration>, Value), AttemptOutcome> {
        let timeout = remaining_limit(deadline);
        let url = append_query(&format!("{}{}", self.base_url, path), query);
        let mut request = self
            .http
            .request(method.clone(), &url)
            .timeout(timeout);
        if let Some(key) = &self.api_key {
            request = request.header("x-api-key", key);
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let sending = async {
            let response = request.send().await.map_err(AttemptOutcome::transport)?;
            let status = response.status().as_u16();
            let retry_after = parse_retry_after(response.headers());
            let mut bytes: Vec<u8> = Vec::new();
            let mut stream = response;
            loop {
                let chunk = stream.chunk().await.map_err(AttemptOutcome::transport)?;
                match chunk {
                    Some(chunk) => {
                        if bytes.len() + chunk.len() > ANSWER_LIMIT {
                            return Err(AttemptOutcome::TooLarge);
                        }
                        bytes.extend_from_slice(&chunk);
                    }
                    None => break,
                }
            }
            Ok((status, retry_after, bytes))
        };
        let (status, retry_after, bytes) = tokio::select! {
            biased;
            _ = cancelled(signal) => return Err(AttemptOutcome::Cancelled),
            result = sending => result?,
        };
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                Value::String(String::from_utf8_lossy(&bytes).into_owned())
            })
        };
        Ok((status, retry_after, value))
    }
}

enum AttemptOutcome {
    Transport(ApiError),
    Cancelled,
    TooLarge,
}

impl AttemptOutcome {
    fn transport(error: reqwest::Error) -> Self {
        // The vendor message may name the key; the cleaned
        // text is what leaves (E4).
        AttemptOutcome::Transport(ApiError::new(None, redact_text(&error.to_string())))
    }
}

async fn cancelled(signal: &CancelSignal) {
    while !signal.is_cancelled() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn remaining_limit(deadline: Option<Instant>) -> Duration {
    match deadline {
        Some(end) => {
            let remaining = end.saturating_duration_since(Instant::now());
            // A caller with no time left still gets a brief
            // chance to fail fast through the transport.
            remaining.min(CALL_LIMIT).max(Duration::from_millis(1))
        }
        None => CALL_LIMIT,
    }
}

fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 409 | 429) || status >= 500
}

fn retry_wait(attempt: u32, retry_after: Option<Duration>) -> Duration {
    match retry_after {
        Some(wait) => wait.min(Duration::from_secs(60)),
        None => RETRY_WAITS[attempt as usize],
    }
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    let seconds: u64 = raw.trim().parse().ok()?;
    Some(Duration::from_secs(seconds))
}

/// Build the error shape the classifiers read: status,
/// message, and the detail object (the body's `details`,
/// else its `slug`/`message` pair).
fn error_from_body(status: u16, body: &Value) -> ApiError {
    let message = body
        .get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            body.get("error")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("provider answered HTTP {status}"));
    let details = body.get("details").cloned().or_else(|| {
        let slug = body.get("slug");
        if slug.is_some() || body.get("message").is_some() {
            let mut detail = serde_json::Map::new();
            if let Some(slug) = slug {
                detail.insert("slug".to_string(), slug.clone());
            }
            if let Some(message) = body.get("message") {
                detail.insert("message".to_string(), message.clone());
            }
            Some(Value::Object(detail))
        } else {
            None
        }
    });
    ApiError {
        status: Some(status),
        message: redact_text(&message),
        details,
    }
}

fn append_query(url: &str, query: &[(String, String)]) -> String {
    if query.is_empty() {
        return url.to_string();
    }
    let mut out = String::from(url);
    out.push('?');
    for (index, (key, value)) in query.iter().enumerate() {
        if index > 0 {
            out.push('&');
        }
        out.push_str(&percent_encode(key));
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b',' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// `a, b` query joining (one value per list parameter).
pub fn joined(values: &[String]) -> String {
    values.join(",")
}
