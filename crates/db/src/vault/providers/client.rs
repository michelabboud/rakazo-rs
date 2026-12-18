//! One signed provider request (TS
//! `callCredentialProvider`, Q1-Q7): anything that is
//! not exactly right is no answer, and the one log line
//! carries the connection, the path, the outcome class
//! and the milliseconds — nothing else.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use rakazo_auth::provider_protocol::{
    PayloadScope, canonical_request, encode_base64url, open_provider_payload,
    same_hex, sign_provider_request, sign_provider_response,
};
use rakazo_core::provider_transport::{
    ProviderTransport, SignedProviderRequest, TransportError,
};

/// One paired provider as the client uses it. The key
/// never formats.
pub struct Pairing {
    pub connection_id: String,
    pub user_id: String,
    pub origin: String,
    pub key: [u8; 32],
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pairing { key: [redacted] }")
    }
}

/// The payload scope of an answer, bound to this
/// request's nonce when opened (Q4).
#[derive(Clone, Copy, Debug)]
pub struct PayloadSpec<'a> {
    pub kind: &'a str,
    pub item_id: &'a str,
    pub origin: &'a str,
}

/// One provider call (Q1).
pub enum ProviderCall<'a> {
    /// GET with no body and no payload (`/v1/health`).
    Get { path: &'a str },
    /// POST whose body is fixed text.
    Post { path: &'a str, body: &'a str },
    /// POST whose body is made from the request nonce
    /// (a value sealed to this request alone).
    PostSealed {
        path: &'a str,
        body: Box<dyn Fn(&str) -> String + Send + Sync + 'a>,
    },
}

impl<'a> ProviderCall<'a> {
    pub fn method(&self) -> &'a str {
        match self {
            ProviderCall::Get { .. } => "GET",
            ProviderCall::Post { .. } | ProviderCall::PostSealed { .. } => "POST",
        }
    }

    pub fn path(&self) -> &'a str {
        match self {
            ProviderCall::Get { path }
            | ProviderCall::Post { path, .. }
            | ProviderCall::PostSealed { path, .. } => path,
        }
    }

    fn body(&self, nonce: &str) -> String {
        match self {
            ProviderCall::Get { .. } => String::new(),
            ProviderCall::Post { body, .. } => (*body).to_string(),
            ProviderCall::PostSealed { body, .. } => body(nonce),
        }
    }
}

/// Why a call produced no usable answer. Its message
/// never quotes the answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderCallError {
    /// 403: the provider refused.
    Refused,
    /// No answer, or a status other than 200/403.
    Unavailable,
    /// A 200 whose signature, echo or payload failed.
    Invalid,
    /// The caller cancelled (Q5).
    Cancelled,
    /// Not a stored reason; kept for the TS enum parity.
    NotAllowed,
}

impl ProviderCallError {
    /// The public answer for a server that could not be
    /// read (Q7): 503 `PROVIDER_UNREACHABLE`.
    pub fn unreachable_reason(&self) -> &'static str {
        match self {
            ProviderCallError::Refused => "refused",
            ProviderCallError::Unavailable => "unavailable",
            ProviderCallError::Invalid => "invalid",
            ProviderCallError::Cancelled => "cancelled",
            ProviderCallError::NotAllowed => "not_allowed",
        }
    }
}

impl std::fmt::Display for ProviderCallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderCallError::Refused => f.write_str("Credential provider refused"),
            ProviderCallError::Unavailable => f.write_str("Credential provider unavailable"),
            ProviderCallError::Invalid => f.write_str("Credential provider invalid"),
            ProviderCallError::Cancelled => f.write_str("Credential provider cancelled"),
            ProviderCallError::NotAllowed => f.write_str("Credential provider not_allowed"),
        }
    }
}

impl std::error::Error for ProviderCallError {}

fn status_class(status: Option<u16>) -> &'static str {
    match status {
        None => "network",
        Some(200) => "ok",
        Some(401) => "unauthorized",
        Some(403) => "not_available",
        Some(429) => "rate_limited",
        Some(s) if s >= 500 => "unavailable",
        Some(_) => "other",
    }
}

fn random_nonce() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("system random");
    encode_base64url(&bytes)
}

