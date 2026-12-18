//! The external credential provider protocol, version 1
//! (TS `external-credentials.ts`, X1-X8): HKDF key
//! derivation, HMAC-signed requests and answers, and
//! AES-256-GCM payloads keyed per request. Every answer
//! that is not exactly right is treated as no answer by
//! the caller.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Key, Nonce};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

/// One paired provider as the client uses it. The key
/// never formats.
pub struct ProviderPairingKey(pub [u8; 32]);

impl std::fmt::Debug for ProviderPairingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProviderPairingKey([redacted])")
    }
}

/// Why a payload could not be opened or sealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProtocolError {
    /// The nonce is not 16 bytes of strict base64url.
    BadNonce,
    /// The payload is too short, not base64url, or fails authentication.
    BadPayload,
}

impl std::fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtocolError::BadNonce => f.write_str("bad nonce"),
            ProtocolError::BadPayload => f.write_str("bad payload"),
        }
    }
}

impl std::error::Error for ProtocolError {}

fn hkdf32(key: &[u8], salt: &[u8], info: &str) -> [u8; 32] {
    let derived = Hkdf::<Sha256>::new(Some(salt), key);
    let mut out = [0u8; 32];
    derived
        .expand(info.as_bytes(), &mut out)
        .expect("hkdf output is 32 bytes");
    out
}

/// X1: the request-signing key.
pub fn provider_request_key(key: &[u8]) -> [u8; 32] {
    hkdf32(key, &[], "ecp1 req")
}

/// X1: the answer-verifying key.
pub fn provider_response_key(key: &[u8]) -> [u8; 32] {
    hkdf32(key, &[], "ecp1 res")
}

/// X2: strict base64url without padding; text that does
/// not encode back to itself is refused.
pub fn decode_base64url(text: &str) -> Option<Vec<u8>> {
    if !text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    if URL_SAFE_NO_PAD.encode(&bytes) == text {
        Some(bytes)
    } else {
        None
    }
}

/// X2: base64url without padding.
pub fn encode_base64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

/// A key for one request, salted with its nonce (X1).
fn request_key(key: &[u8], nonce: &str, info: &str) -> Result<[u8; 32], ProtocolError> {
    let salt = decode_base64url(nonce).ok_or(ProtocolError::BadNonce)?;
    if salt.len() != 16 {
        return Err(ProtocolError::BadNonce);
    }
    Ok(hkdf32(key, &salt, info))
}

pub fn sha256_hex(body: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(body).into();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// X3: the signed text of a request.
pub fn canonical_request(method: &str, path: &str, ts: &str, nonce: &str, body: &str) -> String {
    [
        "req".to_string(),
        method.to_string(),
        path.to_string(),
        ts.to_string(),
        nonce.to_string(),
        sha256_hex(body.as_bytes()),
    ]
    .join("\n")
}

/// X3: HMAC-SHA-256 with the request key, lower-case hex.
pub fn sign_provider_request(key: &[u8], canonical: &str) -> String {
    hmac_hex(&provider_request_key(key), canonical.as_bytes())
}

/// X4: the signed text of an answer, HMAC with the answer key.
pub fn sign_provider_response(key: &[u8], request_nonce: &str, status: u16, body: &[u8]) -> String {
    let canonical = [
        "res".to_string(),
        request_nonce.to_string(),
        status.to_string(),
        sha256_hex(body),
    ]
    .join("\n");
    hmac_hex(&provider_response_key(key), canonical.as_bytes())
}

fn hmac_hex(key: &[u8], message: &[u8]) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(message);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// X4: constant-time equality for signatures.
pub fn same_hex(left: &str, right: &str) -> bool {
    let (a, b) = (left.as_bytes(), right.as_bytes());
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

/// What binds a sealed payload to one request (X5).
#[derive(Clone, Copy, Debug)]
pub struct PayloadScope<'a> {
    pub kind: &'a str,
    pub connection_id: &'a str,
    pub item_id: &'a str,
    pub origin: &'a str,
    pub nonce: &'a str,
}

fn payload_aad(scope: &PayloadScope<'_>) -> Vec<u8> {
    [
        scope.kind,
        scope.connection_id,
        scope.item_id,
        scope.origin,
        scope.nonce,
    ]
    .join("\n")
    .into_bytes()
}

/// What binds a sealed login to its save request (X6).
#[derive(Clone, Copy, Debug)]
pub struct SaveScope<'a> {
    pub connection_id: &'a str,
    pub origin: &'a str,
    pub request_id: &'a str,
    pub nonce: &'a str,
}

