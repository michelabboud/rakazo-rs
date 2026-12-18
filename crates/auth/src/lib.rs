//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//!
//! Rakazo auth + content-crypto crate: the AES-256-GCM sealed-box
//! format (`rkz1:`) from `packages/db/src/encryption/content-crypto.ts`, the
//! HKDF skeleton over `ENCRYPTION_KEY`, the `rkz_` API-key constants from
//! `packages/auth/src/api-keys.ts`, and the live Better Auth parity surfaces
//! (passkey, SCIM, sessions, MCP OAuth) in their own modules.

pub mod api_keys;
pub mod content_crypto;
pub mod content_rows;
pub mod chat_export;
pub mod kdf;
pub mod mcp_oauth;
pub mod oauth_tokens;
pub mod otp;
pub mod passkey;
pub mod provider_protocol;
pub mod password;
pub mod scim;
pub mod secret_seal;
pub mod sessions;
pub mod signed_cookie;
pub mod social;
pub mod task_callback;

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
pub use oauth_tokens::{
    IDENTITY_CODE_ATTEMPTS, IDENTITY_CODE_EXPIRES_MS, IDENTITY_CONFIRMATION_MS,
    IDENTITY_PASSWORD_FAILURES, IDENTITY_PASSWORD_LOCKOUT_MS, OAUTH_TOKEN_KEY_ID,
    OIDC_CLOCK_SKEW_SECONDS, OIDC_FRESH_AGE_SECONDS, has_recent_identity_confirmation,
    hash_identity_code, identity_attempt_key, identity_code_hash_matches, identity_code_key,
    identity_code_value, identity_confirmation_key, is_current_oidc_account, is_ts_ciphertext,
    oauth_token_key_from_encryption_key_hex, oauth_token_key_from_env,
    oauth_token_key_from_material, oauth_token_location, oauth_token_needs_sealing,
    oidc_auth_time_fresh, oidc_proof_expiry_ms, oidc_proof_key, open_oauth_tokens,
    open_oauth_tokens_with_ts_secret, open_ts_oauth_token, parse_identity_code_value,
    proof_is_current, seal_oauth_tokens, seal_ts_oauth_token, ts_oauth_secret_from_env,
};
pub use otp::{
    OTP_ALLOWED_ATTEMPTS, OTP_EXPIRES_IN_SECONDS, OTP_LENGTH, OtpError, StoredOtp,
    decode_stored_otp, encode_stored_otp, generate_otp, hash_identifier_b64url, hash_otp,
    otp_expires_at, otp_is_expired, sign_in_otp_identifier, verify_otp,
};
#[cfg(feature = "passkey-real")]
pub use passkey::WebauthnPasskeyVerifier;
pub use passkey::{
    CHALLENGE_EXPIRES_IN_SECONDS, Ceremony, CredentialRecord, FakePasskeyVerifier,
    HandRolledOptionsVerifier, MOBILE_CHALLENGE_HEADER, MOBILE_CODE_EXPIRES_IN_SECONDS,
    MOBILE_CODE_HEADER, MOBILE_PASSKEY_SIGN_IN_PATH, PASSKEY_CHALLENGE_COOKIE,
    PASSKEY_CHALLENGE_COOKIE_NAMES, PasskeyConfig, PasskeyDto, PasskeyError, PasskeyResult,
    PasskeyService, PasskeyStore, PasskeyVerifier, StoredChallenge,
    VerifiedAuthentication, VerifiedRegistration, android_apk_key_hash_origins,
    is_mobile_challenge, mobile_challenge_matches, mobile_challenge_of, random_b64url_token,
};
pub use password::{
    MAX_PASSWORD_LENGTH, MIN_PASSWORD_LENGTH, PasswordError, hash_password, verify_password,
};
pub use scim::{
    AdditionalField, CONFLICT_MULTIPLE_ACCOUNTS, CONFLICT_UNVERIFIED_ACCOUNT, DEACTIVATED_AT_FIELD,
    DirectoryAccountChange, LinkProfile, ReconcilePlan, ResolveUserOutcome, SCIM_CONNECTION_ID,
    SCIM_CREDENTIAL_ID, SCIM_RATE_LIMIT, SCIM_SCOPES, ScimConnectionBinding, ScimConnectionConfig,
    ScimGroup, ScimGroupMember, ScimIdentityTombstone, ScimProjectionGrant, ScimRateLimit,
    ScimSubject, ScimUser, ScimValidationError, check_user_data, parse_eq_filter,
    parse_scim_active, reconcile_plan, resolve_user_action,
};
pub use sessions::{
    SESSION_TOKEN_BYTES, SessionError, generate_session_token, hash_session_token,
    reset_password_identifier, verify_session_token,
};
pub use signed_cookie::{
    percent_decode, raw_token_from_bearer, raw_token_from_cookie, sign_or_raw, sign_session_token,
    sign_value, sign_value_signature, verify_signed_session_token, verify_signed_value,
};
pub use social::{
    APPLE_AUTHORIZE_URL, APPLE_CLIENT_SECRET_AUDIENCE, APPLE_CLIENT_SECRET_LIFETIME_SECONDS,
    APPLE_CLIENT_SECRET_MAX_AGE_SECONDS, APPLE_CLIENT_SECRET_REFRESH_MARGIN_SECONDS,
    APPLE_JWKS_URL, APPLE_TOGETHER, APPLE_TOKEN_URL, AppleProviderConfig, AppleUserInfo,
    BuiltinSocialProvider, GOOGLE_AUTHORIZE_URL, GOOGLE_JWKS_URL, GOOGLE_TOGETHER,
    GOOGLE_TOKEN_URL, GoogleProviderConfig, OidcConfig, PublicSignInProvider, SocialAuthConfig,
    SocialAuthFields, StoredAppleUser, apple_signing_key, apple_user_info, display_name,
    google_email_verified, is_builtin_authorization_url, is_messaging_email, is_opaque_name,
    normalize_apple_private_key, oidc_account_subject, oidc_email_verified, oidc_from_env_vars,
    pkce_s256_challenge, public_sign_in_providers, sign_apple_client_secret,
    social_auth_from_fields, social_fields_from_vars, social_from_env_vars, strict_true,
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
