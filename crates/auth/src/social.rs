//! TS sources: ~/projects/rakazo/packages/auth/src/social.ts,
//! `social-presentation.ts`, `apple-client-secret.ts`, `oidc.ts` (helpers),
//! and `index.ts` social-provider wiring (Google `mapProfileToUser`,
//! Apple `getUserInfo`, `accountLinking` + `validateUserInfo` rules).
//!
//! Pure configuration/profile logic for the builtin social providers
//! (`google`, `apple`) plus the deployment OIDC provider id. Provider
//! HTTP (authorize redirect target, code exchange, JWKS) lives behind
//! the gateway seam in `bins/api` (`auth_routes`); this module owns the
//! exact TS decisions: which credentials enable a provider, when an
//! address counts as verified, and what Apple profiles resolve to.

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Google OAuth client credentials (TS `GoogleProviderConfig`).
#[derive(Clone, PartialEq, Eq)]
pub struct GoogleProviderConfig {
    pub client_id: String,
    pub client_secret: String,
}

impl std::fmt::Debug for GoogleProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GoogleProviderConfig")
            .field("id", &"google")
            .field("name", &"Google")
            .field("clientId", &self.client_id)
            .field("clientSecret", &"<redacted>")
            .finish()
    }
}

/// Apple Sign In credentials (TS `AppleProviderConfig`): `client_id` is
/// the Services ID, `team_id`/`key_id` sign the client-secret JWT.
#[derive(Clone, PartialEq, Eq)]
pub struct AppleProviderConfig {
    pub client_id: String,
    pub team_id: String,
    pub key_id: String,
    pub private_key: String,
}

impl std::fmt::Debug for AppleProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppleProviderConfig")
            .field("id", &"apple")
            .field("name", &"Apple")
            .field("clientId", &self.client_id)
            .field("teamId", &self.team_id)
            .field("keyId", &self.key_id)
            .field("privateKey", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuiltinSocialProvider {
    Google(GoogleProviderConfig),
    Apple(AppleProviderConfig),
}

impl BuiltinSocialProvider {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Google(_) => "google",
            Self::Apple(_) => "apple",
        }
    }
    pub fn name(&self) -> &'static str {
        match self {
            Self::Google(_) => "Google",
            Self::Apple(_) => "Apple",
        }
    }
    pub fn client_id(&self) -> &str {
        match self {
            Self::Google(config) => &config.client_id,
            Self::Apple(config) => &config.client_id,
        }
    }
}

/// Enabled builtin social providers (TS `SocialAuthConfig`).
#[derive(Clone, PartialEq, Eq)]
pub struct SocialAuthConfig {
    pub providers: Vec<BuiltinSocialProvider>,
}

impl std::fmt::Debug for SocialAuthConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SocialAuthConfig")
            .field("providers", &self.providers)
            .finish()
    }
}

impl SocialAuthConfig {
    pub fn google(&self) -> Option<&GoogleProviderConfig> {
        self.providers.iter().find_map(|provider| match provider {
            BuiltinSocialProvider::Google(config) => Some(config),
            BuiltinSocialProvider::Apple(_) => None,
        })
    }
    pub fn apple(&self) -> Option<&AppleProviderConfig> {
        self.providers.iter().find_map(|provider| match provider {
            BuiltinSocialProvider::Apple(config) => Some(config),
            BuiltinSocialProvider::Google(_) => None,
        })
    }
    pub fn provider(&self, id: &str) -> Option<&BuiltinSocialProvider> {
        self.providers.iter().find(|provider| provider.id() == id)
    }
}

/// Raw env fields (TS `SocialAuthFields`, apps/api `env.ts` names).
#[derive(Clone, Default)]
pub struct SocialAuthFields {
    pub google_client_id: Option<String>,
    pub google_client_secret: Option<String>,
    pub apple_client_id: Option<String>,
    pub apple_team_id: Option<String>,
    pub apple_key_id: Option<String>,
    pub apple_private_key: Option<String>,
}

pub const GOOGLE_TOGETHER: &str =
    "GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET must be configured together";
pub const APPLE_TOGETHER: &str = "APPLE_CLIENT_ID, APPLE_TEAM_ID, APPLE_KEY_ID and an Apple private key must be configured together";

