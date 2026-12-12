//! Port of `packages/logging/src/axiom.ts`, `axiom-sink.ts` and
//! `bounded-event.ts`. The TS sink delegates batching to the Axiom SDK;
//! here the batch is a pure builder ([`build_ingest_request`]) and the
//! network call sits behind [`AxiomTransport`], so a configured install
//! flushes over HTTP while tests stay offline.
//!
//! Recorded deviation: TS measures string/event sizes in UTF-16 code
//! units; this port counts Unicode scalar values (`chars`) for string
//! caps and bytes for the serialized event cap, which only differs on
//! lines heavy in astral-plane characters.

use std::sync::Mutex;

use serde_json::{Map, Value};

/// TS `MAX_LOG_STRING_CHARS` (bounded-event.ts).
pub const MAX_LOG_STRING_CHARS: usize = 16_384;
/// TS `MAX_LOG_EVENT_CHARS` (bounded-event.ts).
pub const MAX_LOG_EVENT_CHARS: usize = 262_144;
const TRUNCATED_MARKER_CHARS: usize = 32;
const STAND_IN_KEY_CHARS: usize = 128;
const ESSENTIAL_FIELDS: &[&str] = &[
    "timestamp",
    "level",
    "message",
    "service.name",
    "error.name",
];
/// TS stand-in field name for the token env var (exported for callers/tests).
pub const AXIOM_TOKEN_ENV: &str = "AXIOM_TOKEN";
const AXIOM_DATASET_ENV: &str = "AXIOM_DATASET";
const AXIOM_EDGE_ENV: &str = "AXIOM_EDGE";
const AXIOM_EDGE_URL_ENV: &str = "AXIOM_EDGE_URL";

/// Resolved Axiom ingest config. `Err(String)` from
/// [`axiom_config_from_env`] carries the exact TS warning text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxiomConfig {
    pub token: String,
    pub dataset: String,
    pub edge: Option<String>,
    pub edge_url: Option<String>,
}

