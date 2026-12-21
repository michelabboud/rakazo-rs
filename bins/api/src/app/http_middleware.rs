//! Request middleware: request ids and tracing, and the
//! RPC error envelope normalization at the served boundary.

use std::sync::atomic::{AtomicU64, Ordering};

use axum::{
    Json,
    body::Body,
    extract::MatchedPath,
    http::{
        HeaderMap, Request, StatusCode,
        header::{CONTENT_LENGTH, CONTENT_TYPE, HeaderValue, RETRY_AFTER},
    },
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::{Map, Value, json};

use super::MAX_RPC_REQUEST_BYTES;
use crate::rpc;

static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Passes an incoming `x-request-id` through or mints one, echoes it on the
/// response, and logs one tracing line per request (method, path, status).
pub(crate) async fn request_id_and_tracing(req: Request<Body>, next: Next) -> Response {
    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let n = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            format!("req-{}-{n}", std::process::id())
        });
    let method = req.method().to_string();
    let path = req
        .extensions()
        .get::<MatchedPath>()
        .map(MatchedPath::as_str)
        .unwrap_or("<unmatched>")
        .to_owned();
    let mut response = next.run(req).await;
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response.headers_mut().insert("x-request-id", value);
    }
    tracing::info!(%method, %path, status = response.status().as_u16(), request_id = %request_id, "request");
    response
}

/// TS `DATABASE_RETRY_AFTER_SECONDS` (`rpc-errors.ts`): a 503 from a
/// database outage asks the client to retry soon (mobile reads the
/// `Retry-After` header off every error, `api.ts` `httpError`).
pub(super) const DATABASE_RETRY_AFTER_SECONDS: &str = "5";

pub(crate) fn set_database_retry_after(headers: &mut HeaderMap) {
    headers
        .entry(RETRY_AFTER)
        .or_insert(HeaderValue::from_static(DATABASE_RETRY_AFTER_SECONDS));
}

/// True when a client-visible message embeds serde/parse detail instead
/// of TS's generic validation text (wave7 F5). Replace it with
/// [`crate::rpc::VALIDATION_FAILED_MESSAGE`].
fn is_validation_leak(message: &str) -> bool {
    message.starts_with("Input validation failed:")
        || message.starts_with("Request body is not valid JSON:")
        || message.contains(" input is invalid:")
}

/// Aligns a bare or already-wrapped error object with the TS wire rules:
/// generic validation message, and `status` equal to the HTTP status
/// actually answered (web reads the body status, mobile the HTTP one).
/// Returns whether anything changed.
fn normalize_error_object(
    obj: &mut Map<String, Value>,
    http_status: u16,
    procedure: Option<&str>,
) -> bool {
    let mut changed = false;
    let message = obj.get("message").and_then(Value::as_str);
    let redact = message.is_some_and(is_validation_leak);
    if (redact || message == Some(rpc::VALIDATION_FAILED_MESSAGE))
        && let Some(procedure) = procedure
    {
        tracing::warn!(rpc_procedure = procedure, "RPC input validation failed");
    }
    if redact {
        obj.insert(
            "message".to_owned(),
            Value::String(crate::rpc::VALIDATION_FAILED_MESSAGE.to_owned()),
        );
        changed = true;
    }
    if obj.get("status") != Some(&json!(http_status)) {
        obj.insert("status".to_owned(), json!(http_status));
        changed = true;
    }
    changed
}

/// Normalize RPC errors at the served boundary while preserving error data
/// and passing successful and streaming responses through.
pub(crate) async fn wrap_rpc_error_envelope(req: Request<Body>, next: Next) -> Response {
    let path = req.uri().path().to_string();
    let matched_path = req.extensions().get::<MatchedPath>().cloned();
    let procedure = matched_path
        .as_ref()
        .and_then(|path| path.as_str().strip_prefix("/rpc/"));
    let response = next.run(req).await;
    if !path.starts_with("/rpc/")
        || !(response.status().is_client_error() || response.status().is_server_error())
    {
        return response;
    }
    let status = response.status();
    let (mut parts, body) = response.into_parts();
    let bytes = match axum::body::to_bytes(body, MAX_RPC_REQUEST_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            tracing::warn!("rpc error body unreadable");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"json": {"code": "INTERNAL_SERVER_ERROR", "message": "Internal Server Error", "status": 500}})),
            )
                .into_response();
        }
    };
    if status == StatusCode::SERVICE_UNAVAILABLE {
        set_database_retry_after(&mut parts.headers);
    }
    let parsed: Option<Value> = serde_json::from_slice(&bytes).ok();
    let rebuilt: Option<Value> = match &parsed {
        Some(Value::Object(obj)) if obj.contains_key("code") => {
            let mut inner = obj.clone();
            normalize_error_object(&mut inner, status.as_u16(), procedure);
            if !inner.contains_key("message") {
                inner.insert(
                    "message".to_owned(),
                    Value::String(
                        StatusCode::from_u16(status.as_u16())
                            .ok()
                            .and_then(|s| s.canonical_reason())
                            .unwrap_or("Error")
                            .to_owned(),
                    ),
                );
            }
            Some(json!({ "json": inner }))
        }
        Some(Value::Object(obj)) => match obj.get("json").and_then(Value::as_object).cloned() {
            Some(mut inner) if inner.contains_key("code") => {
                if normalize_error_object(&mut inner, status.as_u16(), procedure) {
                    let mut outer = obj.clone();
                    outer.insert("json".to_owned(), Value::Object(inner));
                    Some(Value::Object(outer))
                } else {
                    None
                }
            }
            _ => None,
        },
        _ => None,
    };
    let synthesized: Option<Value> = if rebuilt.is_none() && parsed.is_none_or(|v| !v.is_object()) {
        // Axum's empty-body 404/405 for unmatched /rpc/* paths (3+-segment
        // procedures no static router owns) gets the typed envelope the
        // generic dispatcher already answers for 2-segment paths.
        match status {
            StatusCode::NOT_FOUND => Some(json!({"json": {
                "code": "NOT_FOUND",
                "message": format!("Procedure {} not found", path.trim_start_matches("/rpc/")),
                "status": 404,
            }})),
            StatusCode::METHOD_NOT_ALLOWED => Some(json!({"json": {
                "code": "METHOD_NOT_SUPPORTED",
                "message": "Method not allowed",
                "status": 405,
            }})),
            _ => None,
        }
    } else {
        None
    };
    match rebuilt.or(synthesized) {
        Some(value) => {
            let body = serde_json::to_vec(&value).expect("envelope serializes");
            parts.headers.remove(CONTENT_LENGTH);
            parts
                .headers
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
            Response::from_parts(parts, Body::from(body))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}
