//! TS sources:
//! - `packages/adapters/src/runtime/pi/usage/pi-telemetry.ts` (run span
//!   `rakazo.agent.run`, endpoint gate on `OTEL_EXPORTER_OTLP_ENDPOINT`)
//! - `packages/adapters/src/runtime/pi/usage/pi-usage.ts` (`pi.ai.request`)
//! - `packages/adapters/src/runtime/pi/tools/pi-runtime-tools.ts`
//!   (`pi.agent.tool`)
//! - `packages/adapters/src/runtime/pi/usage/pi-telemetry-otel.ts`
//!   (attribute allowlist; OTLP exporter behind the endpoint env var)
//!
//! Consent model: telemetry is generic and operator-configured,
//! never hardcoded to a fixed destination. Nothing leaves the
//! process unless the operator sets `OTEL_EXPORTER_OTLP_ENDPOINT`
//! (the TS gate); with it unset the exporter is a no-op and no span
//! is ever sent anywhere. When set, spans go to that operator-chosen
//! OTLP/HTTP endpoint only. Attributes are allowlist-sanitized
//! ([`sanitize_span_attributes`], content off) before export.

use std::sync::Arc;

/// TS `withPiTelemetrySpan("rakazo.agent.run", …)` (pi-telemetry.ts).
pub const SPAN_NAME_AGENT_RUN: &str = "rakazo.agent.run";
/// TS span opened per Pi model request (pi-usage.ts).
pub const SPAN_NAME_PI_AI_REQUEST: &str = "pi.ai.request";
/// TS span opened per Pi tool call (pi-runtime-tools.ts).
pub const SPAN_NAME_PI_AGENT_TOOL: &str = "pi.agent.tool";

/// Standard OTLP endpoint env var. TS gates all tracing on it being
/// non-blank (`pi-telemetry.ts` returns the work untraced without it).
pub const OTEL_ENDPOINT_ENV: &str = "OTEL_EXPORTER_OTLP_ENDPOINT";

/// TS `safeAttributes` allowlist (pi-telemetry-otel.ts): metadata that
/// may leave the process on a span. Unknown attributes stay private.
pub const SAFE_ATTRIBUTES: &[&str] = &[
    "rakazo.bot.id",
    "rakazo.run.id",
    "rakazo.routine.id",
    "pi.ai.operation",
    "pi.ai.provider",
    "pi.ai.model",
    "pi.ai.api",
    "pi.ai.streaming",
    "pi.ai.response.stop_reason",
    "pi.ai.usage.input_tokens",
    "pi.ai.usage.output_tokens",
    "pi.ai.usage.cache_read_tokens",
    "pi.ai.usage.cache_write_tokens",
    "pi.ai.usage.reasoning_tokens",
    "pi.ai.usage.total_tokens",
    "pi.ai.usage.cost",
    "pi.agent.tool.name",
    "pi.agent.tool.success",
];

/// TS `contentAttributes`: prompt/response/tool payloads, exported
/// only when content capture is explicitly on.
pub const CONTENT_ATTRIBUTES: &[&str] = &[
    "pi.ai.prompt",
    "pi.ai.response",
    "pi.agent.tool.arguments",
    "pi.agent.tool.result",
];

/// One span attribute value (the subset the Pi spans set).
#[derive(Debug, Clone, PartialEq)]
pub enum SpanAttr {
    Str(String),
    Bool(bool),
    I64(i64),
    F64(f64),
}

/// A finished span handed to a [`SpanExporter`].
#[derive(Debug, Clone, PartialEq)]
pub struct SpanRecord {
    pub name: String,
    pub attributes: Vec<(String, SpanAttr)>,
    pub start_unix_nano: u64,
    pub end_unix_nano: u64,
}

impl SpanRecord {
    pub fn new(name: impl Into<String>, attributes: Vec<(String, SpanAttr)>) -> Self {
        let now = unix_nano_now();
        Self {
            name: name.into(),
            attributes,
            start_unix_nano: now,
            end_unix_nano: now,
        }
    }

