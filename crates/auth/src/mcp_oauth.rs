//! TS source: ~/projects/rakazo/packages/auth/src/mcp-oauth.ts
//! (config: packages/auth/src/mcp-oauth-config.ts; paths:
//! packages/contracts/src/bot-access/mcp-paths.ts)
//!
//! Static OAuth shape and the pure decisions around it: scopes (including
//! `offline_access`), 300 s access tokens, the protocol-only endpoint allow
//! list, secure-origin config building, access-token claim validation
//! (the grant is ready only with a consent claim), the DPoP replay check, and
//! the fixed-window MCP rate-limit math. Token issuance/verification against
//! JWKS and the Postgres fixed-window upsert belong to the api/db slice.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use sha2::Digest;

/// The one scope that opens the MCP route (`MCP_SCOPE`).
pub const MCP_SCOPE: &str = "mcp:use";

/// Offline access, so a grant can refresh.
pub const OFFLINE_ACCESS_SCOPE: &str = "offline_access";

/// Resource scopes offered to MCP clients (`SCOPES` in TS).
pub const MCP_SCOPES: [&str; 2] = [MCP_SCOPE, OFFLINE_ACCESS_SCOPE];

/// Claim carrying the consent row id on access tokens.
pub const CONSENT_CLAIM: &str = "rakazo_mcp_consent";

/// Access-token lifetime in seconds (TS `accessTokenExpiresIn: 300`).
pub const ACCESS_TOKEN_EXPIRES_IN_SECONDS: u64 = 300;

/// Refresh-token reuse interval in seconds (TS: 0, no grace window).
pub const REFRESH_TOKEN_REUSE_INTERVAL_SECONDS: u64 = 0;

/// Grant types the MCP plugin allows.
pub const GRANT_TYPES: [&str; 2] = ["authorization_code", "refresh_token"];

/// OAuth access-token `typ` (`at+jwt`).
pub const ACCESS_TOKEN_TYP: &str = "at+jwt";

/// Claims an MCP access token must carry (TS `requiredClaims`).
pub const REQUIRED_CLAIMS: [&str; 5] = ["exp", "sub", "azp", "sid", CONSENT_CLAIM];

/// The only OAuth2 paths the protocol-only plugin serves; other `/oauth2/*`
/// (and `/admin/oauth2/*`) paths are NOT_FOUND.
pub const MCP_OAUTH_ENDPOINTS: [&str; 6] = [
    "/oauth2/authorize",
    "/oauth2/consent",
    "/oauth2/introspect",
    "/oauth2/register",
    "/oauth2/revoke",
    "/oauth2/token",
];

/// Dynamic client registration limit (TS `register: { window: 15*60, max: 15 }`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegisterRateLimit {
    pub window_seconds: u64,
    pub max_requests: u32,
}

pub const REGISTER_RATE_LIMIT: RegisterRateLimit = RegisterRateLimit {
    window_seconds: 15 * 60,
    max_requests: 15,
};

/// Abandoned anonymous registrations are pruned at 30 days (TS retention hook).
pub const CLIENT_RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// Max registrations pruned per registration hook run (TS `limit: 100`).
pub const CLIENT_PRUNE_LIMIT: u32 = 100;

/// CIMD metadata profile (TS `metadataProfile: "mcp-2026-07-28"`).
pub const CIMD_METADATA_PROFILE: &str = "mcp-2026-07-28";

/// MCP resource path on the web origin (`BOT_MCP_PATH`).
pub const BOT_MCP_PATH: &str = "/api/mcp";

/// Consent page path on the web origin (`BOT_MCP_CONSENT_PATH`).
pub const BOT_MCP_CONSENT_PATH: &str = "/mcp/connect";

pub fn is_mcp_oauth_endpoint(path: &str) -> bool {
    MCP_OAUTH_ENDPOINTS.contains(&path)
}

/// Anonymous registration cannot request server-side fetches outside the
/// client metadata resolver (`jwks_uri`) or OIDC logout callbacks
/// (`backchannel_logout_uri`); either field is `invalid_client_metadata`.
pub fn registration_metadata_forbidden(
    has_backchannel_logout_uri: bool,
    has_jwks_uri: bool,
) -> bool {
    has_backchannel_logout_uri || has_jwks_uri
}

