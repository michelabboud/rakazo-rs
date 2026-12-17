//! One-time export link tokens (ACC-16 sibling ACC-17, L1/L2):
//! issue, read, and spend through the verification store. The
//! identifier is hashed by the store like every other
//! identifier; the row is gone the moment it is spent.
//! TS source: packages/auth/src/account-export-token.ts.

use crate::auth_routes::{AuthError, AuthStore};

/// The store calls' result type (auth_routes' private alias).
pub type AuthResult<T> = Result<T, AuthError>;

/// `ACCOUNT_EXPORT_TOKEN_PREFIX` (TS account-export-token.ts):
/// one prefix for the account export link.
pub const PREFIX: &str = "account-export-";
/// `ACCOUNT_EXPORT_TOKEN_TTL_MS` (L2): one minute.
pub const TOKEN_TTL_MS: i64 = 60_000;

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// 32 random bytes as unpadded base64url (43 chars), as TS.
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("random token bytes");
    base64url(&bytes)
}

/// `BOTS_EXPORT_TOKEN_PREFIX`: the chosen-bots download link;
/// its value is the grant JSON text.
pub const BOTS_PREFIX: &str = "bots-export-";

/// Mint a one-time token under `prefix` holding `value`.
pub async fn issue_value(store: &AuthStore, prefix: &str, value: &str) -> AuthResult<String> {
    let token = random_token();
    let now = now_ms();
    store
        .create_verification(&format!("{prefix}{token}"), value, now + TOKEN_TTL_MS, now)
        .await?;
    Ok(token)
}

/// L1: mint a one-time token for this person.
pub async fn issue(store: &AuthStore, user_id: &str) -> AuthResult<String> {
    issue_value(store, PREFIX, user_id).await
}

/// Spend a token under `prefix` at once; the value inside its
/// minute, or nothing (an expired row is spent either way).
pub async fn consume_value(
    store: &AuthStore,
    prefix: &str,
    token: &str,
) -> AuthResult<Option<String>> {
    if token.is_empty() {
        return Ok(None);
    }
    let found = store
        .consume_verification(&format!("{prefix}{token}"))
        .await?;
    Ok(found
        .filter(|record| record.expires_at_ms > now_ms())
        .map(|record| record.value))
}

/// L1: the owner this token names, still inside its minute.
pub async fn read_token(store: &AuthStore, token: &str) -> AuthResult<Option<String>> {
    if token.is_empty() {
        return Ok(None);
    }
    let found = store.find_verification(&format!("{PREFIX}{token}")).await?;
    Ok(found
        .filter(|record| record.expires_at_ms > now_ms())
        .map(|record| record.value))
}

/// L1: spend the token atomically; the row is gone either way.
pub async fn spend_token(store: &AuthStore, token: &str) -> AuthResult<Option<String>> {
    if token.is_empty() {
        return Ok(None);
    }
    let found = store
        .consume_verification(&format!("{PREFIX}{token}"))
        .await?;
    Ok(found.map(|record| record.value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_43_char_base64url() {
        let token = random_token();
        assert_eq!(token.len(), 43);
        assert!(
            token
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        assert_ne!(random_token(), random_token());
    }
}
