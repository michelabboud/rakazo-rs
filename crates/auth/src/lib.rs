//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//!
//! Rakazo auth + content-crypto crate. Ported now: the AES-256-GCM sealed-box
//! format (`rkz1:`) from `packages/db/src/encryption/content-crypto.ts`, the
//! HKDF skeleton over `ENCRYPTION_KEY`, and the `rkz_` API-key constants from
//! `packages/auth/src/api-keys.ts`. Live Better Auth parity (passkey/SCIM/
//! sessions/MCP OAuth) is Wave 4 — see `better_auth_stub`.

pub mod api_keys;
pub mod better_auth_stub;
pub mod content_crypto;
pub mod kdf;
pub mod mcp_oauth;
pub mod otp;
pub mod password;
pub mod scim;
pub mod sessions;

pub use api_keys::{
    API_KEY_ENTROPY_BYTES, API_KEY_NAME_LIMIT, API_KEY_PREFIX, API_KEY_RATE_LIMIT,
    API_KEY_START_LEN, ApiKeyError, ApiKeyRateLimit, CreatedApiKey, GeneratedApiKey,
    RateLimitDecision, SlidingWindowRateLimiter, StoredApiKey, VerifiedApiKey, VerifyResult,
    create_api_key, generate_api_key, generate_api_key_from_entropy, hash_api_key, hashes_equal,
    sync_api_key_rate_limit, validate_api_key_name, verified_api_key, verify_against_stored,
    verify_api_key_record,
};
pub use content_crypto::{
    CIPHERTEXT_PREFIX, ContentDecryptionError, ContentLocation, DataKey, SEALED_FIELD,
    SearchTokenDomain, artifact_key_id, ciphertext_key_id, decrypt_text, encrypt_text,
    is_ciphertext, is_sealed_artifact, json_key_ids, json_needs_sealing, open_artifact, open_json,
    open_text, query_search_tokens, seal_artifact, seal_json, seal_text, search_terms,
    search_tokens,
};
pub use kdf::{KdfError, derive_from_encryption_key, derive_key, parse_encryption_key};
pub use mcp_oauth::{
    ACCESS_TOKEN_EXPIRES_IN_SECONDS, ACCESS_TOKEN_TYP, BOT_MCP_CONSENT_PATH, BOT_MCP_PATH,
    CIMD_METADATA_PROFILE, CLIENT_PRUNE_LIMIT, CLIENT_RETENTION_MS, CONSENT_CLAIM,
    DPOP_REPLAY_WINDOW_MS, DpopError, DpopProof, DpopReplayCache, GRANT_TYPES, MCP_OAUTH_ENDPOINTS,
    MCP_SCOPE, MCP_SCOPES, McpAccessDenied, McpAccessTokenClaims, McpOAuthConfig, McpOAuthGrant,
    McpOAuthPluginConfig, OFFLINE_ACCESS_SCOPE, REFRESH_TOKEN_REUSE_INTERVAL_SECONDS,
    REGISTER_RATE_LIMIT, REQUIRED_CLAIMS, RegisterRateLimit, StoredTokenForm,
    is_mcp_oauth_endpoint, mcp_fixed_window_retry_after_seconds, mcp_oauth_config,
    mcp_rate_limit_key, registration_metadata_forbidden, validate_access_token_claims,
};
pub use otp::{
    OTP_ALLOWED_ATTEMPTS, OTP_EXPIRES_IN_SECONDS, OTP_LENGTH, OtpError, StoredOtp, generate_otp,
    hash_otp, otp_expires_at, otp_is_expired, verify_otp,
};
pub use password::{
    MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, PasswordError, hash_password, verify_password,
};
pub use scim::{
    AdditionalField, CONFLICT_MULTIPLE_ACCOUNTS, CONFLICT_UNVERIFIED_ACCOUNT, DEACTIVATED_AT_FIELD,
    DirectoryAccountChange, LinkProfile, ReconcilePlan, ResolveUserOutcome, SCIM_CONNECTION_ID,
    SCIM_CREDENTIAL_ID, SCIM_RATE_LIMIT, SCIM_SCOPES, ScimConnectionBinding, ScimConnectionConfig,
    ScimGroup, ScimGroupMember, ScimIdentityTombstone, ScimProjectionGrant, ScimRateLimit,
    ScimSubject, ScimUser, ScimValidationError, check_user_data, reconcile_plan,
    resolve_user_action,
};
pub use sessions::{
    SESSION_TOKEN_BYTES, SessionError, generate_session_token, hash_session_token,
    verify_session_token,
};

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/auth/src/index.ts";

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
