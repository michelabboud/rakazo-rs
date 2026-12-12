//! Bounded HTTP plumbing for `capabilities.pluginPreview`: the GitHub text
//! reader (the TypeScript `readPublicPluginText` seam), remote endpoint
//! safety checks, and OAuth requirement inspection.
//!
//! Deviations from the TypeScript original, kept bounded:
//! - The reader follows redirects itself (5 hops, HTTPS only) instead of the
//!   DNS-pinned `fetchSafeWebText`; byte caps and the GitHub token scoping
//!   match. Repository content is parsed, never executed.
//! - Endpoint safety resolves the host and refuses private/loopback/
//!   link-local addresses (link-local always refused) instead of connecting
//!   to pinned addresses; previews only fetch discovery documents.
//! - OAuth discovery reimplements RFC 9728/8414 lookup against the MCP SDK
//!   behavior, with a 5 second total budget and no default OAuth clients.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::time::Duration;

use futures_util::StreamExt;
use rakazo_adapters::plugin_preview::PluginTextReader;

const MAX_REDIRECTS: usize = 5;
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_MAX_BYTES: usize = 256 * 1024;

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(READ_TIMEOUT)
        .user_agent("rakazo-api")
        .build()
        .unwrap_or_default()
}

/// Whether a deployment may use private MCP endpoints (the TypeScript
/// `MCP_ALLOW_PRIVATE_ENDPOINT` escape).
fn allow_private_endpoint() -> bool {
    std::env::var("MCP_ALLOW_PRIVATE_ENDPOINT")
        .is_ok_and(|v| v == "true")
}

fn plugin_github_token() -> Option<String> {
    std::env::var("PLUGIN_GITHUB_TOKEN")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// The production PluginTextReader: bounded, HTTPS-only, redirect-limited.
pub struct HttpPluginReader {
    client: reqwest::Client,
    token: Option<String>,
}

impl HttpPluginReader {
    pub fn new() -> Self {
        Self {
            client: http_client(),
            token: plugin_github_token(),
        }
    }
}

impl Default for HttpPluginReader {
    fn default() -> Self {
        Self::new()
    }
}

impl PluginTextReader for HttpPluginReader {
    fn read<'a>(
        &'a self,
        url: String,
        max_bytes: usize,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + 'a>> {
        Box::pin(async move {
            let mut current = url;
            for _ in 0..=MAX_REDIRECTS {
                let parsed =
                    reqwest::Url::parse(&current).map_err(|_| "Invalid plugin URL".to_string())?;
                if parsed.scheme() != "https" {
                    return Err("Plugin fetches must use HTTPS".to_string());
                }
                let mut request = self.client.get(parsed.clone());
                // The operator token goes to the GitHub API only.
                if parsed.origin().ascii_serialization() == "https://api.github.com"
                    && let Some(token) = &self.token
                {
                    request = request.bearer_auth(token);
                }
                let response = request
                    .send()
                    .await
                    .map_err(|e| format!("Plugin fetch failed: {e}"))?;
                let status = response.status();
                if status.is_redirection() {
                    let Some(location) = response.headers().get(reqwest::header::LOCATION) else {
                        return Err(format!("HTTP {}", status.as_u16()));
                    };
                    let location = location.to_str().map_err(|_| "Invalid redirect".to_string())?;
                    current = parsed
                        .join(location)
                        .map_err(|_| "Invalid redirect".to_string())?
                        .to_string();
                    continue;
                }
                if !status.is_success() {
                    return Err(format!("HTTP {}", status.as_u16()));
                }
                let mut stream = response.bytes_stream();
                let mut body: Vec<u8> = Vec::new();
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| format!("Plugin fetch failed: {e}"))?;
                    if body.len() + chunk.len() > max_bytes {
                        return Err("Plugin file is too large".to_string());
                    }
                    body.extend_from_slice(&chunk);
                }
                return String::from_utf8(body)
                    .map_err(|_| "Plugin file is not valid UTF-8".to_string());
            }
            Err("Plugin fetch redirected too many times".to_string())
        })
    }
}

fn is_private_or_reserved(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 100 && (v4.octets()[1] & 0xc0) == 0x40
                || v4.octets()[0] == 192 && v4.octets()[1] == 0 && v4.octets()[2] == 0
                || v4.octets()[0] == 198 && (v4.octets()[1] & 0xfe) == 18
                || v4.octets()[0] >= 224
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_unique_local()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xffc0) == 0xfe80
                || v6.to_ipv4_mapped().is_some_and(|v4| is_private_or_reserved(IpAddr::V4(v4)))
        }
    }
}

fn is_always_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => (v6.segments()[0] & 0xffc0) == 0xfe80,
    }
}

fn is_metadata_host(hostname: &str) -> bool {
    let host = hostname.to_lowercase();
    host == "metadata.google.internal"
        || host == "metadata"
        || host == "169.254.169.254"
        || host == "fd00:ec2::254"
}

