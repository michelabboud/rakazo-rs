//! Port of `packages/logging/src/sentry.ts`, `monitoring.ts` and
//! `pseudonym.ts` (plus `errorSummary` from `serialize-error.ts`).
//! The TS sink delegates transport and event shaping to the Sentry SDK;
//! here the envelope is a pure builder over a `serde_json` event map
//! (the TS `LogEvent` shape) so every redaction/tag/user rule is
//! testable offline. Only error-level events are reported.

use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::redact_sensitive_text;

type HmacSha256 = Hmac<Sha256>;

/// TS `CORRELATION_TAG_KEYS` (monitoring.ts): also the collector tags.
pub const CORRELATION_TAG_KEYS: &[&str] = &[
    "request.id",
    "trace.id",
    "job.id",
    "run.id",
    "space.id",
    "thread.id",
    "bot.id",
    "computer.id",
    "routine.id",
    "skill.id",
    "connector.id",
];
/// TS `TAG_KEYS`: correlation tags plus the failing model.
const TAG_KEYS: &[&str] = &[
    "request.id",
    "trace.id",
    "job.id",
    "run.id",
    "space.id",
    "thread.id",
    "bot.id",
    "computer.id",
    "routine.id",
    "skill.id",
    "connector.id",
    "model.provider",
    "model.id",
];

