//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//! (Better Auth sessions: the client holds the raw bearer token, the
//! `session` table stores only a hash of it — see the signed-token handling
//! at index.ts:1161-1183 and `sessionForAuthHook` in account-security.ts.)
//!
//! Shape kept: 32 random bytes, base64url-no-pad on the wire (43 chars),
//! SHA-256 hex (64 chars) at rest, constant-time comparison on verify.

use base64::Engine;
use sha2::{Digest, Sha256};

/// Raw entropy of a generated session token, in bytes.
pub const SESSION_TOKEN_BYTES: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session token generation failed: {0}")]
    Generate(getrandom::Error),
}

/// Generate a fresh session token: 32 random bytes, base64url without padding.
pub fn generate_session_token() -> Result<String, SessionError> {
    let mut bytes = [0u8; SESSION_TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(SessionError::Generate)?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

/// The at-rest form of a session token: lowercase SHA-256 hex of its bytes
/// as presented by the client. Deterministic, so a lookup by hash works.
pub fn hash_session_token(token: &str) -> String {
    sha256_hex(token.as_bytes())
}

/// Constant-time check of a presented token against its stored hash.
pub fn verify_session_token(token: &str, stored_hash: &str) -> bool {
    constant_time_eq(hash_session_token(token).as_bytes(), stored_hash.as_bytes())
}

/// Lowercase hex SHA-256. Shared with `otp` (same at-rest convention).
pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Byte comparison that does not short-circuit on the first difference.
/// Length mismatch is folded into the accumulator so timing does not reveal
/// the matching prefix either.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = (a.len() ^ b.len()) as u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    // Include any tail bytes when lengths differ.
    let tail = if a.len() > b.len() {
        &a[b.len()..]
    } else {
        &b[a.len()..]
    };
    for byte in tail {
        diff |= *byte;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SHA-256 of "abc" (FIPS 180-4 example vector).
    const SHA256_ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn token_hash_is_deterministic() {
        assert_eq!(hash_session_token("abc"), SHA256_ABC);
        assert_eq!(hash_session_token("abc"), hash_session_token("abc"));
        assert_eq!(hash_session_token("abc").len(), 64);
    }

    #[test]
    fn verify_accepts_match_and_rejects_others() {
        let stored = hash_session_token("abc");
        assert!(verify_session_token("abc", &stored));
        assert!(!verify_session_token("abd", &stored));
        assert!(!verify_session_token("abc", &hash_session_token("other")));
        assert!(!verify_session_token("abc", "short"));
        assert!(!verify_session_token("abc", ""));
    }

    #[test]
    fn generated_token_shape() {
        let token = generate_session_token().unwrap();
        assert_eq!(token.len(), 43, "32 bytes base64url-no-pad");
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(&token)
            .unwrap();
        assert_eq!(decoded.len(), SESSION_TOKEN_BYTES);
        assert_ne!(token, generate_session_token().unwrap());
    }

    #[test]
    fn generated_token_verifies_against_its_hash() {
        let token = generate_session_token().unwrap();
        let stored = hash_session_token(&token);
        assert!(verify_session_token(&token, &stored));
        assert!(!verify_session_token(&format!("{token}x"), &stored));
    }
}
