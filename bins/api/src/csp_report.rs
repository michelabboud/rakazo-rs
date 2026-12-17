//! Content-Security-Policy violation reports (ACC-20 C1-C5).
//! Browsers post them without credentials, so the endpoint is
//! open; a per-address budget, a body cap and burst
//! de-duplication keep it cheap. Each new violation becomes
//! one warn log line (`csp.violation`).
//! TS source: `apps/api/src/telemetry/csp-report.ts`.

use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Extension;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rakazo_logging::redact_sensitive_text;
use serde_json::Value;

use crate::client_ip::ClientIp;
use crate::window_counter::{WindowCounter, throttle_key};

/// `CSP_REPORT_PATH` (contracts content-security-policy).
pub const CSP_REPORT_PATH: &str = "/api/csp-report";
/// `MAX_CSP_REPORT_BYTES`: 64 KiB.
pub const MAX_CSP_REPORT_BYTES: usize = 64 * 1024;
const MAX_VIOLATIONS_PER_REQUEST: usize = 20;
const WINDOW: Duration = Duration::from_secs(60);
const REQUESTS_PER_WINDOW: u32 = 30;
const REPORT_TYPES: [&str; 3] = [
    "application/csp-report",
    "application/reports+json",
    "application/json",
];
/// Values a browser reports in place of a URL (inline, eval).
const KEYWORD_MAX_LEN: usize = 512;

/// One reduced violation (C5's log fields).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CspViolation {
    pub directive: String,
    pub blocked: String,
    pub page: String,
    pub source: Option<String>,
    pub disposition: &'static str,
}

fn field(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    if text.is_empty() {
        return None;
    }
    // The first 512 characters (TS slices UTF-16 units; cutting
    // at a character border keeps the text valid).
    Some(text.chars().take(KEYWORD_MAX_LEN).collect())
}

/// `^[a-z][a-z-]*$`
fn is_keyword(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c == '-')
}

/// The origin of a blocked URL, its scheme, or the keyword the
/// browser sent (C4). `unknown` when nothing parses.
fn blocked_source(value: Option<String>) -> String {
    let Some(value) = value else {
        return "unknown".to_string();
    };
    if is_keyword(&value) {
        return value;
    }
    let Some((scheme, rest)) = value.split_once(':') else {
        return "unknown".to_string();
    };
    let scheme = scheme.to_ascii_lowercase();
    if !looks_like_scheme(&scheme) {
        return "unknown".to_string();
    }
    if matches!(scheme.as_str(), "http" | "https" | "ws" | "wss") {
        match url_origin(&scheme, rest) {
            Some(origin) => origin,
            None => "unknown".to_string(),
        }
    } else {
        scheme
    }
}

fn looks_like_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
}

/// `scheme://host[:port]` with userinfo dropped, host lowered,
/// and the scheme's default port removed.
fn url_origin(scheme: &str, rest: &str) -> Option<String> {
    let authority = rest.strip_prefix("//")?;
    let hostport = authority.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = hostport.rsplit('@').next().unwrap_or("");
    if hostport.is_empty() {
        return None;
    }
    let (host, port) = match hostport.split_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (hostport, None),
    };
    if host.is_empty() {
        return None;
    }
    let default_port = match scheme {
        "http" | "ws" => Some("80"),
        "https" | "wss" => Some("443"),
        _ => None,
    };
    match port {
        Some(port) if Some(port) != default_port => {
            Some(format!("{scheme}://{}:{port}", host.to_ascii_lowercase()))
        }
        _ => Some(format!("{scheme}://{}", host.to_ascii_lowercase())),
    }
}

/// The page path only: query strings and fragments go (C4).
fn page_path(value: Option<String>) -> String {
    let Some(value) = value else {
        return "unknown".to_string();
    };
    let Some((scheme, rest)) = value.split_once(':') else {
        return "unknown".to_string();
    };
    if !looks_like_scheme(&scheme.to_ascii_lowercase()) {
        return "unknown".to_string();
    }
    let Some(after) = rest.strip_prefix("//") else {
        return "unknown".to_string();
    };
    let path = match after.find('/') {
        Some(at) => after[at..].split(['?', '#']).next().unwrap_or("/"),
        None => "/",
    };
    redact_sensitive_text(path)
}

fn strip_url(value: &str) -> String {
    redact_sensitive_text(value.split(['?', '#']).next().unwrap_or(""))
}