fn present(get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// TS `createAxiomSinkFromEnv` resolution (minus the SDK load): both
/// token and dataset are required; a partial config or a bad edge
/// yields the TS warning string.
pub fn axiom_config_from_env(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<AxiomConfig>, String> {
    let token = present(get, AXIOM_TOKEN_ENV);
    let dataset = present(get, AXIOM_DATASET_ENV);
    let edge = present(get, AXIOM_EDGE_ENV);
    let edge_url = present(get, AXIOM_EDGE_URL_ENV);
    let partial = token.is_some() || dataset.is_some() || edge.is_some() || edge_url.is_some();
    match (token, dataset) {
        (Some(token), Some(dataset)) => {
            let (edge, edge_url) = resolve_axiom_edge(edge, edge_url)?;
            Ok(Some(AxiomConfig {
                token,
                dataset,
                edge,
                edge_url,
            }))
        }
        _ if partial => Err(
            "Axiom logging is disabled; AXIOM_TOKEN and AXIOM_DATASET must both be set."
                .to_string(),
        ),
        _ => Ok(None),
    }
}

/// TS `EDGE_HOST`: a hostname with at least one dot; labels do not
/// start or end with a hyphen. Case-insensitive like the TS regex.
fn is_edge_hostname(edge: &str) -> bool {
    if edge.contains("://") || edge.contains('/') || edge.contains('@') {
        return false;
    }
    let labels: Vec<&str> = edge.split('.').collect();
    labels.len() >= 2
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

fn resolve_axiom_edge(
    edge: Option<String>,
    edge_url: Option<String>,
) -> Result<(Option<String>, Option<String>), String> {
    if let Some(url) = edge_url {
        // Manual equivalent of the TS URL checks (https, no credentials).
        let Some(rest) = url.strip_prefix("https://").or_else(|| {
            if url.len() >= 8 && url[..8].eq_ignore_ascii_case("https://") {
                Some(&url[8..])
            } else {
                None
            }
        }) else {
            // Distinguish "not a URL at all" only loosely: TS reports the
            // https warning for a parseable non-https URL; anything else
            // without an https scheme gets the same guidance shape.
            return Err("Axiom logging is disabled; AXIOM_EDGE_URL must use https.".to_string());
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return Err(
                "Axiom logging is disabled; AXIOM_EDGE_URL must not include credentials."
                    .to_string(),
            );
        }
        if authority.is_empty() {
            return Err(
                "Axiom logging is disabled; AXIOM_EDGE_URL is not a valid URL.".to_string(),
            );
        }
        let trimmed = url.strip_suffix('/').unwrap_or(&url).to_string();
        return Ok((None, Some(trimmed)));
    }
    if let Some(edge) = edge {
        if !is_edge_hostname(&edge) {
            return Err(
                "Axiom logging is disabled; AXIOM_EDGE must be a hostname such as \
                 eu-central-1.aws.edge.axiom.co."
                    .to_string(),
            );
        }
        return Ok((Some(edge), None));
    }
    Ok((None, None))
}

/// TS `cap`: at most `limit` characters, the `… [N characters]` note included.
fn cap(value: &str, limit: usize) -> String {
    let count = value.chars().count();
    if count <= limit {
        return value.to_string();
    }
    let note = format!("… [{count} characters]");
    let keep = limit.saturating_sub(note.chars().count());
    let head: String = value.chars().take(keep).collect();
    format!("{head}{note}")
}

/// Recursively cap long strings (TS stringifier replacer), flagging truncation.
fn cap_value(value: &Value, truncated: &mut bool) -> Value {
    match value {
        Value::String(s) if s.chars().count() > MAX_LOG_STRING_CHARS => {
            *truncated = true;
            Value::String(cap(s, MAX_LOG_STRING_CHARS))
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| cap_value(v, truncated)).collect())
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), cap_value(v, truncated)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn is_essential(key: &str) -> bool {
    ESSENTIAL_FIELDS.contains(&key) || key.ends_with(".id")
}

struct StandInLimits {
    max_fields: usize,
    string_chars: usize,
    essential_only: bool,
}

/// TS `plainFields`: scalars only, keys capped, capped length included.
fn plain_fields(fields: &[(String, Value)], limits: &StandInLimits) -> Vec<(String, Value)> {
    let mut kept: Vec<(String, Value)> = Vec::new();
    for (field, value) in fields {
        if kept.len() >= limits.max_fields {
            break;
        }
        let key = cap(field, STAND_IN_KEY_CHARS);
        if limits.essential_only && !is_essential(&key) {
            continue;
        }
        if kept.iter().any(|(k, _)| k == &key) {
            continue;
        }
        let value = match value {
            Value::String(s) => Value::String(cap(s, limits.string_chars)),
            Value::Number(n) => Value::Number(n.clone()),
            Value::Bool(b) => Value::Bool(*b),
            _ => continue,
        };
        kept.push((key, value));
    }
    kept
}

/// TS `standIn`: error name/message and identifiers first, flag last.
fn stand_in(event: &Map<String, Value>, flag: &str) -> Map<String, Value> {
    let mut fields: Vec<(String, Value)> = Vec::new();
    if let Some(error) = event.get("error").and_then(Value::as_object) {
        if let Some(name) = error.get("name").and_then(Value::as_str) {
            fields.push(("error.name".to_string(), Value::String(name.to_string())));
        }
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            fields.push((
                "error.message".to_string(),
                Value::String(message.to_string()),
            ));
        }
    }
    let mut rest: Vec<(String, Value)> = Vec::new();
    for (key, value) in event {
        if is_essential(key) {
            fields.push((key.clone(), value.clone()));
        } else {
            rest.push((key.clone(), value.clone()));
        }
    }
    fields.extend(rest);
    let build = |limits: &StandInLimits| -> Map<String, Value> {
        let mut map: Map<String, Value> = plain_fields(&fields, limits).into_iter().collect();
        map.insert(flag.to_string(), Value::Bool(true));
        map
    };
    let kept = build(&StandInLimits {
        max_fields: 64,
        string_chars: 1_024,
        essential_only: false,
    });
    let fits = serde_json::to_string(&Value::Object(kept.clone()))
        .map(|s| s.len() <= MAX_LOG_EVENT_CHARS)
        .unwrap_or(false);
    if fits {
        kept
    } else {
        build(&StandInLimits {
            max_fields: 16,
            string_chars: 256,
            essential_only: true,
        })
    }
}

/// TS `boundLogEvent`: the line as plain data, string-capped, with an
/// oversized/unserializable stand-in so one huge line cannot lose a batch.
pub fn bound_log_event(event: &Map<String, Value>) -> Map<String, Value> {
    let mut truncated = false;
    let capped = cap_value(&Value::Object(event.clone()), &mut truncated);
    let Ok(json) = serde_json::to_string(&capped) else {
        return stand_in(event, "log.unserializable");
    };
    if json.len() > MAX_LOG_EVENT_CHARS - TRUNCATED_MARKER_CHARS {
        return stand_in(event, "log.oversized");
    }
    let Ok(Value::Object(mut line)) = serde_json::from_str::<Value>(&json) else {
        return stand_in(event, "log.unserializable");
    };
    if truncated {
        line.insert("log.truncated".to_string(), Value::Bool(true));
    }
    line
}

/// One fully-built Axiom ingest request: URL, NDJSON body, auth header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxiomIngestRequest {
    pub dataset: String,
    pub url: String,
    pub authorization: String,
    pub content_type: String,
    pub body: String,
}

fn percent_encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// TS SDK ingest target: edge URL wins, then edge host, then the
/// default `api.axiom.co` host (`{base}/v1/datasets/{dataset}/ingest`).
pub fn ingest_url(config: &AxiomConfig) -> String {
    let base = if let Some(edge_url) = &config.edge_url {
        edge_url.trim_end_matches('/').to_string()
    } else if let Some(edge) = &config.edge {
        format!("https://{edge}")
    } else {
        "https://api.axiom.co".to_string()
    };
    format!(
        "{base}/v1/datasets/{}/ingest",
        percent_encode_segment(&config.dataset)
    )
}

/// NDJSON batch body: one bound event per line, as the Axiom ingest
/// endpoint (and the TS SDK) accepts. Serialization of a `Value` map
/// cannot fail here; an unserializable entry becomes an empty object
/// rather than losing the batch (TS stand-in parity lives in
/// [`bound_log_event`], applied by [`AxiomSink::write`]).
pub fn build_axiom_batch_body(events: &[Map<String, Value>]) -> String {
    events
        .iter()
        .map(|event| serde_json::to_string(&Value::Object(event.clone())).unwrap_or_default())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Pure batch builder: bound events in, one ingest request out.
pub fn build_ingest_request(
    config: &AxiomConfig,
    events: &[Map<String, Value>],
) -> AxiomIngestRequest {
    AxiomIngestRequest {
        dataset: config.dataset.clone(),
        url: ingest_url(config),
        authorization: format!("Bearer {}", config.token),
        content_type: "application/x-ndjson".to_string(),
        body: build_axiom_batch_body(events),
    }
}

/// Flush seam: production sends the built request over HTTP; tests
/// record it. Implementations must not panic on transport failure.
pub trait AxiomTransport: Send + Sync {
    fn send(&self, request: &AxiomIngestRequest) -> Result<(), String>;
}

/// Default transport: drops the batch (no HTTP client loaded).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAxiomTransport;

impl AxiomTransport for NoopAxiomTransport {
    fn send(&self, _request: &AxiomIngestRequest) -> Result<(), String> {
        Ok(())
    }
}

/// Test transport capturing every built request.
#[derive(Debug, Default)]
pub struct RecordingAxiomTransport {
    pub requests: Mutex<Vec<AxiomIngestRequest>>,
}

impl RecordingAxiomTransport {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn bodies(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.body.clone())
            .collect()
    }
}

impl AxiomTransport for RecordingAxiomTransport {
    fn send(&self, request: &AxiomIngestRequest) -> Result<(), String> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(())
    }
}

