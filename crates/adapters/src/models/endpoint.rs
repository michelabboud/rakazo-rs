//! Which model-server addresses a deployment may reach, and the refusals.
//!
//! TS sources: `models/endpoints/openai-compatible-url.ts` (URL policy),
//! `packages/contracts/src/clients/network-host.ts` (host classification),
//! and `normalizeOpenAiCompatibleBaseUrl` from contracts
//! `models/openai-compatible-ui.ts`. Pure functions only; the transport
//! that enforces them lives in `endpoint_transport.rs`.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;

use super::allowlist::ProviderAllowlist;

/// A refusal whose text may be shown to the member. Never carries secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionSetupError(pub Cow<'static, str>);

impl ConnectionSetupError {
    pub fn new(message: impl Into<Cow<'static, str>>) -> ConnectionSetupError {
        ConnectionSetupError(message.into())
    }

    pub fn message(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ConnectionSetupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConnectionSetupError {}

/// Private model endpoints need this operator setting.
pub const PRIVATE_MODEL_ENDPOINT_MESSAGE: &str =
    "Private model endpoints need MCP_ALLOW_PRIVATE_ENDPOINT=true on the API and worker.";

/// The value of `MCP_ALLOW_PRIVATE_ENDPOINT` that opens private endpoints.
pub const MCP_ALLOW_PRIVATE_ENDPOINT: &str = "MCP_ALLOW_PRIVATE_ENDPOINT";

/// Who may reach which model endpoints. `allow_private` comes from
/// operator configuration; the rest from the environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointPolicy {
    pub allow_private: bool,
    pub allow_public: bool,
    /// Normalized host names treated as private (`RAKAZO_OPENAI_COMPAT_PRIVATE_HOSTS`).
    pub private_hosts: HashSet<String>,
    /// `RAKAZO_LOOPBACK_HOST`: loopback URLs are rewritten to this host.
    pub loopback_host: Option<String>,
    /// Hosts of the endpoint presets still offered (public-host exemption).
    pub preset_hosts: HashSet<String>,
}

impl EndpointPolicy {
    /// Read the operator settings from environment values. `allow_private`
    /// is the already-parsed `MCP_ALLOW_PRIVATE_ENDPOINT` switch; an
    /// unparsable public flag is a refusal, not a silent default.
    pub fn from_env(
        allow_private: bool,
        allow_public_raw: Option<&str>,
        private_hosts_raw: Option<&str>,
        loopback_host_raw: Option<&str>,
        allow: &ProviderAllowlist,
    ) -> Result<EndpointPolicy, ConnectionSetupError> {
        let allow_public = parse_env_flag("RAKAZO_OPENAI_COMPAT_ALLOW_PUBLIC", allow_public_raw, true)?;
        let private_hosts = private_hosts_raw
            .unwrap_or("")
            .split(',')
            .map(|entry| normalize_host(entry.trim()))
            .filter(|entry| !entry.is_empty())
            .collect();
        let loopback_host = loopback_host_raw
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned);
        Ok(EndpointPolicy {
            allow_private,
            allow_public,
            private_hosts,
            loopback_host,
            preset_hosts: preset_hosts_for(allow),
        })
    }

    /// The policy from the process environment.
    pub fn from_process_env(
        allow_private: bool,
        allow: &ProviderAllowlist,
    ) -> Result<EndpointPolicy, ConnectionSetupError> {
        let read = |name: &str| std::env::var(name).ok();
        Self::from_env(
            allow_private,
            read("RAKAZO_OPENAI_COMPAT_ALLOW_PUBLIC").as_deref(),
            read("RAKAZO_OPENAI_COMPAT_PRIVATE_HOSTS").as_deref(),
            read("RAKAZO_LOOPBACK_HOST").as_deref(),
            allow,
        )
    }
}

/// `true`/`1` and `false`/`0` (case-insensitive); anything else refuses.
pub fn parse_env_flag(
    name: &str,
    value: Option<&str>,
    default: bool,
) -> Result<bool, ConnectionSetupError> {
    let normalized = value.map(|value| value.trim().to_ascii_lowercase());
    match normalized.as_deref() {
        None | Some("") => Ok(default),
        Some("true") | Some("1") => Ok(true),
        Some("false") | Some("0") => Ok(false),
        Some(_) => Err(ConnectionSetupError::new(format!("{name} must be true or false"))),
    }
}

