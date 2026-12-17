//! Bounded request-body reads (ACC-13 D2): the TS
//! `readBoundedBody` (apps/api/src/http/http-body.ts) — the byte
//! count is checked as the body streams in, and an over-limit body
//! reads as nothing. The caller checks the Content-Length header
//! first (an absent or unparsable length is already too large).

use axum::body::{Body, Bytes};
use serde_json::Value;

/// Read at most `max` bytes; more (or a stream error) is `None`.
/// The bounded read stops at the limit without draining the rest,
/// like the TS streaming count.
pub(crate) async fn read_bounded(body: Body, max: usize) -> Option<Bytes> {
    axum::body::to_bytes(body, max).await.ok()
}

/// TS `parseJson`: a JSON text, or nothing when it does not parse.
pub(crate) fn parse_json(bytes: &[u8]) -> Option<Value> {
    serde_json::from_slice(bytes).ok()
}

/// The Content-Length pre-check: a finite, non-negative length at
/// most `max` passes; anything else (absent, unparsable, larger)
/// is already too large.
pub(crate) fn content_length_within(header: Option<&str>, max: usize) -> bool {
    let Some(header) = header else {
        return false;
    };
    match header.trim().parse::<f64>() {
        Ok(length) => length.is_finite() && length >= 0.0 && length <= max as f64,
        Err(_) => false,
    }
}
