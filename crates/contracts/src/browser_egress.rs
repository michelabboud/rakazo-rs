//! Browser egress on a paired computer (ACC-15): the public-DNS
//! host rule (W3), the stored consent revision (W4), strict
//! parsing of the stored approval and of the device's activation
//! bodies, and the coverage rules the desktop confirmation and
//! the tunnel permission share. The wire types themselves live
//! in `computers`.
//! TS sources: packages/contracts/src/computers/browser-egress.ts,
//! packages/contracts/src/clients/network-host.ts,
//! packages/adapters/src/computers/browser-egress-access.ts,
//! apps/api/src/auth/user-devices.ts (W4).

use serde_json::Value;

use crate::computers::{BrowserEgressApproval, BrowserEgressConsentProof, BrowserEgressSettings};
use crate::ids::Id;

/// The one refusal text for a bad host (`BrowserEgressHost`).
pub const HOST_ERROR: &str = "Enter a website hostname, such as www.example.com";

/// W3: trimmed, lowercased, at most 253 chars, a public DNS name
/// with at least one dot, labels of 1 to 63, no IP literal in any
/// spelling an address parser accepts (a numeric last label reads
/// as IPv4 to the URL parser), and no internal or metadata name.
/// The URL round-trip in TS (`hostname === name`) is what the
/// label and numeric rules reproduce.
pub fn parse_host(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim().to_lowercase();
    if name.is_empty() || name.len() > 253 {
        return Err(HOST_ERROR);
    }
    let labels: Vec<&str> = name.split('.').collect();
    if labels.len() < 2 {
        return Err(HOST_ERROR);
    }
    for label in &labels {
        let valid = !label.is_empty()
            && label.len() <= 63
            && label.as_bytes()[0].is_ascii_alphanumeric()
            && label.as_bytes()[label.len() - 1].is_ascii_alphanumeric()
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !valid {
            return Err(HOST_ERROR);
        }
    }
    let last = labels[labels.len() - 1];
    if !last.is_empty() && last.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(HOST_ERROR);
    }
    if parse_ipv4(&name).is_some() {
        return Err(HOST_ERROR);
    }
    if name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".local")
        || name.ends_with(".internal")
        || name == "metadata.goog"
    {
        return Err(HOST_ERROR);
    }
    Ok(name)
}

fn parse_ipv4(value: &str) -> Option<u32> {
    let mut result: u32 = 0;
    let mut parts = value.split('.');
    for _ in 0..4 {
        let octet = parts.next()?;
        if octet.is_empty() || octet.len() > 3 || (octet.len() > 1 && octet.starts_with('0')) {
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

/// `BrowserEgressHosts`: at most 20 hosts, each by W3. An empty
/// list means all public https sites.
pub fn parse_hosts(value: &Value) -> Option<Vec<String>> {
    let items = value.as_array()?;
    if items.len() > 20 {
        return None;
    }
    items
        .iter()
        .map(|item| item.as_str().and_then(|text| parse_host(text).ok()))
        .collect()
}

/// The zod `uuid` shape (versions 1 to 8, standard variant).
pub fn valid_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, &byte)| match index {
        8 | 13 | 18 | 23 => byte == b'-',
        14 => (b'1'..=b'8').contains(&byte),
        19 => matches!(byte, b'8' | b'9' | b'a' | b'b' | b'A' | b'B'),
        _ => byte.is_ascii_hexdigit(),
    })
}

fn uuid_field(value: &Value) -> Option<String> {
    let text = value.as_str()?;
    valid_uuid(text).then(|| text.to_string())
}

/// W4: the consent revision of a stored value — `activationRevision`
/// when present (null falls through), else `revision`, only when
/// it is a UUID; else null.
pub fn consent_revision(stored: &Value) -> Option<String> {
    let object = stored.as_object()?;
    let candidate = object
        .get("activationRevision")
        .filter(|value| !value.is_null())
        .or_else(|| object.get("revision"))?;
    uuid_field(candidate)
}

/// One activation body (`BrowserEgressActivation`), strictly read:
/// both consent keys are required (the revision may be null).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActivationInput {
    pub expected_revision: Option<String>,
    pub nonce: String,
    pub hosts: Vec<String>,
}

impl ActivationInput {
    pub fn consent(&self) -> BrowserEgressConsentProof {
        BrowserEgressConsentProof {
            expected_revision: self.expected_revision.clone(),
            nonce: self.nonce.clone(),
        }
    }
}

fn expected_revision_of(object: &serde_json::Map<String, Value>) -> Option<Option<String>> {
    // Nullable but required: a missing key is not a null.
    let value = object.get("expectedRevision")?;
    if value.is_null() {
        return Some(None);
    }
    uuid_field(value).map(Some)
}

