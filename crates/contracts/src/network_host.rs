//! One classifier for local, private, and non-public hosts (TS
//! `packages/contracts/src/clients/network-host.ts`). Pure so web,
//! Electron, Expo, and the server share it.
//!
//! Address predicates take an IP literal (brackets, case, and an
//! IPv6 zone are tolerated). Host predicates take a URL hostname
//! or a typed host and also classify names.
//!
//! Allow predicates match names exactly: a trailing-dot name such
//! as `localhost.` is sent to DNS by some resolvers, so it is not
//! trusted as local. Block predicates strip one trailing dot so
//! that form cannot slip past them.

/// IPv4 as a 32-bit number.
type Ipv4 = u32;
/// Eight 16-bit IPv6 groups.
type Ipv6 = [u16; 8];

const CLOUD_METADATA_IPV4: [Ipv4; 3] = [0xa9fe_a9fe, 0xa9fe_aa02, 0x6464_64c8];
const CLOUD_METADATA_NAMES: [&str; 2] = ["metadata.google.internal", "metadata.goog"];
/// AWS IMDS over IPv6, fd00:ec2::254.
const AWS_IMDS_IPV6: Ipv6 = [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254];

/// IPv4 special-purpose ranges (RFC 6890) that are not globally
/// reachable unicast. Documentation ranges are left out: they are
/// not routed on the internet, and tests use them as public.
const NON_PUBLIC_IPV4: [(Ipv4, u32); 12] = [
    (0x0000_0000, 8),  // "this network"
    (0x0a00_0000, 8),  // RFC 1918
    (0x6440_0000, 10), // shared address space (CGNAT, Tailscale)
    (0x7f00_0000, 8),  // loopback
    (0xa9fe_0000, 16), // link-local, cloud metadata
    (0xac10_0000, 12), // RFC 1918
    (0xc000_0000, 24), // IETF protocol assignments
    (0xc058_6300, 24), // deprecated 6to4 relay anycast
    (0xc0a8_0000, 16), // RFC 1918
    (0xc612_0000, 15), // benchmarking
    (0xe000_0000, 4),  // multicast
    (0xf000_0000, 4),  // reserved, including broadcast
];

const DOCUMENTATION_IPV4: [(Ipv4, u32); 3] =
    [(0xc000_0200, 24), (0xc633_6400, 24), (0xcb00_7100, 24)];

/// Ranges a person's own network uses: loopback, RFC 1918, and
/// CGNAT (Tailscale).
const PRIVATE_NETWORK_IPV4: [(Ipv4, u32); 5] = [
    (0x0a00_0000, 8),
    (0x6440_0000, 10),
    (0x7f00_0000, 8),
    (0xac10_0000, 12),
    (0xc0a8_0000, 16),
];

/// Lowercase, unbracketed, without one trailing dot.
pub fn normalize_host(hostname: &str) -> String {
    canonical(hostname)
        .strip_suffix('.')
        .map(str::to_owned)
        .unwrap_or_else(|| canonical(hostname))
}

/// 4 or 6 for an IP literal, 0 for anything else.
pub fn ip_version(host: &str) -> u32 {
    let value = canonical(host);
    if parse_ipv4(&value).is_some() {
        4
    } else if parse_ipv6(&value).is_none() {
        0
    } else {
        6
    }
}

/// 127.0.0.0/8, ::1, and their IPv4-mapped forms.
pub fn is_loopback_address(address: &str) -> bool {
    let value = canonical(address);
    if let Some(v4) = parse_ipv4(&value) {
        return v4 >> 24 == 127;
    }
    let Some(v6) = parse_ipv6(&value) else {
        return false;
    };
    if let Some(mapped) = mapped_ipv4(&v6) {
        return mapped >> 24 == 127;
    }
    is_ipv6_loopback(&v6)
}

/// 169.254.0.0/16 and fe80::/10, including IPv4 embedded in IPv6.
pub fn is_link_local_address(address: &str) -> bool {
    let value = canonical(address);
    if let Some(v4) = parse_ipv4(&value) {
        return is_link_local_ipv4(v4);
    }
    let Some(v6) = parse_ipv6(&value) else {
        return false;
    };
    if let Some(embedded) = embedded_ipv4(&v6) {
        return is_link_local_ipv4(embedded);
    }
    group(&v6, 0) & 0xffc0 == 0xfe80
}

