//! TS source: ~/projects/rakazo/packages/db/src/encryption/content-crypto.ts
//! (HKDF usage: `searchKey` above) and the `ENCRYPTION_KEY` (64-hex) env
//! contract in ~/projects/rakazo/.env.example / docs/01-infrastructure.md §3.
//!
//! Skeleton KDF: HKDF-SHA256 over the master key from `ENCRYPTION_KEY`.
//! Per-space data keys are generated and wrapped in the `space_keys` table by
//! the db layer (Wave 3/4); this module only derives child keys from a master.

use hkdf::Hkdf;
use sha2::Sha256;

#[derive(Debug, thiserror::Error)]
pub enum KdfError {
    #[error("ENCRYPTION_KEY must be 64 hex characters (32 bytes)")]
    BadMasterKey,
    #[error("hkdf expand failed: {0}")]
    ExpandFailed(String),
}

/// Parses the 64-hex `ENCRYPTION_KEY` env value into 32 raw bytes.
pub fn parse_encryption_key(hex: &str) -> Result<Vec<u8>, KdfError> {
    let hex = hex.trim();
    if hex.len() != 64 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(KdfError::BadMasterKey);
    }
    let mut out = Vec::with_capacity(32);
    let bytes = hex.as_bytes();
    for i in (0..64).step_by(2) {
        let hi = (bytes[i] as char)
            .to_digit(16)
            .ok_or(KdfError::BadMasterKey)? as u8;
        let lo = (bytes[i + 1] as char)
            .to_digit(16)
            .ok_or(KdfError::BadMasterKey)? as u8;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

/// HKDF-SHA256 extract over `master` (salt may be empty, matching
/// `hkdfSync("sha256", key, Buffer.alloc(0), info, 32)` in the TS source),
/// then expand with `info` to `out_len` bytes.
pub fn derive_key(
    master: &[u8],
    salt: &[u8],
    info: &[u8],
    out_len: usize,
) -> Result<Vec<u8>, KdfError> {
    let hk = Hkdf::<Sha256>::new(Some(salt), master);
    let mut out = vec![0u8; out_len];
    hk.expand(info, &mut out)
        .map_err(|e| KdfError::ExpandFailed(e.to_string()))?;
    Ok(out)
}

/// Derives a 32-byte child key from the `ENCRYPTION_KEY` hex string.
pub fn derive_from_encryption_key(
    encryption_key_hex: &str,
    salt: &[u8],
    info: &[u8],
) -> Result<Vec<u8>, KdfError> {
    let master = parse_encryption_key(encryption_key_hex)?;
    derive_key(&master, salt, info, 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_64_hex() {
        let key = parse_encryption_key(&"ab".repeat(32)).unwrap();
        assert_eq!(key.len(), 32);
        assert!(key.iter().all(|b| *b == 0xab));
    }

    #[test]
    fn rejects_bad_master() {
        assert!(parse_encryption_key("abcd").is_err());
        assert!(parse_encryption_key(&"zz".repeat(32)).is_err());
        assert!(parse_encryption_key("").is_err());
    }

    #[test]
    fn derive_is_deterministic_and_info_bound() {
        let master_hex = "00".repeat(32);
        let a = derive_from_encryption_key(&master_hex, b"", b"rakazo/content/v1").unwrap();
        let b = derive_from_encryption_key(&master_hex, b"", b"rakazo/content/v1").unwrap();
        let c = derive_from_encryption_key(&master_hex, b"", b"rakazo/search/v1").unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