    pub fn started(mut self, start_unix_nano: u64) -> Self {
        self.start_unix_nano = start_unix_nano;
        self.end_unix_nano = unix_nano_now().max(start_unix_nano);
        self
    }
}

pub(crate) fn unix_nano_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.as_nanos()).min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// Exporter seam: the real OTLP exporter implements this in a later
/// wave; the default is [`NoopSpanExporter`].
pub trait SpanExporter: Send + Sync {
    fn export_span(&self, span: &SpanRecord);
    fn flush(&self) {}
    fn shutdown(&self) {}
}

/// Drops every span. The Wave-8 default, with or without an endpoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSpanExporter;

impl SpanExporter for NoopSpanExporter {
    fn export_span(&self, _span: &SpanRecord) {}
}

/// Standard OTLP headers env var (`key=value` pairs, comma-separated).
pub const OTEL_HEADERS_ENV: &str = "OTEL_EXPORTER_OTLP_HEADERS";

/// Resolved OTLP endpoint config. `endpoint: None` mirrors the TS
/// untraced path (env unset, blank, or not an http(s) URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtelConfig {
    pub endpoint: Option<String>,
    pub headers: Vec<(String, String)>,
}

impl OtelConfig {
    pub fn from_env() -> Self {
        Self::from_get(&|key| std::env::var(key).ok())
    }

    pub fn from_get(get: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            endpoint: get(OTEL_ENDPOINT_ENV).and_then(|raw| parse_otlp_endpoint(&raw)),
            headers: get(OTEL_HEADERS_ENV)
                .map(|raw| parse_otlp_headers(&raw))
                .unwrap_or_default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.endpoint.is_some()
    }
}

fn parse_otlp_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            let key = key.trim();
            if key.is_empty() {
                return None;
            }
            Some((key.to_string(), value.trim().to_string()))
        })
        .collect()
}

/// Resolve the traces URL for an endpoint: standard OTLP exporter
/// semantics keep an explicit `/v1/traces` path and otherwise append
/// it to the operator-configured base.
pub fn traces_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    if trimmed.ends_with("/v1/traces") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1/traces")
    }
}

/// Parse an OTLP endpoint: trimmed, `http://` or `https://`, non-empty
/// host, no whitespace. A trailing path (e.g. `/v1/traces`) is kept,
/// matching the standard exporter env semantics.
pub fn parse_otlp_endpoint(raw: &str) -> Option<String> {
    let value = raw.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return None;
    }
    let rest = value
        .strip_prefix("http://")
        .or_else(|| value.strip_prefix("https://"))?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(value.to_string())
}

/// The exporter for this process: a real OTLP/HTTP exporter when the
/// operator configured an endpoint, otherwise the no-op exporter.
/// Nothing is ever sent to a destination the operator did not choose
/// via `OTEL_EXPORTER_OTLP_ENDPOINT`.
pub fn default_span_exporter(config: &OtelConfig) -> Arc<dyn SpanExporter> {
    match &config.endpoint {
        Some(endpoint) => Arc::new(OtlpHttpExporter::new(
            endpoint.clone(),
            config.headers.clone(),
        )),
        None => Arc::new(NoopSpanExporter),
    }
}

/// Generic OTLP/HTTP exporter: buffers allowlist-sanitized spans and
/// POSTs OTLP/JSON batches to the operator-configured endpoint.
/// Best-effort by design: export failures are logged and dropped,
/// never propagated into run handling (mirrors the TS bridge, where
/// invalid telemetry config must not fail a run).
pub struct OtlpHttpExporter {
    url: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
    queue: std::sync::Mutex<std::collections::VecDeque<SpanRecord>>,
    senders: std::sync::Mutex<Vec<std::thread::JoinHandle<()>>>,
    dropped: std::sync::atomic::AtomicU64,
}

