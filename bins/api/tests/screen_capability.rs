//! Port of TS `packages/core/src/node/screen-capability.test.ts`:
//! sealed capability issuing, opening, scope checks, and the
//! pinned prior-token vector (the repeatable seal must reproduce
//! TS byte-for-byte).

use std::collections::BTreeMap;

use rakazo_core::node::screen_capability::{
    OpenedScreenCapability, ScreenCapabilityScope, add_screen_proxy_capability,
    is_loopback_screen_target, issue_screen_capability, open_screen_capability, screen_policy_path,
    seal_screen_capability,
};

const SECRET: &str = "test-secret-for-screen-capability-tests";
const ORIGIN: &str = "https://app.example";
const NOW: i64 = 1_900_000_100_000;
/// From the TS suite: produced by the original screen capability
/// codec for the fixture inputs in `prior_vector_reproduces`.
const PRIOR_PATH: &str = "/novnc/session/view/3600000.ddPyhv6h6qc50CILkZ3_KkdkMwJWZWREt7EJdMcmPECYz-iZXNhUxVR3ZgZDXNI4HmFm2rde1cPZdGsEe3eOwnyWyZYDo6X8W1l9gK3ShaSz8BOTfGJDirz0aroH80rhA4aWeL62sluQCWIqUUElKRGmbwEu-obsvgiUPZAl2s7kKtBLwQm6iPOCTQ4oOzPhpmV5tQQz45hbyfDSi6XCDNgcaV3Z4tygfobTPJgcgj1uRZ8_hNokFoy0ciqa3NdxCIKSDFRV-YIakck0UpG1iD64DQ/vnc.html";

fn scope() -> ScreenCapabilityScope {
    ScreenCapabilityScope {
        bot_id: "bot-1".to_owned(),
        computer_id: "computer-1".to_owned(),
        bot_generation: 2,
        computer_generation: 3,
        control_lease_id: Some("lease-1".to_owned()),
    }
}

fn path_only(issued: &str) -> String {
    let url = url::Url::parse(issued).unwrap();
    format!(
        "{}{}",
        url.path(),
        url.query().map(|q| format!("?{q}")).unwrap_or_default()
    )
}

fn opened(path: &str, now: i64) -> OpenedScreenCapability {
    open_screen_capability(Some(path), SECRET, now).expect("capability opens")
}

