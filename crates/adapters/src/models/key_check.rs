//! Whether a provider accepts an API key before it is saved: only a
//! provider rejection refuses; silence or another status never blocks.
//!
//! TS sources: `verifyCatalogProviderApiKey` in
//! `runtime/pi/models/pi-models.ts`, the key-check rows of
//! `models/model-provider-registry.ts`, and
//! `assertHeaderSafeApiKey` from contracts `model-provider.ts`.

use std::time::Duration;

use rakazo_contracts::models::{
    canonical_pi_provider_id, GOOGLE_KEY_AUTHENTICATION_ERROR, MODEL_KEY_FORMAT_ERROR,
    MODEL_KEY_REJECTED_ERROR,
};
use reqwest::Method;
use serde_json::Value;

use super::endpoint::{ConnectionSetupError, EndpointPolicy};
use super::endpoint_transport::{ModelHttp, ModelHttpRequest};
use super::registry::{provider_facts, KeyCheck};
use crate::safe_http::ResolveHostname;
use crate::types::AbortSignal;

/// The member cancelled the check.
pub const KEY_CHECK_CANCELLED: &str = "Could not verify the API key. Try again.";

/// A key with the punctuation of ordinary keys only (K1).
pub fn assert_header_safe_api_key(api_key: &str) -> Result<(), ConnectionSetupError> {
    if api_key.is_empty() || !api_key.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return Err(ConnectionSetupError::new(MODEL_KEY_FORMAT_ERROR));
    }
    Ok(())
}

fn auth_header(check: KeyCheck, api_key: &str) -> (String, String) {
    match check {
        KeyCheck::Google => ("x-goog-api-key".to_owned(), api_key.to_owned()),
        KeyCheck::OpenRouter | KeyCheck::DeepSeek => {
            ("Authorization".to_owned(), format!("Bearer {api_key}"))
        }
    }
}

/// The rejection a key-check answer carries, if any (K3). Any other
/// status verifies nothing and refuses nothing (K4).
pub fn key_check_rejection(check: KeyCheck, status: u16, body: &[u8]) -> Option<String> {
    match check {
        KeyCheck::Google => google_rejection(status, body),
        _ => {
            if status == 401 || status == 403 {
                Some(MODEL_KEY_REJECTED_ERROR.to_owned())
            } else {
                None
            }
        }
    }
}

fn google_rejection(status: u16, body: &[u8]) -> Option<String> {
    if status == 401 {
        return Some(
            if google_error_has_reason(body, "ACCESS_TOKEN_TYPE_UNSUPPORTED") {
                GOOGLE_KEY_AUTHENTICATION_ERROR.to_owned()
            } else {
                MODEL_KEY_REJECTED_ERROR.to_owned()
            },
        );
    }
    if status == 400 && google_error_has_reason(body, "API_KEY_INVALID") {
        return Some(MODEL_KEY_REJECTED_ERROR.to_owned());
    }
    if status == 401 || status == 403 {
        Some(MODEL_KEY_REJECTED_ERROR.to_owned())
    } else {
        None
    }
}

fn google_error_has_reason(body: &[u8], reason: &str) -> bool {
    let Ok(parsed) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    parsed
        .get("error")
        .and_then(Value::as_object)
        .and_then(|error| error.get("details"))
        .and_then(Value::as_array)
        .is_some_and(|details| {
            details
                .iter()
                .any(|detail| detail.get("reason").and_then(Value::as_str) == Some(reason))
        })
}

/// Verify one key against its provider's own check (K1-K4). `signal` is
/// the caller's cancellation; only it turns silence into a refusal.
pub async fn verify_catalog_provider_api_key<R: ResolveHostname>(
    http: &ModelHttp<R>,
    policy: &EndpointPolicy,
    provider: &str,
    api_key: &str,
    signal: Option<&AbortSignal>,
) -> Result<(), ConnectionSetupError> {
    let api_key = api_key.trim();
    assert_header_safe_api_key(api_key)?;
    let provider = canonical_pi_provider_id(provider);
    let Some(check) = provider_facts(provider).and_then(|facts| facts.key_check) else {
        return Ok(());
    };
    let cancelled = || ConnectionSetupError::new(KEY_CHECK_CANCELLED);
    let url = reqwest::Url::parse(check.url())
        .map_err(|_| ConnectionSetupError::new(KEY_CHECK_CANCELLED))?;
    let response = http
        .send(
            policy,
            ModelHttpRequest {
                method: Method::GET,
                url,
                headers: vec![auth_header(check, api_key)],
                custom_headers: None,
                body: None,
                stream: false,
                deadline: Some(Duration::from_secs(30)),
            },
        )
        .await;
    let mut response = match response {
        Ok(response) => response,
        Err(_) => {
            if signal.is_some_and(|signal| signal.is_aborted()) {
                return Err(cancelled());
            }
            return Ok(());
        }
    };
    if signal.is_some_and(|signal| signal.is_aborted()) {
        return Err(cancelled());
    }
    let status = response.status().as_u16();
    let rejection = if check == KeyCheck::Google && (status == 401 || status == 400) {
        // At most 4,096 bytes, within one second (K3).
        let body = tokio::time::timeout(Duration::from_secs(1), read_prefix(&mut response, 4096))
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        key_check_rejection(check, status, &body)
    } else {
        key_check_rejection(check, status, &[])
    };
    if signal.is_some_and(|signal| signal.is_aborted()) {
        return Err(cancelled());
    }
    match rejection {
        Some(text) => Err(ConnectionSetupError::new(text)),
        None => Ok(()),
    }
}

async fn read_prefix(response: &mut reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body: Vec<u8> = Vec::new();
    while body.len() < limit {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            _ => break,
        }
    }
    body.truncate(limit);
    Some(body)
}
