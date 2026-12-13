use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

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
    .0
}

fn address(resolver: &ClientIpResolver, peer: &str, chain: &str) -> Option<IpAddr> {
    let mut headers = HeaderMap::new();
    headers.insert(resolver.header.clone(), chain.parse().unwrap());
    resolver.resolve(peer.parse().ok(), &headers).0
}

#[test]
fn forwarding_requires_a_trusted_peer() {
    let trusted = resolver(Some("10.12.0.0/16"), None);
    assert_eq!(
        address(&trusted, "198.51.100.10", "203.0.113.7"),
        Some("198.51.100.10".parse().unwrap()),
    );
    assert_eq!(address(&trusted, "", "203.0.113.7"), None);
    let none = resolver(Some("none"), None);
    assert_eq!(
        address(&none, "127.0.0.1", "203.0.113.7"),
        Some(Ipv4Addr::LOCALHOST.into()),
    );
}

#[test]
fn forwarding_walks_trusted_hops_and_handles_address_forms() {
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
            address(&trusted, "::ffff:10.12.0.3", chain),
            Some(expected.parse().unwrap()),
            "{chain}",
        );
    }
}

#[test]
fn forwarding_uses_the_configured_header_and_order_of_field_lines() {
    let resolver = resolver(Some("127.0.0.1 ,\t10.0.0.0/8\n192.0.2.1"), Some("X-Client-Chain"));
    let mut headers = HeaderMap::new();
    headers.insert(DEFAULT_HEADER, "192.0.2.9".parse().unwrap());
    let peer = Some(Ipv4Addr::LOCALHOST.into());
    assert_eq!(resolver.resolve(peer, &headers).0, peer);

    headers.append("x-client-chain", "203.0.113.7".parse().unwrap());
    headers.append("x-client-chain", "10.1.1.1, 10.1.1.2".parse().unwrap());
    assert_eq!(
        resolver.resolve(peer, &headers).0,
        Some("203.0.113.7".parse().unwrap()),
    );
}

#[test]
fn default_proxy_trust_depends_on_the_runtime() {
    for in_container in [false, true] {
        let (resolver, _) = ClientIpResolver::from_vars(
            |_| Err(VarError::NotPresent),
            in_container,
            || Ok(vec![parse_network("127.0.0.0/8").unwrap(), parse_network("192.168.42.5/24").unwrap()]),
        ).unwrap();

        let expected = if in_container { "203.0.113.7" } else { "192.168.42.1" };
        assert_eq!(
            address(&resolver, "192.168.42.1", "203.0.113.7"),
            Some(expected.parse().unwrap()),
        );
        assert_eq!(
            address(&resolver, "127.0.0.1", "203.0.113.7"),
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

#[test]
fn none_must_be_the_only_trusted_proxy_entry() {
    for value in ["none, 127.0.0.1", "gateway none", "local-networks, none"] {
        let error = ClientIpResolver::from_vars(
            |name| if name == "TRUSTED_PROXIES" { Ok(value.into()) } else { Err(VarError::NotPresent) },
            false,
            || panic!("contradictory settings must fail before interface lookup"),
        ).err().expect("none cannot be combined with other proxy entries");
        assert_eq!(error.to_string(), "TRUSTED_PROXIES must list none on its own");
    }
}

#[tokio::test]
async fn hostname_refresh_replaces_answers_and_keeps_the_last_answer_on_error() {
    let (resolver, refresh) = ClientIpResolver::from_vars(
        |name| match name {
            "TRUSTED_PROXIES" => Ok("gateway, edge, pending".to_owned()),
            _ => Err(VarError::NotPresent),
        },
        false,
        || panic!("unexpected interface lookup"),
    ).unwrap();
    let start = Arc::new(AtomicUsize::new(0));
    let (tick, mut ticks) = tokio::sync::mpsc::unbounded_channel();
    let (ready, started) = oneshot::channel();
    let release = Arc::new(tokio::sync::Notify::new());
    let lookup_started = Arc::new(tokio::sync::Notify::new());
    let lookup = {
        let start = start.clone();
        let release = release.clone();
        let lookup_started = lookup_started.clone();
        move |name: String| {
            let tick = start.load(Ordering::Relaxed);
            let release = release.clone();
            let lookup_started = lookup_started.clone();
            async move {
                match (name.as_str(), tick) {
                    ("gateway", 0) => Ok(vec!["::ffff:10.2.3.4".parse().unwrap()]),
                    ("gateway", _) => {
                        lookup_started.notify_one();
                        release.notified().await;
                        Ok(vec!["10.2.3.5".parse().unwrap()])
                    }
                    ("edge", 0) => Ok(vec!["10.2.3.6".parse().unwrap()]),
                    ("edge", _) | ("pending", 0) => Err(io::Error::other("resolver unavailable")),
                    ("pending", _) => Ok(vec!["10.2.3.7".parse().unwrap()]),
                    _ => unreachable!(),
                }
            }
        }
    };

    let refresh = tokio::spawn(refresh.run(async move || {
        ticks.recv().await.expect("test clock stopped");
    }, lookup, ready));
    started.await.unwrap();

    let mut updates = resolver.hosts.clone();
    updates.borrow_and_update();
    let client = "203.0.113.7";
    assert_eq!(address(&resolver, "10.2.3.4", client), client.parse().ok());
    assert_eq!(address(&resolver, "10.2.3.7", client), "10.2.3.7".parse().ok());

    start.store(1, Ordering::Relaxed);
    tick.send(()).unwrap();
    lookup_started.notified().await;
    assert_eq!(address(&resolver, "10.2.3.4", client), client.parse().ok());
    assert_eq!(address(&resolver, "10.2.3.5", client), "10.2.3.5".parse().ok());

    release.notify_one();
    updates.changed().await.unwrap();
    assert_eq!(address(&resolver, "10.2.3.4", client), "10.2.3.4".parse().ok());
    for host in ["10.2.3.5", "10.2.3.6", "10.2.3.7"] {
        assert_eq!(address(&resolver, host, client), client.parse().ok());
    }

    tick.send(()).unwrap();
    lookup_started.notified().await;
    drop(updates);
    drop(resolver);
    refresh.await.unwrap();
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
