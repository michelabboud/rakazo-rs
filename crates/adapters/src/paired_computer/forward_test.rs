//! I1/I6: the forward secret compare, the origin validation, and
//! the own-address derivation over injected interfaces.

use super::*;

fn iface(address: &str, is_ipv4: bool, internal: bool) -> InterfaceAddr {
    InterfaceAddr {
        address: address.to_string(),
        is_ipv4,
        internal,
    }
}

#[test]
fn secret_compare_is_bearer_and_constant_time_shaped() {
    let secret = forward_secret("test-key");
    assert!(valid_forward_secret(
        &secret,
        Some(&format!("Bearer {secret}"))
    ));
    assert!(!valid_forward_secret(
        &secret,
        Some(&format!("Bearer {}", "x".repeat(64)))
    ));
    assert!(!valid_forward_secret(&secret, Some(&secret)));
    assert!(!valid_forward_secret(&secret, Some("Bearer ")));
    assert!(!valid_forward_secret(&secret, None));
    // The derivation is the documented HMAC, pinned by shape.
    assert_eq!(secret.len(), 64);
    assert_ne!(secret, forward_secret("other-key"));
}

#[test]
fn origin_validation_normalizes_and_refuses() {
    assert_eq!(validate_forward_origin(None).unwrap(), None);
    assert_eq!(validate_forward_origin(Some("  ")).unwrap(), None);
    assert_eq!(
        validate_forward_origin(Some(" https://EXAMPLE.com:443/ ")).unwrap(),
        Some("https://example.com".to_string())
    );
    assert_eq!(
        validate_forward_origin(Some("http://127.0.0.1:80")).unwrap(),
        Some("http://127.0.0.1".to_string())
    );
    assert_eq!(
        validate_forward_origin(Some("http://[::1]:3100")).unwrap(),
        Some("http://[::1]:3100".to_string())
    );
    for bad in [
        "ftp://example.com",
        "http://user:pass@example.com",
        "http://user@example.com",
        "http://example.com/path",
        "http://example.com/?q=1",
        "http://example.com/#frag",
        "not a url",
        "http://",
    ] {
        assert_eq!(
            validate_forward_origin(Some(bad)),
            Err(BAD_ORIGIN_MESSAGE.to_string()),
            "{bad}"
        );
    }
}

#[test]
fn address_rules_follow_the_fallback_order() {
    let no_source = |_: &str| None;
    // Configured origin wins outright.
    assert_eq!(
        internal_address(
            "0.0.0.0",
            3100,
            Some("http://origin.test:9000"),
            None,
            &[],
            &no_source
        ),
        "http://origin.test:9000"
    );
    // A concrete bind host passes through (IPv6 bracketed).
    assert_eq!(
        internal_address("127.0.0.1", 3100, None, None, &[], &no_source),
        "http://127.0.0.1:3100"
    );
    assert_eq!(
        internal_address("::1", 3100, None, None, &[], &no_source),
        "http://[::1]:3100"
    );
    // Wildcard: the database-route address wins over the first IPv4.
    let interfaces = vec![
        iface("10.0.0.5", true, false),
        iface("192.168.1.9", true, false),
        iface("fe80::1", false, false),
        iface("127.0.0.1", true, true),
    ];
    let routed = |_: &str| Some("192.168.1.9".to_string());
    assert_eq!(
        internal_address(
            "0.0.0.0",
            3100,
            None,
            Some("postgres://u:p@db.internal:5432/x"),
            &interfaces,
            &routed
        ),
        "http://192.168.1.9:3100"
    );
    // No route source: first external IPv4.
    assert_eq!(
        internal_address(
            "0.0.0.0",
            3100,
            None,
            Some("postgres://u:p@db.internal/x"),
            &interfaces,
            &no_source
        ),
        "http://10.0.0.5:3100"
    );
    // Only non-link-local IPv6 external.
    let v6_only = vec![
        iface("fe80::1", false, false),
        iface("2001:db8::7", false, false),
    ];
    assert_eq!(
        internal_address("::", 3100, None, None, &v6_only, &no_source),
        "http://[2001:db8::7]:3100"
    );
    // Nothing external: loopback.
    let internal_only = vec![iface("127.0.0.1", true, true)];
    assert_eq!(
        internal_address("0.0.0.0", 3100, None, None, &internal_only, &no_source),
        "http://127.0.0.1:3100"
    );
    assert_eq!(
        database_host("postgres://u:p@[::1]:5432/db").as_deref(),
        Some("::1")
    );
    assert_eq!(
        database_host("postgres://u:p@db.host/db").as_deref(),
        Some("db.host")
    );
    assert_eq!(database_host("nonsense"), None);
}