/// How tokens are stored by the plugin (TS `storeTokens: "hashed"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StoredTokenForm {
    Hashed,
}

/// Static MCP plugin options (the `mcp()` call in TS), minus live endpoints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthPluginConfig {
    pub resource: String,
    pub scopes: Vec<String>,
    pub grant_types: Vec<String>,
    pub access_token_expires_in: u64,
    pub refresh_token_reuse_interval: u64,
    pub allow_dynamic_client_registration: bool,
    pub allow_unauthenticated_client_registration: bool,
    pub store_tokens: StoredTokenForm,
    pub register_window_seconds: u64,
    pub register_max_requests: u32,
}

impl McpOAuthPluginConfig {
    pub fn new(config: &McpOAuthConfig) -> Self {
        Self {
            resource: config.resource.clone(),
            scopes: MCP_SCOPES.iter().map(|s| s.to_string()).collect(),
            grant_types: GRANT_TYPES.iter().map(|s| s.to_string()).collect(),
            access_token_expires_in: ACCESS_TOKEN_EXPIRES_IN_SECONDS,
            refresh_token_reuse_interval: REFRESH_TOKEN_REUSE_INTERVAL_SECONDS,
            allow_dynamic_client_registration: true,
            allow_unauthenticated_client_registration: true,
            store_tokens: StoredTokenForm::Hashed,
            register_window_seconds: REGISTER_RATE_LIMIT.window_seconds,
            register_max_requests: REGISTER_RATE_LIMIT.max_requests,
        }
    }
}

/// Resource/issuer/consent-page triple (TS `McpOAuthConfig`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthConfig {
    pub resource: String,
    pub issuer: String,
    pub consent_page: String,
}

struct ParsedOrigin {
    scheme: String,
    authority: String,
    host: String,
}

/// Minimal `scheme://authority` split (no `url` crate in this crate): strips
/// userinfo and port from the host, keeps IPv6 brackets.
fn parse_origin(url: &str) -> Option<ParsedOrigin> {
    let (scheme, rest) = url.split_once("://")?;
    if scheme.is_empty() || rest.is_empty() {
        return None;
    }
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(end) = hostport.strip_prefix('[').and_then(|_| hostport.find(']')) {
        &hostport[..=end]
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    };
    if host.is_empty() {
        return None;
    }
    Some(ParsedOrigin {
        scheme: scheme.to_ascii_lowercase(),
        authority: authority.to_string(),
        host: host.to_ascii_lowercase(),
    })
}

/// TS `secureOrigin`: HTTPS anywhere, or HTTP on a loopback host only.
fn is_secure_parsed(origin: &ParsedOrigin) -> bool {
    origin.scheme == "https"
        || (origin.scheme == "http"
            && ["localhost", "127.0.0.1", "[::1]"].contains(&origin.host.as_str()))
}

/// Port of `mcpOAuthConfig`: resource and consent page sit on the web origin,
/// the issuer is the auth origin (path stripped). `None` when either origin
/// is not secure (plain HTTP off-loopback, or unparseable).
pub fn mcp_oauth_config(web_origin: &str, auth_origin: &str) -> Option<McpOAuthConfig> {
    let web = parse_origin(web_origin)?;
    let auth = parse_origin(auth_origin)?;
    if !is_secure_parsed(&web) || !is_secure_parsed(&auth) {
        return None;
    }
    let web_origin_str = format!("{}://{}", web.scheme, web.authority);
    Some(McpOAuthConfig {
        resource: format!("{web_origin_str}{BOT_MCP_PATH}"),
        issuer: format!("{}://{}", auth.scheme, auth.authority),
        consent_page: format!("{web_origin_str}{BOT_MCP_CONSENT_PATH}"),
    })
}

/// An accepted MCP grant (TS `McpOAuthGrant`; the `stillActive` re-check is a
/// session/consent lookup done by the caller, as in TS).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpOAuthGrant {
    pub user_id: String,
    pub email: String,
    pub client_id: String,
}