/// Cloud provider metadata endpoints, including IPv4-mapped, NAT64,
/// 6to4, and AWS IPv6 forms.
pub fn is_cloud_metadata_address(address: &str) -> bool {
    let value = canonical(address);
    if let Some(v4) = parse_ipv4(&value) {
        return CLOUD_METADATA_IPV4.contains(&v4);
    }
    let Some(v6) = parse_ipv6(&value) else {
        return false;
    };
    if v6 == AWS_IMDS_IPV6 {
        return true;
    }
    embedded_ipv4(&v6).is_some_and(|embedded| CLOUD_METADATA_IPV4.contains(&embedded))
}

/// Anything that is not globally reachable unicast. This is the
/// SSRF boundary: it fails closed, so a value that is not an IP
/// literal counts as non-public.
pub fn is_non_public_address(address: &str) -> bool {
    let value = canonical(address);
    if let Some(v4) = parse_ipv4(&value) {
        return in_ranges(v4, &NON_PUBLIC_IPV4);
    }
    let Some(v6) = parse_ipv6(&value) else {
        return true;
    };
    let first = group(&v6, 0);
    // ::/128 unspecified and ::1 loopback.
    if is_unspecified_prefix(&v6, 7) && group(&v6, 7) <= 1 {
        return true;
    }
    // ff00::/8 multicast.
    if first >> 8 == 0xff {
        return true;
    }
    // fe80::/10 link-local and fec0::/10 deprecated site-local.
    if first & 0xff80 == 0xfe80 {
        return true;
    }
    // fc00::/7 unique local (ULA), including fd00::/8.
    if first & 0xfe00 == 0xfc00 {
        return true;
    }
    // 64:ff9b:1::/48 local-use NAT64 (RFC 8215).
    if first == 0x64 && group(&v6, 1) == 0xff9b && group(&v6, 2) == 1 {
        return true;
    }
    // 100::/64 discard-only.
    if first == 0x100 && group(&v6, 1) == 0 && group(&v6, 2) == 0 && group(&v6, 3) == 0 {
        return true;
    }
    // 2001::/23 IETF protocol assignments, including 2001::/32
    // Teredo and 2001:2::/48 benchmarking.
    if first == 0x2001 && group(&v6, 1) < 0x200 {
        return true;
    }
    embedded_ipv4(&v6).is_some_and(|embedded| in_ranges(embedded, &NON_PUBLIC_IPV4))
}

/// Addresses reserved for documentation, including IPv4 embedded
/// in IPv6.
pub fn is_documentation_address(address: &str) -> bool {
    let value = canonical(address);
    if let Some(v4) = parse_ipv4(&value) {
        return in_ranges(v4, &DOCUMENTATION_IPV4);
    }
    let Some(v6) = parse_ipv6(&value) else {
        return false;
    };
    let first = group(&v6, 0);
    let second = group(&v6, 1);
    if (first == 0x2001 && second == 0x0db8) || (first == 0x3fff && second < 0x1000) {
        return true;
    }
    embedded_ipv4(&v6).is_some_and(|embedded| in_ranges(embedded, &DOCUMENTATION_IPV4))
}

/// An address on the person's own network: loopback, RFC 1918,
/// CGNAT 100.64.0.0/10, or IPv6 unique-local fc00::/7. Link-local
/// and cloud metadata are excluded: those ranges host metadata
/// services and are never a legitimate server address. IPv4-mapped
/// IPv6 is not accepted either.
pub fn is_private_network_address(address: &str) -> bool {
    let value = canonical(address);
    if is_cloud_metadata_address(&value) {
        return false;
    }
    if let Some(v4) = parse_ipv4(&value) {
        return in_ranges(v4, &PRIVATE_NETWORK_IPV4);
    }
    let Some(v6) = parse_ipv6(&value) else {
        return false;
    };
    is_ipv6_loopback(&v6) || (group(&v6, 0) & 0xfe00) == 0xfc00
}

