//! TS sources:
//! - `packages/adapters/src/runtime/pi/usage/pi-telemetry.ts` (run span
//!   `rakazo.agent.run`, endpoint gate on `OTEL_EXPORTER_OTLP_ENDPOINT`)
//! - `packages/adapters/src/runtime/pi/usage/pi-usage.ts` (`pi.ai.request`)
//! - `packages/adapters/src/runtime/pi/tools/pi-runtime-tools.ts`
//!   (`pi.agent.tool`)
//! - `packages/adapters/src/runtime/pi/usage/pi-telemetry-otel.ts`
//!   (attribute allowlist; OTLP exporter behind the endpoint env var)
//!
//! Wave-8 scope: span-name constants, endpoint env parsing, the
//! attribute allowlist, and a no-op exporter stub behind
//! [`SpanExporter`]. No OTLP exporter is linked yet; the default
//! exporter drops spans even when an endpoint is configured, so boot
//! behavior is unchanged until the exporter wave lands the real sink.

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
}

/// Exporter seam: the real OTLP exporter implements this in a later
/// wave; the default is [`NoopSpanExporter`].
pub trait SpanExporter: Send + Sync {
    fn export_span(&self, span: &SpanRecord);
    fn flush(&self) {}
}

/// Drops every span. The Wave-8 default, with or without an endpoint.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSpanExporter;

impl SpanExporter for NoopSpanExporter {
    fn export_span(&self, _span: &SpanRecord) {}
}

/// Resolved OTLP endpoint config. `endpoint: None` mirrors the TS
/// untraced path (env unset, blank, or not an http(s) URL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OtelConfig {
    pub endpoint: Option<String>,
}

impl OtelConfig {
    pub fn from_env() -> Self {
        Self::from_get(&|key| std::env::var(key).ok())
    }

    pub fn from_get(get: &dyn Fn(&str) -> Option<String>) -> Self {
        Self {
            endpoint: get(OTEL_ENDPOINT_ENV).and_then(|raw| parse_otlp_endpoint(&raw)),
        }
    }

    pub fn enabled(&self) -> bool {
        self.endpoint.is_some()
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

/// The exporter for this process: always the no-op stub in this wave,
/// whatever the endpoint config says.
pub fn default_span_exporter(_config: &OtelConfig) -> Arc<dyn SpanExporter> {
    Arc::new(NoopSpanExporter)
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
    fn default_exporter_is_noop_even_when_configured() {
        let config = OtelConfig::from_get(&env(&[(OTEL_ENDPOINT_ENV, "http://collector:4318")]));
        let exporter = default_span_exporter(&config);
        exporter.export_span(&SpanRecord {
            name: SPAN_NAME_AGENT_RUN.to_string(),
            attributes: vec![("rakazo.run.id".to_string(), SpanAttr::Str("r1".to_string()))],
        });
        exporter.flush();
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