fn blank(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Enables each provider only when its credentials are complete;
/// anything partial refuses (TS `socialAuthFromFields`, social.ts:58).
/// Returns `Ok(None)` when nothing is configured.
pub fn social_auth_from_fields(
    fields: &SocialAuthFields,
) -> Result<Option<SocialAuthConfig>, String> {
    let google_client_id = blank(fields.google_client_id.as_deref());
    let google_client_secret = blank(fields.google_client_secret.as_deref());
    if google_client_id.is_some() != google_client_secret.is_some() {
        return Err(GOOGLE_TOGETHER.to_string());
    }
    let apple_client_id = blank(fields.apple_client_id.as_deref());
    let team_id = blank(fields.apple_team_id.as_deref());
    let key_id = blank(fields.apple_key_id.as_deref());
    let private_key = blank(fields.apple_private_key.as_deref());
    let apple_parts = [&apple_client_id, &team_id, &key_id, &private_key];
    if apple_parts.iter().any(|part| part.is_some())
        && apple_parts.iter().any(|part| part.is_none())
    {
        return Err(APPLE_TOGETHER.to_string());
    }
    for (label, value) in [
        ("GOOGLE_CLIENT_ID", &google_client_id),
        ("APPLE_CLIENT_ID", &apple_client_id),
        ("APPLE_TEAM_ID", &team_id),
        ("APPLE_KEY_ID", &key_id),
    ] {
        if let Some(value) = value
            && value.contains(char::is_whitespace)
        {
            return Err(format!("{label} must not contain spaces"));
        }
    }
    if let Some(private_key) = &private_key {
        apple_signing_key(private_key)?;
    }
    let mut providers = Vec::new();
    if let (Some(client_id), Some(client_secret)) = (google_client_id, google_client_secret) {
        providers.push(BuiltinSocialProvider::Google(GoogleProviderConfig {
            client_id,
            client_secret,
        }));
    }
    if let (Some(client_id), Some(team_id), Some(key_id), Some(private_key)) =
        (apple_client_id, team_id, key_id, private_key)
    {
        providers.push(BuiltinSocialProvider::Apple(AppleProviderConfig {
            client_id,
            team_id,
            key_id,
            private_key,
        }));
    }
    Ok(if providers.is_empty() {
        None
    } else {
        Some(SocialAuthConfig { providers })
    })
}

/// Read the TS env names (`GOOGLE_CLIENT_ID`, `APPLE_PRIVATE_KEY` or
/// `APPLE_PRIVATE_KEY_FILE`, apps/api `env.ts:321-328,544-554`).
pub fn social_fields_from_vars<F: Fn(&str) -> Option<String>>(get: F) -> SocialAuthFields {
    SocialAuthFields {
        google_client_id: get("GOOGLE_CLIENT_ID"),
        google_client_secret: get("GOOGLE_CLIENT_SECRET"),
        apple_client_id: get("APPLE_CLIENT_ID"),
        apple_team_id: get("APPLE_TEAM_ID"),
        apple_key_id: get("APPLE_KEY_ID"),
        apple_private_key: apple_private_key_from_vars(&get),
    }
}

fn apple_private_key_from_vars<F: Fn(&str) -> Option<String>>(get: &F) -> Option<String> {
    let inline = get("APPLE_PRIVATE_KEY")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let file = get("APPLE_PRIVATE_KEY_FILE")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match (inline, file) {
        (Some(_), Some(_)) => {
            // TS throws at boot; the env loader surfaces this as a config
            // error (see `social_from_env_vars`).
            None
        }
        (Some(value), None) => Some(value),
        (None, Some(path)) => std::fs::read_to_string(path).ok(),
        (None, None) => None,
    }
}

/// `social_auth_from_fields` over process-style env vars. The TS boot
/// throws on partial/invalid config (`env.ts`); callers in the api
/// binary log the error and disable social providers instead of
/// refusing to boot (the Rust composition root stays best-effort).
pub fn social_from_env_vars<F: Fn(&str) -> Option<String>>(
    get: F,
) -> Result<Option<SocialAuthConfig>, String> {
    let inline = get("APPLE_PRIVATE_KEY")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let file = get("APPLE_PRIVATE_KEY_FILE")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    if inline.is_some() && file.is_some() {
        return Err("Set APPLE_PRIVATE_KEY or APPLE_PRIVATE_KEY_FILE, not both".to_string());
    }
    if let Some(path) = &file
        && std::fs::read_to_string(path).is_err()
    {
        return Err("APPLE_PRIVATE_KEY_FILE could not be read".to_string());
    }
    social_auth_from_fields(&social_fields_from_vars(get))
}

/// Public provider entry for the capabilities endpoint (TS
/// `PublicSignInProvider`, social.ts:47): names only, never secrets.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PublicSignInProvider {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<serde_json::Value>,
}