#[cfg(feature = "axiom-reqwest")]
/// Blocking-reqwest transport. Compiled only with `axiom-reqwest`, so
/// default installs never load an HTTP client (TS lazy-SDK parity).
pub struct ReqwestAxiomTransport {
    client: reqwest::blocking::Client,
}

#[cfg(feature = "axiom-reqwest")]
impl ReqwestAxiomTransport {
    pub fn new() -> Result<Self, String> {
        reqwest::blocking::Client::builder()
            .build()
            .map(|client| Self { client })
            .map_err(|e| format!("Axiom HTTP client failed to build: {e}"))
    }
}

#[cfg(feature = "axiom-reqwest")]
impl Default for ReqwestAxiomTransport {
    fn default() -> Self {
        Self::new().expect("blocking reqwest client builds with rustls")
    }
}

#[cfg(feature = "axiom-reqwest")]
impl AxiomTransport for ReqwestAxiomTransport {
    fn send(&self, request: &AxiomIngestRequest) -> Result<(), String> {
        let response = self
            .client
            .post(&request.url)
            .header(reqwest::header::AUTHORIZATION, &request.authorization)
            .header(reqwest::header::CONTENT_TYPE, &request.content_type)
            .body(request.body.clone())
            .send()
            .map_err(|e| format!("Axiom ingest failed: {e}"))?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("Axiom ingest returned HTTP {}", response.status()))
        }
    }
}

