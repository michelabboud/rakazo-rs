//! Feature configuration (CON-29 K0): resource, issuer and consent
//! page from the web and sign-in origins, off unless both are secure.

use rakazo_auth::mcp_oauth::{McpOAuthConfig, mcp_oauth_config};
use rakazo_auth::oauth_tokens::ts_oauth_secret_from_env;

use crate::browser_egress_routes::web_origin_from_env;

/// Everything `McpOAuth::from_process` resolves: the config triple,
/// the sign-in secret, and the endpoint base URL (trailing slashes
/// trimmed, as the library joins paths onto it).
pub struct ResolvedConfig {
    pub config: McpOAuthConfig,
    pub secret: String,
    pub base_url: String,
}

/// Resolve from the process environment and the sign-in base URL.
/// `None` (feature off) when either origin is insecure or the
/// sign-in secret is unset.
pub fn resolve(auth_base_url: &str) -> Option<ResolvedConfig> {
    let config = mcp_oauth_config(&web_origin_from_env(), auth_base_url)?;
    let secret = ts_oauth_secret_from_env(|key| std::env::var(key).ok())?;
    // Endpoint base: the sign-in origin plus the auth mount path
    // (already present when the configured URL carries it).
    let trimmed = auth_base_url.trim_end_matches('/');
    let base_url = if trimmed.ends_with("/api/auth") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/api/auth")
    };
    Some(ResolvedConfig {
        config,
        secret,
        base_url,
    })
}