/// Strictly reads a consent proof (`BrowserEgressConsentProof`).
pub fn consent_proof_of(value: &Value) -> Option<BrowserEgressConsentProof> {
    let object = value.as_object()?;
    let expected_revision = expected_revision_of(object)?;
    let nonce = uuid_field(object.get("nonce")?)?;
    Some(BrowserEgressConsentProof {
        expected_revision,
        nonce,
    })
}

/// Strictly reads an activation body (`BrowserEgressActivation`).
pub fn activation_of(value: &Value) -> Option<ActivationInput> {
    let object = value.as_object()?;
    let expected_revision = expected_revision_of(object)?;
    let nonce = uuid_field(object.get("nonce")?)?;
    let hosts = parse_hosts(object.get("hosts")?)?;
    Some(ActivationInput {
        expected_revision,
        nonce,
        hosts,
    })
}

fn consent_of(object: &serde_json::Map<String, Value>) -> Option<BrowserEgressConsentProof> {
    consent_proof_of(object.get("consent")?)
}

/// The stored approval (`BrowserEgressApproval`), strictly read.
/// Extra keys (such as `activationRevision`) are dropped, as zod
/// objects drop them.
pub fn approval_of(stored: &Value) -> Option<BrowserEgressApproval> {
    let object = stored.as_object()?;
    let device_id = Id::new(object.get("deviceId")?.as_str()?).ok()?;
    let hosts = parse_hosts(object.get("hosts")?)?;
    let revision = uuid_field(object.get("revision")?)?;
    let consent = consent_of(object)?;
    Some(BrowserEgressApproval {
        settings: BrowserEgressSettings { device_id, hosts },
        revision,
        consent,
    })
}

/// The stored setting (`BrowserEgressSettings`), strictly read (P1).
pub fn settings_of(stored: &Value) -> Option<BrowserEgressSettings> {
    let object = stored.as_object()?;
    let device_id = Id::new(object.get("deviceId")?.as_str()?).ok()?;
    let hosts = parse_hosts(object.get("hosts")?)?;
    Some(BrowserEgressSettings { device_id, hosts })
}

/// C3's already-saved test: same computer, same nonce, same
/// expected revision, same hosts in the same order.
pub fn same_activation(
    approval: &BrowserEgressApproval,
    device_id: &str,
    activation: &ActivationInput,
) -> bool {
    approval.settings.device_id.as_str() == device_id
        && approval.consent.nonce == activation.nonce
        && approval.consent.expected_revision == activation.expected_revision
        && approval.settings.hosts == activation.hosts
}

/// X `matchesBrowserEgressApproval` for one tunnel host: an empty
/// stored list is the widest permission.
pub fn approval_covers_host(
    approval: &BrowserEgressApproval,
    device_id: &str,
    revision: &str,
    host: &str,
) -> bool {
    approval.revision == revision
        && approval.settings.device_id.as_str() == device_id
        && (approval.settings.hosts.is_empty() || approval.settings.hosts.iter().any(|h| h == host))
}

/// X `matchesBrowserEgressApproval` over a host list.
pub fn approval_covers_hosts(
    approval: &BrowserEgressApproval,
    device_id: &str,
    revision: &str,
    hosts: &[String],
) -> bool {
    approval.revision == revision
        && approval.settings.device_id.as_str() == device_id
        && (approval.settings.hosts.is_empty()
            || (!hosts.is_empty()
                && hosts
                    .iter()
                    .all(|host| approval.settings.hosts.contains(host))))
}