const QUEUE_CAP: usize = 4096;
const FLUSH_AT: usize = 16;

impl OtlpHttpExporter {
    pub fn new(endpoint: String, headers: Vec<(String, String)>) -> Self {
        Self {
            url: traces_url(&endpoint),
            headers,
            client: reqwest::Client::new(),
            queue: std::sync::Mutex::new(std::collections::VecDeque::new()),
            senders: std::sync::Mutex::new(Vec::new()),
            dropped: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn dropped_spans(&self) -> u64 {
        self.dropped.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn spawn_send(&self, spans: Vec<SpanRecord>) {
        if spans.is_empty() {
            return;
        }
        let client = self.client.clone();
        let url = self.url.clone();
        let headers = self.headers.clone();
        let handle = std::thread::spawn(move || {
            let payload = otlp_payload(&spans, "rakazo-worker");
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(err) => {
                    tracing::warn!(%err, "OTLP telemetry runtime unavailable; dropping batch");
                    return;
                }
            };
            let result = runtime.block_on(async {
                let mut request = client
                    .post(&url)
                    .header("content-type", "application/json")
                    .timeout(std::time::Duration::from_secs(3))
                    .json(&payload);
                for (key, value) in &headers {
                    request = request.header(key, value);
                }
                request.send().await
            });
            match result {
                Ok(resp) if resp.status().is_success() => {}
                Ok(resp) => {
                    tracing::warn!(status = %resp.status(), "OTLP telemetry export rejected; dropping batch");
                }
                Err(err) => {
                    tracing::warn!(%err, "OTLP telemetry export failed; dropping batch");
                }
            }
        });
        if let Ok(mut senders) = self.senders.lock() {
            senders.push(handle);
            senders.retain(|h| !h.is_finished());
        }
    }
}

impl SpanExporter for OtlpHttpExporter {
    fn export_span(&self, span: &SpanRecord) {
        let sanitized = SpanRecord {
            name: span.name.clone(),
            attributes: sanitize_span_attributes(&span.attributes, false),
            start_unix_nano: span.start_unix_nano,
            end_unix_nano: span.end_unix_nano,
        };
        let should_flush = match self.queue.lock() {
            Ok(mut queue) => {
                if queue.len() >= QUEUE_CAP {
                    self.dropped
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return;
                }
                queue.push_back(sanitized);
                queue.len() >= FLUSH_AT
            }
            Err(_) => return,
        };
        if should_flush {
            self.flush();
        }
    }

    fn flush(&self) {
        let spans: Vec<SpanRecord> = match self.queue.lock() {
            Ok(mut queue) => queue.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        self.spawn_send(spans);
    }

    fn shutdown(&self) {
        self.flush();
        let handles: Vec<_> = self
            .senders
            .lock()
            .map(|mut senders| std::mem::take(&mut *senders))
            .unwrap_or_default();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

/// Build the OTLP/JSON payload for a batch of spans (pure, testable).
pub fn otlp_payload(spans: &[SpanRecord], service_name: &str) -> serde_json::Value {
    use serde_json::json;
    let spans_json: Vec<serde_json::Value> = spans
        .iter()
        .enumerate()
        .map(|(index, span)| {
            let attributes: Vec<serde_json::Value> = span
                .attributes
                .iter()
                .map(|(key, value)| {
                    let v = match value {
                        SpanAttr::Str(s) => json!({ "stringValue": s }),
                        SpanAttr::Bool(b) => json!({ "boolValue": b }),
                        SpanAttr::I64(n) => json!({ "intValue": n.to_string() }),
                        SpanAttr::F64(f) => json!({ "doubleValue": f }),
                    };
                    json!({ "key": key, "value": v })
                })
                .collect();
            json!({
                "traceId": format!("{:032x}", (span.start_unix_nano as u128) << 32 | index as u128),
                "spanId": format!("{:016x}", ((span.start_unix_nano.wrapping_mul(0x9e37_79b9) as u128) << 32) | index as u128),
                "name": span.name,
                "startTimeUnixNano": span.start_unix_nano.to_string(),
                "endTimeUnixNano": span.end_unix_nano.to_string(),
                "attributes": attributes,
            })
        })
        .collect();
    json!({
        "resourceSpans": [{
            "resource": { "attributes": [
                { "key": "service.name", "value": { "stringValue": service_name } },
            ]},
            "scopeSpans": [{ "scope": { "name": "rakazo" }, "spans": spans_json }],
        }],
    })
}

/// TS bridge `attributes(...)`: keep allowlisted metadata always and
/// content attributes only under explicit content capture.
pub fn sanitize_span_attributes(
    attributes: &[(String, SpanAttr)],
    capture_content: bool,
) -> Vec<(String, SpanAttr)> {
    attributes
        .iter()
        .filter(|(key, _)| {
            SAFE_ATTRIBUTES.contains(&key.as_str())
                || (capture_content && CONTENT_ATTRIBUTES.contains(&key.as_str()))
        })
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn span_names_match_ts_literals() {
        assert_eq!(SPAN_NAME_AGENT_RUN, "rakazo.agent.run");
        assert_eq!(SPAN_NAME_PI_AI_REQUEST, "pi.ai.request");
        assert_eq!(SPAN_NAME_PI_AGENT_TOOL, "pi.agent.tool");
        assert_eq!(OTEL_ENDPOINT_ENV, "OTEL_EXPORTER_OTLP_ENDPOINT");
    }

    #[test]
    fn endpoint_parse_matches_ts_gate() {
        // Unset/blank: TS runs untraced.
        assert_eq!(OtelConfig::from_get(&env(&[])).endpoint, None);
        assert!(!OtelConfig::from_get(&env(&[(OTEL_ENDPOINT_ENV, "  ")])).enabled());
        // Trimmed http/https endpoints are kept verbatim.
        let http = OtelConfig::from_get(&env(&[(OTEL_ENDPOINT_ENV, " http://collector:4318 ")]));
        assert_eq!(http.endpoint.as_deref(), Some("http://collector:4318"));
        let with_path = parse_otlp_endpoint("https://collector.example.test:4318/v1/traces");
        assert_eq!(
            with_path.as_deref(),
            Some("https://collector.example.test:4318/v1/traces")
        );
        // Anything else is treated as unset rather than failing boot.
        for bad in [
            "collector:4318",
            "ftp://collector:4318",
            "http://",
            "http://a b",
        ] {
            assert_eq!(parse_otlp_endpoint(bad), None, "{bad}");
        }
    }

    #[test]
    fn unconfigured_exporter_is_noop_and_never_sends() {
        // No endpoint configured by the operator: the consent gate
        // stays closed and every span is dropped locally.
        let config = OtelConfig::from_get(&env(&[]));
        let exporter = default_span_exporter(&config);
        exporter.export_span(&SpanRecord::new(
            SPAN_NAME_AGENT_RUN,
            vec![("rakazo.run.id".to_string(), SpanAttr::Str("r1".to_string()))],
        ));
        exporter.flush();
        exporter.shutdown();
    }

    #[test]
    fn traces_url_resolution() {
        assert_eq!(
            traces_url("http://collector:4318"),
            "http://collector:4318/v1/traces"
        );
        assert_eq!(
            traces_url("http://collector:4318/"),
            "http://collector:4318/v1/traces"
        );
        assert_eq!(
            traces_url("http://collector:4318/v1/traces"),
            "http://collector:4318/v1/traces"
        );
    }

    #[test]
    fn otlp_payload_shape_and_attribute_encoding() {
        let spans = vec![SpanRecord {
            name: SPAN_NAME_PI_AI_REQUEST.to_string(),
            attributes: vec![
                (
                    "pi.ai.provider".to_string(),
                    SpanAttr::Str("openai".to_string()),
                ),
                ("pi.ai.usage.total_tokens".to_string(), SpanAttr::I64(42)),
                ("pi.ai.usage.cost".to_string(), SpanAttr::F64(0.5)),
                ("pi.agent.tool.success".to_string(), SpanAttr::Bool(true)),
            ],
            start_unix_nano: 100,
            end_unix_nano: 250,
        }];
        let payload = otlp_payload(&spans, "test-service");
        let span = &payload["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(span["name"], "pi.ai.request");
        assert_eq!(span["startTimeUnixNano"], "100");
        assert_eq!(span["endTimeUnixNano"], "250");
        let attrs = span["attributes"].as_array().unwrap();
        assert_eq!(attrs[0]["value"]["stringValue"], "openai");
        assert_eq!(attrs[1]["value"]["intValue"], "42");
        assert_eq!(attrs[2]["value"]["doubleValue"], 0.5);
        assert_eq!(attrs[3]["value"]["boolValue"], true);
        assert_eq!(
            payload["resourceSpans"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            "test-service"
        );
    }

    #[test]
    fn otlp_exporter_posts_sanitized_batch_to_configured_endpoint() {
        // Local stub collector: accepts one HTTP request and records it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(e) => panic!("accept: {e}"),
                }
            };
            use std::io::{Read, Write};
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read headers, then body per content-length.
            let mut header_end = None;
            while header_end.is_none() {
                let n = stream.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
                header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
            }
            let text = String::from_utf8_lossy(&buf).to_string();
            let content_length: usize = text
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .map(|v| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0);
            if let Some(he) = header_end {
                let body_start = he + 4;
                while buf.len() < body_start + content_length {
                    let n = stream.read(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                }
            }
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
            String::from_utf8_lossy(&buf).to_string()
        });
        let exporter = OtlpHttpExporter::new(format!("http://127.0.0.1:{port}"), vec![]);
        exporter.export_span(&SpanRecord::new(
            SPAN_NAME_AGENT_RUN,
            vec![
                ("rakazo.run.id".to_string(), SpanAttr::Str("r1".to_string())),
                (
                    "pi.ai.prompt".to_string(),
                    SpanAttr::Str("secret".to_string()),
                ),
            ],
        ));
        exporter.flush();
        exporter.shutdown();
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /v1/traces"), "{request}");
        assert!(request.contains("rakazo.agent.run"), "{request}");
        assert!(request.contains("rakazo.run.id"), "{request}");
        assert!(
            !request.contains("secret"),
            "content attrs must be sanitized out: {request}"
        );
        assert_eq!(exporter.dropped_spans(), 0);
    }

    #[test]
    fn attribute_allowlist_drops_private_and_content_by_default() {
        let attributes = vec![
            ("rakazo.run.id".to_string(), SpanAttr::Str("r1".to_string())),
            ("pi.ai.usage.total_tokens".to_string(), SpanAttr::I64(42)),
            (
                "pi.ai.prompt".to_string(),
                SpanAttr::Str("secret prompt".to_string()),
            ),
            (
                "pi.agent.tool.arguments".to_string(),
                SpanAttr::Str("secret args".to_string()),
            ),
            ("unknown.future".to_string(), SpanAttr::Bool(true)),
        ];
        let kept = sanitize_span_attributes(&attributes, false);
        let keys: Vec<&str> = kept.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["rakazo.run.id", "pi.ai.usage.total_tokens"]);
        let with_content = sanitize_span_attributes(&attributes, true);
        let keys: Vec<&str> = with_content.iter().map(|(k, _)| k.as_str()).collect();
        assert!(keys.contains(&"pi.ai.prompt"), "{keys:?}");
        assert!(keys.contains(&"pi.agent.tool.arguments"), "{keys:?}");
        assert!(!keys.contains(&"unknown.future"), "{keys:?}");
    }
}
