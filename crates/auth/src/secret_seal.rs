//! TS source: ~/projects/rakazo/packages/adapters/src/secrets/secrets.ts
//! (`EncryptedSecretStore`). Secrets at rest (webhook signing keys, bot
//! secrets) seal as `v2:` + base64(salt16 | iv12 | tag16 | enc) with
//! key = scrypt(raw `ENCRYPTION_KEY` string, salt, N=16384 r=8 p=1, 32B),
//! AES-256-GCM, AAD = the secret row id (no space AAD, unlike content
//! rows). Rows written before v2 used key = sha256(key) with no AAD and
//! base64(iv12 | tag16 | enc); they stay readable. `infisical:` remote
//! references are out of scope (TS throws `SecretStoreUnavailableError`).

use aes_gcm::{
    aead::{Aead, Payload},
    Aes256Gcm, KeyInit,
};
use base64::Engine as _;
use scrypt::{scrypt, Params};
use sha2::{Digest, Sha256};

use crate::content_crypto::random_bytes;

const VERSION_PREFIX: &str = "v2:";
const SALT_BYTES: usize = 16;
const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
/// scrypt parameters from the TS store (`keyFromAsync`).
const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;

#[derive(Debug, thiserror::Error)]
pub enum SecretSealError {
    #[error("Encrypted secret is malformed")]
    Malformed,
    #[error("encrypted secret cannot be opened (wrong key, id, or corrupt ciphertext)")]
    OpenFailed,
    #[error("Infisical secret references require SECRET_STORE=infisical; run the reverse migration before switching to encrypted storage")]
    RemoteReference,
    #[error("scrypt parameter setup failed: {0}")]
    Kdf(String),
}

fn derive_v2_key(encryption_key: &str, salt: &[u8]) -> Result<[u8; 32], SecretSealError> {
    let params = Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, 32)
        .map_err(|e| SecretSealError::Kdf(e.to_string()))?;
    let mut out = [0u8; 32];
    scrypt(encryption_key.as_bytes(), salt, &params, &mut out)
        .map_err(|e| SecretSealError::Kdf(e.to_string()))?;
    Ok(out)
}

fn legacy_key(encryption_key: &str) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(encryption_key.as_bytes());
    hasher.finalize().into()
}

/// Seal `plaintext` for the secret row `record_id` (the row's `secrets.id`,
/// used as GCM AAD) in the TS v2 format.
pub fn seal_secret(encryption_key: &str, record_id: &str, plaintext: &str) -> String {
    let salt = random_bytes(SALT_BYTES);
    let iv = random_bytes(IV_BYTES);
    let key = derive_v2_key(encryption_key, &salt).expect("scrypt params are valid constants");
    let cipher = Aes256Gcm::new((&key).into());
    let sealed = cipher
        .encrypt(
            iv.as_slice().into(),
            Payload {
                msg: plaintext.as_bytes(),
                aad: record_id.as_bytes(),
            },
        )
        .expect("aes-gcm seal of in-memory plaintext cannot fail");
    // aes-gcm appends the tag; split it into the TS layout salt|iv|tag|enc.
    let (enc, tag) = sealed.split_at(sealed.len() - TAG_BYTES);
    let mut buf = Vec::with_capacity(SALT_BYTES + IV_BYTES + TAG_BYTES + enc.len());
    buf.extend_from_slice(&salt);
    buf.extend_from_slice(&iv);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(enc);
    format!("{VERSION_PREFIX}{}", base64::engine::general_purpose::STANDARD.encode(buf))
}

