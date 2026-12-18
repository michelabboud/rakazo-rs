//! Redirect-URI syntax and transport rules (CON-29 R8/R9; library
//! `validateClientRedirectUri` plus the core redirect-uri utils).
//! Pure functions over the address as sent: the loopback checks read
//! the raw text, never a normalised form. Rakazo sets no
//! insecure-redirect allowance, so `http:` off exact loopback hosts
//! always fails.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplicationType {
    Web,
    Native,
}

impl ApplicationType {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Native => "native",
        }
    }
}

pub const INSECURE_REDIRECT_URI_MESSAGE: &str =
    "Redirect URI must use HTTPS (HTTP allowed only for loopback hosts)";

const DANGEROUS_SCHEMES: [&str; 3] = ["javascript", "data", "vbscript"];

const NON_PRIVATE_USE_SCHEMES: [&str; 13] = [
    "http",
    "https",
    "ws",
    "wss",
    "file",
    "ftp",
    "mailto",
    "javascript",
    "data",
    "vbscript",
    "blob",
    "about",
    "view-source",
];

fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some_and(|pass| !pass.is_empty())
}

/// The registration schema's redirect-URI syntax layer: the zod
/// problem text, if any (parseability, dangerous scheme, fragment).
pub fn syntax_problem(uri: &str) -> Option<&'static str> {
    let url = Url::parse(uri).ok()?;
    if DANGEROUS_SCHEMES.contains(&url.scheme()) {
        return Some("URL cannot use javascript:, data:, or vbscript: scheme");
    }
    if uri.contains('#') {
        return Some("Redirect URI must not contain a fragment component");
    }
    None
}

/// Whether the address does not parse at all (the schema's URL check).
pub fn is_unparseable(uri: &str) -> bool {
    Url::parse(uri).is_err()
}

/// The registration schema's resource-URI layer text, if any.
pub fn resource_problem(uri: &str) -> Option<&'static str> {
    let Ok(url) = Url::parse(uri) else {
        return Some("resource must be an absolute URI");
    };
    if uri.contains('#') {
        return Some("resource must not contain a fragment");
    }
    if DANGEROUS_SCHEMES.contains(&url.scheme()) {
        return Some("resource cannot use javascript:, data:, or vbscript: scheme");
    }
    None
}

/// `localhost` plus trailing dots, on the parsed hostname.
fn is_dotted_localhost(hostname: &str) -> bool {
    let lowered = hostname.to_ascii_lowercase();
    let Some(rest) = lowered.strip_prefix("localhost") else {
        return false;
    };
    !rest.is_empty() && rest.chars().all(|ch| ch == '.')
}

/// Loopback IP literal or the exact DNS name: `127.0.0.0/8`, `::1`,
/// `localhost` (the library's redirect-loopback test).
fn is_redirect_loopback(hostname: &str) -> bool {
    hostname == "localhost" || is_loopback_ip(hostname)
}

fn is_loopback_ip(hostname: &str) -> bool {
    // The URL parser serialises IPv6 hosts bracketed.
    let bare = hostname
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(hostname);
    match bare.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(addr)) => addr.is_loopback(),
        Ok(std::net::IpAddr::V6(addr)) => {
            if addr.is_loopback() {
                return true;
            }
            // IPv4-mapped form unmaps to its IPv4 kind.
            match addr.segments() {
                [0, 0, 0, 0, 0, 0xffff, hi, lo] => {
                    let v4 = std::net::Ipv4Addr::new(
                        (hi >> 8) as u8,
                        (hi & 0xff) as u8,
                        (lo >> 8) as u8,
                        (lo & 0xff) as u8,
                    );
                    v4.is_loopback()
                }
                _ => false,
            }
        }
        Err(_) => false,
    }
}

/// The permissive loopback-host test (`isLoopbackHost`): loopback IPs,
/// `localhost`, and any `.localhost` name.
pub(crate) fn is_loopback_host(hostname: &str) -> bool {
    let lowered = hostname
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    is_loopback_ip(&lowered)
        || lowered == "localhost"
        || lowered.ends_with(".localhost")
}

/// The hostname exactly as written in an `http://` address (raw text,
/// lowercased, userinfo and port removed, brackets kept).
fn raw_http_hostname(uri: &str) -> Option<String> {
    let authority = {
        let after_scheme = uri.get(7..)?;
        if !uri[..7].eq_ignore_ascii_case("http://") {
            return None;
        }
        after_scheme.split(['/', '?', '#']).next()?
    };
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(rest) = hostport.strip_prefix('[') {
        let end = rest.find(']')?;
        Some(format!("[{}]", &rest[..end]).to_ascii_lowercase())
    } else {
        Some(
            hostport
                .split(':')
                .next()
                .unwrap_or(hostport)
                .to_ascii_lowercase(),
        )
    }
}

