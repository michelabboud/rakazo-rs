use std::env::{self, VarError};

use axum::http::HeaderMap;
use rakazo_contracts::account::EXACT_SIGN_IN_CALLBACK_URL;
use url::Url;

use crate::auth_guard::{DEFAULT_WEB_ORIGIN, NATIVE_ORIGIN_PREFIX, TrustedOrigins};

use super::{AuthError, AuthResult};

pub(super) const RESET_PASSWORD_PATH: &str = "/reset-password";

#[derive(Clone)]
pub(super) struct AuthRedirects {
    trusted: TrustedOrigins,
    web_origin: Url,
}

impl AuthRedirects {
    pub(super) fn from_process(auth_base: &str) -> AuthResult<Self> {
        Self::from_vars(auth_base, |key| match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(VarError::NotPresent) => Ok(None),
            Err(VarError::NotUnicode(_)) => Err(()),
        })
    }

    pub(super) fn from_vars(
        auth_base: &str,
        get: impl Fn(&'static str) -> Result<Option<String>, ()>,
    ) -> AuthResult<Self> {
        let invalid = |_| AuthError::internal("Invalid authentication origin configuration");
        let trusted = TrustedOrigins::from_vars(|key| {
            let value = get(key)?;
            Ok(if key == "BETTER_AUTH_URL" {
                Some(auth_base.to_owned())
            } else {
                value
            })
        })
        .map_err(invalid)?;
        let web = get("WEB_ORIGIN").map_err(|()| invalid("WEB_ORIGIN"))?;
        let web = match web.filter(|s| !s.trim().is_empty()) {
            Some(web) => Some(web),
            None => get("RAKAZO_WEB_ORIGIN").map_err(|()| invalid("RAKAZO_WEB_ORIGIN"))?,
        };
        let raw = web.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let web_origin = absolute_url(raw.unwrap_or(DEFAULT_WEB_ORIGIN))
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| invalid("WEB_ORIGIN"))?;
        Ok(Self {
            trusted,
            web_origin,
        })
    }

    pub(super) fn web_url(&self, path: &str) -> AuthResult<Url> {
        self.web_origin
            .join(path)
            .map_err(|_| AuthError::internal("Invalid web destination"))
    }

    pub(super) fn check_request_origin(&self, headers: &HeaderMap) -> AuthResult<()> {
        if self.trusted.refuses_origin(headers) {
            return Err(AuthError::new("INVALID_ORIGIN", "Request origin is not allowed.", 403));
        }
        Ok(())
    }

    pub(super) fn target(&self, value: &str) -> Option<Url> {
        if !clean_url_text(value) {
            return None;
        }
        if value.starts_with('/') {
            let path = value.split(['?', '#']).next()?;
            let url = self.web_origin.join(value).ok()?;
            return (relative_path(path) && url.origin() == self.web_origin.origin())
                .then_some(url);
        }
        let (scheme, rest) = value.split_once(':')?;
        if is_app_scheme(scheme) {
            if rest.strip_prefix("//").is_some_and(invalid_authority) {
                return None;
            }
            return Url::parse(value).ok();
        }
        let url = absolute_url(value)?;
        self.trusted.contains_http_origin(&url).then_some(url)
    }
}

fn is_app_scheme(scheme: &str) -> bool {
    [NATIVE_ORIGIN_PREFIX, EXACT_SIGN_IN_CALLBACK_URL]
        .into_iter()
        .filter_map(|registered| registered.split_once(':'))
        .any(|(registered, _)| registered.eq_ignore_ascii_case(scheme))
}

fn clean_url_text(value: &str) -> bool {
    !value.is_empty()
        && value.trim() == value
        && !value.chars().any(|ch| ch == '\\' || ch.is_control())
}

fn authority(rest: &str) -> &str {
    rest.split(['/', '?', '#']).next().unwrap_or_default()
}

fn invalid_authority(rest: &str) -> bool {
    authority(rest).contains(['@', '%'])
}