/// TS `monitoringUserId` (pseudonym.ts): HMAC-SHA256 hex over
/// `monitoring-user:{user_id}`, stable per secret, distinct from the
/// analytics id made with the same secret.
pub fn monitoring_user_id(secret: &str, user_id: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts any key");
    mac.update(format!("monitoring-user:{user_id}").as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// TS `isMonitoringUserId`: exactly 64 lowercase hex chars.
pub fn is_monitoring_user_id(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// TS `monitoringPseudonymSecret`: `ANALYTICS_PSEUDONYM_SECRET`, trimmed.
/// Unset means reports carry no user.
pub fn monitoring_pseudonym_secret(get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    get("ANALYTICS_PSEUDONYM_SECRET")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// TS `scrubMonitoringText` is `redactSensitiveText`.
pub fn scrub_monitoring_text(value: &str) -> String {
    redact_sensitive_text(value)
}

/// TS `stripMonitoringUrl`: drop query/fragment, then scrub.
pub fn strip_monitoring_url(value: &str) -> String {
    let path = value.split(['?', '#']).next().unwrap_or("");
    scrub_monitoring_text(path)
}

/// TS `SentryConfig` (sentry.ts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SentryConfig {
    pub dsn: String,
    pub environment: Option<String>,
    pub release: Option<String>,
    /// Keys the pseudonymous user id; without it reports carry no user.
    pub pseudonym_secret: Option<String>,
}

fn present(get: &dyn Fn(&str) -> Option<String>, key: &str) -> Option<String> {
    get(key)
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn release_from_git_sha(sha: Option<String>) -> Option<String> {
    sha.filter(|value| value != "unknown")
}

/// TS `sentryConfigFromEnv`: `Err(String)` carries the TS warning text.
pub fn sentry_config_from_env(
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<SentryConfig>, String> {
    let Some(dsn) = present(get, "SENTRY_DSN") else {
        return Ok(None);
    };
    if !is_valid_dsn(&dsn) {
        return Err("Error reporting is disabled; SENTRY_DSN is not a valid DSN.".to_string());
    }
    Ok(Some(SentryConfig {
        dsn,
        environment: present(get, "SENTRY_ENVIRONMENT"),
        release: present(get, "SENTRY_RELEASE")
            .or_else(|| release_from_git_sha(present(get, "GIT_SHA"))),
        pseudonym_secret: monitoring_pseudonym_secret(get),
    }))
}

/// Parsed DSN target: the TS `parseDsn` result (apps/api telemetry).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DsnTarget {
    pub public_key: String,
    pub project_id: String,
    pub envelope_url: String,
}

fn is_project_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Manual `https://{publicKey}@{host}[:port]{/prefix}/{projectId}` parse,
/// mirroring TS `parseDsn` (https only, username required, last path
/// segment `[\w-]+`). Returns None for anything else.
pub fn parse_dsn(dsn: &str) -> Option<DsnTarget> {
    let rest = dsn.strip_prefix("https://").or_else(|| {
        if dsn.len() >= 8 && dsn[..8].eq_ignore_ascii_case("https://") {
            Some(&dsn[8..])
        } else {
            None
        }
    })?;
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    let at = authority.rfind('@')?;
    let userinfo = &authority[..at];
    let host = &authority[at + 1..];
    let public_key = userinfo.split(':').next().unwrap_or("");
    if public_key.is_empty() || host.is_empty() {
        return None;
    }
    let clean_path = path.split(['?', '#']).next().unwrap_or("");
    let segments: Vec<&str> = clean_path.split('/').filter(|s| !s.is_empty()).collect();
    let project_id = segments.last().copied()?;
    if !is_project_segment(project_id) {
        return None;
    }
    let prefix = if segments.len() > 1 {
        format!("/{}", segments[..segments.len() - 1].join("/"))
    } else {
        String::new()
    };
    Some(DsnTarget {
        public_key: public_key.to_string(),
        project_id: project_id.to_string(),
        envelope_url: format!("https://{host}{prefix}/api/{project_id}/envelope/"),
    })
}

/// TS `isValidDsn`: https, a username, and a `/[\w-]+$` pathname tail.
pub fn is_valid_dsn(dsn: &str) -> bool {
    parse_dsn(dsn).is_some()
}

/// TS `errorSummary` (serialize-error.ts): Prisma invocations are
/// titled by code + model operation; other messages lead with the
/// machine code when it is not already in the summary.
pub fn error_summary(message: &str, code: Option<&str>) -> String {
    let lines: Vec<&str> = message
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let summary = match lines.first().and_then(|line| prisma_invocation_call(line)) {
        Some(call) => {
            let rest = lines[1..].join(" ");
            if rest.is_empty() {
                call
            } else {
                format!("{call}: {rest}")
            }
        }
        None => message.trim_start().to_string(),
    };
    match code {
        Some(code) if !code.is_empty() && !summary.contains(code) => {
            format!("{code} {summary}")
        }
        _ => summary,
    }
}

/// Match ``Invalid `(?:\w+\.)*(\w+\.\w+)()` invocation`` at line start.
fn prisma_invocation_call(line: &str) -> Option<String> {
    let after = line.strip_prefix("Invalid `")?;
    // The call name ends where the closing backtick's "()" does:
    // `prisma.connection.findMany()` invocation.
    let inner = &after[..after.find("()` invocation")?];
    let last_two: Vec<&str> = inner.split('.').collect();
    if last_two.len() < 2 {
        return None;
    }
    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !last_two.iter().all(|part| word(part)) {
        return None;
    }
    Some(format!(
        "{}.{}",
        last_two[last_two.len() - 2],
        last_two[last_two.len() - 1]
    ))
}

fn event_str<'a>(event: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    event.get(key).and_then(Value::as_str)
}

/// TS template-literal value rendering for the report title.
fn title_value(event: &Map<String, Value>, key: &str) -> String {
    match event.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => "undefined".to_string(),
    }
}

/// TS `reportTitle`: a failed request groups by method, route and status.
fn report_title(event: &Map<String, Value>) -> String {
    let message = event_str(event, "message").unwrap_or("");
    if event_str(event, "http.route").is_none() {
        return message.to_string();
    }
    format!(
        "{message} {} {} {}",
        title_value(event, "http.method"),
        title_value(event, "http.route"),
        title_value(event, "http.status")
    )
}

/// One serialized-exception value, cause-chain order handled by the caller.
fn exception_value(error: &Map<String, Value>) -> Value {
    let name = redact_sensitive_text(error.get("name").and_then(Value::as_str).unwrap_or("Error"));
    let raw_message = error.get("message").and_then(Value::as_str).unwrap_or("");
    let code = error.get("code").and_then(Value::as_str);
    let value = error_summary(&redact_sensitive_text(raw_message), code);
    let mut value_obj = Map::new();
    value_obj.insert("type".to_string(), Value::String(name));
    value_obj.insert("value".to_string(), Value::String(value));
    // Frame filenames come from the stack lines after the first (the
    // `Error: message` header line mirrors TS `rebuildError`'s fallback).
    if let Some(stack) = error.get("stack").and_then(Value::as_str) {
        let frames: Vec<Value> = stack
            .lines()
            .skip(1)
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                let mut frame = Map::new();
                frame.insert(
                    "filename".to_string(),
                    Value::String(redact_sensitive_text(line)),
                );
                Value::Object(frame)
            })
            .collect();
        if !frames.is_empty() {
            let mut trace = Map::new();
            trace.insert("frames".to_string(), Value::Array(frames));
            value_obj.insert("stacktrace".to_string(), Value::Object(trace));
        }
    }
    Value::Object(value_obj)
}