/// Hosts of the presets a deployment allowlist still offers.
pub fn preset_hosts_for(allow: &ProviderAllowlist) -> HashSet<String> {
    super::allowlist::compatible_endpoint_presets_for(allow)
        .iter()
        .filter_map(|preset| Url::parse(&preset.base_url).ok())
        .filter_map(|url| url.host_str().map(normalize_host))
        .collect()
}

/// Whether `allow_private` is open in an environment map (`== "true"`).
pub fn allow_private_from_env(value: Option<&str>) -> bool {
    value == Some("true")
}

/// Lowercase, unbracketed, without one trailing dot.
pub fn normalize_host(hostname: &str) -> String {
    let canonical = canonical_host(hostname);
    canonical.strip_suffix('.').unwrap_or(&canonical).to_owned()
}

fn canonical_host(hostname: &str) -> String {
    let lowered = hostname.to_ascii_lowercase();
    let lowered = lowered.strip_prefix('[').unwrap_or(&lowered);
    let lowered = lowered.strip_suffix(']').unwrap_or(lowered);
    lowered.to_owned()
}

/// 4 or 6 for an IP literal, 0 for anything else.
pub fn ip_version(host: &str) -> u8 {
    let value = canonical_host(host);
    if parse_ipv4(&value).is_some() {
        return 4;
    }
    if parse_ipv6(&value).is_some() {
        6
    } else {
        0
    }
}

/// The address of an IP-literal host (brackets and zones tolerated).
pub fn ip_literal(host: &str) -> Option<IpAddr> {
    let value = canonical_host(host);
    if let Some(ip) = parse_ipv4(&value) {
        return Some(IpAddr::V4(ip));
    }
    parse_ipv6(&value).map(IpAddr::V6)
}

fn parse_ipv4(value: &str) -> Option<Ipv4Addr> {
    let mut octets = [0u8; 4];
    let mut parts = value.split('.');
    for octet in octets.iter_mut() {
        let part = parts.next()?;
        if part.is_empty() || part.len() > 3 || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        if !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *octet = part.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(Ipv4Addr::from(octets))
}

fn parse_ipv6(value: &str) -> Option<Ipv6Addr> {
    if !value.contains(':') {
        return None;
    }
    let address = match value.find('%') {
        Some(zone) => {
            let zone_id = &value[zone + 1..];
            if zone_id.is_empty()
                || !zone_id.bytes().all(|byte| {
                    byte.is_ascii_digit()
                        || byte.is_ascii_alphabetic()
                        || matches!(byte, b'.' | b'_' | b'~' | b'-')
                })
            {
                return None;
            }
            &value[..zone]
        }
        None => value,
    };
    let halves: Vec<&str> = address.split("::").collect();
    if halves.len() > 2 {
        return None;
    }
    let parse_half = |half: &str, is_last: bool| -> Option<Vec<u16>> {
        if half.is_empty() {
            return Some(Vec::new());
        }
        let parts: Vec<&str> = half.split(':').collect();
        let count = parts.len();
        let mut groups: Vec<u16> = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            if is_last && index == count - 1 && part.contains('.') {
                let v4 = parse_ipv4(part)?;
                let number = u32::from(v4);
                groups.push((number >> 16) as u16);
                groups.push((number & 0xffff) as u16);
            } else {
                if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                groups.push(u16::from_str_radix(part, 16).ok()?);
            }
        }
        Some(groups)
    };
    let left = parse_half(halves[0], halves.len() == 1)?;
    if halves.len() == 1 {
        if left.len() != 8 {
            return None;
        }
        let mut out = [0u16; 8];
        out.copy_from_slice(&left);
        return Some(Ipv6Addr::from(out));
    }
    let right = parse_half(halves[1], true)?;
    if left.len() + right.len() > 7 {
        return None;
    }
    let mut out = [0u16; 8];
    out[..left.len()].copy_from_slice(&left);
    out[8 - right.len()..].copy_from_slice(&right);
    Some(Ipv6Addr::from(out))
}

fn segments(ip: &Ipv6Addr) -> [u16; 8] {
    ip.segments()
}

fn mapped_ipv4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    let parts = segments(ip);
    if parts[..5].iter().all(|part| *part == 0) && parts[5] == 0xffff {
        Some(Ipv4Addr::from((u32::from(parts[6]) << 16) | u32::from(parts[7])))
    } else {
        None
    }
}