/// The one denial an MCP route returns (TS `denied()`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("MCP sign-in required")]
pub struct McpAccessDenied {
    pub code: &'static str,
}

impl Default for McpAccessDenied {
    fn default() -> Self {
        Self {
            code: "UNAUTHORIZED",
        }
    }
}

/// Claims extracted from a verified MCP access token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpAccessTokenClaims {
    pub user_id: String,
    pub client_id: String,
    pub session_id: String,
    pub consent_id: String,
    pub expires_at: i64,
}

fn claim_string<'a>(claims: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    claims
        .get(name)
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
}

fn audience_matches(claims: &serde_json::Value, resource: &str) -> bool {
    match claims.get("aud") {
        Some(serde_json::Value::String(aud)) => aud == resource,
        Some(serde_json::Value::Array(auds)) => auds.iter().any(|a| a.as_str() == Some(resource)),
        _ => false,
    }
}

fn scope_includes(claims: &serde_json::Value, scope: &str) -> bool {
    match claims.get("scope") {
        Some(serde_json::Value::String(s)) => s.split_whitespace().any(|x| x == scope),
        Some(serde_json::Value::Array(scopes)) => scopes.iter().any(|x| x.as_str() == Some(scope)),
        _ => false,
    }
}

/// Pure port of the claim checks in `verifyAccessTokenRequest` wiring:
/// `typ` must be `at+jwt`, audience/issuer must match the config, the
/// `mcp:use` scope must be present, and `exp`, `sub`, `azp`, `sid` plus the
/// consent claim must all be present (expiry checked against injected
/// `now_seconds`). Signature/JWKS verification happens before this step.
pub fn validate_access_token_claims(
    claims: &serde_json::Value,
    typ: Option<&str>,
    config: &McpOAuthConfig,
    now_seconds: i64,
) -> Result<McpAccessTokenClaims, McpAccessDenied> {
    let denied = McpAccessDenied::default();
    if typ != Some(ACCESS_TOKEN_TYP) {
        return Err(denied);
    }
    if claims.get("iss").and_then(serde_json::Value::as_str) != Some(config.issuer.as_str()) {
        return Err(denied);
    }
    if !audience_matches(claims, &config.resource) {
        return Err(denied);
    }
    if !scope_includes(claims, MCP_SCOPE) {
        return Err(denied);
    }
    let exp = claims
        .get("exp")
        .and_then(serde_json::Value::as_i64)
        .ok_or(denied)?;
    if exp <= now_seconds {
        return Err(denied);
    }
    // One `?` per required claim keeps the presence/type checks explicit.
    let sub = claim_string(claims, "sub").ok_or(denied)?;
    let azp = claim_string(claims, "azp").ok_or(denied)?;
    let sid = claim_string(claims, "sid").ok_or(denied)?;
    let consent = claim_string(claims, CONSENT_CLAIM).ok_or(denied)?;
    Ok(McpAccessTokenClaims {
        user_id: sub.to_string(),
        client_id: azp.to_string(),
        session_id: sid.to_string(),
        consent_id: consent.to_string(),
        expires_at: exp,
    })
}

/// DPoP proof shape (jti replay id, method/URL binding, issued-at seconds).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DpopProof {
    pub jti: String,
    pub htm: String,
    pub htu: String,
    pub iat: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DpopError {
    #[error("DPoP proof method/URL does not match the request")]
    BindingMismatch,
    #[error("DPoP proof jti already seen (replay)")]
    Replay,
}

/// Default replay window for the in-memory DPoP store shape (5 min); the
/// Postgres-backed store in the db slice keys off the same jti contract.
pub const DPOP_REPLAY_WINDOW_MS: i64 = 5 * 60 * 1000;

/// In-memory DPoP replay cache: a `jti` seen within the window rejects a
/// second presentation; entries age out of the window (clock-injected).
#[derive(Clone, Debug)]
pub struct DpopReplayCache {
    seen: HashMap<String, i64>,
    window_ms: i64,
}