/// Sends one signed request and returns the opened
/// payload of a verified 200 (None when the call asks
/// for none, Q4).
pub async fn call(
    transport: &dyn ProviderTransport,
    pairing: &Pairing,
    call: &ProviderCall<'_>,
    payload: Option<PayloadSpec<'_>>,
    cancelled: &AtomicBool,
) -> Result<Option<String>, ProviderCallError> {
    let started = Instant::now();
    let nonce = random_nonce();
    let ts = chrono::Utc::now().timestamp_millis().to_string();
    let body = call.body(&nonce);
    let method = call.method();
    let path = call.path();
    let mut headers = vec![
        (
            "x-ecp-connection".to_string(),
            pairing.connection_id.clone(),
        ),
        ("x-ecp-ts".to_string(), ts.clone()),
        ("x-ecp-nonce".to_string(), nonce.clone()),
        (
            "x-ecp-sig".to_string(),
            sign_provider_request(
                &pairing.key,
                &canonical_request(method, path, &ts, &nonce, &body),
            ),
        ),
    ];
    if method == "POST" {
        headers.push((
            "content-type".to_string(),
            "application/json".to_string(),
        ));
    }
    let request = SignedProviderRequest {
        method: method.to_string(),
        url: format!("{}{path}", pairing.origin),
        headers,
        body: body.into_bytes(),
    };
    let mut status: Option<u16> = None;
    let mut outcome: Option<&'static str> = None;
    let result = async {
        let response = transport.send(request, cancelled).await;
        let response = match response {
            Ok(response) => response,
            Err(TransportError::Cancelled) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(ProviderCallError::Cancelled);
                }
                return Err(ProviderCallError::Unavailable);
            }
            Err(TransportError::Failed) => {
                if cancelled.load(Ordering::SeqCst) {
                    return Err(ProviderCallError::Cancelled);
                }
                return Err(ProviderCallError::Unavailable);
            }
        };
        status = Some(response.status);
        let code = response.status;
        if code != 200 {
            return Err(if code == 403 {
                ProviderCallError::Refused
            } else {
                ProviderCallError::Unavailable
            });
        }
        // Q2/Q4: an over-cap 200 is no answer.
        if response.body.len() > 65_536 {
            outcome = Some("invalid");
            return Err(ProviderCallError::Invalid);
        }
        let signature = response.signature.as_deref().unwrap_or_default();
        if !same_hex(
            signature,
            &sign_provider_response(&pairing.key, &nonce, 200, &response.body),
        ) {
            outcome = Some("invalid");
            return Err(ProviderCallError::Invalid);
        }
        let answer: serde_json::Value =
            match serde_json::from_slice(&response.body) {
                Ok(value) => value,
                Err(_) => {
                    outcome = Some("invalid");
                    return Err(ProviderCallError::Invalid);
                }
            };
        let field = |name: &str| answer.get(name).cloned().unwrap_or(serde_json::Value::Null);
        let echoed = field("v") == serde_json::json!(1)
            && field("connectionId") == serde_json::json!(pairing.connection_id)
            && field("userId") == serde_json::json!(pairing.user_id)
            && field("nonce") == serde_json::json!(nonce)
            && field("status") == serde_json::json!("ok");
        if !echoed {
            outcome = Some("invalid");
            return Err(ProviderCallError::Invalid);
        }
        let Some(spec) = payload else {
            return Ok(None);
        };
        let Some(payload_text) = field("payload").as_str().map(str::to_string) else {
            outcome = Some("invalid");
            return Err(ProviderCallError::Invalid);
        };
        let scope = PayloadScope {
            kind: spec.kind,
            connection_id: &pairing.connection_id,
            item_id: spec.item_id,
            origin: spec.origin,
            nonce: &nonce,
        };
        match open_provider_payload(&pairing.key, &scope, &payload_text) {
            Ok(text) => Ok(Some(text)),
            Err(_) => {
                outcome = Some("invalid");
                Err(ProviderCallError::Invalid)
            }
        }
    }
    .await;
    let logged = outcome.unwrap_or_else(|| status_class(status));
    tracing::info!(
        connection_id = %pairing.connection_id,
        path,
        outcome = logged,
        ms = started.elapsed().as_millis() as u64,
        "credential_provider.request"
    );
    result
}
