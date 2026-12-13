use std::env::VarError;

use axum::http::{HeaderMap, header};
use rakazo_auth::{is_messaging_email, oidc_from_env_vars};
use ring::hmac;
use sha2::{Digest, Sha256};

use super::{AuthError, AuthResult, AuthStore, UserRecord, normalize_email};

const LOCAL_SIGNUP_COOKIE: &str = "rakazo_local_signup";
const LOCAL_SIGNUP_CONTEXT: &[u8] = b"rakazo:local-signup";

#[derive(Clone)]
pub(crate) struct SignupPolicy {
    enabled: bool,
    password_enabled: bool,
    allowlist: Vec<String>,
    desktop_key: Option<hmac::Key>,
}

/// An address admitted for a new account by the public policy or the directory.
pub(crate) struct AdmittedEmail(String);

impl AdmittedEmail {
    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

pub(super) enum DirectoryAuthError {
    Disabled,
    MissingToken,
    InvalidToken,
}

pub(super) struct DirectoryAccess(());

impl DirectoryAccess {
    pub(super) fn authenticate(
        store: &AuthStore,
        headers: &HeaderMap,
    ) -> Result<Self, DirectoryAuthError> {
        let expected = store.scim_token().ok_or(DirectoryAuthError::Disabled)?;
        let authorization = headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let supplied = authorization
            .strip_prefix("Bearer ")
            .or_else(|| authorization.strip_prefix("bearer "))
            .unwrap_or_default()
            .trim();
        if supplied.is_empty() {
            return Err(DirectoryAuthError::MissingToken);
        }
        let context = b"rakazo:scim-operator";
        let expected = hmac::Key::new(hmac::HMAC_SHA256, &Sha256::digest(expected));
        let supplied = hmac::Key::new(hmac::HMAC_SHA256, &Sha256::digest(supplied));
        let tag = hmac::sign(&supplied, context);
        hmac::verify(&expected, context, tag.as_ref())
            .map_err(|_| DirectoryAuthError::InvalidToken)?;
        Ok(Self(()))
    }

    pub(super) fn admit(&self, email: &str) -> AuthResult<AdmittedEmail> {
        SignupPolicy::check_address(email)?;
        normalize_email(email).map(AdmittedEmail)
    }
}

impl SignupPolicy {
    pub(super) fn read_process() -> Result<Self, &'static str> {
        Self::read(|name| std::env::var(name))
    }

    pub(crate) fn from_process() -> Self {
        match Self::read_process() {
            Ok(policy) => policy,
            Err(reason) => {
                tracing::error!(reason, "registration disabled due to configuration");
                Self {
                    enabled: false,
                    password_enabled: false,
                    allowlist: vec![],
                    desktop_key: None,
                }
            }
        }
    }

