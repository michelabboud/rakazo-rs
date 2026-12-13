//! Signed browser allowances for the address quotas.

use std::io;

use axum::{
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rakazo_auth::{derive_key, sign_value, verify_signed_value};

use crate::auth_routes::{AuthStore, UserRecord};

use super::AuthRateLimits;

const COOKIE: &str = "rakazo.auth-browser";
const SECURE_COOKIE: &str = "__Host-rakazo.auth-browser";
const PURPOSE: &[u8] = b"rakazo:auth-browser-allowance:v2";
const LIFETIME_SECONDS: i64 = 180 * 24 * 60 * 60;
const MAX_ACCOUNTS: usize = 5;
const BROWSER_SLOT_COUNT: u8 = 8;
pub(super) const ADDRESS_SCOPE: &str = "browser-allowance";

pub(super) struct BrowserKey {
    key: String,
    secure: bool,
}

struct Claim<'a> {
    address: &'a str,
    slot: u8,
    expires: i64,
}

impl BrowserKey {
    pub(super) fn new(secret: &[u8], secure: bool) -> io::Result<Self> {
        let derived = derive_key(secret, &[], PURPOSE, super::EMAIL_KEY_BYTES)
            .map_err(|_| io::Error::other("could not derive authentication browser key"))?;
        Ok(Self { key: URL_SAFE_NO_PAD.encode(derived), secure })
    }

    fn name(&self) -> &'static str {
        if self.secure { SECURE_COOKIE } else { COOKIE }
    }

    fn read(&self, headers: &HeaderMap) -> Option<String> {
        let cookie = headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|part| part.trim().split_once('='))
            .find_map(|(name, value)| (name == self.name()).then_some(value))?;
        verify_signed_value(cookie, &self.key)
    }

    fn claims(value: &str, now: i64) -> impl Iterator<Item = Claim<'_>> {
        value.split('~').take(MAX_ACCOUNTS).filter_map(move |part| {
            let (address, rest) = part.split_once(':')?;
            let (slot, expires) = rest.split_once(':')?;
            let slot = slot.parse().ok()?;
            let expires = expires.parse().ok()?;
            (slot < BROWSER_SLOT_COUNT && expires > now).then_some(Claim { address, slot, expires })
        })
    }

    pub(super) fn slot(&self, headers: &HeaderMap, address: &str, now: i64) -> Option<u8> {
        let value = self.read(headers)?;
        Self::claims(&value, now)
            .find(|claim| claim.address == address)
            .map(|claim| claim.slot)
    }

    #[cfg(test)]
    pub(super) fn signed_claim_headers(&self, claim: &str) -> HeaderMap {
        let signed = sign_value(claim, &self.key);
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("{}={signed}", self.name()).parse().unwrap());
        headers
    }

    fn refresh(&self, headers: &HeaderMap, address: &str, now: i64) -> Option<HeaderValue> {
        let previous = self.read(headers);
        let mut slot = None;
        let mut accounts = Vec::with_capacity(MAX_ACCOUNTS);
        if let Some(value) = previous.as_deref() {
            for claim in Self::claims(value, now) {
                if claim.address == address {
                    slot = Some(claim.slot);
                } else {
                    accounts.push(format!("{}:{}:{}", claim.address, claim.slot, claim.expires));
                }
            }
        }
        let slot = match slot {
            Some(slot) => slot,
            None => {
                let mut byte = [0];
                getrandom::fill(&mut byte).map_err(|_| {
                    tracing::error!("could not choose authentication browser slot");
                }).ok()?;
                // Eight slots divide the byte range evenly.
                byte[0] % BROWSER_SLOT_COUNT
            }
        };
        if accounts.len() == MAX_ACCOUNTS {
            accounts.remove(0);
        }
        let expires = now + LIFETIME_SECONDS;
        accounts.push(format!("{address}:{slot}:{expires}"));
        let signed = sign_value(&accounts.join("~"), &self.key);
        let name = self.name();
        let secure = if self.secure { "; Secure" } else { "" };
        let value = HeaderValue::from_str(&format!(
            "{name}={signed}; Path=/; HttpOnly; SameSite=Lax; Max-Age={LIFETIME_SECONDS}{secure}",
        ));
        value.map_err(|_| tracing::error!("could not encode authentication browser cookie")).ok()
    }
}

