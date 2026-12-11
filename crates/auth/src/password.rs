//! TS source: ~/projects/rakazo/packages/auth/src/index.ts
//! (`export { hashPassword, verifyPassword } from "better-auth/crypto"`, line 89;
//! length policy from `packages/core/src/account/password-policy.ts`, applied
//! by the Better Auth config at index.ts:397-398.)
//!
//! Better Auth hashes credential passwords with Argon2id and stores the PHC
//! string (`$argon2id$v=19$m=...,t=...,p=...$salt$hash`). Verification reads
//! the parameters embedded in the stored PHC string, so a hash written by the
//! TS app verifies here with no re-hash on migration.

use argon2::password_hash::{PasswordHash, PasswordVerifier, SaltString};
use argon2::{Argon2, PasswordHasher};

/// Shortest accepted new password (`MIN_PASSWORD_LENGTH`).
pub const MIN_PASSWORD_LENGTH: usize = 8;

/// Longest accepted new password (`MAX_PASSWORD_LENGTH`).
pub const MAX_PASSWORD_LENGTH: usize = 128;

#[derive(Debug, thiserror::Error)]
pub enum PasswordError {
    #[error("password hashing failed: {0}")]
    Hash(argon2::password_hash::Error),
    #[error("stored password hash is not a valid PHC string: {0}")]
    InvalidHash(argon2::password_hash::Error),
}

/// Hash `password` with Argon2id (RustCrypto defaults: 19 MiB, t=2, p=1) and a
/// fresh random salt. Returns the PHC string to store in `account.password`.
pub fn hash_password(password: &str) -> Result<String, PasswordError> {
    let salt = SaltString::generate(&mut argon2::password_hash::rand_core::OsRng);
    Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(PasswordError::Hash)
}

/// Verify `password` against a stored PHC string. A wrong password is
/// `Ok(false)`; a malformed stored hash is an error so callers fail closed
/// instead of treating corruption as a mismatch.
pub fn verify_password(password: &str, stored_phc: &str) -> Result<bool, PasswordError> {
    let parsed = PasswordHash::new(stored_phc).map_err(PasswordError::InvalidHash)?;
    match Argon2::default().verify_password(password.as_bytes(), &parsed) {
        Ok(()) => Ok(true),
        Err(argon2::password_hash::Error::Password) => Ok(false),
        Err(e) => Err(PasswordError::InvalidHash(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_verify_round_trip() {
        let stored = hash_password("correct horse battery staple").unwrap();
        assert!(stored.starts_with("$argon2id$"), "PHC string: {stored}");
        assert!(verify_password("correct horse battery staple", &stored).unwrap());
    }

    #[test]
    fn wrong_password_fails() {
        let stored = hash_password("correct horse battery staple").unwrap();
        assert!(!verify_password("correct horse battery staplE", &stored).unwrap());
        assert!(!verify_password("", &stored).unwrap());
    }

    #[test]
    fn malformed_stored_hash_errors() {
        assert!(verify_password("whatever-123", "not-a-phc-string").is_err());
        assert!(verify_password("whatever-123", "").is_err());
    }

    #[test]
    fn hashes_are_salted() {
        let a = hash_password("same-password-123").unwrap();
        let b = hash_password("same-password-123").unwrap();
        assert_ne!(a, b);
        assert!(verify_password("same-password-123", &a).unwrap());
        assert!(verify_password("same-password-123", &b).unwrap());
    }

    #[test]
    fn length_policy_consts_match_ts() {
        assert_eq!(MIN_PASSWORD_LENGTH, 8);
        assert_eq!(MAX_PASSWORD_LENGTH, 128);
    }
}
