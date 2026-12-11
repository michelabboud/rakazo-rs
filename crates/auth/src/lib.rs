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

pub use api_keys::{
    API_KEY_PREFIX, API_KEY_RATE_LIMIT, ApiKeyRateLimit, VerifiedApiKey, VerifyResult,
    verified_api_key,
};
pub use content_crypto::{
    CIPHERTEXT_PREFIX, ContentDecryptionError, ContentLocation, DataKey, SEALED_FIELD,
    SearchTokenDomain, artifact_key_id, ciphertext_key_id, decrypt_text, encrypt_text,
    is_ciphertext, is_sealed_artifact, json_key_ids, json_needs_sealing, open_artifact, open_json,
    open_text, query_search_tokens, seal_artifact, seal_json, seal_text, search_terms,
    search_tokens,
};
pub use kdf::{KdfError, derive_from_encryption_key, derive_key, parse_encryption_key};

/// Identifies the originating TypeScript module for this crate.
pub const TS_SOURCE: &str = "packages/auth/src/index.ts";

#[cfg(test)]
mod tests {
    #[test]
    fn ts_source_recorded() {
        assert!(!super::TS_SOURCE.is_empty());
    }
}
