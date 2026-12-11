//! TS source: ~/projects/rakazo/packages/auth/src/api-keys.ts
//!
//! Ported constants and verdict mapping only. Key creation/verification goes
//! through the Better Auth `@better-auth/api-key` plugin in TS; the Rust twin
//! (hash-only storage, own tables) is Wave 4 — see `better_auth_stub`.
//! Behavior kept: only a hash is stored, a key reaches no session, and
//! `enableSessionForAPIKeys` stays false.

/// Marks a Rakazo key in logs and secret scanners.
pub const API_KEY_PREFIX: &str = "rkz_";

/// Requests one key may make in a window; a key that runs out waits for the window to pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApiKeyRateLimit {
    pub time_window_ms: u64,
    pub max_requests: u32,
}

pub const API_KEY_RATE_LIMIT: ApiKeyRateLimit = ApiKeyRateLimit {
    time_window_ms: 60_000,
    max_requests: 60,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedApiKey {
    Ok { user_id: String, key_id: String },
    Invalid,
    RateLimited { retry_after_ms: u64 },
}

/// Shape of the plugin's `verifyApiKey` answer (TS `VerifyResult`).
#[derive(Clone, Debug)]
pub struct VerifyResult {
    pub valid: bool,
    pub error_code: Option<String>,
    pub try_again_in_ms: Option<u64>,
    pub key_id: Option<String>,
    pub reference_id: Option<String>,
}

/// Reads `verifyApiKey`'s answer: an unknown, disabled or expired key is simply invalid.
pub fn verified_api_key(result: &VerifyResult) -> VerifiedApiKey {
    if result.valid
        && let (Some(key_id), Some(reference_id)) = (&result.key_id, &result.reference_id) {
            return VerifiedApiKey::Ok {
                user_id: reference_id.clone(),
                key_id: key_id.clone(),
            };
        }
    if result.error_code.as_deref() == Some("RATE_LIMITED") {
        return VerifiedApiKey::RateLimited {
            retry_after_ms: result
                .try_again_in_ms
                .unwrap_or(API_KEY_RATE_LIMIT.time_window_ms),
        };
    }
    VerifiedApiKey::Invalid
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ported_constants() {
        assert_eq!(API_KEY_PREFIX, "rkz_");
        assert_eq!(API_KEY_RATE_LIMIT.max_requests, 60);
        assert_eq!(API_KEY_RATE_LIMIT.time_window_ms, 60_000);
    }

    #[test]
    fn valid_key_maps_to_ok() {
        let r = VerifyResult {
            valid: true,
            error_code: None,
            try_again_in_ms: None,
            key_id: Some("k1".into()),
            reference_id: Some("u1".into()),
        };
        assert_eq!(
            verified_api_key(&r),
            VerifiedApiKey::Ok {
                user_id: "u1".into(),
                key_id: "k1".into()
            }
        );
    }

    #[test]
    fn rate_limited_maps_with_retry() {
        let r = VerifyResult {
            valid: false,
            error_code: Some("RATE_LIMITED".into()),
            try_again_in_ms: Some(12_345),
            key_id: None,
            reference_id: None,
        };
        assert_eq!(
            verified_api_key(&r),
            VerifiedApiKey::RateLimited {
                retry_after_ms: 12_345
            }
        );
        let r2 = VerifyResult {
            try_again_in_ms: None,
            ..r.clone()
        };
        assert_eq!(
            verified_api_key(&r2),
            VerifiedApiKey::RateLimited {
                retry_after_ms: API_KEY_RATE_LIMIT.time_window_ms
            }
        );
    }

    #[test]
    fn unknown_or_keyless_valid_is_invalid() {
        let r = VerifyResult {
            valid: false,
            error_code: Some("NOT_FOUND".into()),
            try_again_in_ms: None,
            key_id: None,
            reference_id: None,
        };
        assert_eq!(verified_api_key(&r), VerifiedApiKey::Invalid);
        let keyless = VerifyResult { valid: true, ..r };
        assert_eq!(verified_api_key(&keyless), VerifiedApiKey::Invalid);
    }
}
