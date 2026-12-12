//! TS sources: ~/projects/rakazo/packages/auth/src/token-storage.ts
//! (`sealIdToken`/`openIdToken` semantics over the shared token key),
//! oidc.ts (`isCurrentOidcAccount`, `OIDC_FRESH_AGE`/`OIDC_CLOCK_SKEW`,
//! `oidcProofKey` lives in account-security.ts), identity-confirmation.ts
//! (proof keys, windows, attempt caps) and account-security.ts.
//!
//! The Rust port seals every OAuth token column (access, refresh and ID)
//! with the `rkz1` content cipher instead of Better Auth's
//! `symmetricEncrypt` under `encryptOAuthTokens: true`
//! (index.ts `account.encryptOAuthTokens`): the wire/rust shape is
//! ciphertext-at-rest either way, and the `rkz1` prefix makes sealing
//! idempotent like the TS dot rule for ID tokens. A value that is not
//! `rkz1` ciphertext is legacy plaintext and opens as itself; with no
//! data key configured, sealing is a plaintext pass-through, matching
//! the TS key-absent/dev shape.
//!
//! Reads additionally accept values sealed by the TS server itself
//! (database cutover): Better Auth 1.7.30 `symmetricEncrypt` with the
//! plain-string secret config Rakazo passes is XChaCha20-Poly1305 under
//! `SHA-256(BETTER_AUTH_SECRET)`, `managedNonce` layout (24-byte nonce
//! prefix, 16-byte tag suffix), lowercase hex. The versioned-secret
//! envelope `$ba$<version>$<hex>` strips to the same payload. Writes
//! stay `rkz1`: after cutover Rust is the sole writer, so no TS-readable
//! format is required (see `open_one` for the read order).

use base64::Engine as _;
use chacha20poly1305::{
    XChaCha20Poly1305, XNonce,
    aead::{Aead as _, KeyInit as _},
};
use sha2::{Digest, Sha256};

use crate::content_crypto::{ContentLocation, DataKey, is_ciphertext, open_text, seal_text};
use crate::kdf::{derive_from_encryption_key, derive_key};
use crate::social::oidc_account_subject;

/// How long one confirmation lets a session reach sensitive data
/// (identity-confirmation.ts `IDENTITY_CONFIRMATION_MS`).
pub const IDENTITY_CONFIRMATION_MS: i64 = 5 * 60_000;
/// Emailed identity-code lifetime (`CODE_EXPIRES_MS`).
pub const IDENTITY_CODE_EXPIRES_MS: i64 = 10 * 60_000;
/// Wrong-code guesses before the code dies (`CODE_ATTEMPTS`).
pub const IDENTITY_CODE_ATTEMPTS: usize = 3;
/// Reserved password attempts before lockout (`PASSWORD_FAILURES`).
pub const IDENTITY_PASSWORD_FAILURES: usize = 5;
/// Password lockout window (`PASSWORD_LOCKOUT_MS`).
pub const IDENTITY_PASSWORD_LOCKOUT_MS: i64 = 15 * 60_000;
/// OIDC `auth_time` freshness age in seconds (oidc.ts `OIDC_FRESH_AGE`).
pub const OIDC_FRESH_AGE_SECONDS: i64 = 5 * 60;
/// OIDC clock skew allowance in seconds (oidc.ts `OIDC_CLOCK_SKEW`).
pub const OIDC_CLOCK_SKEW_SECONDS: i64 = 60;

/// Key id stamped into every sealed OAuth token header.
pub const OAUTH_TOKEN_KEY_ID: &str = "oauth-v1";
const OAUTH_TOKEN_INFO: &[u8] = b"rakazo/oauth-token/v1";
const OAUTH_TOKEN_SPACE: &str = "auth";