fn embedded_ipv4(ip: &Ipv6Addr) -> Option<Ipv4Addr> {
    if let Some(mapped) = mapped_ipv4(ip) {
        return Some(mapped);
    }
    let parts = segments(ip);
    if parts[..6].iter().all(|part| *part == 0) {
        return Some(Ipv4Addr::from((u32::from(parts[6]) << 16) | u32::from(parts[7])));
    }
    if parts[0] == 0x64 && parts[1] == 0xff9b && parts[2..6].iter().all(|part| *part == 0) {
        return Some(Ipv4Addr::from((u32::from(parts[6]) << 16) | u32::from(parts[7])));
    }
    if parts[0] == 0x2002 {
        return Some(Ipv4Addr::from((u32::from(parts[1]) << 16) | u32::from(parts[2])));
    }
    None
}

fn in_ipv4_ranges(ip: Ipv4Addr, ranges: &[(Ipv4Addr, u32)]) -> bool {
    ranges.iter().any(|&(network, prefix)| {
        let shift = u32::BITS - prefix;
        u32::from(ip) >> shift == u32::from(network) >> shift
    })
}

/// IPv4 ranges that are not globally reachable unicast (TS list; the
/// documentation ranges are deliberately public here).
const NON_PUBLIC_IPV4: &[(Ipv4Addr, u32)] = &[
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 0, 0, 0), 24),
    (Ipv4Addr::new(192, 88, 99, 0), 24),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 18, 0, 0), 15),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
];

const CLOUD_METADATA_IPV4: [Ipv4Addr; 3] = [
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
    Ipv4Addr::new(100, 100, 100, 200),
];

const AWS_IMDS_IPV6: [u16; 8] = [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254];

/// Whether an address is a cloud metadata endpoint (any embedded form).
pub fn is_cloud_metadata_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => CLOUD_METADATA_IPV4.contains(ip),
        IpAddr::V6(ip) => {
            if segments(ip) == AWS_IMDS_IPV6 {
                return true;
            }
            embedded_ipv4(ip).is_some_and(|embedded| CLOUD_METADATA_IPV4.contains(&embedded))
        }
    }
}

/// Whether a hostname names a cloud metadata service.
pub fn is_cloud_metadata_host(hostname: &str) -> bool {
    let host = normalize_host(hostname);
    if host == "metadata.google.internal" || host == "metadata.goog" {
        return true;
    }
    ip_literal(&host).is_some_and(|ip| is_cloud_metadata_address(&ip))
}

/// 169.254.0.0/16 and fe80::/10, including IPv4 embedded in IPv6.
pub fn is_link_local_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => ip.octets()[..2] == [169, 254],
        IpAddr::V6(ip) => {
            if let Some(embedded) = embedded_ipv4(ip) {
                return embedded.octets()[..2] == [169, 254];
            }
            segments(ip)[0] & 0xffc0 == 0xfe80
        }
    }
}

/// Anything that is not globally reachable unicast. A value that is not
/// an IP literal counts as non-public (the SSRF boundary fails closed).
pub fn is_non_public_address(address: &IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => in_ipv4_ranges(*ip, NON_PUBLIC_IPV4),
        IpAddr::V6(ip) => {
            let parts = segments(ip);
            if parts[..7].iter().all(|part| *part == 0) && parts[7] <= 1 {
                return true;
            }
            if parts[0] >> 8 == 0xff {
                return true;
            }
            if parts[0] & 0xff80 == 0xfe80 {
                return true;
            }
            if parts[0] & 0xfe00 == 0xfc00 {
                return true;
            }
            if parts[0] == 0x64 && parts[1] == 0xff9b && parts[2] == 1 {
                return true;
            }
            if parts[0] == 0x100 && parts[1] == 0 && parts[2] == 0 && parts[3] == 0 {
                return true;
            }
            if parts[0] == 0x2001 && parts[1] < 0x200 {
                return true;
            }
            embedded_ipv4(ip).is_some_and(|embedded| in_ipv4_ranges(embedded, NON_PUBLIC_IPV4))
        }
    }
}

/// `localhost`, `*.localhost`, 127.0.0.0/8, or ::1 (no trailing-dot trust).
pub fn is_loopback_host(hostname: &str) -> bool {
    let host = canonical_host(hostname);
    if host == "localhost" || host.ends_with(".localhost") {
        return true;
    }
    match ip_literal(&host) {
        Some(IpAddr::V4(ip)) => ip.octets()[0] == 127,
        Some(IpAddr::V6(ip)) => {
            if let Some(mapped) = mapped_ipv4(&ip) {
                return mapped.octets()[0] == 127;
            }
            let parts = segments(&ip);
            parts[..7].iter().all(|part| *part == 0) && parts[7] == 1
        }
        None => false,
    }
}