pub(super) fn absolute_url(value: &str) -> Option<Url> {
    if !clean_url_text(value) {
        return None;
    }
    let (_, rest) = value.split_once("://")?;
    if authority(rest).is_empty() || invalid_authority(rest) {
        return None;
    }
    let url = Url::parse(value).ok()?;
    (url.has_host() && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn relative_path(path: &str) -> bool {
    if path.starts_with("//") {
        return false;
    }
    // Reduce escapes as they arrive, including escapes formed by decoding a percent sign.
    let mut decoded = Vec::with_capacity(path.len());
    for byte in path.bytes() {
        decoded.push(byte);
        while let [.., b'%', high, low] = decoded.as_slice() {
            let Some(high) = char::from(*high).to_digit(16) else {
                break;
            };
            let Some(low) = char::from(*low).to_digit(16) else {
                break;
            };
            let byte = (high * 16 + low) as u8;
            if matches!(byte, b'/' | b'\\' | 0..=31 | 127) {
                return false;
            }
            decoded.truncate(decoded.len() - 3);
            decoded.push(byte);
        }
    }
    true
}

pub(super) fn password_reset_url(mut target: Url, token: &str) -> Url {
    if target.query_pairs().any(|(name, _)| name == "token") {
        let retained: Vec<_> = target
            .query_pairs()
            .filter(|(name, _)| name != "token")
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        target.query_pairs_mut().clear().extend_pairs(retained);
    }
    target.query_pairs_mut().append_pair("token", token);
    target
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_targets_follow_configured_origins_and_app_schemes() {
        let redirects = AuthRedirects::from_vars("https://auth.example.test", |key| {
            Ok(match key {
                "RAKAZO_WEB_ORIGIN" => Some("https://web.example.test"),
                "API_URL" => Some("https://api.example.test"),
                "RAKAZO_EXTRA_AUTH_ORIGINS" => {
                    Some("https://extra.example.test http://10.0.0.1:8080")
                }
                "NODE_ENV" => Some("production"),
                _ => None,
            }
            .map(str::to_owned))
        })
        .unwrap();

        for value in [
            "/",
            "/reset?next=%2Faccount#top",
            "/reset%20password",
            "/reset%25account",
            "https://web.example.test:443/reset",
            "https://auth.example.test/reset",
            "https://api.example.test/reset",
            "https://extra.example.test/return",
            "http://10.0.0.1:8080/return",
            "rakazo://account/reset",
            "rakazo://",
            "rakazo:/reset",
            "rakazo:reset",
            "rakazo-exact://sign-in",
        ] {
            assert!(redirects.target(value).is_some(), "{value}");
        }
        for value in [
            "",
            " ",
            "reset",
            "?reset",
            "#reset",
            "//other.example.test",
            r"/\other.example.test",
            r"\other.example.test",
            "/%2fother.example.test",
            "/%5Cother.example.test",
            "/%252Fother.example.test",
            "/%25%32%66other.example.test",
            "/%09next",
            "/ reset\n",
            "https://other.example.test",
            "https://web.example.test.other.example.test",
            "https://web.example.test:444",
            "http://web.example.test",
            "https://user@web.example.test",
            "https://@web.example.test",
            "https://web.example.test@other.example.test",
            "https://%77eb.example.test",
            r"https:\web.example.test",
            "https:////web.example.test",
            "https://web.example.test\t/",
            " https://web.example.test",
            "http://localhost:8081",
            "rakazo://name@account",
            "rakazo://%61ccount",
            "exp://account",
            "data:text/plain,fixture",
        ] {
            assert!(redirects.target(value).is_none(), "{value:?}");
        }
    }

    #[test]
    fn reset_link_preserves_destination_and_encodes_the_token() {
        let target =
            Url::parse("https://web.example.test/reset?next=%2Fhome&token=old#start").unwrap();
        let link = password_reset_url(target, "a&b+#?=/");
        assert_eq!(
            link.query(),
            Some("next=%2Fhome&token=a%26b%2B%23%3F%3D%2F")
        );
        assert_eq!(link.fragment(), Some("start"));
    }
}