impl AuthRateLimits {
    pub(crate) fn with_browser_cookie(
        &self,
        mut response: Response,
        store: &AuthStore,
        user: &UserRecord,
        headers: &HeaderMap,
        now: i64,
    ) -> Response {
        // Without mail delivery no address can be verified, and the slots still bound the allowances.
        let eligible = user.email_verified || !store.email_enabled();
        if eligible && let Some(limits) = &self.0 {
            let digest = limits.address_digest(ADDRESS_SCOPE, &user.email.trim().to_lowercase());
            if let Some(cookie) = limits.browser.refresh(headers, &digest, now) {
                response.headers_mut().append(header::SET_COOKIE, cookie);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn next_request(cookie: &HeaderValue) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let pair = cookie.to_str().unwrap().split(';').next().unwrap();
        headers.insert(header::COOKIE, pair.parse().unwrap());
        headers
    }

    #[test]
    fn cookie_is_bound_to_address_and_signing_key_and_expires() {
        let key = BrowserKey::new(b"fixture secret", true).unwrap();
        let other_key = BrowserKey::new(b"another secret", true).unwrap();
        let at = 3600;
        let cookie = key.refresh(&HeaderMap::new(), "first", at).unwrap();
        assert!(cookie.to_str().unwrap().starts_with("__Host-rakazo.auth-browser="));
        assert!(cookie.to_str().unwrap().ends_with("; Path=/; HttpOnly; SameSite=Lax; Max-Age=15552000; Secure"));
        let mut headers = next_request(&cookie);
        let id = key.slot(&headers, "first", at).unwrap();
        assert!(key.slot(&headers, "second", at).is_none());
        assert!(other_key.slot(&headers, "first", at).is_none());
        assert!(key.slot(&headers, "first", at + LIFETIME_SECONDS).is_none());

        let after = at + LIFETIME_SECONDS / 2;
        let refreshed = key.refresh(&headers, "first", after).unwrap();
        assert_eq!(key.slot(&next_request(&refreshed), "first", at + LIFETIME_SECONDS), Some(id));

        let pair = headers[header::COOKIE].to_str().unwrap().replace("first", "other");
        headers.insert(header::COOKIE, pair.parse().unwrap());
        assert!(key.slot(&headers, "other", at).is_none());
    }

    #[test]
    fn signed_out_of_range_slot_is_ignored() {
        let key = BrowserKey::new(b"fixture secret", false).unwrap();
        let at = 3600;
        let headers = key.signed_claim_headers("first:8:7200");
        assert!(key.slot(&headers, "first", at).is_none());
        let refreshed = key.refresh(&headers, "first", at).unwrap();
        assert!(key.slot(&next_request(&refreshed), "first", at).is_some());
    }

    #[test]
    fn earlier_cookie_format_is_ignored() {
        let secret = b"fixture secret";
        let legacy = derive_key(secret, &[], b"rakazo:auth-browser-allowance:v1", super::super::EMAIL_KEY_BYTES).unwrap();
        let claim = sign_value("first:opaque-device-id:7200", &URL_SAFE_NO_PAD.encode(legacy));
        let key = BrowserKey::new(secret, false).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, format!("{}={claim}", key.name()).parse().unwrap());
        assert!(key.read(&headers).is_none());
    }

    #[test]
    fn refreshing_an_account_keeps_its_slot_and_drops_the_oldest_at_capacity() {
        let key = BrowserKey::new(b"fixture secret", false).unwrap();
        let at = 3600;
        let mut headers = HeaderMap::new();
        for account in 0..MAX_ACCOUNTS {
            headers = next_request(&key.refresh(&headers, &account.to_string(), at).unwrap());
        }
        let first = key.slot(&headers, "0", at).unwrap();
        headers = next_request(&key.refresh(&headers, "0", at).unwrap());
        headers = next_request(&key.refresh(&headers, "another", at).unwrap());
        assert_eq!(key.slot(&headers, "0", at), Some(first));
        assert!(key.slot(&headers, "1", at).is_none());
        assert!(key.slot(&headers, "another", at).is_some());
        let value = key.read(&headers).unwrap();
        assert_eq!(BrowserKey::claims(&value, at).count(), MAX_ACCOUNTS);
    }
}