    pub(super) fn read(
        get: impl Fn(&str) -> Result<String, VarError>,
    ) -> Result<Self, &'static str> {
        let read = |name, message| match get(name) {
            Ok(value) => Ok(value),
            Err(VarError::NotPresent) => Ok(String::new()),
            Err(VarError::NotUnicode(_)) => Err(message),
        };
        let enabled = read("SIGNUPS_ENABLED", "SIGNUPS_ENABLED must be UTF-8")?;
        let enabled = match enabled.trim().to_ascii_lowercase().as_str() {
            "" | "true" | "1" => true,
            "false" | "0" => false,
            _ => return Err("SIGNUPS_ENABLED must be true or false"),
        };
        let password_enabled = match read(
            "AUTH_PASSWORD_ENABLED",
            "AUTH_PASSWORD_ENABLED must be UTF-8",
        )?
        .as_str()
        {
            "" | "true" => true,
            "false" => false,
            _ => return Err("AUTH_PASSWORD_ENABLED must be true or false"),
        };
        let allowlist = read("SIGNUP_ALLOWLIST", "SIGNUP_ALLOWLIST must be UTF-8")?;
        let desktop = read(
            "RAKAZO_DESKTOP_STACK_TOKEN",
            "RAKAZO_DESKTOP_STACK_TOKEN must be UTF-8",
        )?;
        let desktop = desktop.trim();
        Ok(Self {
            enabled,
            password_enabled,
            allowlist: vec![],
            desktop_key: (!desktop.is_empty())
                .then(|| hmac::Key::new(hmac::HMAC_SHA256, desktop.as_bytes())),
        }
        .with_rules(enabled, allowlist.split(',')))
    }

    pub(super) fn with_rules(
        mut self,
        enabled: bool,
        allowlist: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Self {
        self.enabled = enabled;
        self.allowlist = allowlist
            .into_iter()
            .map(|entry| entry.as_ref().trim().to_lowercase())
            .filter(|entry| !entry.is_empty())
            .collect();
        self
    }

    pub(super) fn validate_startup(
        get: impl Fn(&str) -> Result<String, VarError>,
    ) -> Result<(), &'static str> {
        if get("RAKAZO_FIRST_ACCOUNT_SETUP").is_ok_and(|value| {
            let value = value.trim();
            !value.is_empty() && value != "false"
        }) {
            tracing::error!("RAKAZO_FIRST_ACCOUNT_SETUP has no effect in this server");
        }
        if !Self::read(&get)?.password_enabled {
            let oidc = oidc_from_env_vars(|name| get(name).ok())
                .ok_or("AUTH_PASSWORD_ENABLED=false requires OIDC configuration")?;
            let valid_issuer = url::Url::parse(&oidc.issuer).is_ok_and(|issuer| {
                issuer.scheme() == "https"
                    && issuer.host().is_some()
                    && issuer.username().is_empty()
                    && issuer.password().is_none()
                    && issuer.query().is_none()
                    && issuer.fragment().is_none()
            });
            if !valid_issuer {
                return Err("OIDC_ISSUER must be an HTTPS issuer URL");
            }
        }
        Ok(())
    }

    pub(super) fn password_enabled(&self) -> bool {
        self.password_enabled
    }

    pub(crate) fn require_passkey_auth(&self) -> AuthResult<()> {
        self.password_enabled
            .then_some(())
            .ok_or_else(AuthError::passkey_not_configured)
    }

    pub(crate) fn require_password_auth(&self) -> AuthResult<()> {
        if self.password_enabled {
            Ok(())
        } else {
            Err(AuthError::new(
                "PASSWORD_AUTH_DISABLED",
                "Password authentication is disabled",
                403,
            ))
        }
    }

    pub(crate) fn check_session(&self, user: &UserRecord, bypass: bool) -> AuthResult<()> {
        if user.is_deactivated() {
            return Err(AuthError::account_deactivated());
        }
        if is_messaging_email(&user.email)
            || (self.has_allowlist() && !bypass && !user.email_verified)
        {
            return Err(AuthError::email_verification_required());
        }
        Ok(())
    }

    pub(crate) fn otp_attempts_exhausted(
        &self,
        email: &str,
        headers: Option<&HeaderMap>,
    ) -> AuthError {
        if self.admit_email_code(email, headers).is_ok() {
            AuthError::otp_too_many_attempts()
        } else {
            AuthError::otp_invalid()
        }
    }

    pub(crate) fn has_allowlist(&self) -> bool {
        !self.allowlist.is_empty()
    }

    pub(super) fn is_desktop(&self) -> bool {
        self.desktop_key.is_some()
    }

    pub(super) fn enabled_for(&self, headers: Option<&HeaderMap>) -> bool {
        self.enabled
            && self.desktop_key.as_ref().is_none_or(|key| {
                let supplied = headers
                    .and_then(|headers| headers.get(header::COOKIE))
                    .and_then(|value| value.to_str().ok())
                    .and_then(|cookies| {
                        cookies.split(';').find_map(|cookie| {
                            let (name, value) = cookie.trim().split_once('=')?;
                            (name == LOCAL_SIGNUP_COOKIE).then_some(value)
                        })
                    });
                supplied
                    .and_then(desktop_cookie_digest)
                    .is_some_and(|tag| hmac::verify(key, LOCAL_SIGNUP_CONTEXT, &tag).is_ok())
            })
    }

    fn allows_email(&self, email: &str) -> bool {
        if !self.has_allowlist() {
            return true;
        }
        let email = email.trim().to_lowercase();
        let domain = email
            .split_once('@')
            .and_then(|(_, domain)| (!domain.contains('@')).then_some(domain));
        self.allowlist
            .iter()
            .any(|entry| match entry.strip_prefix('@') {
                Some(allowed) => domain == Some(allowed),
                None => &email == entry,
            })
    }

    pub(crate) fn check_address(email: &str) -> AuthResult<()> {
        if is_messaging_email(email) {
            return Err(AuthError::new("BAD_REQUEST", "Email is not available", 400));
        }
        Ok(())
    }

    fn admit_public(
        &self,
        email: &str,
        headers: Option<&HeaderMap>,
        bypass_allowlist: bool,
    ) -> AuthResult<AdmittedEmail> {
        Self::check_address(email)?;
        if !self.enabled_for(headers) {
            return Err(AuthError::registration_closed());
        }
        if !bypass_allowlist && !self.allows_email(email) {
            return Err(AuthError::email_not_allowed());
        }
        normalize_email(email).map(AdmittedEmail)
    }

    pub(crate) fn admit_password(
        &self,
        email: &str,
        headers: Option<&HeaderMap>,
        email_delivery: bool,
    ) -> AuthResult<AdmittedEmail> {
        self.require_password_auth()?;
        let admitted = self.admit_public(email, headers, false)?;
        if self.has_allowlist() && !email_delivery {
            return Err(AuthError::new(
                "BAD_REQUEST",
                "Registration requires email delivery",
                400,
            ));
        }
        Ok(admitted)
    }

    pub(crate) fn admit_email_code(
        &self,
        email: &str,
        headers: Option<&HeaderMap>,
    ) -> AuthResult<AdmittedEmail> {
        self.admit_public(email, headers, false)
            .map_err(|_| AuthError::otp_invalid())
    }

    pub(super) fn admit_social(
        &self,
        email: &str,
        headers: Option<&HeaderMap>,
        builtin: bool,
        bypass_allowlist: bool,
        verified: bool,
    ) -> AuthResult<AdmittedEmail> {
        let admitted = self.admit_public(email, headers, bypass_allowlist)?;
        if !verified && (builtin || (!bypass_allowlist && self.has_allowlist())) {
            return Err(AuthError::email_verification_required());
        }
        Ok(admitted)
    }
}

fn desktop_cookie_digest(value: &str) -> Option<[u8; 32]> {
    let value: &[u8; 64] = value.as_bytes().try_into().ok()?;
    let mut digest = [0; 32];
    let nibble = |byte| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let (pairs, _) = value.as_chunks::<2>();
    for (output, &[high, low]) in digest.iter_mut().zip(pairs) {
        *output = nibble(high)? << 4 | nibble(low)?;
    }
    Some(digest)
}
