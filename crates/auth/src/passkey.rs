//! TS sources: ~/projects/rakazo/packages/auth/src/passkey.ts
//! (`passkeyRelyingParty`, `androidApkKeyHashOrigin`),
//! ~/projects/rakazo/packages/auth/src/mobile-passkey.ts (PKCE-bound
//! one-time code exchange), and the Better Auth 1.7.30 passkey plugin
//! (`@better-auth/passkey` routes: generate-register-options,
//! generate-authenticate-options, verify-registration,
//! verify-authentication, list-user-passkeys, delete-passkey,
//! update-passkey; challenge cookie `better-auth.better-auth-passkey`,
//! 5-minute challenge lifetime).
//!
//! Ceremony *finish* (attestation/assertion verification) sits behind
//! [`PasskeyVerifier`] so tests drive the full flow with
//! [`FakePasskeyVerifier`]. The real webauthn-rs verifier compiles only
//! under the `passkey-real` feature; production wiring
//! ([`PasskeyService::from_env`]) stays disabled — no RP config, the
//! unconfigured-plugin 404 — whenever no real verifier can be built,
//! rather than generating options no ceremony could finish.

use std::{
    collections::HashMap,
    net::IpAddr,
    sync::{Arc, Mutex},
};

use base64::Engine;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::sessions::constant_time_eq;

/// Challenge cookie names (`better-auth.better-auth-passkey`, plus the
/// `__Secure-` twin mobile/web clients echo back verbatim).
pub const PASSKEY_CHALLENGE_COOKIE_NAMES: [&str; 2] = [
    "better-auth.better-auth-passkey",
    "__Secure-better-auth.better-auth-passkey",
];

/// Cookie name issued by generate-options (non-secure twin; the secure
/// prefix is a deployment concern of the cookie getter in TS).
pub const PASSKEY_CHALLENGE_COOKIE: &str = PASSKEY_CHALLENGE_COOKIE_NAMES[0];

/// Challenge lifetime: Better Auth passkey `MAX_AGE_IN_SECONDS = 60 * 5`.
pub const CHALLENGE_EXPIRES_IN_SECONDS: i64 = 5 * 60;

/// Mobile-passkey code lifetime (TS `CODE_EXPIRES_MS = 5 * 60_000`).
pub const MOBILE_CODE_EXPIRES_IN_SECONDS: i64 = 5 * 60;

/// Header carrying the mobile browser challenge into verify-authentication.
pub const MOBILE_CHALLENGE_HEADER: &str = "x-mobile-passkey-challenge";
/// Header carrying the minted one-time code back to the mobile page.
pub const MOBILE_CODE_HEADER: &str = "x-mobile-passkey-code";

/// Browser passkey sign-in page path for mobile clients (TS `MOBILE_PASSKEY_SIGN_IN_PATH`).
pub const MOBILE_PASSKEY_SIGN_IN_PATH: &str = "/api/auth/mobile-passkey";

// ---------------------------------------------------------------------------
// Relying-party configuration (passkey.ts)
// ---------------------------------------------------------------------------

/// The deployment's WebAuthn relying party, derived from its web origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasskeyConfig {
    pub rp_id: String,
    pub rp_name: String,
    /// Exact WebAuthn client origins (web origin first, then Android
    /// `android:apk-key-hash:` signers).
    pub origins: Vec<String>,
    /// The deployment web origin as configured (mobile-passkey page URL base).
    pub web_origin: String,
}

impl PasskeyConfig {
    /// Port of `passkeyRelyingParty`: loopback origins collapse to the
    /// `localhost` twin; IP hosts and non-HTTPS origins yield `None`
    /// (browsers cannot create passkeys there, so TS mounts no plugin).
    pub fn from_web_origin(web_origin: &str, android_cert_fingerprints: &[String]) -> Option<Self> {
        let (scheme, host_port) = web_origin.split_once("://")?;
        let host_port = host_port.split('/').next()?.trim_end_matches('/');
        if host_port.is_empty() {
            return None;
        }
        let host = host_port.rsplit_once(':').map_or(host_port, |(h, _)| h);
        // Strip brackets only for the ::1 host form; keep `[::1]:port`
        // host parsing to the bracketed span.
        let host = if let Some(rest) = host_port.strip_prefix('[') {
            rest.split(']').next()?
        } else {
            host
        };
        let origin = format!("{scheme}://{host_port}");
        let loopback = host == "localhost" || host == "127.0.0.1" || host == "::1";
        if loopback {
            let port_suffix = if host_port.starts_with('[') {
                host_port
                    .rsplit(':')
                    .next()
                    .filter(|_| host_port.contains("]:"))
            } else {
                host_port.rsplit_once(':').map(|(_, p)| p)
            };
            let local_origin = match port_suffix {
                Some(port) => format!("{scheme}://localhost:{port}"),
                None => format!("{scheme}://localhost"),
            };
            return Some(Self {
                rp_id: "localhost".to_owned(),
                rp_name: "Rakazo".to_owned(),
                origins: vec![local_origin],
                web_origin: web_origin.trim_end_matches('/').to_owned(),
            });
        }
        if host.parse::<IpAddr>().is_ok() || scheme != "https" {
            return None;
        }
        let mut origins = vec![origin];
        for fingerprint in android_cert_fingerprints {
            origins.extend(android_apk_key_hash_origins(fingerprint));
        }
        Some(Self {
            rp_id: host.to_owned(),
            rp_name: "Rakazo".to_owned(),
            origins,
            web_origin: web_origin.trim_end_matches('/').to_owned(),
        })
    }

    /// Production default: derive from `WEB_ORIGIN` (the same env name TS
    /// reads in `webOriginFromEnv`), falling back to the loopback twin.
    pub fn from_env() -> Option<Self> {
        let web_origin = std::env::var("WEB_ORIGIN")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "http://localhost:5173".to_owned());
        Self::from_web_origin(&web_origin, &[])
    }

    /// Loopback config for tests and scripted runs.
    pub fn localhost() -> Self {
        Self::from_web_origin("http://localhost:5173", &[]).expect("loopback config")
    }
}

