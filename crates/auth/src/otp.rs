//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//! (emailOTP plugin config at index.ts:571-575: `otpLength: 6`,
//! `expiresIn: SIGN_IN_CODE_EXPIRES_IN_SECONDS`, `allowedAttempts: 3`,
//! `storeOTP: "hashed"`; the expiry constant at index.ts:179 — "Sign-in codes
//! are short-lived, single use and hashed at rest".)
//!
//! Only the code shape lives here. Delivery (signInCodeEmail), the attempt
//! counter and single-use consumption stay with the caller/`verification`
//! table, exactly as the TS plugin splits them.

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

/// The at-rest form of a code: lowercase SHA-256 hex (`storeOTP: "hashed"`).
/// The raw code only ever exists in the email.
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
    /// SHA-256 hex of the lookup identifier — never the raw email/topic, so
    /// the table holds no usable code or address (TS `storeIdentifier:
    /// "hashed"` at index.ts:346-359).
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