/// Whether a host is private for model endpoints (E2). A metadata host
/// is never private.
pub fn is_private_hostname(hostname: &str, policy: &EndpointPolicy) -> bool {
    let normalized = normalize_host(hostname);
    if is_loopback_host(&normalized)
        || normalized == "host.docker.internal"
        || normalized.ends_with(".local")
    {
        return true;
    }
    if is_cloud_metadata_host(&normalized) {
        return false;
    }
    if let Some(ip) = ip_literal(&normalized) {
        return is_non_public_address(&ip);
    }
    policy.private_hosts.contains(&normalized)
}

fn is_blocked_hostname(hostname: &str) -> bool {
    let normalized = normalize_host(hostname);
    is_cloud_metadata_host(&normalized)
        || ip_literal(&normalized).is_some_and(|ip| is_link_local_address(&ip))
}

/// The normal form of a base URL (TS `normalizeOpenAiCompatibleBaseUrl`).
pub fn normalize_base_url(raw: &str) -> Result<Url, ConnectionSetupError> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|_| {
        ConnectionSetupError::new("Base URL must be an absolute HTTP(S) URL")
    })?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(ConnectionSetupError::new("Base URL must use http or https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConnectionSetupError::new("Base URL must not contain credentials"));
    }
    let origin = url.origin().ascii_serialization();
    let mut path = url.path().trim_end_matches('/').to_owned();
    for suffix in ["chat/completions", "completions", "responses", "models", "embeddings"] {
        let marker = format!("/{suffix}");
        if path.len() >= marker.len() && path.to_ascii_lowercase().ends_with(&marker) {
            path.truncate(path.len() - marker.len());
            break;
        }
    }
    let has_version = path.split('/').any(is_version_segment);
    if !has_version {
        if path.is_empty() {
            path = "/v1".to_owned();
        } else {
            path = format!("{path}/v1");
        }
    }
    Url::parse(&format!("{origin}{path}"))
        .map_err(|_| ConnectionSetupError::new("Base URL must be an absolute HTTP(S) URL"))
}

fn is_version_segment(segment: &str) -> bool {
    let Some(rest) = segment.strip_prefix('v') else {
        return false;
    };
    let digits = rest.chars().take_while(|ch| ch.is_ascii_digit()).count();
    digits > 0 && rest[digits..].chars().all(|ch| ch.is_ascii_lowercase())
}

/// Normalize a base URL, then apply the request-URL rules (E1-E4).
pub fn check_url(raw: &str, policy: &EndpointPolicy) -> Result<Url, ConnectionSetupError> {
    let normalized = normalize_base_url(raw)?;
    assert_request_url(&normalized, policy)?;
    Ok(normalized)
}

