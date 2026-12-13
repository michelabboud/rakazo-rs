//! Signed browser allowances for the address quotas.

use std::io;

use axum::{
    http::{HeaderMap, HeaderValue, header},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rakazo_auth::{derive_key, sign_value, verify_signed_value};

use super::{AuthRateLimits, random_id};

const COOKIE: &str = "rakazo.auth-browser";
const SECURE_COOKIE: &str = "__Host-rakazo.auth-browser";
const PURPOSE: &[u8] = b"rakazo:auth-browser-allowance:v1";
const LIFETIME_SECONDS: i64 = 180 * 24 * 60 * 60;
const MAX_ACCOUNTS: usize = 5;
pub(super) const ADDRESS_SCOPE: &str = "browser-allowance";

pub(super) struct BrowserKey {
    key: String,
    secure: bool,
}

struct Claim<'a> {
    address: &'a str,
    device: &'a str,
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
            let (device, expires) = rest.split_once(':')?;
            let expires = expires.parse().ok()?;
            (expires > now).then_some(Claim { address, device, expires })
        })
    }

    pub(super) fn device(&self, headers: &HeaderMap, address: &str, now: i64) -> Option<String> {
        let value = self.read(headers)?;
        Self::claims(&value, now)
            .find(|claim| claim.address == address)
            .map(|claim| claim.device.to_owned())
    }

    fn refresh(&self, headers: &HeaderMap, address: &str, now: i64) -> Option<HeaderValue> {
        let previous = self.read(headers);
        let mut device = None;
        let mut accounts = Vec::with_capacity(MAX_ACCOUNTS);
        if let Some(value) = previous.as_deref() {
            for claim in Self::claims(value, now) {
                if claim.address == address {
                    device = Some(claim.device);
                } else {
                    accounts.push(format!("{}:{}:{}", claim.address, claim.device, claim.expires));
                }
            }
        }
        let generated;
        let device = match device {
            Some(device) => device,
            None => {
                generated = random_id().ok()?;
                &generated
            }
        };
        if accounts.len() == MAX_ACCOUNTS {
            accounts.remove(0);
        }
        let expires = now + LIFETIME_SECONDS;
        accounts.push(format!("{address}:{device}:{expires}"));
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
        email: &str,
        headers: &HeaderMap,
        now: i64,
    ) -> Response {
        if let Some(limits) = &self.0 {
            let digest = limits.address_digest(ADDRESS_SCOPE, &email.trim().to_lowercase());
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
        let id = key.device(&headers, "first", at).unwrap();
        assert!(key.device(&headers, "second", at).is_none());
        assert!(other_key.device(&headers, "first", at).is_none());
        assert!(key.device(&headers, "first", at + LIFETIME_SECONDS).is_none());

        let after = at + LIFETIME_SECONDS / 2;
        let refreshed = key.refresh(&headers, "first", after).unwrap();
        assert_eq!(key.device(&next_request(&refreshed), "first", at + LIFETIME_SECONDS), Some(id));

        let pair = headers[header::COOKIE].to_str().unwrap().replace("first", "other");
        headers.insert(header::COOKIE, pair.parse().unwrap());
        assert!(key.device(&headers, "other", at).is_none());
    }

    #[test]
    fn refreshing_an_account_keeps_its_device_and_drops_the_oldest_at_capacity() {
        let key = BrowserKey::new(b"fixture secret", false).unwrap();
        let at = 3600;
        let mut headers = HeaderMap::new();
        for account in 0..MAX_ACCOUNTS {
            headers = next_request(&key.refresh(&headers, &account.to_string(), at).unwrap());
        }
        let first = key.device(&headers, "0", at).unwrap();
        headers = next_request(&key.refresh(&headers, "0", at).unwrap());
        headers = next_request(&key.refresh(&headers, "another", at).unwrap());
        assert_eq!(key.device(&headers, "0", at), Some(first));
        assert!(key.device(&headers, "1", at).is_none());
        assert!(key.device(&headers, "another", at).is_some());
        let value = key.read(&headers).unwrap();
        assert_eq!(BrowserKey::claims(&value, at).count(), MAX_ACCOUNTS);
    }
}