/// Buffered Axiom sink: [`AxiomSink::write`] bounds and buffers one
/// event (TS `guardedWrite` + `boundLogEvent`), [`AxiomSink::flush_with`]
/// sends the batch through a transport (TS `guardedFlush`).
#[derive(Debug)]
pub struct AxiomSink {
    config: AxiomConfig,
    buffer: Mutex<Vec<Map<String, Value>>>,
}

impl AxiomSink {
    pub fn new(config: AxiomConfig) -> Self {
        Self {
            config,
            buffer: Mutex::new(Vec::new()),
        }
    }
    pub fn config(&self) -> &AxiomConfig {
        &self.config
    }
    pub fn pending(&self) -> usize {
        self.buffer.lock().unwrap().len()
    }
    pub fn write(&self, event: &Map<String, Value>) {
        let bound = bound_log_event(event);
        self.buffer.lock().unwrap().push(bound);
    }
    /// Drain the buffer as one NDJSON batch. An empty buffer sends nothing.
    /// On transport error the batch is dropped (events were already
    /// bounded copies) and the error is returned to the caller.
    pub fn flush_with(&self, transport: &dyn AxiomTransport) -> Result<(), String> {
        let events: Vec<Map<String, Value>> = std::mem::take(&mut *self.buffer.lock().unwrap());
        if events.is_empty() {
            return Ok(());
        }
        let request = build_ingest_request(&self.config, &events);
        transport.send(&request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn config() -> AxiomConfig {
        AxiomConfig {
            token: "tok".to_string(),
            dataset: "rakazo-logs".to_string(),
            edge: None,
            edge_url: None,
        }
    }

    #[test]
    fn env_requires_token_and_dataset_together() {
        assert_eq!(axiom_config_from_env(&env(&[])).unwrap(), None);
        let err = axiom_config_from_env(&env(&[("AXIOM_TOKEN", "t")])).unwrap_err();
        assert_eq!(
            err,
            "Axiom logging is disabled; AXIOM_TOKEN and AXIOM_DATASET must both be set."
        );
        assert!(axiom_config_from_env(&env(&[("AXIOM_DATASET", "logs")])).is_err());
        let on = axiom_config_from_env(&env(&[
            ("AXIOM_TOKEN", " t "),
            ("AXIOM_DATASET", " logs "),
            ("AXIOM_EDGE", "eu-central-1.aws.edge.axiom.co"),
            ("AXIOM_EDGE_URL", "https://edge.example/"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(on.token, "t");
        assert_eq!(on.dataset, "logs");
        assert_eq!(on.edge_url.as_deref(), Some("https://edge.example"));
        assert_eq!(on.edge, None, "edge URL wins, as in TS");
    }

    #[test]
    fn env_rejects_non_https_edge_url_credentials_and_bad_edge_host() {
        let http = axiom_config_from_env(&env(&[
            ("AXIOM_TOKEN", "t"),
            ("AXIOM_DATASET", "logs"),
            ("AXIOM_EDGE_URL", "http://edge.example"),
        ]))
        .unwrap_err();
        assert!(http.contains("https"), "{http}");
        let creds = axiom_config_from_env(&env(&[
            ("AXIOM_TOKEN", "t"),
            ("AXIOM_DATASET", "logs"),
            ("AXIOM_EDGE_URL", "https://user:pass@edge.example"),
        ]))
        .unwrap_err();
        assert!(creds.contains("credentials"), "{creds}");
        let bad_host = axiom_config_from_env(&env(&[
            ("AXIOM_TOKEN", "t"),
            ("AXIOM_DATASET", "logs"),
            ("AXIOM_EDGE", "https://eu-central-1.aws.edge.axiom.co"),
        ]))
        .unwrap_err();
        assert!(bad_host.contains("hostname"), "{bad_host}");
        let nodot = axiom_config_from_env(&env(&[
            ("AXIOM_TOKEN", "t"),
            ("AXIOM_DATASET", "logs"),
            ("AXIOM_EDGE", "localhost"),
        ]))
        .unwrap_err();
        assert!(nodot.contains("hostname"), "{nodot}");
    }

    #[test]
    fn batch_body_is_ndjson_with_auth_and_ingest_url() {
        let events = vec![
            json!({"message":"hello","service.name":"rakazo-api","request.id":"r1"})
                .as_object()
                .unwrap()
                .clone(),
            json!({"message":"second","level":"warn"})
                .as_object()
                .unwrap()
                .clone(),
        ];
        let req = build_ingest_request(&config(), &events);
        assert_eq!(
            req.url,
            "https://api.axiom.co/v1/datasets/rakazo-logs/ingest"
        );
        assert_eq!(req.authorization, "Bearer tok");
        assert_eq!(req.content_type, "application/x-ndjson");
        let lines: Vec<Value> = req
            .body
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["request.id"], "r1");

        let mut edge = config();
        edge.edge = Some("eu-central-1.aws.edge.axiom.co".to_string());
        assert_eq!(
            ingest_url(&edge),
            "https://eu-central-1.aws.edge.axiom.co/v1/datasets/rakazo-logs/ingest"
        );
        let mut edge_url = config();
        edge_url.edge_url = Some("https://edge.example/base".to_string());
        assert_eq!(
            ingest_url(&edge_url),
            "https://edge.example/base/v1/datasets/rakazo-logs/ingest"
        );
    }

    #[test]
    fn bound_event_caps_long_strings_and_flags_truncation() {
        let event = json!({
            "message": "run.setup_failed",
            "level": "warn",
            "service.name": "rakazo-worker",
            "run.id": "run-a",
            "error": {"name": "Error", "message": "x".repeat(100_000)},
        })
        .as_object()
        .unwrap()
        .clone();
        let bound = bound_log_event(&event);
        assert_eq!(bound["log.truncated"], true);
        let message = bound["error"]["message"].as_str().unwrap();
        assert!(
            message.chars().count() <= MAX_LOG_STRING_CHARS,
            "{}",
            message.chars().count()
        );
        assert!(message.ends_with("characters]"), "{message}");
        assert_eq!(bound["run.id"], "run-a");
    }

    #[test]
    fn bound_event_stands_in_for_oversized_lines_keeping_ids() {
        let mut event = json!({
            "message": "run.setup_failed",
            "level": "warn",
            "service.name": "rakazo-worker",
            "run.id": "run-a",
        })
        .as_object()
        .unwrap()
        .clone();
        for i in 0..200 {
            event.insert(format!("attempt-{i}"), json!("y".repeat(10_000)));
        }
        let bound = bound_log_event(&event);
        assert_eq!(bound["log.oversized"], true);
        assert_eq!(bound["run.id"], "run-a");
        assert!(bound.get("attempts").is_none());
        let encoded = serde_json::to_string(&bound).unwrap();
        assert!(encoded.len() <= MAX_LOG_EVENT_CHARS, "{}", encoded.len());
    }

    #[test]
    fn sink_buffers_bound_events_and_flushes_one_batch() {
        let sink = AxiomSink::new(config());
        let transport = RecordingAxiomTransport::new();
        sink.write(
            &json!({"message":"hello","service.name":"rakazo-api"})
                .as_object()
                .unwrap()
                .clone(),
        );
        sink.write(
            &json!({"message":"bye","service.name":"rakazo-api"})
                .as_object()
                .unwrap()
                .clone(),
        );
        assert_eq!(sink.pending(), 2);
        sink.flush_with(&transport).unwrap();
        assert_eq!(sink.pending(), 0);
        {
            let requests = transport.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert_eq!(requests[0].dataset, "rakazo-logs");
            assert_eq!(requests[0].body.lines().count(), 2);
        }
        // Empty flush sends nothing; noop transport never fails.
        sink.flush_with(&transport).unwrap();
        assert_eq!(transport.requests.lock().unwrap().len(), 1);
        sink.write(&json!({"message":"x"}).as_object().unwrap().clone());
        sink.flush_with(&NoopAxiomTransport).unwrap();
    }
}