impl DpopReplayCache {
    pub fn new(window_ms: i64) -> Self {
        Self {
            seen: HashMap::new(),
            window_ms: window_ms.max(1),
        }
    }

    pub fn with_default_window() -> Self {
        Self::new(DPOP_REPLAY_WINDOW_MS)
    }

    /// Binds the proof to this request (`htm`/`htu`) and records its `jti`.
    pub fn check_and_record(
        &mut self,
        proof: &DpopProof,
        method: &str,
        url: &str,
        now_ms: i64,
    ) -> Result<(), DpopError> {
        if proof.htm != method || proof.htu != url {
            return Err(DpopError::BindingMismatch);
        }
        self.prune(now_ms);
        if self.seen.contains_key(&proof.jti) {
            return Err(DpopError::Replay);
        }
        self.seen.insert(proof.jti.clone(), now_ms);
        Ok(())
    }

    pub fn prune(&mut self, now_ms: i64) {
        let cutoff = now_ms.saturating_sub(self.window_ms);
        self.seen.retain(|_, ts| *ts > cutoff);
    }

    pub fn tracked_jtis(&self) -> usize {
        self.seen.len()
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Rate-limit row key for one (user, client) pair (TS
/// `mcp:<sha256(JSON [userId, clientId])>`), shared across API instances
/// because it survives token refresh.
pub fn mcp_rate_limit_key(user_id: &str, client_id: &str) -> String {
    let serialized = serde_json::to_string(&[user_id, client_id]).unwrap_or_default();
    format!(
        "mcp:{}",
        hex_lower(&sha2::Sha256::digest(serialized.as_bytes()))
    )
}

/// Retry-after math of the fixed-window MCP limiter (TS `mcpRequestRetryAfter`):
/// 0 when the upsert was allowed, else whole seconds until the current
/// window ends (rounded up). The SQL upsert itself lives in the db slice.
pub fn mcp_fixed_window_retry_after_seconds(
    now_ms: i64,
    time_window_ms: i64,
    allowed: bool,
) -> i64 {
    if allowed {
        return 0;
    }
    let window = time_window_ms.max(1);
    let window_start = (now_ms.div_euclid(window)) * window;
    let remaining_ms = window_start + window - now_ms;
    // Ceil division for non-negative values (milliseconds left in the window).
    (remaining_ms + 999) / 1_000
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> McpOAuthConfig {
        mcp_oauth_config("https://app.rakazo.test", "https://api.rakazo.test").unwrap()
    }

    fn good_claims() -> serde_json::Value {
        json!({
            "iss": "https://api.rakazo.test",
            "aud": "https://app.rakazo.test/api/mcp",
            "scope": "mcp:use offline_access",
            "exp": 2_000,
            "sub": "user-1",
            "azp": "client-1",
            "sid": "session-1",
            "rakazo_mcp_consent": "consent-1"
        })
    }

    #[test]
    fn scopes_and_lifetimes_match_ts() {
        assert_eq!(MCP_SCOPE, "mcp:use");
        assert!(MCP_SCOPES.contains(&"offline_access"));
        assert_eq!(ACCESS_TOKEN_EXPIRES_IN_SECONDS, 300);
        assert_eq!(REFRESH_TOKEN_REUSE_INTERVAL_SECONDS, 0);
        assert_eq!(GRANT_TYPES, ["authorization_code", "refresh_token"]);
        assert_eq!(REGISTER_RATE_LIMIT.window_seconds, 900);
        assert_eq!(REGISTER_RATE_LIMIT.max_requests, 15);
        assert_eq!(CLIENT_RETENTION_MS, 2_592_000_000);
        assert_eq!(CLIENT_PRUNE_LIMIT, 100);
        assert_eq!(CONSENT_CLAIM, "rakazo_mcp_consent");
    }

    #[test]
    fn plugin_config_carries_the_static_options() {
        let plugin = McpOAuthPluginConfig::new(&config());
        assert_eq!(plugin.resource, "https://app.rakazo.test/api/mcp");
        assert_eq!(plugin.scopes, ["mcp:use", "offline_access"]);
        assert_eq!(plugin.access_token_expires_in, 300);
        assert_eq!(plugin.refresh_token_reuse_interval, 0);
        assert!(plugin.allow_dynamic_client_registration);
        assert!(plugin.allow_unauthenticated_client_registration);
        assert_eq!(plugin.store_tokens, StoredTokenForm::Hashed);
        assert_eq!(plugin.register_window_seconds, 900);
        assert_eq!(plugin.register_max_requests, 15);
    }

    #[test]
    fn config_builds_resource_issuer_and_consent_page() {
        let cfg = config();
        assert_eq!(cfg.resource, "https://app.rakazo.test/api/mcp");
        assert_eq!(cfg.issuer, "https://api.rakazo.test");
        assert_eq!(cfg.consent_page, "https://app.rakazo.test/mcp/connect");
        // Issuer path is stripped (TS `.origin`).
        let cfg2 = mcp_oauth_config("https://app.test/", "https://api.test/auth").unwrap();
        assert_eq!(cfg2.issuer, "https://api.test");
        assert_eq!(
            cfg2.resource,
            "https://api.test/api/mcp".replace("api.test", "app.test")
        );
    }

    #[test]
    fn config_requires_secure_origins() {
        assert!(mcp_oauth_config("http://localhost:3100", "http://127.0.0.1:3100").is_some());
        assert!(mcp_oauth_config("http://[::1]:3100", "https://api.test").is_some());
        assert!(mcp_oauth_config("http://app.example.test", "https://api.test").is_none());
        assert!(mcp_oauth_config("https://app.test", "http://api.example.test").is_none());
        assert!(mcp_oauth_config("not a url", "https://api.test").is_none());
        assert!(mcp_oauth_config("", "https://api.test").is_none());
    }

    #[test]
    fn endpoint_allow_list_matches_ts() {
        for path in MCP_OAUTH_ENDPOINTS {
            assert!(is_mcp_oauth_endpoint(path), "{path}");
        }
        assert!(!is_mcp_oauth_endpoint("/oauth2/unknown"));
        assert!(!is_mcp_oauth_endpoint("/admin/oauth2/token"));
        assert!(!is_mcp_oauth_endpoint("/api/mcp"));
        assert!(!is_mcp_oauth_endpoint("/oauth2/token/extra"));
    }

    #[test]
    fn registration_forbidden_metadata_fields() {
        assert!(!registration_metadata_forbidden(false, false));
        assert!(registration_metadata_forbidden(true, false));
        assert!(registration_metadata_forbidden(false, true));
        assert!(registration_metadata_forbidden(true, true));
    }

    #[test]
    fn valid_claims_extract_the_grant_ids() {
        let claims =
            validate_access_token_claims(&good_claims(), Some("at+jwt"), &config(), 1_000).unwrap();
        assert_eq!(claims.user_id, "user-1");
        assert_eq!(claims.client_id, "client-1");
        assert_eq!(claims.session_id, "session-1");
        assert_eq!(claims.consent_id, "consent-1");
        assert_eq!(claims.expires_at, 2_000);
        // Array-form aud and scope are accepted too.
        let mut v = good_claims();
        v["aud"] = json!(["https://app.rakazo.test/api/mcp"]);
        v["scope"] = json!(["offline_access", "mcp:use"]);
        assert!(validate_access_token_claims(&v, Some("at+jwt"), &config(), 1_000).is_ok());
    }

    #[test]
    fn every_required_claim_is_enforced() {
        for missing in ["exp", "sub", "azp", "sid", "rakazo_mcp_consent"] {
            let mut v = good_claims();
            v.as_object_mut().unwrap().remove(missing);
            let err = validate_access_token_claims(&v, Some("at+jwt"), &config(), 1_000)
                .expect_err(missing);
            assert_eq!(err.code, "UNAUTHORIZED");
            assert_eq!(err.to_string(), "MCP sign-in required");
        }
    }

    #[test]
    fn wrong_typ_issuer_audience_scope_or_expiry_is_denied() {
        let cfg = config();
        assert!(validate_access_token_claims(&good_claims(), Some("JWT"), &cfg, 1_000).is_err());
        assert!(validate_access_token_claims(&good_claims(), None, &cfg, 1_000).is_err());
        let mut v = good_claims();
        v["iss"] = json!("https://evil.test");
        assert!(validate_access_token_claims(&v, Some("at+jwt"), &cfg, 1_000).is_err());
        let mut v = good_claims();
        v["aud"] = json!("https://app.rakazo.test/other");
        assert!(validate_access_token_claims(&v, Some("at+jwt"), &cfg, 1_000).is_err());
        let mut v = good_claims();
        v["scope"] = json!("offline_access");
        assert!(validate_access_token_claims(&v, Some("at+jwt"), &cfg, 1_000).is_err());
        // exp == now is already expired.
        assert!(validate_access_token_claims(&good_claims(), Some("at+jwt"), &cfg, 2_000).is_err());
        assert!(validate_access_token_claims(&good_claims(), Some("at+jwt"), &cfg, 1_999).is_ok());
    }

    fn proof(jti: &str) -> DpopProof {
        DpopProof {
            jti: jti.into(),
            htm: "POST".into(),
            htu: "https://app.rakazo.test/api/mcp".into(),
            iat: 1_000,
        }
    }

    #[test]
    fn dpop_replay_is_rejected_within_the_window_only() {
        let mut cache = DpopReplayCache::new(60_000);
        let url = "https://app.rakazo.test/api/mcp";
        assert!(
            cache
                .check_and_record(&proof("j1"), "POST", url, 10_000)
                .is_ok()
        );
        assert_eq!(
            cache.check_and_record(&proof("j1"), "POST", url, 11_000),
            Err(DpopError::Replay)
        );
        assert!(
            cache
                .check_and_record(&proof("j2"), "POST", url, 11_000)
                .is_ok()
        );
        // After the window the same jti is fresh again.
        assert!(
            cache
                .check_and_record(&proof("j1"), "POST", url, 70_001)
                .is_ok()
        );
    }

    #[test]
    fn dpop_binding_mismatch_is_rejected_without_consuming_jti() {
        let mut cache = DpopReplayCache::with_default_window();
        let url = "https://app.rakazo.test/api/mcp";
        assert_eq!(
            cache.check_and_record(&proof("j1"), "GET", url, 0),
            Err(DpopError::BindingMismatch)
        );
        assert_eq!(
            cache.check_and_record(&proof("j1"), "POST", "https://evil.test/", 0),
            Err(DpopError::BindingMismatch)
        );
        assert!(cache.check_and_record(&proof("j1"), "POST", url, 0).is_ok());
        assert_eq!(cache.tracked_jtis(), 1);
    }

    #[test]
    fn fixed_window_retry_after_matches_ts_math() {
        // Window 60_000 ms: at 61_500 the window started at 60_000, 58_500 ms remain -> 59 s (ceil).
        assert_eq!(
            mcp_fixed_window_retry_after_seconds(61_500, 60_000, false),
            59
        );
        assert_eq!(
            mcp_fixed_window_retry_after_seconds(60_001, 60_000, false),
            60
        );
        assert_eq!(
            mcp_fixed_window_retry_after_seconds(119_999, 60_000, false),
            1
        );
        assert_eq!(
            mcp_fixed_window_retry_after_seconds(61_500, 60_000, true),
            0
        );
    }

    #[test]
    fn rate_limit_key_is_stable_prefixed_and_pair_specific() {
        let key = mcp_rate_limit_key("user-1", "client-1");
        assert_eq!(key, mcp_rate_limit_key("user-1", "client-1"));
        assert_ne!(key, mcp_rate_limit_key("user-1", "client-2"));
        assert_ne!(key, mcp_rate_limit_key("user-2", "client-1"));
        assert!(key.starts_with("mcp:"));
        assert_eq!(key.len(), 4 + 64);
        // Independent recomputation of the TS derivation.
        use sha2::Digest as _;
        let expected = format!(
            "mcp:{}",
            sha2::Sha256::digest(br#"["user-1","client-1"]"#)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        assert_eq!(key, expected);
    }
}
