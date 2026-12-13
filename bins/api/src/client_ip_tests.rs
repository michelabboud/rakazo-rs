use super::*;
use std::{cell::Cell, future::ready};

fn resolver(proxies: Option<&str>, header: Option<&str>) -> ClientIpResolver {
    ClientIpResolver::from_vars(
        |name| match name {
            "TRUSTED_PROXIES" => proxies.map(str::to_owned).ok_or(VarError::NotPresent),
            "CLIENT_IP_HEADER" => header.map(str::to_owned).ok_or(VarError::NotPresent),
            _ => unreachable!(),
        },
        false,
        || panic!("unexpected interface lookup"),
    )
    .unwrap()
}

async fn address(resolver: &ClientIpResolver, peer: &str, chain: &str) -> Option<IpAddr> {
    let mut headers = HeaderMap::new();
    headers.insert(resolver.header.clone(), chain.parse().unwrap());
    resolver.resolve(peer.parse().ok(), &headers).await.0
}

#[tokio::test]
async fn forwarding_requires_a_trusted_peer() {
    let trusted = resolver(Some("10.12.0.0/16"), None);
    assert_eq!(
        address(&trusted, "198.51.100.10", "203.0.113.7").await,
        Some("198.51.100.10".parse().unwrap()),
    );
    assert_eq!(address(&trusted, "", "203.0.113.7").await, None);
    let none = resolver(Some("none"), None);
    assert_eq!(
        address(&none, "127.0.0.1", "203.0.113.7").await,
        Some(Ipv4Addr::LOCALHOST.into()),
    );
}

#[tokio::test]
async fn forwarding_walks_trusted_hops_and_handles_address_forms() {
    let trusted = resolver(Some("10.12.0.0/16,fd00::/8"), Some("X-Client-Chain"));
    for (chain, expected) in [
        ("192.0.2.8, [2001:DB8::5]:443, fd00::2", "2001:db8::5"),
        ("203.0.113.7:8443, ::ffff:a0c:4", "203.0.113.7"),
        ("10.12.0.9, fd00::2", "10.12.0.9"),
        ("203.0.113.7, unknown", "10.12.0.3"),
        ("203.0.113.7, , fd00::2", "10.12.0.3"),
        ("203.0.113.7, fe80::2%eth0", "fe80::2"),
    ] {
        assert_eq!(
            address(&trusted, "::ffff:10.12.0.3", chain).await,
            Some(expected.parse().unwrap()),
            "{chain}",
        );
    }
}

#[tokio::test]
async fn forwarding_uses_the_configured_header_and_order_of_field_lines() {
    let resolver = resolver(Some("127.0.0.1 ,\t10.0.0.0/8\n192.0.2.1"), Some("X-Client-Chain"));
    let mut headers = HeaderMap::new();
    headers.insert(DEFAULT_HEADER, "192.0.2.9".parse().unwrap());
    let peer = Some(Ipv4Addr::LOCALHOST.into());
    assert_eq!(resolver.resolve(peer, &headers).await.0, peer);

    headers.append("x-client-chain", "203.0.113.7".parse().unwrap());
    headers.append("x-client-chain", "10.1.1.1, 10.1.1.2".parse().unwrap());
    assert_eq!(
        resolver.resolve(peer, &headers).await.0,
        Some("203.0.113.7".parse().unwrap()),
    );
}

#[tokio::test]
async fn default_proxy_trust_depends_on_the_runtime() {
    for in_container in [false, true] {
        let resolver = ClientIpResolver::from_vars(
            |_| Err(VarError::NotPresent),
            in_container,
            || Ok(vec![parse_network("127.0.0.0/8").unwrap(), parse_network("192.168.42.5/24").unwrap()]),
        ).unwrap();

        let expected = if in_container { "203.0.113.7" } else { "192.168.42.1" };
        assert_eq!(
            address(&resolver, "192.168.42.1", "203.0.113.7").await,
            Some(expected.parse().unwrap()),
        );
        assert_eq!(
            address(&resolver, "127.0.0.1", "203.0.113.7").await,
            Some("203.0.113.7".parse().unwrap()),
        );
    }
}

#[test]
fn invalid_proxy_configuration_is_rejected_without_echoing_values() {
    for value in ["10.0.0.0/33", "fd00::/129", "fd00::/+1", "10.0.0.0/8/1", "not_a_host", "10.0.0.0/x"] {
        let error = ClientIpResolver::from_vars(
            |name| if name == "TRUSTED_PROXIES" { Ok(value.into()) } else { Err(VarError::NotPresent) },
            false,
            || panic!("unexpected interface lookup"),
        ).err().expect("invalid proxy entries must fail");
        assert!(error.to_string().contains("TRUSTED_PROXIES"));
        assert!(!error.to_string().contains(value));
    }
}

#[tokio::test]
async fn hostname_refresh_replaces_answers_and_keeps_the_last_answer_on_error() {
    let resolver = resolver(Some("gateway, edge"), None);
    let start = Instant::now();
    let now = Cell::new(start);
    let lookups = Cell::new(0);
    let lookup = |name: String| {
        lookups.set(lookups.get() + 1);
        let refreshed = now.get() >= start + HOST_TTL;
        ready(match (name.as_str(), refreshed) {
            ("gateway", false) => Ok(vec!["::ffff:10.2.3.4".parse().unwrap()]),
            ("gateway", true) => Ok(vec!["10.2.3.5".parse().unwrap()]),
            ("edge", false) => Ok(vec!["10.2.3.6".parse().unwrap()]),
            ("edge", true) => Err(io::Error::other("resolver unavailable")),
            _ => unreachable!(),
        })
    };
    let mut hosts = resolver.hosts.lock().await;
    hosts.refresh(|| now.get(), lookup).await;
    assert_eq!(hosts.hosts[0].addresses, ["10.2.3.4".parse::<IpAddr>().unwrap()]);
    now.set(start + HOST_TTL - Duration::from_millis(1));
    hosts.refresh(|| now.get(), lookup).await;
    assert_eq!(lookups.get(), 2);
    now.set(start + HOST_TTL);
    hosts.refresh(|| now.get(), lookup).await;
    assert_eq!(lookups.get(), 4);
    assert_eq!(hosts.hosts[0].addresses, ["10.2.3.5".parse::<IpAddr>().unwrap()]);
    assert_eq!(hosts.hosts[1].addresses, ["10.2.3.6".parse::<IpAddr>().unwrap()]);
}

#[test]
fn local_network_configuration_reports_interface_errors() {
    let error = ClientIpResolver::from_vars(
        |_| Err(VarError::NotPresent),
        true,
        || Err(io::Error::new(io::ErrorKind::PermissionDenied, "interface access denied")),
    )
    .err()
    .expect("local network enumeration is required");
    assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[test]
fn operating_system_interfaces_include_loopback() {
    let networks = interfaces::local_networks().unwrap();
    assert!(networks.iter().any(|network| network.contains(Ipv4Addr::LOCALHOST.into())));
}