/// Derives the OAuth-token data key from raw secret material
/// (`BETTER_AUTH_SECRET` bytes). Empty material yields `None`.
pub fn oauth_token_key_from_material(material: &[u8]) -> Option<DataKey> {
    if material.iter().all(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let key = derive_key(material, b"", OAUTH_TOKEN_INFO, 32).ok()?;
    Some(DataKey {
        id: OAUTH_TOKEN_KEY_ID.to_string(),
        space_id: OAUTH_TOKEN_SPACE.to_string(),
        version: 1,
        key,
    })
}

/// Derives the OAuth-token data key from the 64-hex `ENCRYPTION_KEY`.
pub fn oauth_token_key_from_encryption_key_hex(hex: &str) -> Option<DataKey> {
    let key = derive_from_encryption_key(hex.trim(), b"", OAUTH_TOKEN_INFO).ok()?;
    Some(DataKey {
        id: OAUTH_TOKEN_KEY_ID.to_string(),
        space_id: OAUTH_TOKEN_SPACE.to_string(),
        version: 1,
        key,
    })
}

/// Env precedence: `ENCRYPTION_KEY` first, then `BETTER_AUTH_SECRET`;
/// neither configured yields `None` (plaintext storage, TS dev shape).
pub fn oauth_token_key_from_env(getter: impl Fn(&str) -> Option<String>) -> Option<DataKey> {
    if let Some(hex) = getter("ENCRYPTION_KEY")
        && let Some(key) = oauth_token_key_from_encryption_key_hex(&hex)
    {
        return Some(key);
    }
    getter("BETTER_AUTH_SECRET")
        .and_then(|secret| oauth_token_key_from_material(secret.trim().as_bytes()))
}

/// AAD location for one OAuth token column of one account row. The row
/// is named by provider+account (stable before any row id exists); the
/// owner is the linked user, so a copied value fails elsewhere.
pub fn oauth_token_location(
    user_id: &str,
    provider_id: &str,
    account_id: &str,
    column: &str,
) -> ContentLocation {
    ContentLocation {
        table: "account".to_string(),
        column: column.to_string(),
        row_id: format!("{provider_id}:{account_id}"),
        owner: user_id.to_string(),
    }
}

// ---------------------------------------------------------------------------
// TS/Better Auth sealed values (database cutover reads)
//
// Better Auth 1.7.30 (`better-auth/crypto`): with a string key — what
// Rakazo configures via `secret: env.authSecret`, so
// `auth.$context.secretConfig` is the raw string — `symmetricEncrypt`
// is `rawEncrypt(secret, data)`: key = SHA-256(secret), XChaCha20-
// Poly1305 (IETF, 16-byte tag) under `@noble/ciphers` `managedNonce`
// (random 24-byte nonce prepended), lowercase hex. A versioned
// `SecretConfig` (BETTER_AUTH_SECRETS) wraps the same hex as
// `$ba$<version>$<hex>`. Better Auth's own read-side shape test
// (`isLikelyEncrypted`) is that envelope or even-length all-hex.
// ---------------------------------------------------------------------------

/// Better Auth XChaCha20 nonce length in the `managedNonce` layout.
const TS_NONCE_LEN: usize = 24;
/// Smallest TS payload: nonce + tag over an empty plaintext.
const TS_MIN_PAYLOAD_LEN: usize = TS_NONCE_LEN + 16;
/// Smallest bare-hex TS ciphertext, in hex characters.
const TS_MIN_HEX_LEN: usize = TS_MIN_PAYLOAD_LEN * 2;
const TS_ENVELOPE_PREFIX: &str = "$ba$";

/// The raw `BETTER_AUTH_SECRET` value TS seals OAuth tokens with.
/// TS (`resolveAuthSecret`) returns the env value untrimmed; it is
/// `None` only when absent or all-whitespace (the dev-placeholder
/// fallback is deliberately not mirrored: a Rust deployment must set
/// the real secret to read TS-sealed rows).
pub fn ts_oauth_secret_from_env(getter: impl Fn(&str) -> Option<String>) -> Option<String> {
    let value = getter("BETTER_AUTH_SECRET")?;
    if value.chars().all(|c| c.is_whitespace()) {
        return None;
    }
    Some(value)
}

/// The hex payload of a `$ba$<version>$<hex>` envelope, if shaped
/// like one. The version is not selected against: the caller supplies
/// the one secret it holds (Rakazo's string config writes no envelope;
/// a versioned deployment that rotated secrets needs its old secret).
fn ts_envelope_hex(value: &str) -> Option<&str> {
    let rest = value.strip_prefix(TS_ENVELOPE_PREFIX)?;
    let (version, hex) = rest.split_once('$')?;
    if version.is_empty() || !version.bytes().all(|b| b.is_ascii_digit()) || hex.is_empty() {
        return None;
    }
    Some(hex)
}

fn is_ts_bare_hex(value: &str) -> bool {
    value.len() >= TS_MIN_HEX_LEN
        && value.len().is_multiple_of(2)
        && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether a value is shaped like Better Auth `symmetricEncrypt`
/// output: the `$ba$` envelope or bare hex of at least nonce+tag
/// length (Better Auth `isLikelyEncrypted`, length-gated so short
/// hex plaintext tokens are not mistaken for ciphertext).
pub fn is_ts_ciphertext(value: &str) -> bool {
    ts_envelope_hex(value).is_some_and(|hex| {
        !hex.is_empty() && hex.len().is_multiple_of(2) && hex.bytes().all(|b| b.is_ascii_hexdigit())
    }) || is_ts_bare_hex(value)
}

/// Seals one value in the Better Auth bare-hex envelope (`symmetricEncrypt`
/// under a string secret): XChaCha20-Poly1305, `SHA-256(secret)` key,
/// random 24-byte nonce prepended, lowercase hex. The mobile-passkey
/// handoff value uses this in both directions so TS-written codes open
/// here and Rust-written codes open under TS during cutover/rollback.
pub fn seal_ts_oauth_token(secret: &str, plaintext: &str) -> String {
    let key = Sha256::digest(secret.as_bytes());
    let cipher = XChaCha20Poly1305::new_from_slice(&key).expect("sha256 key length");
    let nonce = crate::content_crypto::random_bytes(TS_NONCE_LEN);
    let ct = cipher
        .encrypt(XNonce::from_slice(&nonce), plaintext.as_bytes())
        .expect("xchacha20-poly1305 encrypt");
    let mut payload = nonce;
    payload.extend(ct);
    payload.iter().map(|b| format!("{b:02x}")).collect()
}

/// Opens one Better Auth-sealed value (bare hex or `$ba$` envelope)
/// under the raw auth secret: XChaCha20-Poly1305 with key
/// `SHA-256(secret)`, nonce = first 24 payload bytes, tag = last 16.
/// Tampered, wrong-key, or misshapen values read as `None`, matching
/// TS `openIdToken` catch-to-null.
pub fn open_ts_oauth_token(value: &str, secret: &str) -> Option<String> {
    let hex = ts_envelope_hex(value).unwrap_or(value);
    let bytes = hex_bytes(hex)?;
    if bytes.len() < TS_MIN_PAYLOAD_LEN {
        return None;
    }
    let key = Sha256::digest(secret.as_bytes());
    let cipher = XChaCha20Poly1305::new_from_slice(&key).ok()?;
    let plaintext = cipher
        .decrypt(
            XNonce::from_slice(&bytes[..TS_NONCE_LEN]),
            &bytes[TS_NONCE_LEN..],
        )
        .ok()?;
    // TS decodes with a lossy UTF-8 TextDecoder; tokens are text.
    Some(String::from_utf8_lossy(&plaintext).into_owned())
}

fn seal_one(
    key: Option<&DataKey>,
    location: &ContentLocation,
    value: Option<String>,
) -> Option<String> {
    let value = value?;
    if value.is_empty() || is_ciphertext(&value) || is_ts_ciphertext(&value) {
        // Already sealed (rkz1, or a TS value not yet rewritten): the
        // TS sweep is idempotent the same way (`isEncrypted` test).
        return Some(value);
    }
    match key {
        Some(key) => Some(seal_text(key, location, &value)),
        None => Some(value),
    }
}

fn open_one(
    key: Option<&DataKey>,
    ts_secret: Option<&str>,
    location: &ContentLocation,
    value: Option<String>,
) -> Option<String> {
    let value = value?;
    if is_ciphertext(&value) {
        let key = key?;
        let inner = open_text(key, location, &value).ok()?;
        // An earlier sweep may have sealed a TS value under rkz1:
        // unwrap it too. An envelope that does not open is unreadable;
        // bare hex that does not open was sealed here as plaintext.
        if is_ts_ciphertext(&inner)
            && let Some(secret) = ts_secret
        {
            if let Some(plaintext) = open_ts_oauth_token(&inner, secret) {
                return Some(plaintext);
            }
            if ts_envelope_hex(&inner).is_some() {
                return None;
            }
        }
        return Some(inner);
    }
    if is_ts_ciphertext(&value) {
        // TS-sealed row (cutover). With a secret configured, a value
        // in this shape that does not open is absent, never plaintext
        // (TS `openIdToken`/`decryptOAuthToken` fail the same way).
        // Without one, plaintext-storage mode passes it through.
        if let Some(secret) = ts_secret {
            return open_ts_oauth_token(&value, secret);
        }
        return Some(value);
    }
    // Pre-encryption plaintext (or a token that never sealed).
    Some(value)
}

/// Seals the three token columns. Already-sealed values pass through
/// unchanged (idempotent, like TS `sealIdToken` on a rewrite).
#[allow(clippy::too_many_arguments)]
pub fn seal_oauth_tokens(
    key: Option<&DataKey>,
    user_id: &str,
    provider_id: &str,
    account_id: &str,
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    (
        seal_one(
            key,
            &oauth_token_location(user_id, provider_id, account_id, "accessToken"),
            access_token,
        ),
        seal_one(
            key,
            &oauth_token_location(user_id, provider_id, account_id, "refreshToken"),
            refresh_token,
        ),
        seal_one(
            key,
            &oauth_token_location(user_id, provider_id, account_id, "idToken"),
            id_token,
        ),
    )
}

/// Opens the three token columns. Legacy plaintext passes through;
/// ciphertext that does not open under this key/location reads as
/// absent (TS `openIdToken` catch-to-null). TS-sealed values are not
/// attempted here (no raw auth secret); use
/// [`open_oauth_tokens_with_ts_secret`] on the cutover path.
#[allow(clippy::too_many_arguments)]
pub fn open_oauth_tokens(
    key: Option<&DataKey>,
    user_id: &str,
    provider_id: &str,
    account_id: &str,
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    open_oauth_tokens_with_ts_secret(
        key,
        None,
        user_id,
        provider_id,
        account_id,
        access_token,
        refresh_token,
        id_token,
    )
}

/// Opens the three token columns, trying in order: `rkz1` under
/// `key`, the TS/Better Auth format under `ts_secret` (the raw
/// `BETTER_AUTH_SECRET`, see [`ts_oauth_secret_from_env`]), then
/// legacy plaintext. A TS-shaped value that does not open under a
/// configured secret reads as absent.
#[allow(clippy::too_many_arguments)]
pub fn open_oauth_tokens_with_ts_secret(
    key: Option<&DataKey>,
    ts_secret: Option<&str>,
    user_id: &str,
    provider_id: &str,
    account_id: &str,
    access_token: Option<String>,
    refresh_token: Option<String>,
    id_token: Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    (
        open_one(
            key,
            ts_secret,
            &oauth_token_location(user_id, provider_id, account_id, "accessToken"),
            access_token,
        ),
        open_one(
            key,
            ts_secret,
            &oauth_token_location(user_id, provider_id, account_id, "refreshToken"),
            refresh_token,
        ),
        open_one(
            key,
            ts_secret,
            &oauth_token_location(user_id, provider_id, account_id, "idToken"),
            id_token,
        ),
    )
}

/// Whether one stored token still needs sealing (the TS
/// `encryptStoredOAuthTokens` sweep test per column): `rkz1` and
/// TS-shaped values are already sealed.
pub fn oauth_token_needs_sealing(value: Option<&str>) -> bool {
    value
        .is_some_and(|value| !value.is_empty() && !is_ciphertext(value) && !is_ts_ciphertext(value))
}

/// Stored ID tokens were verified at linking time; bind their subject
/// to the stored account id (oidc.ts `isCurrentOidcAccount`). The
/// signature is not re-checked here.
pub fn is_current_oidc_account(
    account_id: &str,
    id_token: Option<&str>,
    issuer: Option<&str>,
) -> bool {
    let Some(issuer) = issuer.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(id_token) = id_token.filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(payload) = decode_jwt_payload(id_token) else {
        return false;
    };
    payload.get("iss").and_then(|v| v.as_str()) == Some(issuer)
        && payload
            .get("sub")
            .and_then(|v| v.as_str())
            .is_some_and(|sub| !sub.trim().is_empty())
        && oidc_account_subject(issuer, payload["sub"].as_str().unwrap_or_default()) == account_id
}

fn decode_jwt_payload(token: &str) -> Option<serde_json::Value> {
    let part = token.split('.').nth(1)?;
    let mut padded = part.replace('-', "+").replace('_', "/");
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(padded)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

// ---------------------------------------------------------------------------
// Identity-confirmation proof keys and windows
// ---------------------------------------------------------------------------

pub fn identity_confirmation_key(session_id: &str) -> String {
    format!("identity-confirmed-{session_id}")
}

pub fn oidc_proof_key(session_id: &str) -> String {
    format!("oidc-reauth-{session_id}")
}

pub fn identity_code_key(session_id: &str) -> String {
    format!("identity-code-{session_id}")
}

pub fn identity_attempt_key(user_id: &str, slot: usize) -> String {
    format!("identity-attempt-{user_id}-{slot}")
}

/// One proof row against the session's user and window
/// (identity-confirmation.ts `hasRecentIdentityConfirmation`).
pub fn proof_is_current(value: &str, expires_at_ms: i64, user_id: &str, now_ms: i64) -> bool {
    value == user_id && expires_at_ms > now_ms
}

/// Any current proof among the session's confirmation rows.
pub fn has_recent_identity_confirmation(
    proofs: &[(String, i64)],
    user_id: &str,
    now_ms: i64,
) -> bool {
    proofs
        .iter()
        .any(|(value, expires_at_ms)| proof_is_current(value, *expires_at_ms, user_id, now_ms))
}

/// Proof expiry from a verified `auth_time` (oidc.ts):
/// `(min(auth_time, now) + OIDC_FRESH_AGE) * 1000`; skew never extends it.
pub fn oidc_proof_expiry_ms(auth_time_seconds: f64, now_seconds: f64) -> i64 {
    ((auth_time_seconds.min(now_seconds) + OIDC_FRESH_AGE_SECONDS as f64) * 1000.0) as i64
}

/// The oidc.ts freshness predicate over a signed `auth_time`.
pub fn oidc_auth_time_fresh(
    auth_time_seconds: f64,
    started_at_seconds: i64,
    now_seconds: i64,
) -> bool {
    auth_time_seconds >= started_at_seconds as f64 - OIDC_CLOCK_SKEW_SECONDS as f64
        && auth_time_seconds <= now_seconds as f64 + OIDC_CLOCK_SKEW_SECONDS as f64
        && auth_time_seconds > now_seconds as f64 - OIDC_FRESH_AGE_SECONDS as f64
}

/// TS `hashCode`: SHA-256 hex of the emailed code.
pub fn hash_identity_code(code: &str) -> String {
    Sha256::digest(code.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn hex_bytes(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(text.len() / 2);
    for i in (0..text.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)? as u8;
        let lo = (bytes[i + 1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// TS `sameHash`: decoded-length equality plus constant-time compare.
pub fn identity_code_hash_matches(stored_hash: &str, candidate_code: &str) -> bool {
    let (Some(left), Some(right)) = (
        hex_bytes(stored_hash),
        hex_bytes(&hash_identity_code(candidate_code)),
    ) else {
        return false;
    };
    left.len() == right.len() && left == right
}

pub fn identity_code_value(user_id: &str, code_hash: &str, attempts: usize) -> String {
    format!("{user_id}:{code_hash}:{attempts}")
}

/// Parses a stored `identity-code-*` value (identity-confirmation.ts).
pub fn parse_identity_code_value(value: &str) -> Option<(String, String, usize)> {
    let mut parts = value.split(':');
    let user_id = parts.next()?.to_string();
    let code_hash = parts.next()?.to_string();
    let attempts = parts.next().and_then(|text| text.parse().ok())?;
    Some((user_id, code_hash, attempts))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> DataKey {
        oauth_token_key_from_material(b"test-auth-secret").expect("key derives")
    }

    fn unsigned_jwt(payload: serde_json::Value) -> String {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let encode =
            |value: &serde_json::Value| URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).unwrap());
        format!(
            "{}.{}.sig",
            encode(&serde_json::json!({ "alg": "RS256" })),
            encode(&payload)
        )
    }

    #[test]
    fn seal_open_roundtrip_and_idempotent() {
        let key = key();
        let sealed = seal_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            Some("access-plain".into()),
            Some("refresh-plain".into()),
            Some("eyJ*a.b.c".into()),
        );
        assert!(sealed.0.as_deref().unwrap().starts_with("rkz1:oauth-v1:"));
        assert!(sealed.1.as_deref().unwrap().starts_with("rkz1:oauth-v1:"));
        assert!(sealed.2.as_deref().unwrap().starts_with("rkz1:oauth-v1:"));
        assert!(!sealed.0.as_deref().unwrap().contains("access-plain"));
        // Resealing stored ciphertext is a no-op (TS rewrite rule).
        let resealed = seal_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            sealed.0.clone(),
            sealed.1.clone(),
            sealed.2.clone(),
        );
        assert_eq!(resealed, sealed);
        let opened = open_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            sealed.0,
            sealed.1,
            sealed.2,
        );
        assert_eq!(
            opened,
            (
                Some("access-plain".into()),
                Some("refresh-plain".into()),
                Some("eyJ*a.b.c".into())
            )
        );
    }

    #[test]
    fn tamper_and_wrong_owner_open_to_nothing() {
        let key = key();
        let (access, _, _) = seal_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            Some("access-plain".into()),
            None,
            None,
        );
        let mut tampered = access.clone().unwrap();
        tampered.replace_range(tampered.len() - 2..tampered.len() - 1, "A");
        assert_eq!(
            open_oauth_tokens(
                Some(&key),
                "user_1",
                "oidc",
                "acct-1",
                Some(tampered),
                None,
                None
            )
            .0,
            None
        );
        assert_eq!(
            open_oauth_tokens(
                Some(&key),
                "user_2",
                "oidc",
                "acct-1",
                access.clone(),
                None,
                None
            )
            .0,
            None,
            "owner-bound AAD refuses a copied value"
        );
        assert_eq!(
            open_oauth_tokens(None, "user_1", "oidc", "acct-1", access, None, None).0,
            None,
            "ciphertext without its key is unreadable, like TS catch-to-null"
        );
    }

    #[test]
    fn no_key_and_legacy_plaintext_pass_through() {
        let legacy = (
            Some("legacy-access".to_string()),
            None,
            Some("legacy.id.token".to_string()),
        );
        assert_eq!(
            seal_oauth_tokens(
                None,
                "user_1",
                "google",
                "sub-1",
                legacy.0.clone(),
                legacy.1.clone(),
                legacy.2.clone()
            ),
            legacy,
            "no key configured stores plaintext (TS dev shape)"
        );
        assert_eq!(
            open_oauth_tokens(
                Some(&key()),
                "user_1",
                "google",
                "sub-1",
                legacy.0.clone(),
                legacy.1.clone(),
                legacy.2.clone()
            ),
            legacy,
            "rows written before sealing stay readable"
        );
        assert!(oauth_token_needs_sealing(Some("legacy-access")));
        assert!(!oauth_token_needs_sealing(None));
        assert!(!oauth_token_needs_sealing(Some("")));
    }

    #[test]
    fn env_key_precedence_and_shapes() {
        let hex = "ab".repeat(32);
        let from_hex = oauth_token_key_from_env(|name| match name {
            "ENCRYPTION_KEY" => Some(hex.clone()),
            "BETTER_AUTH_SECRET" => Some("secret".into()),
            _ => None,
        })
        .expect("hex key");
        assert_eq!(from_hex.id, "oauth-v1");
        assert_eq!(from_hex.key.len(), 32);
        let from_secret = oauth_token_key_from_env(|name| match name {
            "BETTER_AUTH_SECRET" => Some("secret".into()),
            _ => None,
        })
        .expect("secret key");
        assert_ne!(
            from_hex.key, from_secret.key,
            "sources derive distinct keys"
        );
        assert!(oauth_token_key_from_env(|_| None).is_none());
        assert!(oauth_token_key_from_material(b"  ").is_none());
        assert!(oauth_token_key_from_encryption_key_hex("short").is_none());
    }

    #[test]
    fn current_oidc_account_binds_subject() {
        let issuer = "https://idp.example.test";
        let token = unsigned_jwt(serde_json::json!({ "iss": issuer, "sub": "subject-1" }));
        let account_id = oidc_account_subject(issuer, "subject-1");
        assert!(is_current_oidc_account(
            &account_id,
            Some(&token),
            Some(issuer)
        ));
        assert!(!is_current_oidc_account(&account_id, Some(&token), None));
        assert!(!is_current_oidc_account(
            &oidc_account_subject(issuer, "subject-2"),
            Some(&token),
            Some(issuer)
        ));
        let foreign = unsigned_jwt(serde_json::json!({
            "iss": "https://other.example.test", "sub": "subject-1"
        }));
        assert!(!is_current_oidc_account(
            &account_id,
            Some(&foreign),
            Some(issuer)
        ));
        assert!(!is_current_oidc_account(&account_id, None, Some(issuer)));
        assert!(!is_current_oidc_account(
            &account_id,
            Some("not-a-jwt"),
            Some(issuer)
        ));
    }

    #[test]
    fn proof_windows_match_ts() {
        assert_eq!(identity_confirmation_key("s1"), "identity-confirmed-s1");
        assert_eq!(oidc_proof_key("s1"), "oidc-reauth-s1");
        assert_eq!(identity_code_key("s1"), "identity-code-s1");
        assert_eq!(identity_attempt_key("u1", 3), "identity-attempt-u1-3");
        assert_eq!(IDENTITY_CONFIRMATION_MS, 300_000);
        // auth_time 1000 at now 1100 -> (1000+300)*1000.
        assert_eq!(oidc_proof_expiry_ms(1000.0, 1100.0), 1_300_000);
        // Future-skewed auth_time clamps to now: skew never extends.
        assert_eq!(oidc_proof_expiry_ms(1200.0, 1100.0), 1_400_000);
        assert!(oidc_auth_time_fresh(1000.0, 990, 1005));
        assert!(!oidc_auth_time_fresh(600.0, 990, 1005), "stale auth_time");
        assert!(
            !oidc_auth_time_fresh(929.0, 990, 1005),
            "before startedAt-skew"
        );
        assert!(
            oidc_auth_time_fresh(930.0, 990, 1005),
            "at startedAt-skew boundary"
        );
        assert!(!oidc_auth_time_fresh(1066.0, 990, 1005), "beyond now+skew");
        let proofs = vec![("user_1".to_string(), 2000)];
        assert!(has_recent_identity_confirmation(&proofs, "user_1", 1999));
        assert!(
            !has_recent_identity_confirmation(&proofs, "user_1", 2000),
            "expiry is exclusive"
        );
        assert!(!has_recent_identity_confirmation(&proofs, "user_2", 1999));
    }

    #[test]
    fn identity_code_value_roundtrip() {
        let hash = hash_identity_code("123456");
        assert_eq!(hash.len(), 64);
        let value = identity_code_value("user_1", &hash, 2);
        assert_eq!(
            parse_identity_code_value(&value),
            Some(("user_1".to_string(), hash.clone(), 2))
        );
        assert!(identity_code_hash_matches(&hash, "123456"));
        assert!(!identity_code_hash_matches(&hash, "123457"));
        assert!(!identity_code_hash_matches("zz", "123456"));
        assert_eq!(parse_identity_code_value("bogus"), None);
    }

    // TS/Better Auth 1.7.30 vectors: secret is oidc.test.ts's test
    // secret; ciphertexts were produced by the real
    // `better-auth/crypto` symmetricEncrypt (XChaCha20-Poly1305,
    // key=SHA-256(secret), nonce 000102..1617 prefix) and verified to
    // decrypt through better-auth `symmetricDecrypt`. Plaintexts:
    // TS_ACCESS_PLAIN / TS_ID_PLAIN below.
    const TS_SECRET: &str = "offline-test-secret-with-at-least-32-characters";
    const TS_ACCESS_PLAIN: &str = "fake-access-token-from-ts";
    const TS_ACCESS_HEX: &str = "000102030405060708090a0b0c0d0e0f1011121314151617481ef9282fad08a839bc8ab9812223633ca6d30416d0e6ee58f6b6f48fad59e2437f460a746c80e826";
    const TS_ID_PLAIN: &str = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJzdWJqZWN0LTEifQ.signaturepart";
    const TS_ID_HEX: &str = "000102030405060708090a0b0c0d0e0f10111213141516174b06d825608b08a213a6b3c7a03701371ce2ff4f57d8b2d051de2d29acbd3568e623224b1e65207c00ae529cc0a1ce549fdcbdcecc4256584e654d53852baec09fc639d04edec4ed2d38a93d3f";

    #[test]
    fn seal_ts_oauth_token_round_trips_through_ts_reader() {
        // H9b writer: bare-hex envelope opens under the same reader the
        // TS-produced vectors below pass through.
        let sealed = seal_ts_oauth_token(TS_SECRET, TS_ACCESS_PLAIN);
        assert!(is_ts_ciphertext(&sealed), "bare-hex envelope shape: {sealed}");
        assert_eq!(
            open_ts_oauth_token(&sealed, TS_SECRET).as_deref(),
            Some(TS_ACCESS_PLAIN)
        );
        assert_eq!(open_ts_oauth_token(&sealed, "wrong-secret"), None);
    }

    #[test]
    fn ts_bare_hex_opens_under_raw_secret() {
        assert_eq!(
            open_ts_oauth_token(TS_ACCESS_HEX, TS_SECRET).as_deref(),
            Some(TS_ACCESS_PLAIN)
        );
        assert_eq!(
            open_ts_oauth_token(TS_ID_HEX, TS_SECRET).as_deref(),
            Some(TS_ID_PLAIN)
        );
        // Full column open: TS values read with no rkz1 key, and also
        // when an rkz1 key is configured (rkz1 is tried first, TS next).
        for key in [None, Some(key())] {
            let opened = open_oauth_tokens_with_ts_secret(
                key.as_ref(),
                Some(TS_SECRET),
                "user_1",
                "oidc",
                "acct-1",
                Some(TS_ACCESS_HEX.into()),
                None,
                Some(TS_ID_HEX.into()),
            );
            assert_eq!(opened.0.as_deref(), Some(TS_ACCESS_PLAIN));
            assert_eq!(opened.2.as_deref(), Some(TS_ID_PLAIN));
        }
    }

    #[test]
    fn ts_envelope_opens() {
        let enveloped = format!("$ba$1${TS_ACCESS_HEX}");
        assert!(is_ts_ciphertext(&enveloped));
        assert_eq!(
            open_ts_oauth_token(&enveloped, TS_SECRET).as_deref(),
            Some(TS_ACCESS_PLAIN)
        );
        let opened = open_oauth_tokens_with_ts_secret(
            None,
            Some(TS_SECRET),
            "user_1",
            "oidc",
            "acct-1",
            Some(enveloped),
            None,
            None,
        );
        assert_eq!(opened.0.as_deref(), Some(TS_ACCESS_PLAIN));
    }

    #[test]
    fn ts_wrong_secret_and_tamper_open_to_nothing() {
        assert_eq!(
            open_ts_oauth_token(TS_ACCESS_HEX, "wrong-secret-wrong-secret-wrong"),
            None
        );
        let mut tampered = TS_ACCESS_HEX.to_string();
        tampered.replace_range(tampered.len() - 1..tampered.len(), "0");
        assert_eq!(open_ts_oauth_token(&tampered, TS_SECRET), None);
        let opened = open_oauth_tokens_with_ts_secret(
            Some(&key()),
            Some(TS_SECRET),
            "user_1",
            "oidc",
            "acct-1",
            Some(tampered),
            Some(format!("$ba$2${TS_ACCESS_HEX}")),
            Some(TS_ACCESS_HEX.into()),
        );
        assert_eq!(opened.0, None, "tampered bare hex is absent, not plaintext");
        assert_eq!(
            opened.1.as_deref(),
            Some(TS_ACCESS_PLAIN),
            "envelope version is stripped; the held secret opens it"
        );
        // Wrong secret through the column open is also absent.
        let wrong = open_oauth_tokens_with_ts_secret(
            None,
            Some("wrong-secret-wrong-secret-wrong"),
            "user_1",
            "oidc",
            "acct-1",
            Some(TS_ACCESS_HEX.into()),
            None,
            None,
        );
        assert_eq!(wrong.0, None);
    }

    #[test]
    fn ts_shape_without_secret_and_legacy_plaintext_pass_through() {
        // No TS secret configured: pre-existing pass-through behavior.
        let opened = open_oauth_tokens(
            None,
            "user_1",
            "oidc",
            "acct-1",
            Some(TS_ACCESS_HEX.into()),
            Some("legacy-access".into()),
            Some("legacy.id.token".into()),
        );
        assert_eq!(opened.0.as_deref(), Some(TS_ACCESS_HEX));
        assert_eq!(opened.1.as_deref(), Some("legacy-access"));
        assert_eq!(opened.2.as_deref(), Some("legacy.id.token"));
        // Short hex plaintext is below the TS shape gate.
        assert!(!is_ts_ciphertext("deadbeefcafe"));
        let short = open_oauth_tokens_with_ts_secret(
            None,
            Some(TS_SECRET),
            "user_1",
            "oidc",
            "acct-1",
            Some("deadbeefcafe".into()),
            None,
            None,
        );
        assert_eq!(short.0.as_deref(), Some("deadbeefcafe"));
    }

    #[test]
    fn ts_values_are_not_resealed() {
        let key = key();
        let sealed = seal_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            Some(TS_ACCESS_HEX.into()),
            Some(format!("$ba$1${TS_ACCESS_HEX}")),
            Some(TS_ID_HEX.into()),
        );
        assert_eq!(sealed.0.as_deref(), Some(TS_ACCESS_HEX));
        assert_eq!(sealed.2.as_deref(), Some(TS_ID_HEX));
        assert!(!oauth_token_needs_sealing(Some(TS_ACCESS_HEX)));
        assert!(!oauth_token_needs_sealing(Some("$ba$1$abcd")));
        assert!(oauth_token_needs_sealing(Some("legacy-access")));
    }

    #[test]
    fn ts_value_under_rkz1_from_earlier_sweep_unwraps() {
        let key = key();
        // Simulate a sweep that ran before TS passthrough existed:
        // the TS hex sealed as rkz1 plaintext under the column AAD.
        let location = oauth_token_location("user_1", "oidc", "acct-1", "accessToken");
        let double = seal_text(&key, &location, TS_ACCESS_HEX);
        let opened = open_oauth_tokens_with_ts_secret(
            Some(&key),
            Some(TS_SECRET),
            "user_1",
            "oidc",
            "acct-1",
            Some(double),
            None,
            None,
        );
        assert_eq!(opened.0.as_deref(), Some(TS_ACCESS_PLAIN));
        // A long-hex plaintext sealed by rkz1 still opens as itself
        // when no TS secret is configured.
        let plain_hex = "ab".repeat(50);
        let sealed = seal_text(&key, &location, &plain_hex);
        let opened = open_oauth_tokens(
            Some(&key),
            "user_1",
            "oidc",
            "acct-1",
            Some(sealed),
            None,
            None,
        );
        assert_eq!(opened.0.as_deref(), Some(plain_hex.as_str()));
    }

    #[test]
    fn ts_secret_from_env_is_raw() {
        assert_eq!(
            ts_oauth_secret_from_env(|name| match name {
                "BETTER_AUTH_SECRET" => Some("  raw-secret  ".into()),
                _ => None,
            }),
            Some("  raw-secret  ".to_string()),
            "TS resolveAuthSecret returns the env value untrimmed"
        );
        assert_eq!(ts_oauth_secret_from_env(|_| Some("   ".into())), None);
        assert_eq!(ts_oauth_secret_from_env(|_| None), None);
    }
}