/// What the public capabilities endpoint may say (TS
/// `publicSignInProviders`, social.ts:104): the deployment OIDC
/// provider leads, then each configured social provider.
pub fn public_sign_in_providers(
    social: Option<&SocialAuthConfig>,
    oidc_name: Option<&str>,
) -> Vec<PublicSignInProvider> {
    let mut providers = Vec::new();
    if let Some(name) = oidc_name {
        providers.push(PublicSignInProvider {
            id: "oidc".to_string(),
            name: name.to_string(),
            presentation: None,
        });
    }
    if let Some(social) = social {
        for provider in &social.providers {
            providers.push(PublicSignInProvider {
                id: provider.id().to_string(),
                name: provider.name().to_string(),
                presentation: social_presentation(provider.id()),
            });
        }
    }
    providers
}

/// Provider-owned brand assets (TS `social-presentation.ts` verbatim).
pub fn social_presentation(id: &str) -> Option<serde_json::Value> {
    match id {
        "google" => Some(serde_json::json!({
            "variant": "outline",
            "mark": {
                "viewBox": "0 0 48 48",
                "paths": [
                    {"d": "M24 9.5c3.54 0 6.71 1.22 9.21 3.6l6.85-6.85C35.9 2.38 30.47 0 24 0 14.62 0 6.51 5.38 2.56 13.22l7.98 6.19C12.43 13.72 17.74 9.5 24 9.5z", "fill": "#EA4335"},
                    {"d": "M46.98 24.55c0-1.57-.15-3.09-.38-4.55H24v9.02h12.94c-.58 2.96-2.26 5.48-4.78 7.18l7.73 6c4.51-4.18 7.09-10.36 7.09-17.65z", "fill": "#4285F4"},
                    {"d": "M10.53 28.59c-.48-1.45-.76-2.99-.76-4.59s.27-3.14.76-4.59l-7.98-6.19C.92 16.46 0 20.12 0 24c0 3.88.92 7.54 2.56 10.78l7.97-6.19z", "fill": "#FBBC05"},
                    {"d": "M24 48c6.48 0 11.93-2.13 15.89-5.81l-7.73-6c-2.15 1.45-4.92 2.3-8.16 2.3-6.26 0-11.57-4.22-13.47-9.91l-7.98 6.19C6.51 42.62 14.62 48 24 48z", "fill": "#34A853"}
                ]
            }
        })),
        "apple" => Some(serde_json::json!({
            "variant": "solid",
            "mark": {
                "viewBox": "0 0 24 24",
                "paths": [
                    {"d": "M17.05 20.28c-.98.95-2.05.8-3.08.35-1.09-.46-2.09-.48-3.24 0-1.44.62-2.2.44-3.06-.35C2.79 15.25 3.51 7.59 9.05 7.31c1.35.07 2.29.74 3.08.8 1.18-.24 2.31-.93 3.57-.84 1.51.12 2.65.72 3.4 1.8-3.12 1.87-2.38 5.98.48 7.13-.57 1.5-1.31 2.99-2.54 4.09zM12.03 7.25c-.15-2.23 1.66-4.07 3.74-4.25.29 2.58-2.34 4.5-3.74 4.25z"}
                ]
            }
        })),
        _ => None,
    }
}