fn is_exact_loopback_http(uri: &str) -> bool {
    matches!(
        raw_http_hostname(uri).as_deref(),
        Some("localhost" | "127.0.0.1" | "[::1]")
    )
}

/// One domain label of the reverse-domain scheme pattern:
/// `[a-z](?:[a-z0-9-]*[a-z0-9])?` (case-insensitive).
fn is_scheme_label(label: &str) -> bool {
    let bytes = label.as_bytes();
    if bytes.is_empty() || !bytes[0].is_ascii_alphabetic() {
        return false;
    }
    if bytes.len() == 1 {
        return true;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        && bytes[bytes.len() - 1].is_ascii_alphanumeric()
}

fn is_reverse_domain_scheme(scheme: &str) -> bool {
    let labels: Vec<&str> = scheme.split('.').collect();
    labels.len() >= 2 && labels.iter().all(|label| is_scheme_label(label))
}

/// The authority-free reverse-domain private-use form.
pub(crate) fn is_reverse_domain_private_use(url: &Url) -> bool {
    let scheme = url.scheme();
    let after_scheme = &url.as_str()[scheme.len() + 1..];
    scheme != "http"
        && scheme != "https"
        && url.host_str().is_none_or(|host| host.is_empty())
        && after_scheme.starts_with('/')
        && !after_scheme.starts_with("//")
        && is_reverse_domain_scheme(scheme)
}

/// RFC 8252 private-use forms: an authority-free reverse-domain URI,
/// or a custom scheme carrying a host and a path.
pub(crate) fn is_native_private_use(url: &Url) -> bool {
    let scheme = url.scheme();
    if is_reverse_domain_private_use(url) {
        return true;
    }
    if NON_PRIVATE_USE_SCHEMES.contains(&scheme) {
        return false;
    }
    url.host_str().is_some_and(|host| !host.is_empty()) && url.path().starts_with('/')
}

/// R8 for one redirect address; the error text ends with the address.
pub fn validate_client_redirect_uri(
    uri: &str,
    application_type: ApplicationType,
) -> Result<(), String> {
    let url = Url::parse(uri)
        .map_err(|_| format!("redirect URI must be an absolute URI: {uri}"))?;
    if uri.contains('#') || has_credentials(&url) {
        return Err(format!(
            "redirect URI must not include credentials or a fragment: {uri}"
        ));
    }
    let hostname = url.host_str().unwrap_or("");
    if is_dotted_localhost(hostname) {
        return Err(format!(
            "redirect URI localhost must not include trailing dots: {uri}"
        ));
    }
    let loopback = is_redirect_loopback(hostname);
    match application_type {
        ApplicationType::Web => {
            if url.scheme() != "https" || loopback {
                return Err(format!(
                    "web clients require https redirect URIs on non-loopback hosts: {uri}"
                ));
            }
            Ok(())
        }
        ApplicationType::Native => {
            match url.scheme() {
                "https" => {
                    if loopback {
                        Err(format!(
                            "native clients must not use https loopback redirect URIs: {uri}"
                        ))
                    } else {
                        Ok(())
                    }
                }
                "http" => {
                    if is_exact_loopback_http(uri) {
                        return Ok(());
                    }
                    Err(format!(
                        "native clients may use http only on the exact loopback hosts \
                         localhost, 127.0.0.1, or [::1]: {uri}"
                    ))
                }
                _ => {
                    if is_native_private_use(&url) {
                        Ok(())
                    } else {
                        Err(format!(
                            "native private-use redirect URI schemes must not use a \
                             reserved scheme; they must be an authority-free \
                             reverse-domain URI or a custom-scheme URI with a host \
                             and a path: {uri}"
                        ))
                    }
                }
            }
        }
    }
}

/// R7 post-logout transport: an absolute URI without credentials,
/// `https`, or `http` on a loopback host; the error carries the address.
pub fn validate_post_logout_uri(uri: &str) -> Result<(), String> {
    let url = Url::parse(uri).ok().filter(|url| !has_credentials(url));
    let Some(url) = url else {
        return Err(format!(
            "post-logout redirect URI must be an absolute URI without credentials: {uri}"
        ));
    };
    if url.scheme() == "http" && !is_loopback_host(url.host_str().unwrap_or("")) {
        return Err(format!("{INSECURE_REDIRECT_URI_MESSAGE}: {uri}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Host classification (library `classifyHost`): public-routable only
// ---------------------------------------------------------------------------

const CLOUD_METADATA_HOSTS: [&str; 5] = [
    "metadata.google.internal",
    "metadata.goog",
    "metadata",
    "instance-data",
    "instance-data.ec2.internal",
];

fn classify_ipv4(ip: Ipv4Addr) -> &'static str {
    let value = u32::from(ip);
    let in_range = |base: u32, prefix: u32| -> bool {
        let mask: u32 = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        value & mask == base & mask
    };
    let v4 = |a: u8, b: u8, c: u8, d: u8| u32::from(Ipv4Addr::new(a, b, c, d));
    if ip == Ipv4Addr::UNSPECIFIED {
        "unspecified"
    } else if ip == Ipv4Addr::BROADCAST {
        "broadcast"
    } else if in_range(v4(127, 0, 0, 0), 8) {
        "loopback"
    } else if in_range(v4(10, 0, 0, 0), 8)
        || in_range(v4(172, 16, 0, 0), 12)
        || in_range(v4(192, 168, 0, 0), 16)
    {
        "private"
    } else if in_range(v4(169, 254, 0, 0), 16) {
        "linkLocal"
    } else if in_range(v4(100, 64, 0, 0), 10) {
        "sharedAddressSpace"
    } else if in_range(v4(192, 0, 2, 0), 24)
        || in_range(v4(198, 51, 100, 0), 24)
        || in_range(v4(203, 0, 113, 0), 24)
    {
        "documentation"
    } else if in_range(v4(198, 18, 0, 0), 15) {
        "benchmarking"
    } else if in_range(v4(224, 0, 0, 0), 4) {
        "multicast"
    } else if in_range(0, 8)
        || in_range(v4(192, 0, 0, 0), 24)
        || in_range(v4(192, 88, 99, 0), 24)
        || in_range(v4(240, 0, 0, 0), 4)
    {
        "reserved"
    } else {
        "public"
    }
}

fn classify_ipv6(addr: Ipv6Addr) -> &'static str {
    let seg = addr.segments();
    if addr.is_unspecified() {
        return "unspecified";
    }
    if addr.is_loopback() {
        return "loopback";
    }
    let first = (seg[0] >> 8) as u8;
    let second = (seg[0] & 0xff) as u8;
    if first == 255 {
        return "multicast";
    }
    if first == 254 && second & 192 == 128 {
        return "linkLocal";
    }
    if first & 254 == 252 {
        return "private";
    }
    // Well-known NAT64 64:ff9b::/96 takes its embedded IPv4's class.
    if seg[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        let embedded = Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        );
        return if classify_ipv4(embedded) == "public" {
            "public"
        } else {
            "reserved"
        };
    }
    if first & 224 != 32 {
        return "reserved";
    }
    if seg[0] == 0x2001 && seg[1] == 0x0db8 {
        return "documentation";
    }
    if seg[0] == 0x3fff && seg[1] >> 12 == 0 {
        return "documentation";
    }
    if seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0 {
        return "benchmarking";
    }
    if seg[0] == 0x2001 && seg[1] == 0 {
        return "reserved";
    }
    if seg[0] == 0x2002 {
        let embedded = Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            (seg[1] & 0xff) as u8,
            (seg[2] >> 8) as u8,
            (seg[2] & 0xff) as u8,
        );
        if classify_ipv4(embedded) != "public" {
            return "reserved";
        }
    }
    "public"
}

/// Whether a hostname (as the URL parser presents it) is a public
/// routable destination: loopback, private, link-local, reserved,
/// documentation, multicast, shared, benchmarking, broadcast, and
/// cloud-metadata names are all refused.
pub(crate) fn is_public_routable_host(hostname: &str) -> bool {
    let bare = hostname
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or(hostname);
    let without_zone = bare.split('%').next().unwrap_or(bare);
    let lowered = without_zone
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if lowered.is_empty() {
        return false;
    }
    match lowered.parse::<IpAddr>() {
        Ok(IpAddr::V4(addr)) => classify_ipv4(addr) == "public",
        Ok(IpAddr::V6(addr)) => {
            // IPv4-mapped addresses classify as their IPv4.
            if let [0, 0, 0, 0, 0, 0xffff, hi, lo] = addr.segments() {
                let v4 = Ipv4Addr::new(
                    (hi >> 8) as u8,
                    (hi & 0xff) as u8,
                    (lo >> 8) as u8,
                    (lo & 0xff) as u8,
                );
                return classify_ipv4(v4) == "public";
            }
            classify_ipv6(addr) == "public"
        }
        Err(_) => {
            lowered != "localhost"
                && !lowered.ends_with(".localhost")
                && !CLOUD_METADATA_HOSTS.contains(&lowered.as_str())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ApplicationType::{Native, Web};
    use super::*;

    // (address, web ok, native ok) from the transport rules.
    const CASES: &[(&str, bool, bool)] = &[
        ("https://example.com/cb", true, true),
        ("https://localhost/cb", false, false),
        ("https://127.0.0.1/cb", false, false),
        ("https://[::1]/cb", false, false),
        ("http://example.com/cb", false, false),
        ("http://localhost/cb", false, true),
        ("http://localhost:99/cb", false, true),
        ("http://LOCALHOST:99/cb", false, true),
        ("http://127.0.0.1/cb", false, true),
        ("http://[::1]/cb", false, true),
        ("http://[::1]:8080/cb", false, true),
        ("http://127.1/cb", false, false),
        ("http://localhost.:1/cb", false, false),
        ("http://foo.localhost/cb", false, false),
        ("https://foo.localhost/cb", true, true),
        ("https://user@example.com/cb", false, false),
        ("https://example.com/cb#frag", false, false),
        ("cursor://anysphere.cursor-mcp/oauth/callback", false, true),
        ("cursor://host", false, false),
        ("cursor://host?x=1", false, false),
        ("com.example.app:/cb", false, true),
        ("com.example.app://cb", false, false),
        ("com.example.app:///cb", false, false),
        ("javascript:alert(1)", false, false),
        ("myapp://callback", false, false),
        ("myapp://callback/path", false, true),
        ("http://0x7f.1/cb", false, false),
        ("https://example.com:443/cb", true, true),
        ("ftp://example.com/cb", false, false),
        ("file:///cb", false, false),
        ("ws://example.com/cb", false, false),
        ("not a url", false, false),
    ];

    #[test]
    fn redirect_table() {
        for (uri, web_ok, native_ok) in CASES {
            assert_eq!(
                validate_client_redirect_uri(uri, Web).is_ok(),
                *web_ok,
                "web {uri}"
            );
            assert_eq!(
                validate_client_redirect_uri(uri, Native).is_ok(),
                *native_ok,
                "native {uri}"
            );
        }
    }

    #[test]
    fn error_texts_end_with_the_address() {
        assert_eq!(
            validate_client_redirect_uri("nope", Web).unwrap_err(),
            "redirect URI must be an absolute URI: nope"
        );
        assert_eq!(
            validate_client_redirect_uri("https://user@example.com/cb", Web).unwrap_err(),
            "redirect URI must not include credentials or a fragment: \
             https://user@example.com/cb"
        );
        assert_eq!(
            validate_client_redirect_uri("http://localhost/cb", Web).unwrap_err(),
            "web clients require https redirect URIs on non-loopback hosts: \
             http://localhost/cb"
        );
        assert_eq!(
            validate_client_redirect_uri("https://localhost/cb", Native).unwrap_err(),
            "native clients must not use https loopback redirect URIs: https://localhost/cb"
        );
        assert_eq!(
            validate_client_redirect_uri("http://example.com/cb", Native).unwrap_err(),
            "native clients may use http only on the exact loopback hosts \
             localhost, 127.0.0.1, or [::1]: http://example.com/cb"
        );
    }

    #[test]
    fn syntax_layer_texts() {
        assert_eq!(syntax_problem("https://example.com/cb"), None);
        assert_eq!(syntax_problem("javascript:alert(1)"), Some(
            "URL cannot use javascript:, data:, or vbscript: scheme"));
        assert_eq!(
            syntax_problem("https://example.com/cb#x"),
            Some("Redirect URI must not contain a fragment component")
        );
        assert!(is_unparseable("not a url"));
        assert_eq!(resource_problem("https://example.com/x#y"), Some(
            "resource must not contain a fragment"));
        assert_eq!(resource_problem("nope"), Some("resource must be an absolute URI"));
    }

    #[test]
    fn post_logout_transport() {
        assert!(validate_post_logout_uri("https://example.com/out").is_ok());
        assert!(validate_post_logout_uri("http://localhost/out").is_ok());
        assert!(validate_post_logout_uri("http://foo.localhost/out").is_ok());
        assert_eq!(
            validate_post_logout_uri("http://example.com/out").unwrap_err(),
            "Redirect URI must use HTTPS (HTTP allowed only for loopback hosts): \
             http://example.com/out"
        );
        assert_eq!(
            validate_post_logout_uri("https://user@example.com/out").unwrap_err(),
            "post-logout redirect URI must be an absolute URI without credentials: \
             https://user@example.com/out"
        );
    }
}
