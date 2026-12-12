//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//! (emailOTP plugin config at index.ts:571-575: `otpLength: 6`,
//! `expiresIn: SIGN_IN_CODE_EXPIRES_IN_SECONDS`, `allowedAttempts: 3`,
//! `storeOTP: "hashed"`; the expiry constant at index.ts:179 — "Sign-in codes
//! are short-lived, single use and hashed at rest".)
//!
//! Only the code shape lives here. Delivery (signInCodeEmail), the attempt
//! counter and single-use consumption stay with the caller/`verification`
//! table, exactly as the TS plugin splits them.
//!
//! Storage formats (Better Auth 1.7.30, `plugins/email-otp/`):
//! - Lookup identifier: `${type}-otp-${email}` (`toOTPIdentifier`), so the
//!   sign-in row is `sign-in-otp-{email}`. Rakazo's `storeIdentifier`
//!   overrides (index.ts:346-359) do not cover it, so it sits in
//!   `verification.identifier` in PLAIN form.
//! - Hashed identifiers (`storeIdentifier: "hashed"` overrides) and hashed
//!   codes (`storeOTP: "hashed"`) use BA's `defaultKeyHasher`:
//!   base64url-no-pad of SHA-256 — not hex (see [`hash_identifier_b64url`]).
//! - Row value: `{b64url(sha256(code))}:{attemptsUsed}` — attemptsUsed
//!   counts wrong guesses up from 0 (see [`encode_stored_otp`]).

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::sessions::{constant_time_eq, sha256_hex};

/// Digits in a sign-in code (`otpLength: 6`).
pub const OTP_LENGTH: usize = 6;

/// Code lifetime in seconds (`SIGN_IN_CODE_EXPIRES_IN_SECONDS = 10 * 60`).
pub const OTP_EXPIRES_IN_SECONDS: u64 = 10 * 60;

/// Wrong-code budget before the code is dead (`allowedAttempts: 3`).
pub const OTP_ALLOWED_ATTEMPTS: u32 = 3;

#[derive(Debug, thiserror::Error)]
pub enum OtpError {
    #[error("OTP generation failed: {0}")]
    Generate(getrandom::Error),
}