fn save_login_aad(scope: &SaveScope<'_>) -> Vec<u8> {
    [
        "save-req",
        scope.connection_id,
        scope.origin,
        scope.request_id,
    ]
    .join("\n")
    .into_bytes()
}

fn seal(key: &[u8], aad: &[u8], plaintext: &str, iv: &[u8]) -> Result<String, ProtocolError> {
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(key));
    let nonce = Nonce::from_slice(iv);
    let sealed = cipher
        .encrypt(
            nonce,
            Payload {
                msg: plaintext.as_bytes(),
                aad,
            },
        )
        .map_err(|_| ProtocolError::BadPayload)?;
    let mut out = Vec::with_capacity(iv.len() + sealed.len());
    out.extend_from_slice(iv);
    out.extend_from_slice(&sealed);
    Ok(encode_base64url(&out))
}

/// X6: encrypts a new login's values for one save request.
pub fn seal_save_login(
    key: &[u8],
    scope: &SaveScope<'_>,
    plaintext: &str,
    iv: &[u8],
) -> Result<String, ProtocolError> {
    let derived = request_key(key, scope.nonce, "ecp1 save")?;
    seal(&derived, &save_login_aad(scope), plaintext, iv)
}

/// X5: encrypts a payload as a provider does; the client
/// only opens them (and tests seal them).
pub fn seal_provider_payload(
    key: &[u8],
    scope: &PayloadScope<'_>,
    plaintext: &str,
    iv: &[u8],
) -> Result<String, ProtocolError> {
    let derived = request_key(key, scope.nonce, "ecp1 enc")?;
    seal(&derived, &payload_aad(scope), plaintext, iv)
}

/// X5: opens one payload; anything short or inauthentic
/// is refused.
pub fn open_provider_payload(
    key: &[u8],
    scope: &PayloadScope<'_>,
    payload: &str,
) -> Result<String, ProtocolError> {
    let bytes = decode_base64url(payload).ok_or(ProtocolError::BadPayload)?;
    if bytes.len() < 12 + 16 {
        return Err(ProtocolError::BadPayload);
    }
    let derived = request_key(key, scope.nonce, "ecp1 enc")?;
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&derived));
    let opened = cipher
        .decrypt(
            Nonce::from_slice(&bytes[..12]),
            Payload {
                msg: &bytes[12..],
                aad: &payload_aad(scope),
            },
        )
        .map_err(|_| ProtocolError::BadPayload)?;
    String::from_utf8(opened).map_err(|_| ProtocolError::BadPayload)
}

/// X7: what the person pastes into the provider's pair
/// command; shown once, never logged.
pub fn provider_pairing_string(connection_id: &str, user_id: &str, key: &[u8]) -> String {
    format!("ecp1.{connection_id}.{user_id}.{}", encode_base64url(key))
}

/// X7: whether an id fits the pairing string.
pub fn pairable_user_id(user_id: &str) -> bool {
    !user_id.is_empty()
        && user_id.chars().count() <= 128
        && user_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// X8: the origin as the protocol and the allowlist
/// compare it: http or https, no user, password, query,
/// fragment or path; kept as its origin.
pub fn canonical_provider_origin(text: &str) -> Option<String> {
    let url = url::Url::parse(text).ok()?;
    match url.scheme() {
        "http" | "https" => {}
        _ => return None,
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() || url.path() != "/" {
        return None;
    }
    Some(url.origin().ascii_serialization())
}