/// `localhost`, 127.0.0.0/8, or ::1: the hosts that reach this
/// machine without asking DNS.
pub fn is_localhost_or_loopback_ip(hostname: &str) -> bool {
    let host = canonical(hostname);
    if host == "localhost" {
        return true;
    }
    if let Some(v4) = parse_ipv4(&host) {
        return v4 >> 24 == 127;
    }
    parse_ipv6(&host).is_some_and(|v6| is_ipv6_loopback(&v6))
}

/// This machine: `localhost`, `*.localhost` (RFC 6761),
/// 127.0.0.0/8, or ::1.
pub fn is_loopback_host(hostname: &str) -> bool {
    let host = canonical(hostname);
    is_localhost_or_loopback_ip(&host) || host.ends_with(".localhost")
}

/// HTTPS or this machine's HTTP origin.
pub fn secure_http_origin(value: Option<&str>) -> Option<String> {
    let value = value?;
    let url = url::Url::parse(value).ok()?;
    let allowed = url.scheme() == "https"
        || (url.scheme() == "http" && url.host_str().is_some_and(is_loopback_host));
    allowed.then(|| url.origin().ascii_serialization())
}

/// This machine or the person's LAN: loopback hosts, `.local` mDNS
/// names, and private-network IP literals.
pub fn is_private_network_host(hostname: &str) -> bool {
    let host = canonical(hostname);
    if is_loopback_host(&host) || host.ends_with(".local") {
        return true;
    }
    ip_version(&host) != 0 && is_private_network_address(&host)
}

/// Names reserved for local or internal use: `localhost`,
/// `*.localhost`, `*.local`, `*.internal`.
pub fn is_internal_hostname(hostname: &str) -> bool {
    let host = normalize_host(hostname);
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
}

/// Metadata service names and addresses that must never become a
/// request target.
pub fn is_cloud_metadata_host(hostname: &str) -> bool {
    let host = normalize_host(hostname);
    CLOUD_METADATA_NAMES.contains(&host.as_str())
        || (ip_version(&host) != 0 && is_cloud_metadata_address(&host))
}

/// Accepts what a person would actually type ("localhost:5173",
/// "rakazo.example.com") and returns a canonical http(s) origin,
/// or null when the input can never securely address a Rakazo
/// server.
pub fn normalize_server_url(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    const SCHEME: &str = "://";
    let has_scheme = {
        let mut chars = trimmed.chars();
        let first_ok = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
        first_ok
            && trimmed
                .char_indices()
                .take_while(|(_, c)| *c != ':')
                .all(|(_, c)| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            && trimmed.contains(SCHEME)
            && trimmed.find(SCHEME).is_some_and(|pos| {
                pos > 0
                    && trimmed[..pos]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '.' | '-'))
            })
    };
    let url = if has_scheme {
        url::Url::parse(trimmed).ok()?
    } else {
        let candidate = url::Url::parse(&format!("http://{trimmed}")).ok()?;
        let candidate_is_private = candidate.host_str().is_some_and(is_private_network_host);
        if candidate_is_private {
            candidate
        } else {
            url::Url::parse(&format!("https://{trimmed}")).ok()?
        }
    };
    if url.scheme() != "http" && url.scheme() != "https" {
        return None;
    }
    let host = url.host_str()?;
    if host.is_empty() {
        return None;
    }
    // Embedded credentials would be written to disk in cleartext.
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    // Public login cookies and API traffic must never cross a
    // cleartext connection.
    if url.scheme() == "http" && !is_private_network_host(host) {
        return None;
    }
    // Rakazo serves its renderer, RPC, and auth routes from one
    // origin. Keeping a user-supplied path would make the setup
    // probe and the loaded app disagree.
    Some(url.origin().ascii_serialization())
}

fn canonical(hostname: &str) -> String {
    let lowered = hostname.to_lowercase();
    lowered
        .strip_prefix('[')
        .unwrap_or(&lowered)
        .strip_suffix(']')
        .unwrap_or(lowered.strip_prefix('[').unwrap_or(&lowered))
        .to_owned()
}