/// Better Auth's `defaultKeyHasher` (db/verification-token-storage.mjs and
/// plugins/email-otp/utils.mjs): base64url-no-pad of the SHA-256 digest.
/// Used for hashed verification identifiers and hashed OTP codes alike —
/// notably NOT lowercase hex, unlike [`hash_otp`].
pub fn hash_identifier_b64url(identifier: &str) -> String {
    let digest = Sha256::digest(identifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// The sign-in code lookup identifier as Better Auth writes it
/// (`sign-in-otp-{email}`); stored plain under Rakazo's storeIdentifier
/// config (index.ts:346-359 has no override for it).
pub fn sign_in_otp_identifier(email: &str) -> String {
    format!("sign-in-otp-{email}")
}

fn hex_decode(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) || !text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)? as u8;
        let lo = (pair[1] as char).to_digit(16)? as u8;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

/// Encode a stored OTP row value in TS form: `{b64url(sha256(code))}:{used}`
/// where `code_hash` is the lowercase-hex SHA-256 of the code (the
/// [`hash_otp`] form) and `attempts_used` counts wrong guesses from 0.
pub fn encode_stored_otp(code_hash: &str, attempts_used: u32) -> String {
    let part = hex_decode(code_hash)
        .map(|bytes| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
        .unwrap_or_else(|| code_hash.to_string());
    format!("{part}:{attempts_used}")
}

/// Parse a TS-form stored OTP value back to `(hex code hash, attempts used)`.
/// Splits at the last colon, exactly like BA's `splitAtLastColon`.
pub fn decode_stored_otp(value: &str) -> Option<(String, u32)> {
    let (part, used) = value.rsplit_once(':')?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(part)
        .ok()?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Some((hex, used.parse().ok()?))
}

/// The at-rest form of a code as kept by the in-memory shapes: lowercase
/// SHA-256 hex (`storeOTP: "hashed"` before BA's base64url encoding; see
/// [`encode_stored_otp`] for the row form). The raw code only ever exists
/// in the email.
pub fn hash_otp(code: &str) -> String {
    sha256_hex(code.as_bytes())
}

/// Constant-time check of a presented code against its stored hash.
pub fn verify_otp(code: &str, stored_hash: &str) -> bool {
    constant_time_eq(hash_otp(code).as_bytes(), stored_hash.as_bytes())
}

/// Unix seconds at which a code issued at `now_unix` stops verifying.
pub fn otp_expires_at(now_unix: i64) -> i64 {
    now_unix.saturating_add(OTP_EXPIRES_IN_SECONDS as i64)
}

/// Whether a code expiring at `expires_at_unix` is dead at `now_unix`.
/// The expiry instant itself no longer verifies.
pub fn otp_is_expired(expires_at_unix: i64, now_unix: i64) -> bool {
    now_unix >= expires_at_unix
}

/// Hashed storage shape for one outstanding code (a `verification` row).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredOtp {
    /// Lowercase SHA-256 hex of the caller-supplied lookup identifier.
    /// In-memory shape only: the Postgres row identifier is the TS form
    /// ([`sign_in_otp_identifier`], plain), not this hash.
    pub identifier_hash: String,
    /// SHA-256 hex of the 6-digit code (`storeOTP: "hashed"`).
    pub code_hash: String,
    /// Unix seconds when the code stops verifying.
    pub expires_at_unix: i64,
    /// Guess budget left; the row is dead at zero.
    pub attempts_remaining: u32,
}

impl StoredOtp {
    /// Build the stored shape for a freshly generated `code`; pair with
    /// [`generate_otp`] and [`otp_expires_at`]. Consume the row on first use.
    pub fn new(identifier: &str, code: &str, now_unix: i64) -> Self {
        Self {
            identifier_hash: sha256_hex(identifier.as_bytes()),
            code_hash: hash_otp(code),
            expires_at_unix: otp_expires_at(now_unix),
            attempts_remaining: OTP_ALLOWED_ATTEMPTS,
        }
    }

    /// Whether `code` verifies against this row right now (unexpired and
    /// attempts left). Does not decrement attempts — the caller owns the row.
    pub fn verifies(&self, code: &str, now_unix: i64) -> bool {
        self.attempts_remaining > 0
            && !otp_is_expired(self.expires_at_unix, now_unix)
            && verify_otp(code, &self.code_hash)
    }
}

/// Generate a zero-padded 6-digit code. Rejection sampling over a random
/// u32 keeps every code (including `000000`) equally likely.
pub fn generate_otp() -> Result<String, OtpError> {
    let range = 10u32.pow(OTP_LENGTH as u32);
    let limit = u32::MAX - (u32::MAX % range);
    loop {
        let mut bytes = [0u8; 4];
        getrandom::fill(&mut bytes).map_err(OtpError::Generate)?;
        let value = u32::from_le_bytes(bytes);
        if value < limit {
            return Ok(format!("{:0>width$}", value % range, width = OTP_LENGTH));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn consts_match_ts_config() {
        assert_eq!(OTP_LENGTH, 6);
        assert_eq!(OTP_EXPIRES_IN_SECONDS, 600);
        assert_eq!(OTP_ALLOWED_ATTEMPTS, 3);
    }

    #[test]
    fn generated_codes_are_six_digits() {
        for _ in 0..64 {
            let code = generate_otp().unwrap();
            assert_eq!(code.len(), OTP_LENGTH);
            assert!(code.bytes().all(|b| b.is_ascii_digit()), "code: {code}");
        }
    }

    #[test]
    fn hash_is_deterministic_and_verifies() {
        let stored = hash_otp("042069");
        assert_eq!(stored, hash_otp("042069"));
        assert_eq!(stored.len(), 64);
        assert!(stored.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(stored, hash_otp("42069"), "leading zero matters");
        assert!(verify_otp("042069", &stored));
        assert!(!verify_otp("420690", &stored));
        assert!(!verify_otp("042069", "deadbeef"));
    }

    #[test]
    fn expiry_window_is_ten_minutes() {
        let issued = 1_700_000_000;
        let expires = otp_expires_at(issued);
        assert_eq!(expires - issued, 600);
        assert!(!otp_is_expired(expires, issued));
        assert!(!otp_is_expired(expires, expires - 1));
        assert!(otp_is_expired(expires, expires));
        assert!(otp_is_expired(expires, expires + 60));
    }

    /// Fixtures computed from Better Auth 1.7.30 semantics (Node
    /// `createHash("sha256").digest("base64url")`): base64url-no-pad, not hex.
    #[test]
    fn ts_storage_formats_match_better_auth() {
        // SHA-256("abc") base64url-no-pad (FIPS vector, re-encoded).
        assert_eq!(
            hash_identifier_b64url("abc"),
            "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0"
        );
        assert_eq!(
            sign_in_otp_identifier("ts-otp@example.com"),
            "sign-in-otp-ts-otp@example.com"
        );
        // TS row value for code 042069 at issue (attempts used 0).
        let stored = encode_stored_otp(&hash_otp("042069"), 0);
        assert_eq!(stored, "Fhry2lJ7yw-VAKt-rmAONcvyq0z9r_C0Xxhq1gyXOhQ:0");
        assert_eq!(
            decode_stored_otp(&stored),
            Some((hash_otp("042069"), 0)),
            "roundtrip"
        );
        // Two wrong guesses written back by TS.
        assert_eq!(
            decode_stored_otp("Fhry2lJ7yw-VAKt-rmAONcvyq0z9r_C0Xxhq1gyXOhQ:2"),
            Some((hash_otp("042069"), 2))
        );
        assert_eq!(decode_stored_otp("no-colon-here"), None);
        assert_eq!(decode_stored_otp("!!!not-b64url!!!:1"), None);
    }

    #[test]
    fn stored_shape_holds_no_raw_code() {
        let row = StoredOtp::new("sign-in:user@example.test", "123456", 1_700_000_000);
        assert!(!row.identifier_hash.contains("example.test"));
        assert!(!row.code_hash.contains("123456"));
        assert_eq!(row.attempts_remaining, OTP_ALLOWED_ATTEMPTS);
        assert!(row.verifies("123456", 1_700_000_000));
        assert!(row.verifies("123456", 1_700_000_599));
        assert!(!row.verifies("123456", 1_700_000_600));
        assert!(!row.verifies("000000", 1_700_000_000));
    }
}