/// X `desktopHasBrowserApproval` coverage of the desktop's answer:
/// an empty answer covers only an empty request.
pub fn desktop_covers(approved: &[String], requested: &[String]) -> bool {
    if approved.is_empty() {
        requested.is_empty()
    } else {
        !requested.is_empty() && requested.iter().all(|host| approved.contains(host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_accept_the_public_names() {
        assert_eq!(parse_host("www.example.com").unwrap(), "www.example.com");
        assert_eq!(parse_host("  WWW.Example.COM ").unwrap(), "www.example.com");
        assert_eq!(
            parse_host("a-b.c-d.example.org").unwrap(),
            "a-b.c-d.example.org"
        );
        assert_eq!(parse_host("x.io").unwrap(), "x.io");
    }

    #[test]
    fn hosts_refuse_the_empty_and_internal_names() {
        for bad in [
            "1.2.3.4",
            "0x7f.1",
            "127.0.0.1",
            "localhost",
            "a.localhost",
            "a.local",
            "a.internal",
            "metadata.google.internal",
            "metadata.goog",
            "münchen.de",
            "example.com.",
            "example",
            "-bad.example.com",
            "bad-.example.com",
            "exa_mple.com",
            "exam ple.com",
            "123.456",
            "1.2.3",
        ] {
            assert!(parse_host(bad).is_err(), "must refuse {bad}");
        }
        let long_label = format!("{}.example.com", "a".repeat(64));
        assert!(parse_host(&long_label).is_err());
        let long_name = format!("{}.com", "a".repeat(250));
        assert!(parse_host(&long_name).is_err());
    }

    #[test]
    fn hosts_list_caps_at_twenty() {
        let twenty: Vec<Value> = (0..20).map(json_host).collect();
        assert_eq!(parse_hosts(&Value::Array(twenty)).unwrap().len(), 20);
        let twenty_one: Vec<Value> = (0..21).map(json_host).collect();
        assert!(parse_hosts(&Value::Array(twenty_one)).is_none());
        assert!(parse_hosts(&Value::String("www.example.com".to_string())).is_none());
    }

    fn json_host(index: usize) -> Value {
        Value::String(format!("h{index}.example.com"))
    }

    #[test]
    fn consent_revision_prefers_activation_and_requires_uuid() {
        let v = |text: &str| serde_json::from_str::<Value>(text).unwrap();
        let act = "11111111-1111-4111-8111-111111111111";
        let rev = "22222222-2222-4222-8222-222222222222";
        assert_eq!(
            consent_revision(&v(&format!(r#"{{"revision":"{rev}"}}"#))).as_deref(),
            Some(rev)
        );
        assert_eq!(
            consent_revision(&v(&format!(
                r#"{{"revision":"{rev}","activationRevision":"{act}"}}"#
            )))
            .as_deref(),
            Some(act)
        );
        assert_eq!(
            consent_revision(&v(&format!(
                r#"{{"revision":"{rev}","activationRevision":null}}"#
            )))
            .as_deref(),
            Some(rev)
        );
        assert_eq!(consent_revision(&v(r#"{"revision":"nope"}"#)), None);
        assert_eq!(consent_revision(&Value::Null), None);
        assert_eq!(consent_revision(&v(r#"{"deviceId":"d"}"#)), None);
    }

    #[test]
    fn approval_parse_is_strict() {
        let good = r#"{"deviceId":"d1","hosts":["www.example.com"],"revision":"11111111-1111-4111-8111-111111111111","consent":{"expectedRevision":null,"nonce":"22222222-2222-4222-8222-222222222222"},"activationRevision":"33333333-3333-4333-8333-333333333333"}"#;
        let parsed = approval_of(&serde_json::from_str::<Value>(good).unwrap()).unwrap();
        assert_eq!(parsed.settings.device_id.as_str(), "d1");
        assert_eq!(parsed.settings.hosts, vec!["www.example.com".to_string()]);
        // Missing expectedRevision key is not a null.
        let missing = r#"{"deviceId":"d1","hosts":[],"revision":"11111111-1111-4111-8111-111111111111","consent":{"nonce":"22222222-2222-4222-8222-222222222222"}}"#;
        assert!(approval_of(&serde_json::from_str::<Value>(missing).unwrap()).is_none());
        // Bad revision uuid.
        let bad_rev = r#"{"deviceId":"d1","hosts":[],"revision":"x","consent":{"expectedRevision":null,"nonce":"22222222-2222-4222-8222-222222222222"}}"#;
        assert!(approval_of(&serde_json::from_str::<Value>(bad_rev).unwrap()).is_none());
        // Bad host inside the list.
        let bad_host = r#"{"deviceId":"d1","hosts":["localhost"],"revision":"11111111-1111-4111-8111-111111111111","consent":{"expectedRevision":null,"nonce":"22222222-2222-4222-8222-222222222222"}}"#;
        assert!(approval_of(&serde_json::from_str::<Value>(bad_host).unwrap()).is_none());
    }

    #[test]
    fn coverage_empty_means_widest() {
        let approval = approval_of(
            &serde_json::from_str::<Value>(
                r#"{"deviceId":"d1","hosts":[],"revision":"11111111-1111-4111-8111-111111111111","consent":{"expectedRevision":null,"nonce":"22222222-2222-4222-8222-222222222222"}}"#,
            )
            .unwrap(),
        )
        .unwrap();
        let rev = "11111111-1111-4111-8111-111111111111";
        assert!(approval_covers_host(
            &approval,
            "d1",
            rev,
            "anything.example.com"
        ));
        assert!(!approval_covers_host(
            &approval,
            "other",
            rev,
            "anything.example.com"
        ));
        assert!(!approval_covers_host(
            &approval,
            "d1",
            "22222222-2222-4222-8222-222222222222",
            "anything.example.com"
        ));
        assert!(desktop_covers(&[], &[]));
        assert!(!desktop_covers(&[], &["www.example.com".to_string()]));
        assert!(!desktop_covers(&["www.example.com".to_string()], &[]));
        assert!(desktop_covers(
            &["www.example.com".to_string(), "api.example.com".to_string()],
            &["api.example.com".to_string()],
        ));
    }
}