/// The request-URL rules alone (E1-E4) on an already-formed URL.
pub fn assert_request_url(url: &Url, policy: &EndpointPolicy) -> Result<(), ConnectionSetupError> {
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(ConnectionSetupError::new("Model server URL must use http or https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ConnectionSetupError::new("Model server URL must not contain credentials"));
    }
    let hostname = url.host_str().unwrap_or("");
    if is_blocked_hostname(hostname) {
        return Err(ConnectionSetupError::new(
            "Base URL targets a blocked metadata or link-local host",
        ));
    }
    if is_private_hostname(hostname, policy) {
        if !policy.allow_private {
            return Err(ConnectionSetupError::new(PRIVATE_MODEL_ENDPOINT_MESSAGE));
        }
        return Ok(());
    }
    let built_in_public_host = url.scheme() == "https"
        && url.port().is_none()
        && policy.preset_hosts.contains(hostname);
    if !policy.allow_public && !built_in_public_host {
        return Err(ConnectionSetupError::new("Public model endpoints are disabled on this server."));
    }
    Ok(())
}

/// A keyed public endpoint must use HTTPS; private HTTP stays allowed.
pub fn require_https(
    url: &Url,
    has_key: bool,
    has_headers: bool,
    policy: &EndpointPolicy,
) -> Result<(), ConnectionSetupError> {
    if !has_key && !has_headers {
        return Ok(());
    }
    if url.scheme() == "https" {
        return Ok(());
    }
    let hostname = url.host_str().unwrap_or("");
    if is_private_hostname(hostname, policy) {
        return Ok(());
    }
    if has_headers {
        Err(ConnectionSetupError::new(
            "OpenAI-compatible endpoints that send an API key or custom headers must use HTTPS. Use an https:// URL, or omit the API key and custom headers on a private HTTP endpoint.",
        ))
    } else {
        Err(ConnectionSetupError::new(
            "OpenAI-compatible endpoints that send an API key must use HTTPS. Use an https:// URL, or omit the API key on a private HTTP endpoint.",
        ))
    }
}

/// Replace a loopback host with the operator's `RAKAZO_LOOPBACK_HOST`.
pub fn loopback_on_host(url: &Url, policy: &EndpointPolicy) -> Url {
    let Some(host) = &policy.loopback_host else {
        return url.clone();
    };
    let hostname = url.host_str().unwrap_or("");
    if !is_loopback_host(&normalize_host(hostname)) {
        return url.clone();
    }
    let mut replaced = url.clone();
    let _ = replaced.set_host(Some(host));
    replaced
}

/// Check the addresses a hostname resolved to, against the name (E7).
pub fn check_addresses(
    url: &Url,
    addresses: &[IpAddr],
    policy: &EndpointPolicy,
) -> Result<(), ConnectionSetupError> {
    let hostname = url.host_str().unwrap_or("");
    let private_hostname = is_private_hostname(hostname, policy);
    if private_hostname && !policy.allow_private {
        return Err(ConnectionSetupError::new(PRIVATE_MODEL_ENDPOINT_MESSAGE));
    }
    if addresses.is_empty() {
        return Err(ConnectionSetupError::new("Model server did not resolve to an address"));
    }
    if addresses.iter().any(is_cloud_metadata_address) {
        return Err(ConnectionSetupError::new(
            "Model server hostname resolved to a blocked metadata address",
        ));
    }
    if private_hostname {
        if addresses
            .iter()
            .any(|ip| !is_non_public_address(ip) || is_link_local_address(ip))
        {
            return Err(ConnectionSetupError::new(
                "Local model server hostname resolved outside the private network",
            ));
        }
        return Ok(());
    }
    if addresses.iter().any(is_non_public_address) {
        return Err(ConnectionSetupError::new(
            "Public model server hostname resolved to a private address",
        ));
    }
    Ok(())
}

/// Validate custom connection headers (TS `parseModelHeaders`): token
/// names, no reserved or proxy/sec- names, at most eight unique names,
/// printable values. Names come back trimmed.
pub fn parse_model_headers(
    input: &std::collections::BTreeMap<String, String>,
) -> Result<std::collections::BTreeMap<String, String>, ConnectionSetupError> {
    const RESERVED: [&str; 13] = [
        "authorization",
        "proxy-authorization",
        "cookie",
        "host",
        "content-length",
        "content-type",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "upgrade",
        "te",
        "trailer",
        "expect",
    ];
    let invalid = || ConnectionSetupError::new("Invalid custom headers");
    if input.len() > 8 {
        return Err(invalid());
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = std::collections::BTreeMap::new();
    for (name, value) in input {
        let lowered = name.trim().to_ascii_lowercase();
        if lowered.is_empty() || lowered.len() > 256 {
            return Err(invalid());
        }
        let token_chars = b"!#$%&'*+.^_`|~0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz-";
        if !name.trim().bytes().all(|byte| token_chars.contains(&byte)) {
            return Err(invalid());
        }
        if RESERVED.contains(&lowered.as_str())
            || lowered.starts_with("proxy-")
            || lowered.starts_with("sec-")
        {
            return Err(invalid());
        }
        if !seen.insert(lowered) {
            return Err(invalid());
        }
        if value.is_empty() || value.len() > 1024 || !value.bytes().all(|byte| (0x20..=0x7e).contains(&byte)) {
            return Err(invalid());
        }
        out.insert(name.trim().to_owned(), value.clone());
    }
    Ok(out)
}

/// Whether a parsed header set carries an authorization value.
pub fn headers_carry_authorization(
    headers: &[(String, String)],
) -> bool {
    headers.iter().any(|(name, value)| {
        (name.eq_ignore_ascii_case("authorization") || name.eq_ignore_ascii_case("x-api-key"))
            && !value.is_empty()
    })
}