/// Refuses endpoints this deployment would never fetch discovery from:
/// non-HTTPS (unless private endpoints are allowed), credentials, fragments,
/// metadata hosts, and hosts resolving to private addresses.
pub async fn assert_remote_endpoint_public(endpoint: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| "Connector URL is invalid".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("Connector URL must use HTTPS".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Connector URL must not contain credentials".to_string());
    }
    if url.fragment().is_some() {
        return Err("Connector URL must not contain a fragment".to_string());
    }
    let hostname = url.host_str().unwrap_or_default().to_string();
    if is_metadata_host(&hostname) {
        return Err("Connector URL targets a private host".to_string());
    }
    let allow_private = allow_private_endpoint();
    if url.scheme() == "http" && !allow_private {
        return Err("Connector URL must use HTTPS".to_string());
    }
    let addresses: Vec<IpAddr> = if let Ok(ip) = hostname.parse::<IpAddr>() {
        vec![ip]
    } else {
        let port = url.port_or_known_default().unwrap_or(443);
        match tokio::net::lookup_host((hostname.as_str(), port)).await {
            Ok(iter) => iter.map(|a| a.ip()).collect(),
            Err(e) => return Err(format!("Connector URL host could not be found: {e}")),
        }
    };
    if addresses.is_empty() {
        return Err("Connector URL host could not be found".to_string());
    }
    for ip in &addresses {
        if is_always_blocked(*ip) {
            return Err("Connector URL targets a private host".to_string());
        }
        if !allow_private && is_private_or_reserved(*ip) {
            return Err("Connector URL targets a private host".to_string());
        }
    }
    // Loopback literals stay refused even with the escape off for http URLs
    // the TypeScript allows only over http with the setting on; the generic
    // private check above already covers the default path.
    let _ = (Ipv4Addr::LOCALHOST, Ipv6Addr::LOCALHOST);
    Ok(())
}

async fn fetch_discovery_json(
    client: &reqwest::Client,
    url: &reqwest::Url,
) -> Option<serde_json::Value> {
    assert_remote_endpoint_public(url.as_str()).await.ok()?;
    let response = client.get(url.clone()).send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut stream = response.bytes_stream();
    let mut body: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.ok()?;
        if body.len() + chunk.len() > DISCOVERY_MAX_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).ok()
}

fn well_known_candidates(base: &reqwest::Url, well_known: &str) -> Vec<reqwest::Url> {
    // RFC 9728/8414: insert the well-known segment between host and path,
    // progressively stripping path segments, ending with the bare form.
    let mut candidates = Vec::new();
    let path = base.path().trim_end_matches('/');
    let mut current = path.to_string();
    loop {
        let text = format!(
            "{}{well_known}{current}",
            base.origin().ascii_serialization()
        );
        if let Ok(u) = reqwest::Url::parse(&text) {
            candidates.push(u);
        }
        match current.rfind('/') {
            Some(0) | None => break,
            Some(idx) => current.truncate(idx),
        }
        if current.is_empty() {
            break;
        }
    }
    candidates
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthInspection {
    pub oauth_client_required: bool,
    pub authorization_server: Option<String>,
}

/// Bounded port of the TypeScript `inspectOAuthRequirements` (no default
/// OAuth clients in this port). Any failure reports `none`.
pub async fn inspect_oauth_requirements(endpoint: &str) -> OAuthInspection {
    let Ok(server_url) = reqwest::Url::parse(endpoint) else {
        return OAuthInspection::default();
    };
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(INSPECT_TIMEOUT)
        .user_agent("rakazo-api")
        .build()
        .unwrap_or_default();
    let inspect = async {
        let mut advertised: Option<String> = None;
        for candidate in well_known_candidates(&server_url, "/.well-known/oauth-protected-resource") {
            if let Some(doc) = fetch_discovery_json(&client, &candidate).await
                && let Some(servers) = doc
                    .get("authorization_servers")
                    .and_then(|v| v.as_array())
                && let Some(first) = servers.first().and_then(|v| v.as_str())
                && reqwest::Url::parse(first).is_ok()
            {
                advertised = Some(first.to_string());
                break;
            }
        }
        let Some(advertised) = advertised else {
            return OAuthInspection::default();
        };
        let Ok(as_url) = reqwest::Url::parse(&advertised) else {
            return OAuthInspection::default();
        };
        let mut metadata: Option<serde_json::Value> = None;
        for well_known in [
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
        ] {
            for candidate in well_known_candidates(&as_url, well_known) {
                if let Some(doc) = fetch_discovery_json(&client, &candidate).await {
                    metadata = Some(doc);
                    break;
                }
            }
            if metadata.is_some() {
                break;
            }
        }
        let Some(metadata) = metadata else {
            return OAuthInspection {
                oauth_client_required: false,
                authorization_server: Some(advertised),
            };
        };
        let registration_endpoint = metadata
            .get("registration_endpoint")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty());
        let advertised_methods: Vec<String> = metadata
            .get("token_endpoint_auth_methods_supported")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        const REGISTRATION_AUTH_METHODS: [&str; 3] =
            ["none", "client_secret_post", "client_secret_basic"];
        let unsupported_auth_methods = !advertised_methods.is_empty()
            && !advertised_methods
                .iter()
                .any(|m| REGISTRATION_AUTH_METHODS.contains(&m.as_str()));
        OAuthInspection {
            oauth_client_required: registration_endpoint.is_none() || unsupported_auth_methods,
            authorization_server: Some(advertised),
        }
    };
    tokio::time::timeout(INSPECT_TIMEOUT, inspect)
        .await
        .unwrap_or_else(|_| OAuthInspection::default())
}