struct RawFields<'a> {
    directive: Option<&'a Value>,
    blocked: Option<&'a Value>,
    page: Option<&'a Value>,
    source: Option<&'a Value>,
    disposition: Option<&'a Value>,
}

/// Reads both the legacy `report-uri` body and the Reporting
/// API batch; malformed entries drop (C2-C4).
pub fn parse_reports(body: &Value) -> Vec<CspViolation> {
    let mut raw: Vec<RawFields<'_>> = Vec::new();
    if let Some(items) = body.as_array() {
        for report in items {
            let Some(report) = report.as_object() else {
                continue;
            };
            if report.get("type").and_then(Value::as_str) != Some("csp-violation") {
                continue;
            }
            let Some(inner) = report.get("body").and_then(Value::as_object) else {
                continue;
            };
            raw.push(RawFields {
                directive: inner.get("effectiveDirective"),
                blocked: inner.get("blockedURL"),
                page: inner.get("documentURL"),
                source: inner.get("sourceFile"),
                disposition: inner.get("disposition"),
            });
        }
    } else if let Some(report) = body
        .as_object()
        .and_then(|object| object.get("csp-report"))
        .and_then(Value::as_object)
    {
        raw.push(RawFields {
            directive: report
                .get("effective-directive")
                .or_else(|| report.get("violated-directive")),
            blocked: report.get("blocked-uri"),
            page: report.get("document-uri"),
            source: report.get("source-file"),
            disposition: report.get("disposition"),
        });
    }
    raw.truncate(MAX_VIOLATIONS_PER_REQUEST);
    let mut violations = Vec::new();
    for fields in raw {
        let directive =
            field(fields.directive).and_then(|text| text.split(' ').next().map(str::to_string));
        let Some(directive) = directive.filter(|d| is_keyword(d)) else {
            continue;
        };
        let source = field(fields.source).map(|s| strip_url(&s));
        violations.push(CspViolation {
            directive,
            blocked: blocked_source(field(fields.blocked)),
            page: page_path(field(fields.page)),
            source,
            disposition: if fields.disposition.and_then(Value::as_str) == Some("report") {
                "report"
            } else {
                "enforce"
            },
        });
    }
    violations
}

/// Per-address request budget and per-violation de-duplication.
pub struct CspState {
    requests: WindowCounter,
    violations: WindowCounter,
}

impl Default for CspState {
    fn default() -> Self {
        Self {
            requests: WindowCounter::new(WINDOW),
            violations: WindowCounter::new(WINDOW),
        }
    }
}

/// POST /api/csp-report (C1, in this order: type, count, size,
/// parse). Every answer is bodyless.
pub async fn post_csp_report(
    Extension(state): Extension<Arc<CspState>>,
    headers: HeaderMap,
    ip: Option<Extension<ClientIp>>,
    body: Body,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default();
    if !REPORT_TYPES.contains(&content_type.as_str()) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let address = ip.as_ref().and_then(|Extension(client)| client.0);
    if state.requests.count(&throttle_key(address)) > REQUESTS_PER_WINDOW {
        let mut response = StatusCode::TOO_MANY_REQUESTS.into_response();
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    let Some(bytes) = crate::http_body::read_bounded(body, MAX_CSP_REPORT_BYTES).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let Some(parsed) = crate::http_body::parse_json(&bytes) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    for violation in parse_reports(&parsed) {
        let key = [
            violation.directive.as_str(),
            violation.blocked.as_str(),
            violation.page.as_str(),
            violation.source.as_deref().unwrap_or(""),
            violation.disposition,
        ]
        .join(" ");
        // One line per violation per minute (C5).
        if state.violations.count(&key) > 1 {
            continue;
        }
        match &violation.source {
            Some(source) => {
                tracing::warn!(
                    csp.directive = %violation.directive,
                    csp.blocked = %violation.blocked,
                    csp.page = %violation.page,
                    csp.disposition = %violation.disposition,
                    csp.source = %source,
                    "csp.violation"
                );
            }
            None => {
                tracing::warn!(
                    csp.directive = %violation.directive,
                    csp.blocked = %violation.blocked,
                    csp.page = %violation.page,
                    csp.disposition = %violation.disposition,
                    "csp.violation"
                );
            }
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

/// The CSP report route over fresh counters.
pub fn router() -> Router {
    Router::new()
        .route(CSP_REPORT_PATH, post(post_csp_report))
        .layer(Extension(Arc::new(CspState::default())))
}
