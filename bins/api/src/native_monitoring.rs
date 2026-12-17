//! Native mobile/desktop crash-report envelopes (ACC-20
//! N1-N4): parse the length-delimited envelope, rebuild each
//! event from the allow list (N5-N7 in
//! `rakazo_logging::monitoring_event`), and forward upstream
//! like the browser tunnel. TS source:
//! `apps/api/src/telemetry/native-monitoring.ts`
//! (`sanitizeNativeEnvelope`) and `monitoring.ts` (the route).
//!
//! `gzip` envelopes are refused with 400 until an inflate
//! crate is vetted (README decision 3); see
//! `docs/reports/gzip-envelope-no-inflate.md`.

use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Extension, Path};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use rakazo_logging::monitoring_event::{Surface, sanitize_native_event};
use rakazo_logging::sinks::scrub_monitoring_text;
use serde_json::Value;

use crate::monitoring::{MAX_MONITORING_ENVELOPE_BYTES, MonitorState, forward_envelope};

/// The native envelope route pattern (`:surface`).
pub const NATIVE_ENVELOPE_PATH: &str = "/api/monitoring/native/{surface}/api/0/envelope/";

struct Lines<'a> {
    data: &'a [u8],
    offset: usize,
}

impl Lines<'_> {
    fn line(&mut self) -> String {
        let start = self.offset;
        while self.offset < self.data.len() && self.data[self.offset] != b'\n' {
            self.offset += 1;
        }
        let text = String::from_utf8_lossy(&self.data[start..self.offset]).into_owned();
        if self.offset < self.data.len() {
            self.offset += 1;
        }
        text
    }
}

/// Parse and sanitize one native envelope (N2-N4). `None` is
/// every refusal the route answers 400 without forwarding.
pub fn sanitize_native_envelope(
    bytes: &[u8],
    encoding: Option<&str>,
    surface: Surface,
    dsn: &str,
    environment: Option<&str>,
) -> Option<Vec<u8>> {
    match encoding {
        None | Some("identity") => {}
        // gzip waits for a vetted inflate crate (decision 3).
        Some("gzip") => return None,
        Some(_) => return None,
    }
    if bytes.len() > MAX_MONITORING_ENVELOPE_BYTES {
        return None;
    }
    let mut lines = Lines {
        data: bytes,
        offset: 0,
    };
    let _: Value = serde_json::from_str(&lines.line()).ok()?;
    let mut output =
        vec![serde_json::to_string(&serde_json::json!({ "dsn": dsn })).unwrap_or_default()];
    let mut events = 0usize;
    while lines.offset < bytes.len() {
        let header: Value = serde_json::from_str(&lines.line()).ok()?;
        let header_obj = header.as_object();
        let start = lines.offset;
        let payload: Vec<u8> = match header_obj.and_then(|h| h.get("length")) {
            Some(length) => {
                let len = length
                    .as_i64()
                    .or_else(|| {
                        length
                            .as_f64()
                            .filter(|f| f.fract() == 0.0)
                            .map(|f| f as i64)
                    })
                    .filter(|n| *n >= 0 && (*n as usize) <= bytes.len() - lines.offset)?;
                lines.offset += len as usize;
                let payload = bytes[start..lines.offset].to_vec();
                if lines.offset < bytes.len() {
                    if bytes[lines.offset] != b'\n' {
                        return None;
                    }
                    lines.offset += 1;
                }
                payload
            }
            None => lines.line().into_bytes(),
        };
        if header_obj
            .and_then(|h| h.get("type"))
            .and_then(Value::as_str)
            != Some("event")
        {
            continue;
        }
        events += 1;
        if events > 20 {
            return None;
        }
        let payload_text = String::from_utf8_lossy(&payload);
        let event_value: Value = serde_json::from_str(&payload_text).ok()?;
        let mut sanitized = sanitize_native_event(&event_value, surface);
        if let Some(environment) = environment.filter(|e| !e.is_empty())
            && let Value::Object(map) = &mut sanitized
        {
            map.insert(
                "environment".into(),
                Value::String(scrub_monitoring_text(environment)),
            );
        }
        let event_text = serde_json::to_string(&sanitized).unwrap_or_default();
        output.push(
            serde_json::to_string(&serde_json::json!({
                "type": "event",
                "length": event_text.len(),
            }))
            .unwrap_or_default(),
        );
        output.push(event_text);
    }
    if events == 0 {
        return None;
    }
    Some((output.join("\n") + "\n").into_bytes())
}

/// POST the native envelope route (N1): unconfigured or an
/// unknown surface is 404; anything wrong in the envelope is a
/// bodyless 400 and nothing is forwarded.
async fn post_native(
    Path(surface): Path<String>,
    Extension(state): Extension<Arc<MonitorState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > MAX_MONITORING_ENVELOPE_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let parsed_surface = match surface.as_str() {
        "mobile" => Surface::Mobile,
        "desktop" => Surface::Desktop,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let Some(config) = &state.config else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(target) = &state.target else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let encoding = headers
        .get(axum::http::header::CONTENT_ENCODING)
        .and_then(|value| value.to_str().ok());
    match sanitize_native_envelope(
        &body,
        encoding,
        parsed_surface,
        &config.dsn,
        config.environment.as_deref(),
    ) {
        Some(envelope) => forward_envelope(&state, target, &envelope).await,
        None => StatusCode::BAD_REQUEST.into_response(),
    }
}

/// The native envelope route over the shared monitor state.
pub fn router(state: MonitorState) -> Router {
    Router::new()
        .route(NATIVE_ENVELOPE_PATH, post(post_native))
        .layer(Extension(Arc::new(state)))
}