/// Android Credential Manager origins for one SHA-256 signer fingerprint
/// (TS `androidApkKeyHashOrigin`): base64url and unpadded standard base64.
pub fn android_apk_key_hash_origins(fingerprint: &str) -> Vec<String> {
    let hex: String = fingerprint.replace(':', "").trim().to_owned();
    if hex.len() != 64 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Vec::new();
    }
    let mut hash = [0u8; 32];
    for (i, byte) in hash.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap_or(0);
    }
    let url_encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(hash);
    let std_encoded = base64::engine::general_purpose::STANDARD.encode(hash);
    let std_unpadded = std_encoded.trim_end_matches('=');
    let mut encodings = vec![url_encoded];
    if std_unpadded != encodings[0] {
        encodings.push(std_unpadded.to_owned());
    }
    encodings
        .into_iter()
        .map(|encoded| format!("android:apk-key-hash:{encoded}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Credential + challenge records and the in-memory store
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum PasskeyError {
    #[error("invalid passkey response: {0}")]
    InvalidResponse(String),
    #[error("passkey verification failed")]
    VerificationFailed,
    #[error("passkey verification is not configured")]
    Unavailable,
    #[error("passkey internal error: {0}")]
    Internal(String),
}

pub type PasskeyResult<T> = Result<T, PasskeyError>;

/// One stored passkey credential (TS `passkey` table row).
#[derive(Clone, Debug)]
pub struct CredentialRecord {
    pub id: String,
    pub name: Option<String>,
    pub user_id: String,
    /// Client-facing credential id, base64url as presented by the browser.
    pub credential_id: String,
    /// COSE public key bytes (fake verifier: its test bytes).
    pub public_key: Vec<u8>,
    pub counter: u64,
    /// `singleDevice` | `multiDevice` (SimpleWebAuthn `credentialDeviceType`).
    pub device_type: String,
    pub backed_up: bool,
    /// Comma-joined transports, TS storage form (empty = none recorded).
    pub transports: String,
    pub aaguid: Option<String>,
    pub created_at_unix: i64,
    pub updated_at_unix: i64,
    /// Serialized webauthn-rs `Passkey` when the real verifier stored it;
    /// used to rebuild discoverable-authentication state.
    pub native: Option<serde_json::Value>,
}

/// The passkey row as JSON (Better Auth field names). `created_at` is
/// supplied ISO-8601 by the caller (this crate carries no clock format).
#[derive(Clone, Debug, Serialize)]
pub struct PasskeyDto {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(rename = "userId")]
    pub user_id: String,
    #[serde(rename = "credentialID")]
    pub credential_id: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    pub counter: u64,
    #[serde(rename = "deviceType")]
    pub device_type: String,
    #[serde(rename = "backedUp")]
    pub backed_up: bool,
    pub transports: String,
    #[serde(rename = "createdAt")]
    pub created_at: String,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aaguid: Option<String>,
}

impl CredentialRecord {
    pub fn dto(&self, created_at_iso: &str, updated_at_iso: &str) -> PasskeyDto {
        PasskeyDto {
            id: self.id.clone(),
            name: self.name.clone(),
            user_id: self.user_id.clone(),
            credential_id: self.credential_id.clone(),
            // TS stores `base64.encode(publicKey)` (standard alphabet).
            public_key: base64::engine::general_purpose::STANDARD.encode(&self.public_key),
            counter: self.counter,
            device_type: self.device_type.clone(),
            backed_up: self.backed_up,
            transports: self.transports.clone(),
            created_at: created_at_iso.to_owned(),
            updated_at: updated_at_iso.to_owned(),
            aaguid: self.aaguid.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ceremony {
    Registration,
    Authentication,
}

/// A minted WebAuthn challenge bound to its ceremony (TS verification row).
#[derive(Clone, Debug)]
pub struct StoredChallenge {
    pub ceremony: Ceremony,
    pub expected_challenge: String,
    pub user_id: String,
    pub expires_at_unix: i64,
}

/// A consumed-once mobile-passkey code: the browser challenge it was
/// minted under plus the signed session value to hand to the phone.
/// TS encrypts the token at rest (`symmetricEncrypt`); this in-memory
/// Wave-8 store keeps the signed value only, for the 5-minute TTL.
#[derive(Clone, Debug)]
pub struct StoredMobileCode {
    pub challenge: String,
    pub signed_token: String,
    pub expires_at_unix: i64,
}

#[derive(Default)]
struct PasskeyInner {
    credentials_by_id: HashMap<String, CredentialRecord>,
    challenges: HashMap<String, StoredChallenge>,
    mobile_codes: HashMap<String, StoredMobileCode>,
}

/// Cloneable handle over the in-memory credential/challenge store.
/// TODO(wave-8+): Postgres twin over the Better Auth `passkey` and
/// `verification` tables behind this same method seam.
#[derive(Clone)]
pub struct PasskeyStore {
    inner: Arc<Mutex<PasskeyInner>>,
}

impl Default for PasskeyStore {
    fn default() -> Self {
        Self::new_in_memory()
    }
}

impl PasskeyStore {
    pub fn new_in_memory() -> Self {
        Self {
            inner: Arc::new(Mutex::new(PasskeyInner::default())),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PasskeyInner> {
        self.inner.lock().expect("passkey store poisoned")
    }

    pub fn list_for_user(&self, user_id: &str) -> Vec<CredentialRecord> {
        let inner = self.lock();
        let mut rows: Vec<CredentialRecord> = inner
            .credentials_by_id
            .values()
            .filter(|row| row.user_id == user_id)
            .cloned()
            .collect();
        rows.sort_by_key(|row| row.created_at_unix);
        rows
    }

    pub fn get_by_credential_id(&self, credential_id: &str) -> Option<CredentialRecord> {
        self.lock().credentials_by_id.get(credential_id).cloned()
    }

    pub fn get_by_id(&self, id: &str) -> Option<CredentialRecord> {
        self.lock()
            .credentials_by_id
            .values()
            .find(|row| row.id == id)
            .cloned()
    }

    /// Insert a credential; `false` when the credential id already exists
    /// (TS relies on the table unique constraint / PREVIOUSLY_REGISTERED).
    pub fn insert_credential(&self, record: CredentialRecord) -> bool {
        let mut inner = self.lock();
        if inner.credentials_by_id.contains_key(&record.credential_id) {
            return false;
        }
        inner
            .credentials_by_id
            .insert(record.credential_id.clone(), record);
        true
    }

    pub fn update_counter(&self, credential_id: &str, new_counter: u64, now_unix: i64) {
        let mut inner = self.lock();
        if let Some(row) = inner.credentials_by_id.get_mut(credential_id) {
            row.counter = new_counter;
            row.updated_at_unix = now_unix;
        }
    }

    pub fn rename(&self, id: &str, name: &str, now_unix: i64) -> Option<CredentialRecord> {
        let mut inner = self.lock();
        let row = inner
            .credentials_by_id
            .values_mut()
            .find(|row| row.id == id)?;
        row.name = Some(name.to_owned());
        row.updated_at_unix = now_unix;
        Some(row.clone())
    }

    pub fn delete(&self, id: &str) -> bool {
        let mut inner = self.lock();
        let Some(key) = inner
            .credentials_by_id
            .values()
            .find(|row| row.id == id)
            .map(|row| row.credential_id.clone())
        else {
            return false;
        };
        inner.credentials_by_id.remove(&key).is_some()
    }

    pub fn put_challenge(&self, token: String, challenge: StoredChallenge) {
        self.lock().challenges.insert(token, challenge);
    }

    /// Consume a challenge exactly once (TS `consumeVerificationValue`):
    /// expired rows are dropped and read as missing.
    pub fn consume_challenge(&self, token: &str, now_unix: i64) -> Option<StoredChallenge> {
        let mut inner = self.lock();
        let row = inner.challenges.remove(token)?;
        if now_unix >= row.expires_at_unix {
            return None;
        }
        Some(row)
    }

    pub fn put_mobile_code(&self, code: String, stored: StoredMobileCode) {
        self.lock().mobile_codes.insert(code, stored);
    }

    /// Consume a mobile code atomically: a wrong verifier still spends it
    /// (TS comment in mobile-passkey.ts exchange).
    pub fn consume_mobile_code(&self, code: &str, now_unix: i64) -> Option<StoredMobileCode> {
        let mut inner = self.lock();
        let row = inner.mobile_codes.remove(code)?;
        if now_unix >= row.expires_at_unix {
            return None;
        }
        Some(row)
    }
}

// ---------------------------------------------------------------------------
// Verifier seam: options generation + ceremony finish
// ---------------------------------------------------------------------------

/// Attestation outcome handed back to the store layer.
#[derive(Clone, Debug)]
pub struct VerifiedRegistration {
    pub credential_id: String,
    pub public_key: Vec<u8>,
    pub counter: u64,
    pub device_type: String,
    pub backed_up: bool,
    pub aaguid: Option<String>,
    pub native: Option<serde_json::Value>,
}

/// Assertion outcome: the authenticator's new signature counter.
#[derive(Clone, Copy, Debug)]
pub struct VerifiedAuthentication {
    pub new_counter: u64,
}

/// The WebAuthn verifier seam. `generate_*` returns the options JSON sent
/// to the browser plus the challenge string the caller stores. `finish_*`
/// receives the client `response` object (`{id, rawId, type, response}`).
pub trait PasskeyVerifier: Send + Sync {
    fn generate_registration_options(
        &self,
        config: &PasskeyConfig,
        user_id: &str,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)>;

    fn generate_authentication_options(
        &self,
        config: &PasskeyConfig,
        credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)>;

    fn finish_registration(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
    ) -> PasskeyResult<VerifiedRegistration>;

    fn finish_authentication(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
        credential: &CredentialRecord,
    ) -> PasskeyResult<VerifiedAuthentication>;
}

/// 32 random bytes, base64url-no-pad (43 chars) — session-token entropy
/// reused for challenges, verification tokens and mobile verifiers.
pub fn random_b64url_token() -> PasskeyResult<String> {
    crate::sessions::generate_session_token().map_err(|e| PasskeyError::Internal(e.to_string()))
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn b64url_decode(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text.trim_end_matches('='))
        .ok()
}

/// SimpleWebAuthn's default offered algorithms (TS types.ts: EdDSA,
/// ES256, RS256 lead the bundled list).
const DEFAULT_PUB_KEY_CRED_PARAMS: [(bool, i64); 3] = [(false, -8), (false, -7), (false, -257)];

fn credential_descriptor(credential_id: &str, transports: &str) -> serde_json::Value {
    let mut descriptor = serde_json::json!({
        "id": credential_id,
        "type": "public-key",
    });
    let transports: Vec<&str> = transports.split(',').filter(|t| !t.is_empty()).collect();
    if !transports.is_empty() {
        descriptor["transports"] = serde_json::json!(transports);
    }
    descriptor
}

/// Hand-rolled options generation (SimpleWebAuthn-compatible shapes)
/// used when no real verifier is compiled. Finish always refuses.
pub struct HandRolledOptionsVerifier;

impl HandRolledOptionsVerifier {
    fn registration_options(
        config: &PasskeyConfig,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)> {
        let challenge = random_b64url_token()?;
        // TS generates a random user handle per ceremony, never the
        // account id; the binding to the user rides the challenge row.
        let user_handle = random_b64url_token()?;
        let mut selection = serde_json::json!({
            "residentKey": "preferred",
            "userVerification": "preferred",
        });
        if let Some(attachment) = authenticator_attachment {
            selection["authenticatorAttachment"] = serde_json::json!(attachment);
        }
        let options = serde_json::json!({
            "challenge": challenge,
            "rp": { "name": config.rp_name, "id": config.rp_id },
            "user": {
                "id": user_handle,
                "name": user_name,
                "displayName": user_display_name,
            },
            "pubKeyCredParams": DEFAULT_PUB_KEY_CRED_PARAMS
                .iter()
                .map(|(_, alg)| serde_json::json!({ "type": "public-key", "alg": alg }))
                .collect::<Vec<_>>(),
            "timeout": 60_000,
            "excludeCredentials": exclude_credential_ids
                .iter()
                .map(|id| credential_descriptor(id, ""))
                .collect::<Vec<_>>(),
            "authenticatorSelection": selection,
            "attestation": "none",
        });
        Ok((options, challenge))
    }

    fn authentication_options(
        config: &PasskeyConfig,
        credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)> {
        let challenge = random_b64url_token()?;
        let mut options = serde_json::json!({
            "challenge": challenge,
            "timeout": 60_000,
            "rpId": config.rp_id,
            "userVerification": "preferred",
        });
        if !credentials.is_empty() {
            options["allowCredentials"] = serde_json::json!(
                credentials
                    .iter()
                    .map(|c| credential_descriptor(&c.credential_id, &c.transports))
                    .collect::<Vec<_>>()
            );
        }
        Ok((options, challenge))
    }
}

impl PasskeyVerifier for HandRolledOptionsVerifier {
    fn generate_registration_options(
        &self,
        config: &PasskeyConfig,
        _user_id: &str,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)> {
        Self::registration_options(
            config,
            user_name,
            user_display_name,
            exclude_credential_ids,
            authenticator_attachment,
        )
    }

    fn generate_authentication_options(
        &self,
        config: &PasskeyConfig,
        credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)> {
        Self::authentication_options(config, credentials)
    }

    fn finish_registration(
        &self,
        _expected_challenge: &str,
        _response: &serde_json::Value,
    ) -> PasskeyResult<VerifiedRegistration> {
        Err(PasskeyError::Unavailable)
    }

    fn finish_authentication(
        &self,
        _expected_challenge: &str,
        _response: &serde_json::Value,
        _credential: &CredentialRecord,
    ) -> PasskeyResult<VerifiedAuthentication> {
        Err(PasskeyError::Unavailable)
    }
}

/// Extract the client-data `challenge` + `type` from a ceremony response.
fn client_data(response: &serde_json::Value) -> Option<(String, String)> {
    let encoded = response.pointer("/response/clientDataJSON")?.as_str()?;
    let bytes = b64url_decode(encoded)?;
    let parsed: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    Some((
        parsed.get("challenge")?.as_str()?.to_owned(),
        parsed.get("type")?.as_str()?.to_owned(),
    ))
}

fn response_credential_id(response: &serde_json::Value) -> Option<String> {
    response
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Deterministic test double: checks the client-data challenge/type and
/// accepts, deriving the "public key" from the attestation bytes. Tests
/// for ceremony *plumbing* (challenge storage, cookie binding, session
/// creation, counter updates) use explainable outcomes, not real crypto.
pub struct FakePasskeyVerifier;

impl PasskeyVerifier for FakePasskeyVerifier {
    fn generate_registration_options(
        &self,
        config: &PasskeyConfig,
        _user_id: &str,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)> {
        HandRolledOptionsVerifier::registration_options(
            config,
            user_name,
            user_display_name,
            exclude_credential_ids,
            authenticator_attachment,
        )
    }

    fn generate_authentication_options(
        &self,
        config: &PasskeyConfig,
        credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)> {
        HandRolledOptionsVerifier::authentication_options(config, credentials)
    }

    fn finish_registration(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
    ) -> PasskeyResult<VerifiedRegistration> {
        let (challenge, kind) = client_data(response)
            .ok_or_else(|| PasskeyError::InvalidResponse("missing clientDataJSON".into()))?;
        if challenge != expected_challenge || kind != "webauthn.create" {
            return Err(PasskeyError::VerificationFailed);
        }
        let credential_id = response_credential_id(response)
            .ok_or_else(|| PasskeyError::InvalidResponse("missing credential id".into()))?;
        let public_key = response
            .pointer("/response/attestationObject")
            .and_then(serde_json::Value::as_str)
            .and_then(b64url_decode)
            .filter(|bytes| !bytes.is_empty())
            .unwrap_or_else(|| b"fake-passkey-public-key".to_vec());
        Ok(VerifiedRegistration {
            credential_id,
            public_key,
            counter: 0,
            device_type: "singleDevice".to_owned(),
            backed_up: false,
            aaguid: None,
            native: None,
        })
    }

    fn finish_authentication(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
        credential: &CredentialRecord,
    ) -> PasskeyResult<VerifiedAuthentication> {
        let (challenge, kind) = client_data(response)
            .ok_or_else(|| PasskeyError::InvalidResponse("missing clientDataJSON".into()))?;
        if challenge != expected_challenge || kind != "webauthn.get" {
            return Err(PasskeyError::VerificationFailed);
        }
        if response_credential_id(response).as_deref() != Some(credential.credential_id.as_str()) {
            return Err(PasskeyError::VerificationFailed);
        }
        Ok(VerifiedAuthentication {
            new_counter: credential.counter + 1,
        })
    }
}

// ---------------------------------------------------------------------------
// Mobile-passkey PKCE helpers (mobile-passkey.ts)
// ---------------------------------------------------------------------------

/// `challengeOf(verifier)`: base64url(SHA-256(verifier)).
pub fn mobile_challenge_of(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

/// Constant-time check of a stored challenge against a presented verifier.
pub fn mobile_challenge_matches(stored_challenge: &str, verifier: &str) -> bool {
    constant_time_eq(
        stored_challenge.as_bytes(),
        mobile_challenge_of(verifier).as_bytes(),
    )
}

/// TS `CHALLENGE_PATTERN = /^[A-Za-z0-9_-]{43}$/`.
pub fn is_mobile_challenge(value: &str) -> bool {
    value.len() == 43
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

// ---------------------------------------------------------------------------
// Service facade used by the api binary
// ---------------------------------------------------------------------------

/// Store + relying-party config + verifier behind one cloneable handle.
#[derive(Clone)]
pub struct PasskeyService {
    store: PasskeyStore,
    config: Option<PasskeyConfig>,
    verifier: Arc<dyn PasskeyVerifier>,
}

impl Default for PasskeyService {
    fn default() -> Self {
        Self::from_env()
    }
}

impl PasskeyService {
    pub fn new(config: Option<PasskeyConfig>, verifier: Arc<dyn PasskeyVerifier>) -> Self {
        Self {
            store: PasskeyStore::new_in_memory(),
            config,
            verifier,
        }
    }

    /// Production wiring: config derived from `WEB_ORIGIN`; verifier is
    /// the real webauthn-rs one under `passkey-real`. When no real
    /// verifier can be built (feature off, or webauthn-rs rejects the
    /// RP/origins) the service is *disabled* instead: `config()` is
    /// `None`, so every passkey route answers the unconfigured-plugin
    /// 404 exactly like TS mounting no plugin (`index.ts`:
    /// `relyingParty ? passkey(...) : []`). Options are never generated
    /// by a verifier that cannot finish a ceremony — the previous
    /// hand-rolled fallback paired a `Some(config)` with a finish that
    /// always refused, which surfaced in api/auth scope as a 501.
    pub fn from_env() -> Self {
        #[cfg(feature = "passkey-real")]
        if let Some((config, real)) = PasskeyConfig::from_env().and_then(|config| {
            WebauthnPasskeyVerifier::new(&config)
                .ok()
                .map(|real| (config, real))
        }) {
            return Self::new(Some(config), Arc::new(real));
        }
        Self::disabled()
    }

    /// Test/scripted wiring: loopback RP with the given verifier.
    pub fn with_verifier(verifier: Arc<dyn PasskeyVerifier>) -> Self {
        Self::new(Some(PasskeyConfig::localhost()), verifier)
    }

    /// No relying party (TS mounts no passkey plugin in this state).
    pub fn disabled() -> Self {
        Self::new(None, Arc::new(HandRolledOptionsVerifier))
    }

    pub fn store(&self) -> &PasskeyStore {
        &self.store
    }

    pub fn config(&self) -> Option<&PasskeyConfig> {
        self.config.as_ref()
    }

    pub fn verifier(&self) -> &Arc<dyn PasskeyVerifier> {
        &self.verifier
    }

    pub fn generate_registration_options(
        &self,
        user_id: &str,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)> {
        let config = self.config.as_ref().ok_or(PasskeyError::Unavailable)?;
        self.verifier.generate_registration_options(
            config,
            user_id,
            user_name,
            user_display_name,
            exclude_credential_ids,
            authenticator_attachment,
        )
    }

    pub fn generate_authentication_options(
        &self,
        credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)> {
        let config = self.config.as_ref().ok_or(PasskeyError::Unavailable)?;
        self.verifier
            .generate_authentication_options(config, credentials)
    }

    pub fn finish_registration(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
    ) -> PasskeyResult<VerifiedRegistration> {
        self.verifier
            .finish_registration(expected_challenge, response)
    }

    pub fn finish_authentication(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
        credential: &CredentialRecord,
    ) -> PasskeyResult<VerifiedAuthentication> {
        self.verifier
            .finish_authentication(expected_challenge, response, credential)
    }
}

// ---------------------------------------------------------------------------
// Real verifier (webauthn-rs), compiled only under `passkey-real`
// ---------------------------------------------------------------------------

#[cfg(feature = "passkey-real")]
fn user_uuid(user_id: &str) -> webauthn_rs::prelude::Uuid {
    let digest = Sha256::digest(user_id.as_bytes());
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    webauthn_rs::prelude::Uuid::from_bytes(bytes)
}

/// Real attestation/assertion verification. Ceremony state objects are
/// kept in memory keyed by their challenge string (single-use: removed
/// on finish, success or failure).
#[cfg(feature = "passkey-real")]
pub struct WebauthnPasskeyVerifier {
    webauthn: webauthn_rs::prelude::Webauthn,
    registrations: Mutex<HashMap<String, webauthn_rs::prelude::PasskeyRegistration>>,
    authentications: Mutex<HashMap<String, webauthn_rs::prelude::DiscoverableAuthentication>>,
}

#[cfg(feature = "passkey-real")]
impl WebauthnPasskeyVerifier {
    pub fn new(config: &PasskeyConfig) -> PasskeyResult<Self> {
        use webauthn_rs::prelude::*;
        let origins: Vec<Url> = config
            .origins
            .iter()
            .filter_map(|origin| Url::parse(origin).ok())
            .filter(|url| url.scheme() == "http" || url.scheme() == "https")
            .collect();
        let first = origins.first().cloned().ok_or(PasskeyError::Unavailable)?;
        let mut builder = WebauthnBuilder::new(&config.rp_id, &first)
            .map_err(|e| PasskeyError::Internal(e.to_string()))?;
        for extra in origins.iter().skip(1) {
            builder = builder.append_allowed_origin(extra);
        }
        let webauthn = builder
            .build()
            .map_err(|e| PasskeyError::Internal(e.to_string()))?;
        Ok(Self {
            webauthn,
            registrations: Mutex::new(HashMap::new()),
            authentications: Mutex::new(HashMap::new()),
        })
    }

    /// webauthn-rs serializes ceremony options as `{"publicKey": {...}}`
    /// (the `navigator.credentials.create/get` argument object);
    /// Better Auth serves the bare options, and the bundled clients
    /// spread the response into `{ publicKey }` themselves (mobile
    /// passkey page: `options.challenge` at the top level). Unwrap so
    /// the HTTP shape matches TS — and so `challenge` is where both
    /// [`Self::challenge_of`] and clients look for it.
    fn unwrap_public_key_options(options: serde_json::Value) -> serde_json::Value {
        options.get("publicKey").cloned().unwrap_or(options)
    }

    fn challenge_of(options: &serde_json::Value) -> PasskeyResult<String> {
        options
            .get("challenge")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| PasskeyError::Internal("options without challenge".into()))
    }
}

/// One decoded COSE field value: an integer label's payload is either
/// an int (kty/alg/crv) or a byte string (coordinates, RSA n/e); which
/// is which depends on the kty that may appear later in the map, so
/// both are kept until the whole map is read.
#[cfg(feature = "passkey-real")]
enum CoseScalar {
    Int(i64),
    Bytes(Vec<u8>),
}

/// Minimal cursor over CBOR input: major types for unsigned/negative
/// ints, byte strings, arrays, maps and simple values, with the
/// definite-length widths 24-27. Indefinite lengths and reserved
/// additional information are malformed here and fail closed.
#[cfg(feature = "passkey-real")]
struct CborCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

#[cfg(feature = "passkey-real")]
impl<'a> CborCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn take_n(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        let slice = self.bytes.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn take(&mut self, n: u64) -> Option<&'a [u8]> {
        self.take_n(usize::try_from(n).ok()?)
    }

    fn head(&mut self) -> Option<(u8, u64)> {
        let first = *self.bytes.get(self.pos)?;
        self.pos += 1;
        let major = first >> 5;
        let info = first & 0x1f;
        let arg = match info {
            0..=23 => u64::from(info),
            24 => u64::from(self.take_n(1)?[0]),
            25 => {
                let b = self.take_n(2)?;
                u64::from(u16::from_be_bytes([b[0], b[1]]))
            }
            26 => {
                let b = self.take_n(4)?;
                u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            }
            27 => {
                let b = self.take_n(8)?;
                u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
            }
            _ => return None,
        };
        Some((major, arg))
    }

    fn int(&mut self) -> Option<i64> {
        let (major, arg) = self.head()?;
        match major {
            0 => i64::try_from(arg).ok(),
            1 => Some((-1i64).checked_sub(i64::try_from(arg).ok()?)?),
            _ => None,
        }
    }

    fn scalar(&mut self) -> Option<CoseScalar> {
        let (major, arg) = self.head()?;
        match major {
            0 => Some(CoseScalar::Int(i64::try_from(arg).ok()?)),
            1 => Some(CoseScalar::Int(
                (-1i64).checked_sub(i64::try_from(arg).ok()?)?,
            )),
            2 => Some(CoseScalar::Bytes(self.take(arg)?.to_vec())),
            _ => None,
        }
    }

    /// Skip one item of any major type (unknown COSE labels such as a
    /// kid byte string). Depth-bounded so nested garbage cannot smash
    /// the stack; container counts above the remaining byte count are
    /// impossible (every item takes at least one byte) and rejected.
    fn skip(&mut self, depth: u32) -> Option<()> {
        if depth == 0 {
            return None;
        }
        let (major, arg) = self.head()?;
        let remaining = (self.bytes.len() - self.pos) as u64;
        match major {
            0 | 1 | 7 => Some(()),
            2 | 3 => {
                self.take(arg)?;
                Some(())
            }
            4 => {
                if arg > remaining {
                    return None;
                }
                for _ in 0..arg {
                    self.skip(depth - 1)?;
                }
                Some(())
            }
            5 => {
                let items = arg.checked_mul(2)?;
                if items > remaining {
                    return None;
                }
                for _ in 0..items {
                    self.skip(depth - 1)?;
                }
                Some(())
            }
            _ => None,
        }
    }
}

/// Parse one raw COSE_Key CBOR map (the SimpleWebAuthn
/// `credential.publicKey` bytes Better Auth stores base64-encoded)
/// into a webauthn-rs [`COSEKey`](webauthn_rs::prelude::COSEKey):
/// labels 1 (kty), 3 (alg), -1 (crv, or RSA n), -2 (x, or RSA e),
/// -3 (y). Unknown kty/alg/crv, a kty/alg mismatch, wrong scalar
/// types, EC2/OKP coordinate lengths that do not match the curve,
/// trailing bytes and any other malformed CBOR return `None`.
#[cfg(feature = "passkey-real")]
fn parse_cose_cbor(bytes: &[u8]) -> Option<webauthn_rs::prelude::COSEKey> {
    use webauthn_rs::prelude::*;
    let mut cur = CborCursor::new(bytes);
    let (major, count) = cur.head()?;
    if major != 5 || count > bytes.len() as u64 {
        return None;
    }
    let mut kty: Option<i64> = None;
    let mut alg: Option<i64> = None;
    let mut field_m1: Option<CoseScalar> = None;
    let mut field_m2: Option<CoseScalar> = None;
    let mut field_m3: Option<CoseScalar> = None;
    for _ in 0..count {
        match cur.int()? {
            1 => {
                if kty.is_some() {
                    return None;
                }
                kty = Some(cur.int()?);
            }
            3 => {
                if alg.is_some() {
                    return None;
                }
                alg = Some(cur.int()?);
            }
            -1 => {
                if field_m1.is_some() {
                    return None;
                }
                field_m1 = Some(cur.scalar()?);
            }
            -2 => {
                if field_m2.is_some() {
                    return None;
                }
                field_m2 = Some(cur.scalar()?);
            }
            -3 => {
                if field_m3.is_some() {
                    return None;
                }
                field_m3 = Some(cur.scalar()?);
            }
            _ => cur.skip(8)?,
        }
    }
    if cur.pos != bytes.len() {
        return None;
    }
    let algorithm = match alg? {
        -7 => COSEAlgorithm::ES256,
        -35 => COSEAlgorithm::ES384,
        -36 => COSEAlgorithm::ES512,
        -257 => COSEAlgorithm::RS256,
        -258 => COSEAlgorithm::RS384,
        -259 => COSEAlgorithm::RS512,
        -37 => COSEAlgorithm::PS256,
        -38 => COSEAlgorithm::PS384,
        -39 => COSEAlgorithm::PS512,
        -8 => COSEAlgorithm::EDDSA,
        _ => return None,
    };
    let as_int = |field: &Option<CoseScalar>| match field {
        Some(CoseScalar::Int(value)) => Some(*value),
        _ => None,
    };
    let as_bytes = |field: &Option<CoseScalar>| match field {
        Some(CoseScalar::Bytes(value)) => Some(value.clone()),
        _ => None,
    };
    let key = match kty? {
        // EC2: crv -1, x -2, y -3 (ES256/384/512 only).
        2 => {
            if !matches!(
                algorithm,
                COSEAlgorithm::ES256 | COSEAlgorithm::ES384 | COSEAlgorithm::ES512
            ) {
                return None;
            }
            let (curve, coord_len) = match as_int(&field_m1)? {
                1 => (ECDSACurve::SECP256R1, 32),
                2 => (ECDSACurve::SECP384R1, 48),
                3 => (ECDSACurve::SECP521R1, 66),
                _ => return None,
            };
            let x = as_bytes(&field_m2)?;
            let y = as_bytes(&field_m3)?;
            if x.len() != coord_len || y.len() != coord_len {
                return None;
            }
            COSEKeyType::EC_EC2(COSEEC2Key {
                curve,
                x: x.into(),
                y: y.into(),
            })
        }
        // OKP: crv -1, x -2 (EdDSA only; X25519/X448 are ECDH-only and
        // have no EDDSACurve, so they fail closed here).
        1 => {
            if algorithm != COSEAlgorithm::EDDSA {
                return None;
            }
            let (curve, coord_len) = match as_int(&field_m1)? {
                6 => (EDDSACurve::ED25519, 32),
                7 => (EDDSACurve::ED448, 57),
                _ => return None,
            };
            let x = as_bytes(&field_m2)?;
            if x.len() != coord_len {
                return None;
            }
            COSEKeyType::EC_OKP(COSEOKPKey { curve, x: x.into() })
        }
        // RSA: n -1, e -2 as a big-endian exponent of at most 3 bytes,
        // right-aligned into webauthn-rs's `[u8; 3]`.
        3 => {
            if !matches!(
                algorithm,
                COSEAlgorithm::RS256
                    | COSEAlgorithm::RS384
                    | COSEAlgorithm::RS512
                    | COSEAlgorithm::PS256
                    | COSEAlgorithm::PS384
                    | COSEAlgorithm::PS512
            ) {
                return None;
            }
            let n = as_bytes(&field_m1)?;
            if n.is_empty() {
                return None;
            }
            let e_bytes = as_bytes(&field_m2)?;
            if e_bytes.is_empty() || e_bytes.len() > 3 {
                return None;
            }
            let mut e = [0u8; 3];
            e[3 - e_bytes.len()..].copy_from_slice(&e_bytes);
            COSEKeyType::RSA(COSERSAKey { n: n.into(), e })
        }
        _ => return None,
    };
    Some(COSEKey {
        type_: algorithm,
        key,
    })
}

/// Decode a TS-stored passkey public key into a webauthn-rs COSE key.
/// The primary form is raw COSE CBOR: Better Auth stores
/// `base64.encode(credential.publicKey)` (standard padded base64 of
/// the raw COSE bytes) in the `passkey.publicKey` column, and the
/// Postgres reader standard-base64-decodes that column into
/// `CredentialRecord.public_key` bytes. Guarded fallback: bytes that
/// are themselves base64/base64url text (standard or URL-safe,
/// padded or not) are decoded first and then parsed as CBOR, so a
/// caller that skipped the column decode still verifies. Anything
/// else, or any malformed input in either form, returns `None`.
#[cfg(feature = "passkey-real")]
fn cose_key_from_cbor(bytes: &[u8]) -> Option<webauthn_rs::prelude::COSEKey> {
    if let Some(key) = parse_cose_cbor(bytes) {
        return Some(key);
    }
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.is_empty()
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-' | b'_' | b'='))
    {
        return None;
    }
    use base64::engine::general_purpose;
    for decoded in [
        general_purpose::STANDARD.decode(text),
        general_purpose::URL_SAFE.decode(text),
        general_purpose::STANDARD_NO_PAD.decode(text),
        general_purpose::URL_SAFE_NO_PAD.decode(text),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(key) = parse_cose_cbor(&decoded) {
            return Some(key);
        }
    }
    None
}

/// Rebuild the webauthn-rs [`Passkey`](webauthn_rs::prelude::Passkey) for
/// a stored credential whose native blob is absent. Rows read back from
/// Postgres carry no native column (`auth_store_pg` decodes
/// `native: None`), but the `publicKey` column round-trips the exact
/// COSE-key JSON bytes `finish_registration` stored in
/// `public_key`, and the credential id/counter/device type rode along
/// in their own columns — enough to rebuild a verifiable credential.
///
/// Also accepts the TS/Better Auth storage form: `publicKey` as raw
/// COSE CBOR bytes (credentials registered before the Rust cutover),
/// decoded by [`cose_key_from_cbor`].
///
/// Returns `None` when the stored public key is neither form: the
/// caller maps that to a verification failure, never to
/// "unavailable".
#[cfg(feature = "passkey-real")]
fn passkey_from_record(credential: &CredentialRecord) -> Option<webauthn_rs::prelude::Passkey> {
    if let Some(native) = &credential.native {
        return serde_json::from_value(native.clone()).ok();
    }
    // The stored b64url string must decode; it is also the serde form
    // of webauthn-rs `HumanBinaryData` used for `cred_id` below.
    b64url_decode(&credential.credential_id)?;
    let cose_key: serde_json::Value = match serde_json::from_slice(&credential.public_key) {
        Ok(v) => v,
        Err(_) => serde_json::to_value(cose_key_from_cbor(&credential.public_key)?).ok()?,
    };
    // Backup eligibility is not a stored column (registration records
    // the synced-platform defaults); synced passkeys assert BE=1 and
    // webauthn-rs rejects an BE mismatch, so infer it from the device
    // type the registration path recorded. A mismatch fails closed as
    // a verification failure, never as an acceptance.
    let backup_eligible = credential.backed_up || credential.device_type == "multiDevice";
    let blob = serde_json::json!({
        "cred": {
            "cred_id": credential.credential_id,
            "cred": cose_key,
            "counter": u32::try_from(credential.counter).unwrap_or(u32::MAX),
            "transports": null,
            "user_verified": true,
            "backup_eligible": backup_eligible,
            "backup_state": credential.backed_up,
            // Matches the `WebauthnBuilder` default policy our
            // registrations record in the native blob.
            "registration_policy": "required",
            "extensions": {
                "appid": "NotRequested",
                "cred_props": "Ignored",
                "cred_protect": "Ignored",
                "hmac_create_secret": "NotRequested",
            },
            "attestation": { "data": "None", "metadata": "None" },
            "attestation_format": "none",
        }
    });
    serde_json::from_value(blob).ok()
}

#[cfg(feature = "passkey-real")]
impl PasskeyVerifier for WebauthnPasskeyVerifier {
    fn generate_registration_options(
        &self,
        _config: &PasskeyConfig,
        user_id: &str,
        user_name: &str,
        user_display_name: &str,
        exclude_credential_ids: &[String],
        _authenticator_attachment: Option<&str>,
    ) -> PasskeyResult<(serde_json::Value, String)> {
        use webauthn_rs::prelude::*;
        let exclude: Vec<CredentialID> = exclude_credential_ids
            .iter()
            .filter_map(|id| b64url_decode(id).map(CredentialID::from))
            .collect();
        let (creation, state) = self
            .webauthn
            .start_passkey_registration(
                user_uuid(user_id),
                user_name,
                user_display_name,
                if exclude.is_empty() {
                    None
                } else {
                    Some(exclude)
                },
            )
            .map_err(|e| PasskeyError::Internal(e.to_string()))?;
        let options = Self::unwrap_public_key_options(
            serde_json::to_value(&creation).map_err(|e| PasskeyError::Internal(e.to_string()))?,
        );
        let challenge = Self::challenge_of(&options)?;
        self.registrations
            .lock()
            .expect("registrations poisoned")
            .insert(challenge.clone(), state);
        Ok((options, challenge))
    }

    fn generate_authentication_options(
        &self,
        _config: &PasskeyConfig,
        _credentials: &[CredentialRecord],
    ) -> PasskeyResult<(serde_json::Value, String)> {
        let (request, state) = self
            .webauthn
            .start_discoverable_authentication()
            .map_err(|e| PasskeyError::Internal(e.to_string()))?;
        let options = Self::unwrap_public_key_options(
            serde_json::to_value(&request).map_err(|e| PasskeyError::Internal(e.to_string()))?,
        );
        let challenge = Self::challenge_of(&options)?;
        self.authentications
            .lock()
            .expect("authentications poisoned")
            .insert(challenge.clone(), state);
        Ok((options, challenge))
    }

    fn finish_registration(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
    ) -> PasskeyResult<VerifiedRegistration> {
        use webauthn_rs::prelude::*;
        let state = self
            .registrations
            .lock()
            .expect("registrations poisoned")
            .remove(expected_challenge)
            .ok_or(PasskeyError::VerificationFailed)?;
        let credential: RegisterPublicKeyCredential = serde_json::from_value(response.clone())
            .map_err(|e| PasskeyError::InvalidResponse(e.to_string()))?;
        let passkey = self
            .webauthn
            .finish_passkey_registration(&credential, &state)
            .map_err(|_| PasskeyError::VerificationFailed)?;
        let native = serde_json::to_value(&passkey).ok();
        // Derive device type/backed-up from the credential's actual
        // backup flags in the native blob (SimpleWebAuthn semantics:
        // backup-eligible credentials are `multiDevice`/synced).
        // Hardcoding synced defaults here made device-bound (BE=0)
        // credentials unrebuildable from stored columns, because
        // `passkey_from_record` infers eligibility from these fields.
        let (device_type, backed_up) = native
            .as_ref()
            .and_then(|n| n.get("cred"))
            .map(|cred| {
                let eligible = cred
                    .get("backup_eligible")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let state = cred
                    .get("backup_state")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                (
                    if eligible {
                        "multiDevice".to_owned()
                    } else {
                        "singleDevice".to_owned()
                    },
                    state,
                )
            })
            .unwrap_or_else(|| ("multiDevice".to_owned(), false));
        Ok(VerifiedRegistration {
            credential_id: b64url(passkey.cred_id().as_ref()),
            public_key: serde_json::to_vec(passkey.get_public_key()).unwrap_or_default(),
            // A fresh credential's counter starts at 0 (finish updates it).
            counter: 0,
            device_type,
            backed_up,
            aaguid: None,
            native,
        })
    }

    fn finish_authentication(
        &self,
        expected_challenge: &str,
        response: &serde_json::Value,
        credential: &CredentialRecord,
    ) -> PasskeyResult<VerifiedAuthentication> {
        use webauthn_rs::prelude::*;
        let state = self
            .authentications
            .lock()
            .expect("authentications poisoned")
            .remove(expected_challenge)
            .ok_or(PasskeyError::VerificationFailed)?;
        // A credential without a usable native key (no blob and a
        // stored public key that is not rebuildable COSE JSON) can
        // never verify; report a verification failure — the HTTP
        // layer maps it to Better Auth `AUTHENTICATION_FAILED`, not
        // a 501.
        let passkey = passkey_from_record(credential).ok_or(PasskeyError::VerificationFailed)?;
        let assertion: PublicKeyCredential = serde_json::from_value(response.clone())
            .map_err(|e| PasskeyError::InvalidResponse(e.to_string()))?;
        let result = self
            .webauthn
            .finish_discoverable_authentication(
                &assertion,
                state,
                &[DiscoverableKey::from(&passkey)],
            )
            .map_err(|_| PasskeyError::VerificationFailed)?;
        Ok(VerifiedAuthentication {
            new_counter: u64::from(result.counter()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: i64 = 1_700_000_000;

    fn record(credential_id: &str, user_id: &str) -> CredentialRecord {
        CredentialRecord {
            id: format!("passkey_{credential_id}"),
            name: Some("Laptop".to_owned()),
            user_id: user_id.to_owned(),
            credential_id: credential_id.to_owned(),
            public_key: b"public-key-bytes".to_vec(),
            counter: 7,
            device_type: "singleDevice".to_owned(),
            backed_up: false,
            transports: "internal".to_owned(),
            aaguid: None,
            created_at_unix: NOW,
            updated_at_unix: NOW,
            native: None,
        }
    }

    fn client_data_json(challenge: &str, kind: &str) -> String {
        b64url(
            serde_json::to_string(&json!({
                "type": kind,
                "challenge": challenge,
                "origin": "http://localhost:5173",
                "crossOrigin": false,
            }))
            .unwrap()
            .as_bytes(),
        )
    }

    #[test]
    fn relying_party_derivation_matches_ts() {
        let cfg = PasskeyConfig::from_web_origin("https://app.example.com", &[]).unwrap();
        assert_eq!(cfg.rp_id, "app.example.com");
        assert_eq!(cfg.origins, vec!["https://app.example.com"]);
        assert_eq!(cfg.rp_name, "Rakazo");

        // Loopback collapses to the localhost twin (port kept).
        let local = PasskeyConfig::from_web_origin("http://127.0.0.1:5173", &[]).unwrap();
        assert_eq!(local.rp_id, "localhost");
        assert_eq!(local.origins, vec!["http://localhost:5173"]);

        // Browsers cannot create passkeys on IPs or plain HTTP.
        assert!(PasskeyConfig::from_web_origin("https://203.0.113.9", &[]).is_none());
        assert!(PasskeyConfig::from_web_origin("http://app.example.com", &[]).is_none());
        assert!(PasskeyConfig::from_web_origin("not a url", &[]).is_none());

        // Android signer fingerprints become apk-key-hash origins (bytes
        // chosen so standard and url-safe base64 spellings differ).
        let fp = "fbff".repeat(16);
        let with_android =
            PasskeyConfig::from_web_origin("https://app.example.com", &[fp]).unwrap();
        assert_eq!(with_android.origins.len(), 3);
        assert!(
            with_android.origins[1].starts_with("android:apk-key-hash:"),
            "{:?}",
            with_android.origins
        );
        assert!(android_apk_key_hash_origins("zz").is_empty());
    }

    #[test]
    fn registration_options_shape() {
        let service = PasskeyService::with_verifier(Arc::new(FakePasskeyVerifier));
        let (options, challenge) = service
            .generate_registration_options(
                "user_1",
                "ada@example.test",
                "Ada",
                &["cred-existing".to_owned()],
                Some("platform"),
            )
            .unwrap();
        assert_eq!(options["challenge"], challenge);
        assert_eq!(challenge.len(), 43, "32-byte challenge, b64url-no-pad");
        assert_eq!(options["rp"]["id"], "localhost");
        assert_eq!(options["rp"]["name"], "Rakazo");
        assert_eq!(options["user"]["name"], "ada@example.test");
        assert_eq!(options["user"]["displayName"], "Ada");
        assert!(options["user"]["id"].as_str().unwrap().len() >= 43);
        assert_ne!(
            options["user"]["id"], "user_1",
            "handle is not the account id"
        );
        assert_eq!(options["attestation"], "none");
        assert_eq!(options["timeout"], 60_000);
        assert_eq!(
            options["authenticatorSelection"]["authenticatorAttachment"],
            "platform"
        );
        assert_eq!(
            options["authenticatorSelection"]["residentKey"],
            "preferred"
        );
        assert_eq!(options["excludeCredentials"][0]["id"], "cred-existing");
        assert_eq!(options["excludeCredentials"][0]["type"], "public-key");
        let algs: Vec<i64> = options["pubKeyCredParams"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["alg"].as_i64().unwrap())
            .collect();
        assert_eq!(algs, vec![-8, -7, -257]);
    }

    #[test]
    fn authentication_options_shape_with_and_without_credentials() {
        let service = PasskeyService::with_verifier(Arc::new(FakePasskeyVerifier));
        let (discoverable, _) = service.generate_authentication_options(&[]).unwrap();
        assert!(discoverable.get("allowCredentials").is_none());
        assert_eq!(discoverable["rpId"], "localhost");
        assert_eq!(discoverable["userVerification"], "preferred");

        let (scoped, _) = service
            .generate_authentication_options(&[record("cred-1", "user_1")])
            .unwrap();
        assert_eq!(scoped["allowCredentials"][0]["id"], "cred-1");
        assert_eq!(scoped["allowCredentials"][0]["transports"][0], "internal");
    }

    #[test]
    fn fake_verifier_registration_and_authentication_flow() {
        let verifier = FakePasskeyVerifier;
        let registration = json!({
            "id": "cred-9",
            "rawId": "cred-9",
            "type": "public-key",
            "response": {
                "clientDataJSON": client_data_json("chal-1", "webauthn.create"),
                "attestationObject": b64url(b"attested-bytes"),
                "transports": ["internal"],
            },
        });
        let verified = verifier
            .finish_registration("chal-1", &registration)
            .unwrap();
        assert_eq!(verified.credential_id, "cred-9");
        assert_eq!(verified.public_key, b"attested-bytes");

        // Wrong challenge and wrong ceremony type both refuse.
        assert!(matches!(
            verifier.finish_registration("other", &registration),
            Err(PasskeyError::VerificationFailed)
        ));
        let wrong_type = json!({
            "id": "cred-9",
            "response": { "clientDataJSON": client_data_json("chal-1", "webauthn.get") },
        });
        assert!(verifier.finish_registration("chal-1", &wrong_type).is_err());

        let stored = record("cred-9", "user_1");
        let assertion = json!({
            "id": "cred-9",
            "response": { "clientDataJSON": client_data_json("chal-2", "webauthn.get") },
        });
        let auth = verifier
            .finish_authentication("chal-2", &assertion, &stored)
            .unwrap();
        assert_eq!(auth.new_counter, 8);
        let wrong_cred = json!({
            "id": "cred-other",
            "response": { "clientDataJSON": client_data_json("chal-2", "webauthn.get") },
        });
        assert!(
            verifier
                .finish_authentication("chal-2", &wrong_cred, &stored)
                .is_err()
        );
    }

    #[test]
    fn hand_rolled_verifier_refuses_finish() {
        let verifier = HandRolledOptionsVerifier;
        assert!(matches!(
            verifier.finish_registration("c", &json!({})),
            Err(PasskeyError::Unavailable)
        ));
        assert!(matches!(
            verifier.finish_authentication("c", &json!({}), &record("x", "u")),
            Err(PasskeyError::Unavailable)
        ));
    }

    #[test]
    fn store_challenge_is_single_use_and_expires() {
        let store = PasskeyStore::new_in_memory();
        store.put_challenge(
            "tok".to_owned(),
            StoredChallenge {
                ceremony: Ceremony::Registration,
                expected_challenge: "chal".to_owned(),
                user_id: "user_1".to_owned(),
                expires_at_unix: NOW + 300,
            },
        );
        let consumed = store.consume_challenge("tok", NOW).unwrap();
        assert_eq!(consumed.expected_challenge, "chal");
        assert!(store.consume_challenge("tok", NOW).is_none(), "single use");

        store.put_challenge(
            "old".to_owned(),
            StoredChallenge {
                ceremony: Ceremony::Authentication,
                expected_challenge: "chal".to_owned(),
                user_id: String::new(),
                expires_at_unix: NOW,
            },
        );
        assert!(
            store.consume_challenge("old", NOW).is_none(),
            "expired at the boundary"
        );
    }

    #[test]
    fn credential_store_crud_and_duplicate_guard() {
        let store = PasskeyStore::new_in_memory();
        assert!(store.insert_credential(record("cred-1", "user_1")));
        assert!(
            !store.insert_credential(record("cred-1", "user_2")),
            "credential id is unique across users"
        );
        assert_eq!(store.list_for_user("user_1").len(), 1);
        assert!(store.list_for_user("user_2").is_empty());

        let renamed = store.rename("passkey_cred-1", "Phone", NOW + 1).unwrap();
        assert_eq!(renamed.name.as_deref(), Some("Phone"));
        store.update_counter("cred-1", 42, NOW + 2);
        assert_eq!(store.get_by_credential_id("cred-1").unwrap().counter, 42);

        assert!(store.delete("passkey_cred-1"));
        assert!(!store.delete("passkey_cred-1"));
        assert!(store.get_by_id("passkey_cred-1").is_none());
    }

    #[test]
    fn credential_dto_uses_better_auth_field_names() {
        let dto = record("cred-1", "user_1").dto("2023-11-14T22:13:20Z", "2023-11-14T22:13:20Z");
        let value = serde_json::to_value(dto).unwrap();
        assert_eq!(value["credentialID"], "cred-1");
        assert_eq!(value["userId"], "user_1");
        assert_eq!(value["deviceType"], "singleDevice");
        assert_eq!(value["backedUp"], false);
        assert_eq!(value["transports"], "internal");
        assert_eq!(value["counter"], 7);
        // Standard-base64 public key (TS `base64.encode` storage form).
        assert_eq!(value["publicKey"], "cHVibGljLWtleS1ieXRlcw==");
        assert!(value.get("aaguid").is_none(), "absent when unknown");
    }

    #[test]
    fn mobile_pkce_helpers_match_ts() {
        let verifier = random_b64url_token().unwrap();
        assert_eq!(verifier.len(), 43);
        let challenge = mobile_challenge_of(&verifier);
        assert!(is_mobile_challenge(&challenge));
        assert!(mobile_challenge_matches(&challenge, &verifier));
        assert!(!mobile_challenge_matches(&challenge, "wrong-verifier"));
        assert!(!is_mobile_challenge("too-short"));
        assert!(!is_mobile_challenge(&"a".repeat(44)));

        // A wrong verifier still spends the code (consume-first in TS).
        let store = PasskeyStore::new_in_memory();
        store.put_mobile_code(
            "code-1".to_owned(),
            StoredMobileCode {
                challenge: challenge.clone(),
                signed_token: "tok.sig".to_owned(),
                expires_at_unix: NOW + 300,
            },
        );
        let stored = store.consume_mobile_code("code-1", NOW).unwrap();
        assert!(!mobile_challenge_matches(&stored.challenge, "wrong"));
        assert!(store.consume_mobile_code("code-1", NOW).is_none());
    }

    // -- real-verifier ceremony helpers (passkey-real) -----------------------

    #[cfg(feature = "passkey-real")]
    fn cbor_head(major: u8, arg: u64, out: &mut Vec<u8>) {
        let mt = major << 5;
        if arg < 24 {
            out.push(mt | arg as u8);
        } else if arg < 256 {
            out.push(mt | 24);
            out.push(arg as u8);
        } else if arg < 65_536 {
            out.push(mt | 25);
            out.extend((arg as u16).to_be_bytes());
        } else if arg < 4_294_967_296 {
            out.push(mt | 26);
            out.extend((arg as u32).to_be_bytes());
        } else {
            out.push(mt | 27);
            out.extend(arg.to_be_bytes());
        }
    }

    #[cfg(feature = "passkey-real")]
    fn cbor_int(value: i64, out: &mut Vec<u8>) {
        if value >= 0 {
            cbor_head(0, value as u64, out);
        } else {
            cbor_head(1, (-1 - value) as u64, out);
        }
    }

    #[cfg(feature = "passkey-real")]
    fn cbor_text(text: &str, out: &mut Vec<u8>) {
        cbor_head(3, text.len() as u64, out);
        out.extend(text.as_bytes());
    }

    #[cfg(feature = "passkey-real")]
    fn cbor_bytes(bytes: &[u8], out: &mut Vec<u8>) {
        cbor_head(2, bytes.len() as u64, out);
        out.extend(bytes);
    }

    #[cfg(feature = "passkey-real")]
    fn test_signing_key() -> p256::ecdsa::SigningKey {
        p256::ecdsa::SigningKey::from_slice(&[7u8; 32]).unwrap()
    }

    #[cfg(feature = "passkey-real")]
    fn cose_key_cbor(key: &p256::ecdsa::SigningKey) -> Vec<u8> {
        let point = key.verifying_key().to_encoded_point(false);
        let x = &point.as_bytes()[1..33];
        let y = &point.as_bytes()[33..65];
        let mut out = Vec::new();
        cbor_head(5, 5, &mut out);
        cbor_int(1, &mut out);
        cbor_int(2, &mut out);
        cbor_int(3, &mut out);
        cbor_int(-7, &mut out);
        cbor_int(-1, &mut out);
        cbor_int(1, &mut out);
        cbor_int(-2, &mut out);
        cbor_bytes(x, &mut out);
        cbor_int(-3, &mut out);
        cbor_bytes(y, &mut out);
        out
    }

    #[cfg(feature = "passkey-real")]
    fn registration_response(challenge: &str, cred_id: &[u8], cose: &[u8]) -> serde_json::Value {
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        // UP | UV | BE | AT: a synced passkey, matching the
        // `multiDevice` device type the real registration records.
        auth.push(0x4d);
        auth.extend(0u32.to_be_bytes());
        auth.extend([0u8; 16]);
        auth.extend((cred_id.len() as u16).to_be_bytes());
        auth.extend(cred_id);
        auth.extend(cose);
        let mut att = Vec::new();
        cbor_head(5, 3, &mut att);
        cbor_text("fmt", &mut att);
        cbor_text("none", &mut att);
        cbor_text("attStmt", &mut att);
        cbor_head(5, 0, &mut att);
        cbor_text("authData", &mut att);
        cbor_bytes(&auth, &mut att);
        json!({
            "id": b64url(cred_id),
            "rawId": b64url(cred_id),
            "type": "public-key",
            "response": {
                "clientDataJSON": client_data_json(challenge, "webauthn.create"),
                "attestationObject": b64url(&att),
                "transports": ["internal"],
            },
            "clientExtensionResults": {},
        })
    }

    #[cfg(feature = "passkey-real")]
    fn assertion_response(
        challenge: &str,
        cred_id: &[u8],
        key: &p256::ecdsa::SigningKey,
        counter: u32,
        der: bool,
    ) -> serde_json::Value {
        use p256::ecdsa::signature::Signer;
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        // UP | UV | BE (synced passkey assertion; counter = `counter`).
        auth.push(0x0d);
        auth.extend(counter.to_be_bytes());
        let client = client_data_json(challenge, "webauthn.get");
        let client_bytes = b64url_decode(&client).unwrap();
        let mut msg = auth.clone();
        msg.extend(Sha256::digest(&client_bytes));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        let sig_bytes = if der {
            sig.to_der().as_bytes().to_vec()
        } else {
            sig.to_bytes().to_vec()
        };
        json!({
            "id": b64url(cred_id),
            "rawId": b64url(cred_id),
            "type": "public-key",
            "response": {
                "authenticatorData": b64url(&auth),
                "clientDataJSON": client,
                "signature": b64url(&sig_bytes),
                "userHandle": null,
            },
            "clientExtensionResults": {},
        })
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn real_verifier_round_trip_through_native_missing_fallback() {
        let config = PasskeyConfig::localhost();
        let verifier = WebauthnPasskeyVerifier::new(&config).unwrap();
        let key = test_signing_key();
        let cose = cose_key_cbor(&key);
        let cred_id = b"fallback-round-trip-cred".to_vec();

        // Bare Better-Auth-shaped options: `challenge` at the top
        // level, no `publicKey` wrapper.
        let (options, chal) = verifier
            .generate_registration_options(&config, "user_1", "ada@example.test", "Ada", &[], None)
            .unwrap();
        assert_eq!(options["challenge"], chal);
        assert!(options.get("publicKey").is_none());

        let resp = registration_response(&chal, &cred_id, &cose);
        let verified = verifier.finish_registration(&chal, &resp).unwrap();
        assert!(verified.native.is_some(), "registration persists a blob");

        // The record exactly as the HTTP layer stores it — then with
        // the native blob dropped, as a Postgres row read-back yields
        // (`native: None`, public key JSON preserved).
        let mut rec = record(&verified.credential_id, "user_1");
        rec.public_key = verified.public_key.clone();
        rec.counter = verified.counter;
        rec.device_type = verified.device_type.clone();
        rec.backed_up = verified.backed_up;
        rec.native = None;

        let (auth_options, chal2) = verifier
            .generate_authentication_options(&config, &[])
            .unwrap();
        assert_eq!(auth_options["challenge"], chal2);
        let assertion = assertion_response(&chal2, &cred_id, &key, 1, true);
        let auth = verifier
            .finish_authentication(&chal2, &assertion, &rec)
            .unwrap();
        assert_eq!(auth.new_counter, 1);
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn real_verifier_device_bound_round_trip_through_native_missing_fallback() {
        use p256::ecdsa::signature::Signer;
        let config = PasskeyConfig::localhost();
        let verifier = WebauthnPasskeyVerifier::new(&config).unwrap();
        let key = test_signing_key();
        let cose = cose_key_cbor(&key);
        let cred_id = b"device-bound-cred".to_vec();

        let (_options, chal) = verifier
            .generate_registration_options(&config, "user_1", "ada@example.test", "Ada", &[], None)
            .unwrap();
        // Device-bound registration: UP | UV | AT, no BE/BS flags.
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        auth.push(0x45);
        auth.extend(0u32.to_be_bytes());
        auth.extend([0u8; 16]);
        auth.extend((cred_id.len() as u16).to_be_bytes());
        auth.extend(&cred_id);
        auth.extend(&cose);
        let mut att = Vec::new();
        cbor_head(5, 3, &mut att);
        cbor_text("fmt", &mut att);
        cbor_text("none", &mut att);
        cbor_text("attStmt", &mut att);
        cbor_head(5, 0, &mut att);
        cbor_text("authData", &mut att);
        cbor_bytes(&auth, &mut att);
        let resp = json!({
            "id": b64url(&cred_id),
            "rawId": b64url(&cred_id),
            "type": "public-key",
            "response": {
                "clientDataJSON": client_data_json(&chal, "webauthn.create"),
                "attestationObject": b64url(&att),
                "transports": ["internal"],
            },
            "clientExtensionResults": {},
        });
        let verified = verifier.finish_registration(&chal, &resp).unwrap();
        assert_eq!(verified.device_type, "singleDevice");
        assert!(!verified.backed_up);

        let mut rec = record(&verified.credential_id, "user_1");
        rec.public_key = verified.public_key.clone();
        rec.counter = verified.counter;
        rec.device_type = verified.device_type.clone();
        rec.backed_up = verified.backed_up;
        rec.native = None;

        let (_auth_options, chal2) = verifier
            .generate_authentication_options(&config, &[])
            .unwrap();
        // Device-bound assertion: UP | UV, no BE/BS flags.
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        auth.push(0x05);
        auth.extend(1u32.to_be_bytes());
        let client = client_data_json(&chal2, "webauthn.get");
        let client_bytes = b64url_decode(&client).unwrap();
        let mut msg = auth.clone();
        msg.extend(Sha256::digest(&client_bytes));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        let assertion = json!({
            "id": b64url(&cred_id),
            "rawId": b64url(&cred_id),
            "type": "public-key",
            "response": {
                "authenticatorData": b64url(&auth),
                "clientDataJSON": client,
                "signature": b64url(sig.to_der().as_bytes()),
                "userHandle": null,
            },
            "clientExtensionResults": {},
        });
        let auth = verifier
            .finish_authentication(&chal2, &assertion, &rec)
            .unwrap();
        assert_eq!(auth.new_counter, 1);
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn real_verifier_native_missing_garbage_key_is_verification_failure() {
        let config = PasskeyConfig::localhost();
        let verifier = WebauthnPasskeyVerifier::new(&config).unwrap();
        // Legacy/foreign row: no native blob and a stored public key
        // that is not rebuildable COSE JSON. This must read as a
        // verification failure (HTTP `AUTHENTICATION_FAILED`), never
        // `Unavailable` (the old 501 path).
        let mut rec = record("cred-legacy", "user_1");
        rec.public_key = b"public-key-bytes".to_vec();
        rec.native = None;
        let (_opts, chal) = verifier
            .generate_authentication_options(&config, &[])
            .unwrap();
        let assertion = assertion_response(&chal, b"cred-legacy", &test_signing_key(), 1, true);
        assert!(matches!(
            verifier.finish_authentication(&chal, &assertion, &rec),
            Err(PasskeyError::VerificationFailed)
        ));
    }

    /// A record as the Postgres reader yields it for a TS-registered
    /// credential: `native: None`, device fields from the stored
    /// columns, and the public key bytes the caller supplies (raw
    /// COSE CBOR for the TS form).
    #[cfg(feature = "passkey-real")]
    fn ts_format_record(verified: &VerifiedRegistration, public_key: Vec<u8>) -> CredentialRecord {
        let mut rec = record(&verified.credential_id, "user_1");
        rec.public_key = public_key;
        rec.counter = verified.counter;
        rec.device_type = verified.device_type.clone();
        rec.backed_up = verified.backed_up;
        rec.native = None;
        rec
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn real_verifier_ts_cbor_synced_round_trip() {
        let config = PasskeyConfig::localhost();
        let verifier = WebauthnPasskeyVerifier::new(&config).unwrap();
        let key = test_signing_key();
        let cose = cose_key_cbor(&key);
        let cred_id = b"ts-cbor-synced-cred".to_vec();

        let (_options, chal) = verifier
            .generate_registration_options(&config, "user_1", "ada@example.test", "Ada", &[], None)
            .unwrap();
        let resp = registration_response(&chal, &cred_id, &cose);
        let verified = verifier.finish_registration(&chal, &resp).unwrap();
        assert_eq!(verified.device_type, "multiDevice");

        // TS-format row: the column holds standard base64 of the raw
        // COSE CBOR and the PG reader decodes it back to those bytes.
        let rec = ts_format_record(&verified, cose.clone());
        let (_auth_options, chal2) = verifier
            .generate_authentication_options(&config, &[])
            .unwrap();
        let assertion = assertion_response(&chal2, &cred_id, &key, 1, true);
        let auth = verifier
            .finish_authentication(&chal2, &assertion, &rec)
            .unwrap();
        assert_eq!(auth.new_counter, 1);

        // Guarded second encoding: the stored bytes are the base64
        // text itself (standard padded, URL-safe padded, or
        // URL-safe unpadded) rather than the decoded CBOR.
        for encoded in [
            base64::engine::general_purpose::STANDARD.encode(&cose),
            base64::engine::general_purpose::URL_SAFE.encode(&cose),
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&cose),
        ] {
            let rec = ts_format_record(&verified, encoded.into_bytes());
            let (_auth_options, chal3) = verifier
                .generate_authentication_options(&config, &[])
                .unwrap();
            let assertion = assertion_response(&chal3, &cred_id, &key, 1, true);
            let auth = verifier
                .finish_authentication(&chal3, &assertion, &rec)
                .unwrap();
            assert_eq!(auth.new_counter, 1);
        }
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn real_verifier_ts_cbor_device_bound_round_trip() {
        use p256::ecdsa::signature::Signer;
        let config = PasskeyConfig::localhost();
        let verifier = WebauthnPasskeyVerifier::new(&config).unwrap();
        let key = test_signing_key();
        let cose = cose_key_cbor(&key);
        let cred_id = b"ts-cbor-device-bound".to_vec();

        let (_options, chal) = verifier
            .generate_registration_options(&config, "user_1", "ada@example.test", "Ada", &[], None)
            .unwrap();
        // Device-bound registration: UP | UV | AT, no BE/BS flags.
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        auth.push(0x45);
        auth.extend(0u32.to_be_bytes());
        auth.extend([0u8; 16]);
        auth.extend((cred_id.len() as u16).to_be_bytes());
        auth.extend(&cred_id);
        auth.extend(&cose);
        let mut att = Vec::new();
        cbor_head(5, 3, &mut att);
        cbor_text("fmt", &mut att);
        cbor_text("none", &mut att);
        cbor_text("attStmt", &mut att);
        cbor_head(5, 0, &mut att);
        cbor_text("authData", &mut att);
        cbor_bytes(&auth, &mut att);
        let resp = json!({
            "id": b64url(&cred_id),
            "rawId": b64url(&cred_id),
            "type": "public-key",
            "response": {
                "clientDataJSON": client_data_json(&chal, "webauthn.create"),
                "attestationObject": b64url(&att),
                "transports": ["internal"],
            },
            "clientExtensionResults": {},
        });
        let verified = verifier.finish_registration(&chal, &resp).unwrap();
        assert_eq!(verified.device_type, "singleDevice");
        assert!(!verified.backed_up);

        // TS-format row for the device-bound credential.
        let rec = ts_format_record(&verified, cose.clone());
        let (_auth_options, chal2) = verifier
            .generate_authentication_options(&config, &[])
            .unwrap();
        // Device-bound assertion: UP | UV, no BE/BS flags.
        let mut auth = Vec::new();
        auth.extend(Sha256::digest(b"localhost"));
        auth.push(0x05);
        auth.extend(1u32.to_be_bytes());
        let client = client_data_json(&chal2, "webauthn.get");
        let client_bytes = b64url_decode(&client).unwrap();
        let mut msg = auth.clone();
        msg.extend(Sha256::digest(&client_bytes));
        let sig: p256::ecdsa::Signature = key.sign(&msg);
        let assertion = json!({
            "id": b64url(&cred_id),
            "rawId": b64url(&cred_id),
            "type": "public-key",
            "response": {
                "authenticatorData": b64url(&auth),
                "clientDataJSON": client,
                "signature": b64url(sig.to_der().as_bytes()),
                "userHandle": null,
            },
            "clientExtensionResults": {},
        });
        let auth = verifier
            .finish_authentication(&chal2, &assertion, &rec)
            .unwrap();
        assert_eq!(auth.new_counter, 1);
    }

    #[cfg(feature = "passkey-real")]
    #[test]
    fn cose_key_from_cbor_parses_and_rejects() {
        use webauthn_rs::prelude::*;
        fn cose_custom(kty: i64, alg: i64, crv: i64, coord_len: usize) -> Vec<u8> {
            let mut out = Vec::new();
            cbor_head(5, 5, &mut out);
            cbor_int(1, &mut out);
            cbor_int(kty, &mut out);
            cbor_int(3, &mut out);
            cbor_int(alg, &mut out);
            cbor_int(-1, &mut out);
            cbor_int(crv, &mut out);
            cbor_int(-2, &mut out);
            cbor_bytes(&vec![7u8; coord_len], &mut out);
            cbor_int(-3, &mut out);
            cbor_bytes(&vec![9u8; coord_len], &mut out);
            out
        }

        let cose = cose_key_cbor(&test_signing_key());
        let parsed = cose_key_from_cbor(&cose).expect("valid EC2 COSE CBOR parses");
        assert_eq!(parsed.type_, COSEAlgorithm::ES256);
        match parsed.key {
            COSEKeyType::EC_EC2(ec2) => {
                assert_eq!(ec2.curve, ECDSACurve::SECP256R1);
                assert_eq!(ec2.x.len(), 32);
                assert_eq!(ec2.y.len(), 32);
            }
            other => panic!("expected EC2 key, got {other:?}"),
        }

        // Garbage, truncation and trailing bytes fail closed.
        assert!(cose_key_from_cbor(b"").is_none());
        assert!(cose_key_from_cbor(b"public-key-bytes").is_none());
        assert!(cose_key_from_cbor(&[0xa5, 1, 2]).is_none());
        let mut trailing = cose.clone();
        trailing.push(0x00);
        assert!(cose_key_from_cbor(&trailing).is_none());

        // Unknown kty (4 = symmetric), unknown alg, unknown crv, a
        // kty/alg mismatch and a short coordinate all fail closed.
        assert!(cose_key_from_cbor(&cose_custom(4, -7, 1, 32)).is_none());
        assert!(cose_key_from_cbor(&cose_custom(2, -999, 1, 32)).is_none());
        assert!(cose_key_from_cbor(&cose_custom(2, -7, 9, 32)).is_none());
        assert!(cose_key_from_cbor(&cose_custom(2, -257, 1, 32)).is_none());
        assert!(cose_key_from_cbor(&cose_custom(2, -7, 1, 16)).is_none());

        // The base64-text encodings of the same CBOR parse too.
        assert!(
            cose_key_from_cbor(
                base64::engine::general_purpose::STANDARD
                    .encode(&cose)
                    .as_bytes()
            )
            .is_some()
        );
        assert!(
            cose_key_from_cbor(
                base64::engine::general_purpose::URL_SAFE_NO_PAD
                    .encode(&cose)
                    .as_bytes()
            )
            .is_some()
        );
    }
}