/// Builtin authorize endpoints the mobile proxy may open
/// (social.ts:120-131).
pub const GOOGLE_AUTHORIZE_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
pub const APPLE_AUTHORIZE_URL: &str = "https://appleid.apple.com/auth/authorize";
pub const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
pub const APPLE_TOKEN_URL: &str = "https://appleid.apple.com/auth/token";
pub const GOOGLE_JWKS_URL: &str = "https://www.googleapis.com/oauth2/v3/certs";
pub const APPLE_JWKS_URL: &str = "https://appleid.apple.com/auth/keys";

/// Only the enabled provider's real authorization endpoint passes
/// (TS `isBuiltinAuthorizationURL`, social.ts:126).
pub fn is_builtin_authorization_url(provider_id: &str, value: &str) -> bool {
    let expected = match provider_id {
        "google" => GOOGLE_AUTHORIZE_URL,
        "apple" => APPLE_AUTHORIZE_URL,
        _ => return false,
    };
    let Ok(url) = value.parse::<url::Url>() else {
        return false;
    };
    let Ok(expected_url) = expected.parse::<url::Url>() else {
        return false;
    };
    url.origin() == expected_url.origin() && url.path() == expected_url.path()
}

/// Google is authoritative for Gmail and verified Workspace addresses,
/// not third-party mailboxes (TS `googleEmailVerified`, social.ts:146).
pub fn google_email_verified(email: Option<&str>, email_verified: bool, hd: Option<&str>) -> bool {
    if !email_verified {
        return false;
    }
    let domain = email
        .and_then(|address| address.split('@').nth(1))
        .unwrap_or("")
        .to_lowercase();
    if ["gmail.com", "googlemail.com"].contains(&domain.as_str()) {
        return true;
    }
    match hd {
        Some(hd) if !hd.is_empty() => domain == hd.to_lowercase(),
        _ => false,
    }
}

/// PKCE S256 challenge for an authorization request (Better Auth
/// `createAuthorizationURL` default; TS tests assert `S256`).
pub fn pkce_s256_challenge(code_verifier: &str) -> String {
    let digest = Sha256::digest(code_verifier.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(digest)
}

/// A stored account's user projection for the Apple fallback lookup
/// (TS `appleUserInfo` prisma select, social.ts:6-13).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredAppleUser {
    pub email: String,
    pub email_verified: bool,
    pub name: String,
}

/// Resolved Apple profile (TS `appleUserInfo` return `user`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppleUserInfo {
    pub subject: String,
    pub name: String,
    pub email: Option<String>,
    pub email_verified: bool,
}