#[test]
fn seals_round_trip_and_paths_cannot_be_reused_past_expiry() {
    let issued = seal_screen_capability(
        "https://screen.example/vnc.html?token=x",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    assert!(issued.starts_with("https://app.example/novnc/session/view/"));
    let path = path_only(&issued);
    let at_issue = opened(&path, NOW);
    assert_eq!(at_issue.scope, scope());
    assert_eq!(at_issue.expires_at, NOW + 3_600_000);
    assert_eq!(at_issue.target.protocol, "https:");
    assert_eq!(at_issue.target.hostname, "screen.example");
    assert_eq!(at_issue.target.port, 443);
    assert!(!at_issue.target.interactive);
    assert_eq!(at_issue.target.path, "/vnc.html?token=x&view_only=true");
    assert_eq!(at_issue.target.headers, None);
    assert_eq!(at_issue.target.tunnel, None);

    // The sealed path expires on its own clock.
    assert!(open_screen_capability(Some(&path), SECRET, NOW + 3_600_001).is_none());
    // Another server's secret cannot open it.
    assert!(open_screen_capability(Some(&path), "another-secret", NOW).is_none());
    assert!(open_screen_capability(None, SECRET, NOW).is_none());
}

#[test]
fn control_policy_follows_view_only_false() {
    let issued = seal_screen_capability(
        "https://screen.example/vnc.html?view_only=false",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    assert!(issued.contains("/novnc/session/control/"));
    let at_issue = opened(&path_only(&issued), NOW);
    assert!(at_issue.target.interactive);
    assert_eq!(at_issue.target.path, "/vnc.html?view_only=false");
    assert_eq!(
        screen_policy_path("/vnc.html?view_only=true", true),
        "/vnc.html?view_only=false"
    );
    assert_eq!(
        screen_policy_path("/other?view_only=true", false),
        "/other?view_only=true"
    );
}

#[test]
fn loopback_targets_get_fresh_seals_remote_targets_repeat() {
    let local = "http://localhost:7901/vnc.html";
    assert!(is_loopback_screen_target(local));
    let first = issue_screen_capability(local, SECRET, ORIGIN, &scope(), NOW, None, None).unwrap();
    let second = issue_screen_capability(local, SECRET, ORIGIN, &scope(), NOW, None, None).unwrap();
    assert_ne!(first, second);

    let remote = "https://screen.example/vnc.html?token=x";
    assert!(!is_loopback_screen_target(remote));
    let first = issue_screen_capability(remote, SECRET, ORIGIN, &scope(), 100, None, None).unwrap();
    let second =
        issue_screen_capability(remote, SECRET, ORIGIN, &scope(), 200_000, None, None).unwrap();
    assert_eq!(first, second);
    let at_issue = opened(&path_only(&first), 100);
    assert_eq!(at_issue.expires_at, 3_600_000);
}

#[test]
fn embed_html_seals_the_nested_socket_and_keeps_interactive() {
    let issued = seal_screen_capability(
        "https://screen.example/embed.html?token=x&view_only=false",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    let url = url::Url::parse(&issued).unwrap();
    let path = url
        .query_pairs()
        .find(|(key, _)| key == "path")
        .map(|(_, value)| value.into_owned())
        .unwrap();
    assert!(
        path == "websockify" || path.ends_with("/websockify"),
        "{path}"
    );
    assert!(!path.contains("token=x"));
    let at_issue = opened(&path_only(&issued), NOW);
    assert!(at_issue.target.interactive);
    assert_eq!(at_issue.target.path, "/embed.html?token=x&view_only=false");
}

#[test]
fn authenticated_headers_and_tunnels_seal_and_open() {
    let headers: BTreeMap<String, String> = [("Authorization".to_owned(), "Bearer x".to_owned())]
        .into_iter()
        .collect();
    let issued = seal_screen_capability(
        "http://127.0.0.1:7900/websockify?token=x",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        Some(&headers),
        None,
    )
    .unwrap();
    let at_issue = opened(&path_only(&issued), NOW);
    assert_eq!(at_issue.target.headers, Some(headers.clone()));

    let issued = seal_screen_capability(
        "http://127.0.0.1:7900/websockify?token=x",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        Some(&headers),
        Some("wss://tunnel.example/websockify?token=y"),
    )
    .unwrap();
    let at_issue = opened(&path_only(&issued), NOW);
    assert_eq!(
        at_issue.target.tunnel.as_deref(),
        Some("wss://tunnel.example/websockify?token=y")
    );
    assert_eq!(at_issue.target.headers, Some(headers));

    // Hop-by-hop headers are refused at seal time.
    let bad: BTreeMap<String, String> = [("Host".to_owned(), "evil.example".to_owned())]
        .into_iter()
        .collect();
    let error = seal_screen_capability(
        "http://127.0.0.1:7900/websockify",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        Some(&bad),
        None,
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("authentication headers"),
        "{error}"
    );
    // A plain-websocket tunnel off this machine is refused.
    let error = seal_screen_capability(
        "https://screen.example/vnc.html",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        Some("ws://tunnel.example/websockify"),
    )
    .unwrap_err();
    assert!(error.to_string().contains("tunnel"), "{error}");
}

#[test]
fn non_http_schemes_pass_through_unsealed() {
    let added = add_screen_proxy_capability(
        "desktop://host/screen",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    assert_eq!(added, "desktop://host/screen");
    let error = seal_screen_capability(
        "ftp://screen.example/vnc.html",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("protocol"), "{error}");
}

#[test]
fn plain_http_targets_stay_on_trusted_hosts() {
    let issued = seal_screen_capability(
        "http://screen.example:81/vnc.html",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    // Public plain-HTTP screens never open.
    assert!(open_screen_capability(Some(&path_only(&issued)), SECRET, NOW).is_none());

    let issued = seal_screen_capability(
        "http://rakazo-bot-a:49152/vnc.html",
        SECRET,
        ORIGIN,
        &scope(),
        NOW,
        None,
        None,
    )
    .unwrap();
    let at_issue = opened(&path_only(&issued), NOW);
    assert_eq!(at_issue.target.hostname, "rakazo-bot-a");
    assert_eq!(at_issue.target.port, 49152);
}

#[test]
fn plaintext_targets_follow_the_private_network_rules() {
    // Ported it.each lists from the TS suite (sealed at now=100
    // via the repeatable remote seal, opened at 101).
    let open_target = |url: &str| -> Option<String> {
        let issued = issue_screen_capability(url, SECRET, ORIGIN, &scope(), 100, None, None)
            .expect("seal issues");
        open_screen_capability(Some(&path_only(&issued)), SECRET, 101)
            .map(|opened| opened.target.hostname)
    };
    for host in ["::1", "fc00::1", "fd50::8"] {
        assert_eq!(
            open_target(&format!("http://[{host}]:6100/embed.html")),
            Some(format!("[{host}]")),
            "{host}"
        );
    }
    for host in [
        "2001:db8::1",
        "fe80::1",
        "::ffff:127.0.0.1",
        "::",
        "fc::1",
        "fd00:ec2::254",
    ] {
        assert_eq!(
            open_target(&format!("http://[{host}]:6100/embed.html")),
            None,
            "{host}"
        );
    }
    for url in [
        "http://100.64.0.1:49152/embed.html",
        "http://100.127.255.254:49152/embed.html",
    ] {
        assert!(open_target(url).is_some(), "{url}");
    }
    for url in [
        "http://100.63.255.255:49152/embed.html",
        "http://100.128.0.1:49152/embed.html",
        "http://100.100.100.200:49152/embed.html",
        "http://169.254.169.254:49152/embed.html",
        "http://0.0.0.0:49152/embed.html",
        "http://public.example:49152/embed.html",
        "http://127.0.0.1:80/embed.html",
    ] {
        assert_eq!(open_target(url), None, "{url}");
    }
}

#[test]
fn prior_vector_reproduces_byte_for_byte() {
    // TS "keeps issued remote links compatible with existing
    // viewers": the exact fixture inputs and pinned pathname.
    let ts_scope = ScreenCapabilityScope {
        bot_id: "bot".to_owned(),
        computer_id: "computer".to_owned(),
        bot_generation: 2,
        computer_generation: 3,
        control_lease_id: None,
    };
    let headers: BTreeMap<String, String> = [("cookie".to_owned(), "fixture".to_owned())]
        .into_iter()
        .collect();
    let issued = issue_screen_capability(
        "https://screen.example/vnc.html",
        "fake-secret",
        ORIGIN,
        &ts_scope,
        100,
        Some(&headers),
        None,
    )
    .unwrap();
    let pathname = url::Url::parse(&issued).unwrap().path().to_owned();
    assert_eq!(pathname, PRIOR_PATH);
    let at_issue =
        open_screen_capability(Some(PRIOR_PATH), "fake-secret", 101).expect("prior opens");
    assert_eq!(at_issue.target.headers, Some(headers));
}