/// Open a sealed secret, reading both the v2 and legacy TS formats.
/// `record_id` is the secret row id (v2 AAD).
pub fn open_secret(
    encryption_key: &str,
    record_id: &str,
    ciphertext: &str,
) -> Result<String, SecretSealError> {
    if let Some(rest) = ciphertext.strip_prefix("infisical:") {
        let _ = rest;
        return Err(SecretSealError::RemoteReference);
    }
    if let Some(rest) = ciphertext.strip_prefix(VERSION_PREFIX) {
        let buf = base64::engine::general_purpose::STANDARD
            .decode(rest)
            .map_err(|_| SecretSealError::Malformed)?;
        let fixed = SALT_BYTES + IV_BYTES + TAG_BYTES;
        if buf.len() < fixed {
            return Err(SecretSealError::Malformed);
        }
        let (salt, rest) = buf.split_at(SALT_BYTES);
        let (iv, rest) = rest.split_at(IV_BYTES);
        let (tag, enc) = rest.split_at(TAG_BYTES);
        let key = derive_v2_key(encryption_key, salt)?;
        let cipher = Aes256Gcm::new((&key).into());
        let mut sealed = enc.to_vec();
        sealed.extend_from_slice(tag);
        let plain = cipher
            .decrypt(
                iv.into(),
                Payload {
                    msg: &sealed,
                    aad: record_id.as_bytes(),
                },
            )
            .map_err(|_| SecretSealError::OpenFailed)?;
        return String::from_utf8(plain).map_err(|_| SecretSealError::OpenFailed);
    }
    // Legacy: sha256-derived key, no AAD, base64(iv12 | tag16 | enc).
    let buf = base64::engine::general_purpose::STANDARD
        .decode(ciphertext)
        .map_err(|_| SecretSealError::Malformed)?;
    if buf.len() < IV_BYTES + TAG_BYTES {
        return Err(SecretSealError::Malformed);
    }
    let (iv, rest) = buf.split_at(IV_BYTES);
    let (tag, enc) = rest.split_at(TAG_BYTES);
    let cipher = Aes256Gcm::new((&legacy_key(encryption_key)).into());
    let mut sealed = enc.to_vec();
    sealed.extend_from_slice(tag);
    let plain = cipher
        .decrypt(iv.into(), Payload { msg: &sealed, aad: b"" })
        .map_err(|_| SecretSealError::OpenFailed)?;
    String::from_utf8(plain).map_err(|_| SecretSealError::OpenFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "cdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcdcd";
    const _: () = assert!(KEY.len() == 64);
    /// Produced by the TS store's exact parameters (node crypto, fixed
    /// salt/iv) for plaintext `whsec_test123`, record id `secret_test1`.
    const TS_V2: &str = "v2:ABEiM0RVZneImaq7zN3u/wECAwQFBgcICQoLDDntEj9M+5mjAI6Du1OEpH19/wqMQRmrLjLNDtvM";
    /// Legacy sha256-key fixture for plaintext `whsec_legacy`, same iv.
    const TS_LEGACY: &str = "AQIDBAUGBwgJCgsMfC/QtOZgbrKcLNExqJdjy9x0Ut9qN4fpLdWsCw==";

    #[test]
    fn opens_ts_v2_fixture() {
        let plain = open_secret(KEY, "secret_test1", TS_V2).unwrap();
        assert_eq!(plain, "whsec_test123");
    }

    #[test]
    fn opens_ts_legacy_fixture() {
        let plain = open_secret(KEY, "ignored", TS_LEGACY).unwrap();
        assert_eq!(plain, "whsec_legacy");
    }

    #[test]
    fn seal_round_trips_and_binds_record_id() {
        let sealed = seal_secret(KEY, "secret_abc", "whsec_roundtrip");
        assert!(sealed.starts_with("v2:"));
        assert_eq!(
            open_secret(KEY, "secret_abc", &sealed).unwrap(),
            "whsec_roundtrip"
        );
        assert!(open_secret(KEY, "secret_other", &sealed).is_err());
    }

    #[test]
    fn malformed_and_remote_rows_fail_closed() {
        assert!(matches!(
            open_secret(KEY, "x", "v2:!!!notbase64"),
            Err(SecretSealError::Malformed)
        ));
        assert!(matches!(
            open_secret(KEY, "x", "infisical:refs/abc"),
            Err(SecretSealError::RemoteReference)
        ));
        assert!(matches!(
            open_secret(KEY, "x", "tiny"),
            Err(SecretSealError::Malformed)
        ));
    }
}