/// Apple includes the email on first authorization only; a returning
/// account keeps the stored address. Client-supplied `user.email`
/// never counts (TS `appleUserInfo`, social.ts:184-232). `claims` is
/// the verified id-token payload; `user_param` is the form_post `user`
/// JSON (first sign-in only); `stored` is the account lookup result
/// the caller fetched by subject when the claim email is absent.
pub fn apple_user_info(
    claims: &serde_json::Value,
    user_param: Option<&serde_json::Value>,
    stored: Option<&StoredAppleUser>,
    authenticated_link: bool,
) -> Option<AppleUserInfo> {
    let subject = claims.get("sub")?.as_str()?.trim();
    if subject.is_empty() {
        return None;
    }
    let claim_email = claims
        .get("email")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let mut email = claim_email.map(str::to_owned);
    let verified_claim = strict_true(claims.get("email_verified"));
    let domain = claim_email
        .and_then(|address| address.split('@').nth(1))
        .map(str::to_lowercase);
    let managed_mailbox = matches!(
        domain.as_deref(),
        Some(
            "icloud.com" | "me.com" | "mac.com" | "privaterelay.appleid.com" | "private.icloud.com"
        )
    );
    let mut email_verified = verified_claim && (managed_mailbox || authenticated_link);
    let mut stored_name = "";
    if email.is_none()
        && let Some(stored) = stored
        && !stored.email.is_empty()
    {
        email = Some(stored.email.clone());
        email_verified = stored.email_verified;
        stored_name = &stored.name;
    }
    let given = user_param
        .and_then(|user| user.get("name"))
        .and_then(|name| name.get("firstName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let family = user_param
        .and_then(|user| user.get("name"))
        .and_then(|name| name.get("lastName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let provided = format!("{given} {family}");
    let provided = provided.trim();
    let profile_name = claims
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let name = if !provided.is_empty() {
        provided.to_owned()
    } else if !profile_name.is_empty() {
        profile_name.to_owned()
    } else {
        stored_name.to_owned()
    };
    Some(AppleUserInfo {
        subject: subject.to_owned(),
        name,
        email,
        email_verified,
    })
}

/// Boolean `true` or the string `"true"` (TS `email_verified === true
/// || === "true"` for Apple; OIDC helper is case-insensitive).
pub fn strict_true(value: Option<&serde_json::Value>) -> bool {
    match value {
        Some(serde_json::Value::Bool(true)) => true,
        Some(serde_json::Value::String(text)) => text == "true",
        _ => false,
    }
}

/// Whether the ID token proved the profile email: boolean `true` or
/// the string `"true"`, any case (TS `oidcEmailVerified`, oidc.ts:52).
pub fn oidc_email_verified(claims: &serde_json::Value, fallback_claim: Option<&str>) -> bool {
    let claim = match claims.get("email_verified") {
        Some(value) => Some(value),
        None => fallback_claim.and_then(|name| claims.get(name)),
    };
    match claim {
        Some(serde_json::Value::Bool(true)) => true,
        Some(serde_json::Value::String(text)) => text.to_lowercase() == "true",
        _ => false,
    }
}

/// Subject unique within an issuer (TS `oidcAccountSubject`, oidc.ts:279):
/// hex SHA-256 of the JSON pair `[issuer, subject]`.
pub fn oidc_account_subject(issuer: &str, subject: &str) -> String {
    let encoded = serde_json::json!([issuer, subject]).to_string();
    let digest = Sha256::digest(encoded.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Deployment OIDC provider config (TS `OidcConfig`, oidc.ts:11).
#[derive(Clone, PartialEq, Eq)]
pub struct OidcConfig {
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub allow_signup_bypass: bool,
    pub email_verified_claim: Option<String>,
}

impl std::fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer", &self.issuer)
            .field("clientId", &self.client_id)
            .field("clientSecret", &"<redacted>")
            .field("name", &self.name)
            .field("allowSignupBypass", &self.allow_signup_bypass)
            .finish()
    }
}

/// Read `OIDC_*` env vars (apps/api `env.ts` OIDC block). All of
/// issuer/client id/secret must be present or none (TS requires the
/// triple together before building the config).
pub fn oidc_from_env_vars<F: Fn(&str) -> Option<String>>(get: F) -> Option<OidcConfig> {
    let issuer = get("OIDC_ISSUER")
        .map(|v| v.trim().trim_end_matches('/').to_owned())
        .filter(|v| !v.is_empty());
    let client_id = get("OIDC_CLIENT_ID")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let client_secret = get("OIDC_CLIENT_SECRET")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let (issuer, client_id, client_secret) = (issuer?, client_id?, client_secret?);
    let scopes_raw = get("OIDC_SCOPES").unwrap_or_else(|| "openid email profile".to_string());
    let mut scopes: Vec<String> = Vec::new();
    for scope in ["openid", "email", "profile"] {
        scopes.push(scope.to_string());
    }
    for scope in scopes_raw
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
    {
        if !scopes.iter().any(|existing| existing == scope) {
            scopes.push(scope.to_string());
        }
    }
    Some(OidcConfig {
        issuer,
        client_id,
        client_secret,
        name: get("OIDC_NAME")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "SSO".to_string()),
        scopes,
        allow_signup_bypass: get("OIDC_ALLOW_SIGNUP_BYPASS").as_deref() == Some("true"),
        email_verified_claim: get("OIDC_EMAIL_VERIFIED_CLAIM")
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
    })
}

// ---------------------------------------------------------------------------
// Apple client secret (TS `apple-client-secret.ts`)
// ---------------------------------------------------------------------------

pub const APPLE_CLIENT_SECRET_AUDIENCE: &str = "https://appleid.apple.com";
/// Apple rejects a secret dated more than six months ahead.
pub const APPLE_CLIENT_SECRET_MAX_AGE_SECONDS: i64 = 15_777_000;
/// Default lifetime, under Apple's cap (150 days).
pub const APPLE_CLIENT_SECRET_LIFETIME_SECONDS: i64 = 150 * 24 * 60 * 60;
/// Resign while still valid by this margin (14 days).
pub const APPLE_CLIENT_SECRET_REFRESH_MARGIN_SECONDS: i64 = 14 * 24 * 60 * 60;

/// Accepts a PEM block or the same block with escaped newlines
/// (TS `normalizeApplePrivateKey`).
pub fn normalize_apple_private_key(value: &str) -> Result<String, String> {
    let pem = value.trim().replace("\\n", "\n");
    if !pem.contains("BEGIN PRIVATE KEY") || !pem.contains("END PRIVATE KEY") {
        return Err("APPLE_PRIVATE_KEY must be a PKCS#8 PEM private key".to_string());
    }
    Ok(if pem.ends_with('\n') {
        pem
    } else {
        format!("{pem}\n")
    })
}

/// Parse the P-256 signing key (TS `appleSigningKey`): PKCS#8 PEM only.
pub fn apple_signing_key(pem: &str) -> Result<p256::ecdsa::SigningKey, String> {
    use p256::pkcs8::DecodePrivateKey;
    let pem = normalize_apple_private_key(pem)?;
    p256::ecdsa::SigningKey::from_pkcs8_pem(&pem)
        .map_err(|_| "APPLE_PRIVATE_KEY must be a P-256 private key".to_string())
}

/// Sign the client secret Apple expects: ES256 JWT, subject is the
/// Services ID (TS `signAppleClientSecret`). `now_unix` is injected
/// so tests stay deterministic.
pub fn sign_apple_client_secret(
    input: &AppleProviderConfig,
    now_unix: i64,
    lifetime_seconds: i64,
) -> Result<String, String> {
    use p256::ecdsa::{Signature, SigningKey};
    let lifetime = lifetime_seconds.min(APPLE_CLIENT_SECRET_MAX_AGE_SECONDS - 60);
    if lifetime <= 0 {
        return Err("Apple client secret lifetime is invalid".to_string());
    }
    let key: SigningKey = apple_signing_key(&input.private_key)?;
    let iat = now_unix;
    let exp = iat + lifetime;
    let b64 = |bytes: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
    let header = b64(serde_json::json!({ "alg": "ES256", "kid": input.key_id })
        .to_string()
        .as_bytes());
    let payload = b64(serde_json::json!({
        "iss": input.team_id,
        "iat": iat,
        "exp": exp,
        "aud": APPLE_CLIENT_SECRET_AUDIENCE,
        "sub": input.client_id,
    })
    .to_string()
    .as_bytes());
    let signing_input = format!("{header}.{payload}");
    let signature: Signature = {
        use p256::ecdsa::signature::Signer;
        key.sign(signing_input.as_bytes())
    };
    Ok(format!(
        "{signing_input}.{}",
        b64(signature.to_bytes().as_slice())
    ))
}

/// Internal messaging users have no mailbox and cannot authenticate
/// by email (TS `isMessagingEmail`, signup-policy.ts:23).
pub fn is_messaging_email(email: &str) -> bool {
    email.trim().to_lowercase().ends_with("@messaging.invalid")
}

/// Deliberately narrow opaque-name detection (TS `isOpaqueName`,
/// display-name.ts:5): complete tokens only, never prose or handles.
pub fn is_opaque_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    let all = |pred: &dyn Fn(u8) -> bool| bytes.iter().all(|b| pred(*b));
    if name.starts_with("__")
        && name.ends_with("__")
        && name.len() > 4
        && all(&|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return true;
    }
    let lower = name.to_lowercase();
    let uuid_shape = lower.len() == 36
        && lower.bytes().enumerate().all(|(index, b)| {
            if [8, 13, 18, 23].contains(&index) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        });
    if uuid_shape {
        return true;
    }
    let alnum = |s: &str| s.bytes().all(|b| b.is_ascii_alphanumeric());
    if name.len() == 25
        && name.starts_with('c')
        && alnum(name)
        && name.bytes().any(|b| b.is_ascii_digit())
    {
        return true;
    }
    if name.len() == 24
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && alnum(name)
        && name.bytes().any(|b| b.is_ascii_digit())
    {
        // TS second cuid2 shape is lowercase-led 24 alphanumerics; the
        // digit requirement matches its regex.
        let mixed = name.bytes().any(|b| b.is_ascii_lowercase());
        if mixed {
            return true;
        }
    }
    if name.len() >= 20
        && all(&|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && name.bytes().any(|b| b.is_ascii_lowercase())
        && name.bytes().any(|b| b.is_ascii_uppercase())
        && name.bytes().any(|b| b.is_ascii_digit())
        && !looks_like_words_with_digits(name)
    {
        return true;
    }
    false
}

fn looks_like_words_with_digits(name: &str) -> bool {
    // TS exclusions: /^[A-Za-z_-]+[0-9]+$/ and
    // /^[A-Za-z][a-z]*(?:[A-Z][a-z]+|[0-9]|[_-][A-Za-z][a-z]+)*$/
    let chars: Vec<char> = name.chars().collect();
    let letters_then_digits = {
        let split = chars.iter().rposition(|c| !c.is_ascii_digit());
        match split {
            Some(index) => {
                index + 1 < chars.len()
                    && chars[..=index]
                        .iter()
                        .all(|c| c.is_ascii_alphabetic() || *c == '_' || *c == '-')
            }
            None => false,
        }
    };
    if letters_then_digits {
        return true;
    }
    if chars.is_empty() || !chars[0].is_ascii_alphabetic() {
        return false;
    }
    let mut index = 1;
    while index < chars.len() && chars[index].is_ascii_lowercase() {
        index += 1;
    }
    while index < chars.len() {
        let c = chars[index];
        if c.is_ascii_digit() {
            index += 1;
        } else if c == '_' || c == '-' {
            index += 1;
            if index >= chars.len() || !chars[index].is_ascii_uppercase() {
                return false;
            }
            index += 1;
            if index >= chars.len() || !chars[index].is_ascii_lowercase() {
                return false;
            }
            while index < chars.len() && chars[index].is_ascii_lowercase() {
                index += 1;
            }
        } else if c.is_ascii_uppercase() {
            index += 1;
            if index >= chars.len() || !chars[index].is_ascii_lowercase() {
                return false;
            }
            while index < chars.len() && chars[index].is_ascii_lowercase() {
                index += 1;
            }
        } else {
            return false;
        }
    }
    true
}

/// Display-name normalization (TS `displayName`, display-name.ts:22):
/// keep a trimmed name with a letter or digit that is not opaque,
/// else the fallback.
pub fn display_name(name: Option<&str>, fallback: &str) -> String {
    let trimmed = name.unwrap_or("").trim();
    if !trimmed.is_empty()
        && trimmed.chars().any(|c| c.is_alphanumeric())
        && !is_opaque_name(trimmed)
    {
        trimmed.to_owned()
    } else {
        fallback.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields() -> SocialAuthFields {
        SocialAuthFields {
            google_client_id: Some("google-client".into()),
            google_client_secret: Some("google-secret".into()),
            ..SocialAuthFields::default()
        }
    }

    #[test]
    fn enables_nothing_when_unset() {
        assert!(
            social_auth_from_fields(&SocialAuthFields::default())
                .unwrap()
                .is_none()
        );
        assert!(public_sign_in_providers(None, None).is_empty());
    }

    #[test]
    fn google_requires_both_credentials_together() {
        let mut partial = fields();
        partial.google_client_secret = None;
        assert_eq!(
            social_auth_from_fields(&partial).unwrap_err(),
            GOOGLE_TOGETHER
        );
        let config = social_auth_from_fields(&fields()).unwrap().unwrap();
        assert_eq!(config.google().unwrap().client_id, "google-client");
    }

    #[test]
    fn public_providers_never_carry_secrets() {
        let config = social_auth_from_fields(&fields()).unwrap().unwrap();
        let public = public_sign_in_providers(Some(&config), Some("SSO"));
        assert_eq!(public[0].id, "oidc");
        assert_eq!(public[1].id, "google");
        let rendered = serde_json::to_string(&public).unwrap();
        assert!(!rendered.contains("google-secret"), "{rendered}");
    }

    #[test]
    fn google_verified_requires_hosted_mailbox() {
        assert!(google_email_verified(Some("u@gmail.com"), true, None));
        assert!(google_email_verified(Some("u@googlemail.com"), true, None));
        assert!(!google_email_verified(Some("u@example.test"), true, None));
        assert!(!google_email_verified(Some("u@gmail.com"), false, None));
        assert!(google_email_verified(
            Some("u@corp.test"),
            true,
            Some("corp.test")
        ));
        assert!(!google_email_verified(
            Some("u@other.test"),
            true,
            Some("corp.test")
        ));
    }

    #[test]
    fn apple_user_info_never_trusts_client_email() {
        let claims = serde_json::json!({ "sub": "s1", "email_verified": true });
        let user_param = serde_json::json!({ "email": "victim@example.test" });
        let info = apple_user_info(&claims, Some(&user_param), None, false).unwrap();
        assert!(info.email.is_none());
        assert!(!info.email_verified);
    }

    #[test]
    fn apple_user_info_managed_mailbox_and_stored_fallback() {
        let claims =
            serde_json::json!({ "sub": "s1", "email": "u@icloud.com", "email_verified": "true" });
        let info = apple_user_info(&claims, None, None, false).unwrap();
        assert_eq!(info.email.as_deref(), Some("u@icloud.com"));
        assert!(info.email_verified);

        let claims = serde_json::json!({ "sub": "s1" });
        let stored = StoredAppleUser {
            email: "ada@example.test".into(),
            email_verified: true,
            name: "Ada".into(),
        };
        let info = apple_user_info(&claims, None, Some(&stored), false).unwrap();
        assert_eq!(info.email.as_deref(), Some("ada@example.test"));
        assert_eq!(info.name, "Ada");
        assert!(info.email_verified);
    }

    #[test]
    fn apple_client_secret_is_es256_with_service_subject() {
        let pem = "-----BEGIN PRIVATE KEY-----\nMIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgkHbM7PadNHFghpEl\nGqXmAxuBjv7k0s5y0R9UhdaZfl2hRANCAAQTaAFykTR3OVGQTYuVjR5Cg1W1liOp\n5d6xSVfGdde1q+yQVd9ScvkNMlZp8n381h42LtP+nCanyRNpCUunCDyL\n-----END PRIVATE KEY-----\n";
        let config = AppleProviderConfig {
            client_id: "service".into(),
            team_id: "team".into(),
            key_id: "key".into(),
            private_key: pem.into(),
        };
        let token =
            sign_apple_client_secret(&config, 1_700_000_000, APPLE_CLIENT_SECRET_LIFETIME_SECONDS)
                .unwrap();
        let parts: Vec<&str> = token.split('.').collect();
        assert_eq!(parts.len(), 3);
        let decode = |part: &str| {
            let mut text = part.replace('-', "+").replace('_', "/");
            while !text.len().is_multiple_of(4) {
                text.push('=');
            }
            base64::engine::general_purpose::STANDARD
                .decode(text)
                .unwrap()
        };
        let header: serde_json::Value = serde_json::from_slice(&decode(parts[0])).unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&decode(parts[1])).unwrap();
        assert_eq!(header["alg"], "ES256");
        assert_eq!(header["kid"], "key");
        assert_eq!(payload["sub"], "service");
        assert_eq!(payload["iss"], "team");
        assert_eq!(payload["aud"], "https://appleid.apple.com");
    }

    #[test]
    fn messaging_and_display_name_helpers() {
        assert!(is_messaging_email(" MSG-1@Messaging.Invalid "));
        assert!(!is_messaging_email("msg-1@messaging.invalid.example.com"));
        assert_eq!(display_name(Some("  Ada Lovelace "), ""), "Ada Lovelace");
        assert_eq!(display_name(Some("!!!"), "fallback"), "fallback");
        assert_eq!(display_name(Some("__token__"), "fallback"), "fallback");
    }

    #[test]
    fn builtin_authorization_url_checks_origin_and_path() {
        assert!(is_builtin_authorization_url(
            "google",
            "https://accounts.google.com/o/oauth2/v2/auth?state=1"
        ));
        assert!(!is_builtin_authorization_url(
            "google",
            "https://accounts.google.com/o/oauth2/v2/other"
        ));
        assert!(!is_builtin_authorization_url(
            "oidc",
            "https://appleid.apple.com/auth/authorize"
        ));
    }
}