/// Cause-first exception values, mirroring the SDK's capture of the
/// rebuilt cause chain (`rebuildError` in TS).
fn exception_values(error: &Map<String, Value>) -> Vec<Value> {
    let mut chain: Vec<&Map<String, Value>> = Vec::new();
    let mut current = Some(error);
    while let Some(err) = current {
        chain.push(err);
        current = err.get("cause").and_then(Value::as_object);
    }
    chain.reverse();
    chain.iter().map(|err| exception_value(err)).collect()
}

/// Build one Sentry envelope (header line, item header, event payload)
/// for an error-level log event, or None when TS would not report it
/// (non-error level, or `error.report == false`).
///
/// `event_id` and `sent_at` (RFC 3339) are caller-supplied so the
/// builder stays pure. The payload carries only what TS `beforeSend`
/// keeps: no request, breadcrumbs, server name or arbitrary extras;
/// the user is the keyed pseudonym or `{ip_address: null}`.
pub fn build_sentry_envelope(
    config: &SentryConfig,
    service: &str,
    event: &Map<String, Value>,
    event_id: &str,
    sent_at: &str,
) -> Option<String> {
    if event_str(event, "level") != Some("error") {
        return None;
    }
    if event.get("error.report") == Some(&Value::Bool(false)) {
        return None;
    }
    let title = redact_sensitive_text(&report_title(event));
    let service_name = event_str(event, "service.name").unwrap_or(service);
    let mut payload = Map::new();
    payload.insert("event_id".to_string(), Value::String(event_id.to_string()));
    payload.insert("level".to_string(), Value::String("error".to_string()));
    if let Some(environment) = &config.environment {
        payload.insert(
            "environment".to_string(),
            Value::String(environment.clone()),
        );
    }
    if let Some(release) = &config.release {
        payload.insert("release".to_string(), Value::String(release.clone()));
    }
    let mut tags = Map::new();
    tags.insert(
        "service".to_string(),
        Value::String(service_name.to_string()),
    );
    for key in TAG_KEYS {
        if let Some(value) = event_str(event, key)
            && !value.is_empty()
            && value.chars().count() <= 200
        {
            tags.insert(key.to_string(), Value::String(redact_sensitive_text(value)));
        }
    }
    payload.insert("tags".to_string(), Value::Object(tags));
    let mut user = Map::new();
    if let Some(secret) = &config.pseudonym_secret
        && let Some(user_id) = event_str(event, "user.id").filter(|v| !v.is_empty())
    {
        user.insert(
            "id".to_string(),
            Value::String(monitoring_user_id(secret, user_id)),
        );
    }
    user.insert("ip_address".to_string(), Value::Null);
    payload.insert("user".to_string(), Value::Object(user));
    let mut extra = Map::new();
    extra.insert("log.message".to_string(), Value::String(title.clone()));
    if let Some(details) = event_str(event, "error.details") {
        extra.insert(
            "error.details".to_string(),
            Value::String(redact_sensitive_text(details)),
        );
    }
    payload.insert("extra".to_string(), Value::Object(extra));
    if let Some(fingerprint) = event.get("error.fingerprint").and_then(Value::as_array)
        && fingerprint.iter().all(Value::is_string)
    {
        let mut parts = vec![Value::String("{{ default }}".to_string())];
        parts.extend(
            fingerprint
                .iter()
                .map(|part| Value::String(redact_sensitive_text(part.as_str().unwrap_or("")))),
        );
        payload.insert("fingerprint".to_string(), Value::Array(parts));
    }
    match event.get("error").and_then(Value::as_object) {
        Some(error) => {
            let mut exception = Map::new();
            exception.insert("values".to_string(), Value::Array(exception_values(error)));
            payload.insert("exception".to_string(), Value::Object(exception));
        }
        None => {
            payload.insert("message".to_string(), Value::String(title));
        }
    }
    let payload_json = serde_json::to_string(&Value::Object(payload)).ok()?;
    let mut header = Map::new();
    header.insert("event_id".to_string(), Value::String(event_id.to_string()));
    header.insert("dsn".to_string(), Value::String(config.dsn.clone()));
    let mut sdk = Map::new();
    sdk.insert(
        "name".to_string(),
        Value::String("rakazo-logging".to_string()),
    );
    sdk.insert(
        "version".to_string(),
        Value::String(env!("CARGO_PKG_VERSION").to_string()),
    );
    header.insert("sdk".to_string(), Value::Object(sdk));
    header.insert("sent_at".to_string(), Value::String(sent_at.to_string()));
    let header_json = serde_json::to_string(&Value::Object(header)).ok()?;
    let mut item = Map::new();
    item.insert("type".to_string(), Value::String("event".to_string()));
    item.insert(
        "length".to_string(),
        Value::Number(payload_json.len().into()),
    );
    let item_json = serde_json::to_string(&Value::Object(item)).ok()?;
    Some(format!("{header_json}\n{item_json}\n{payload_json}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const DSN: &str = "https://publickey@errors.example.com/7";

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    fn config() -> SentryConfig {
        SentryConfig {
            dsn: DSN.to_string(),
            environment: Some("prod-acme".to_string()),
            release: Some("abc".to_string()),
            pseudonym_secret: None,
        }
    }

    fn payload_of(envelope: &str) -> Value {
        let lines: Vec<&str> = envelope.lines().collect();
        assert_eq!(lines.len(), 3, "{envelope}");
        let header: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(header["dsn"], DSN);
        let item: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(item["type"], "event");
        assert_eq!(item["length"].as_u64().unwrap() as usize, lines[2].len());
        serde_json::from_str(lines[2]).unwrap()
    }

    fn build(config: &SentryConfig, event: &Map<String, Value>) -> Option<Value> {
        build_sentry_envelope(
            config,
            "rakazo-worker",
            event,
            "evt-1",
            "2026-01-02T03:04:05Z",
        )
        .map(|e| payload_of(&e))
    }

    #[test]
    fn pseudonym_matches_hmac_vector_and_shape() {
        let id = monitoring_user_id("secret-a", "user-1");
        assert_eq!(
            id,
            "6ee87048350dc27a331da80e9f29edbd480f852fdd52f77c047b90e3b7f54e91"
        );
        assert_eq!(monitoring_user_id("secret-a", "user-1"), id);
        assert_ne!(monitoring_user_id("secret-a", "user-2"), id);
        assert_ne!(monitoring_user_id("secret-b", "user-1"), id);
        assert!(is_monitoring_user_id(&id));
        for bad in [
            "user-1",
            "ada@example.com",
            &"A".repeat(64),
            "",
            &"a".repeat(63),
        ] {
            assert!(!is_monitoring_user_id(bad), "{bad}");
        }
        assert_eq!(monitoring_pseudonym_secret(&env(&[])), None);
        assert_eq!(
            monitoring_pseudonym_secret(&env(&[("ANALYTICS_PSEUDONYM_SECRET", "  ")])),
            None
        );
        assert_eq!(
            monitoring_pseudonym_secret(&env(&[("ANALYTICS_PSEUDONYM_SECRET", " s ")])),
            Some("s".to_string())
        );
    }

    #[test]
    fn dsn_parsing_and_validation_match_ts() {
        let target = parse_dsn(DSN).unwrap();
        assert_eq!(target.public_key, "publickey");
        assert_eq!(
            target.envelope_url,
            "https://errors.example.com/api/7/envelope/"
        );
        assert_eq!(
            parse_dsn("https://key@host.example.com/prefix/12")
                .unwrap()
                .envelope_url,
            "https://host.example.com/prefix/api/12/envelope/"
        );
        for bad in [
            "https://errors.example.com/7",
            "http://key@host.example.com/1",
            "ftp://key@host.example.com/1",
            "not a dsn",
        ] {
            assert!(parse_dsn(bad).is_none(), "{bad}");
            assert!(!is_valid_dsn(bad), "{bad}");
        }
        assert!(is_valid_dsn(DSN));
    }

    #[test]
    fn config_from_env_matches_ts() {
        assert_eq!(sentry_config_from_env(&env(&[])).unwrap(), None);
        assert_eq!(
            sentry_config_from_env(&env(&[("SENTRY_DSN", "  ")])).unwrap(),
            None
        );
        for bad in [
            "https://errors.example.com/7",
            "http://publickey@errors.example.com/7",
            "not a dsn",
        ] {
            let err = sentry_config_from_env(&env(&[("SENTRY_DSN", bad)])).unwrap_err();
            assert!(err.contains("not a valid DSN"), "{err}");
        }
        let cfg = sentry_config_from_env(&env(&[
            ("SENTRY_DSN", DSN),
            ("SENTRY_ENVIRONMENT", " prod-acme "),
            ("GIT_SHA", "abc123"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(cfg.environment.as_deref(), Some("prod-acme"));
        assert_eq!(cfg.release.as_deref(), Some("abc123"));
        let explicit = sentry_config_from_env(&env(&[
            ("SENTRY_DSN", DSN),
            ("SENTRY_RELEASE", "v1"),
            ("GIT_SHA", "abc"),
        ]))
        .unwrap()
        .unwrap();
        assert_eq!(explicit.release.as_deref(), Some("v1"));
        let unknown_sha =
            sentry_config_from_env(&env(&[("SENTRY_DSN", DSN), ("GIT_SHA", "unknown")]))
                .unwrap()
                .unwrap();
        assert_eq!(unknown_sha.release, None);
    }

    #[test]
    fn envelope_reports_exception_chain_tags_and_no_log_context() {
        let event = json!({
            "timestamp": "2026-01-02T03:04:05.000Z",
            "level": "error",
            "message": "job crashed",
            "service.name": "rakazo-worker",
            "job.id": "j1",
            "run.id": "r1",
            "model.provider": "openai-compatible",
            "model.id": "local-model",
            "apiKey": "sk-secret",
            "content": "private message",
            "user.id": "u1",
            "error": {
                "name": "Error", "message": "run failed",
                "cause": {"name": "TypeError", "message": "bad input"},
            },
        })
        .as_object()
        .unwrap()
        .clone();
        let payload = build(&config(), &event).unwrap();
        assert_eq!(payload["environment"], "prod-acme");
        assert_eq!(payload["release"], "abc");
        assert_eq!(payload["level"], "error");
        assert_eq!(payload["tags"]["service"], "rakazo-worker");
        assert_eq!(payload["tags"]["job.id"], "j1");
        assert_eq!(payload["tags"]["model.provider"], "openai-compatible");
        assert_eq!(payload["extra"], json!({"log.message": "job crashed"}));
        assert!(payload["tags"].get("user.id").is_none());
        let encoded = serde_json::to_string(&payload).unwrap();
        assert!(!encoded.contains("sk-secret"), "{encoded}");
        assert!(!encoded.contains("private message"), "{encoded}");
        assert!(!encoded.contains("\"apiKey\""), "{encoded}");
        let types: Vec<&str> = payload["exception"]["values"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v["type"].as_str().unwrap())
            .collect();
        assert_eq!(types, ["TypeError", "Error"]);
        // No secret configured: user is only the null-ip placeholder.
        assert_eq!(payload["user"], json!({"ip_address": null}));
        assert!(payload.get("request").is_none());
        assert!(payload.get("breadcrumbs").is_none());
        assert!(payload.get("message").is_none());
    }

    #[test]
    fn envelope_names_user_only_by_pseudonym_with_secret() {
        let mut cfg = config();
        cfg.pseudonym_secret = Some("test-pseudonym-secret".to_string());
        let event = json!({
            "level": "error", "message": "rpc failed", "service.name": "rakazo-api",
            "user.id": "user-raw-1", "space.id": "space-1",
            "error": {"name": "Error", "message": "boom"},
        })
        .as_object()
        .unwrap()
        .clone();
        let payload = build(&cfg, &event).unwrap();
        assert_eq!(
            payload["user"]["id"],
            "75e5625c7c59a3a0f84fa8416a93697ecb910d4ac633b5447f2d7bc8fe130ec6"
        );
        assert_eq!(payload["user"]["ip_address"], Value::Null);
        let encoded = serde_json::to_string(&payload).unwrap();
        assert!(!encoded.contains("user-raw-1"), "{encoded}");
    }

    #[test]
    fn envelope_gating_titles_and_redaction_match_ts() {
        // Non-error and error.report=false are not reported.
        for event in [
            json!({"level":"info","message":"started","service.name":"rakazo-api"}),
            json!({"level":"warn","message":"slow","service.name":"rakazo-api"}),
            json!({"level":"error","message":"x","service.name":"rakazo-api","error.report":false}),
        ] {
            assert!(build(&config(), event.as_object().unwrap()).is_none());
        }
        // Message-only error: titled by message, no exception.
        let plain = json!({"level":"error","message":"queue unavailable","service.name":"rakazo-api","request.id":"req-1"})
            .as_object().unwrap().clone();
        let payload = build(&config(), &plain).unwrap();
        assert_eq!(payload["message"], "queue unavailable");
        assert!(payload.get("exception").is_none());
        // Failed request: titled by method, route, status.
        let http = json!({
            "level":"error","message":"http.request.completed","service.name":"rakazo-api",
            "http.method":"POST","http.route":"/api/voice/speak","http.status":502,
        })
        .as_object()
        .unwrap()
        .clone();
        let payload = build(&config(), &http).unwrap();
        assert_eq!(
            payload["message"],
            "http.request.completed POST /api/voice/speak 502"
        );
        // Redaction, tag bounds and types.
        let dirty = json!({
            "level":"error","message":"login failed for ada@example.com","service.name":"rakazo-api",
            "request.id":"Bearer [REDACTED]","password":"hunter2",
            "run.id":"x".repeat(201),"job.id":123,
            "error":{"name":"Error","message":"token=[REDACTED]","stack":"Error: token=[REDACTED]"},
        }).as_object().unwrap().clone();
        let payload = build(&config(), &dirty).unwrap();
        assert_eq!(
            payload["extra"]["log.message"],
            "login failed for [Redacted]"
        );
        assert!(payload["tags"].get("run.id").is_none());
        assert!(payload["tags"].get("job.id").is_none());
        assert_eq!(payload["tags"]["request.id"], "Bearer [Redacted]");
        let encoded = serde_json::to_string(&payload).unwrap();
        assert!(!encoded.contains("hunter2"), "{encoded}");
        assert!(!encoded.contains("ada@example"), "{encoded}");
    }

    #[test]
    fn envelope_fingerprint_details_and_error_summary() {
        let event = json!({
            "level":"error","message":"run.failed","service.name":"rakazo-worker",
            "user.id":"u1",
            "error.fingerprint":["run.failed","openrouter","rate","429"],
            "error.details":"{\"status\":400,\"note\":\"token=sk-live-123\"}",
            "error":{"name":"Error","message":"provider error"},
        })
        .as_object()
        .unwrap()
        .clone();
        let payload = build(&config(), &event).unwrap();
        assert_eq!(
            payload["fingerprint"],
            json!(["{{ default }}", "run.failed", "openrouter", "rate", "429"])
        );
        let details = payload["extra"]["error.details"].as_str().unwrap();
        assert!(details.contains("\"status\":400"), "{details}");
        assert!(!details.contains("sk-live"), "{details}");

        // Prisma-style summaries and machine codes.
        let prisma = "\nInvalid `prisma.connection.findMany()` invocation:\n\n\nTransaction API error: expired transaction.";
        assert_eq!(
            error_summary(prisma, Some("P2028")),
            "P2028 connection.findMany: Transaction API error: expired transaction."
        );
        assert_eq!(
            error_summary("read ECONNRESET", Some("ECONNRESET")),
            "read ECONNRESET"
        );
        assert_eq!(error_summary("boom", Some("E1")), "E1 boom");
        assert_eq!(
            strip_monitoring_url("https://x.test/api/a?token=secret#frag"),
            "https://x.test/api/a"
        );
    }
}