fn parse_ipv4(value: &str) -> Option<Ipv4> {
    let mut result: Ipv4 = 0;
    let mut parts = value.split('.');
    for _ in 0..4 {
        let octet = parts.next()?;
        if octet.is_empty()
            || octet.len() > 3
            || (octet.len() > 1 && octet.starts_with('0'))
            || !octet.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        let number: u32 = octet.parse().ok()?;
        if number > 255 {
            return None;
        }
        result = result * 256 + number;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(result)
}

fn parse_ipv6(value: &str) -> Option<Ipv6> {
    if !value.contains(':') {
        return None;
    }
    let (address, zone_ok) = match value.find('%') {
        Some(zone) => {
            let suffix = &value[zone + 1..];
            let valid = !suffix.is_empty()
                && suffix
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'));
            (&value[..zone], valid)
        }
        None => (value, true),
    };
    if !zone_ok {
        return None;
    }
    let mut halves = address.split("::");
    let first = halves.next().unwrap_or("");
    let second = halves.next();
    if halves.next().is_some() {
        return None;
    }
    let parse_half = |half: &str| -> Option<Vec<u16>> {
        if half.is_empty() {
            return Some(Vec::new());
        }
        let mut groups = Vec::new();
        let parts: Vec<&str> = half.split(':').collect();
        for (index, part) in parts.iter().enumerate() {
            if index == parts.len() - 1 && part.contains('.') {
                let v4 = parse_ipv4(part)?;
                groups.push((v4 >> 16) as u16);
                groups.push((v4 & 0xffff) as u16);
            } else {
                if part.is_empty() || part.len() > 4 || !part.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return None;
                }
                groups.push(u16::from_str_radix(part, 16).ok()?);
            }
        }
        Some(groups)
    };
    let left = parse_half(first)?;
    let Some(rest) = second else {
        let mut groups = [0u16; 8];
        if left.len() != 8 {
            return None;
        }
        groups.copy_from_slice(&left);
        return Some(groups);
    };
    let right = parse_half(rest)?;
    if left.len() + right.len() > 7 {
        return None;
    }
    let mut groups = [0u16; 8];
    groups[..left.len()].copy_from_slice(&left);
    let tail_start = 8 - right.len();
    groups[tail_start..].copy_from_slice(&right);
    Some(groups)
}

fn group(v6: &Ipv6, index: usize) -> u16 {
    v6.get(index).copied().unwrap_or(0)
}

fn is_unspecified_prefix(v6: &Ipv6, groups: usize) -> bool {
    v6.iter().take(groups).all(|part| *part == 0)
}

fn is_ipv6_loopback(v6: &Ipv6) -> bool {
    is_unspecified_prefix(v6, 7) && group(v6, 7) == 1
}

fn low_ipv4(v6: &Ipv6) -> Ipv4 {
    u32::from(group(v6, 6)) * 0x10000 + u32::from(group(v6, 7))
}

/// ::ffff:0:0/96 only. Loopback trusts nothing wider.
fn mapped_ipv4(v6: &Ipv6) -> Option<Ipv4> {
    if is_unspecified_prefix(v6, 5) && group(v6, 5) == 0xffff {
        Some(low_ipv4(v6))
    } else {
        None
    }
}

/// Every IPv6 form that carries an IPv4 destination.
fn embedded_ipv4(v6: &Ipv6) -> Option<Ipv4> {
    if let Some(mapped) = mapped_ipv4(v6) {
        return Some(mapped);
    }
    // ::/96 IPv4-compatible (deprecated).
    if is_unspecified_prefix(v6, 6) {
        return Some(low_ipv4(v6));
    }
    // 64:ff9b::/96 NAT64 well-known prefix.
    if group(v6, 0) == 0x64 && group(v6, 1) == 0xff9b && v6[2..6].iter().all(|p| *p == 0) {
        return Some(low_ipv4(v6));
    }
    // 2002::/16 6to4: the IPv4 address is the next 32 bits.
    if group(v6, 0) == 0x2002 {
        return Some(u32::from(group(v6, 1)) * 0x10000 + u32::from(group(v6, 2)));
    }
    None
}

fn is_link_local_ipv4(value: Ipv4) -> bool {
    value >> 16 == 0xa9fe
}

fn in_ranges(value: Ipv4, list: &[(Ipv4, u32)]) -> bool {
    list.iter().any(|(network, prefix)| {
        let mask = if *prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        value & mask == *network
    })
}
