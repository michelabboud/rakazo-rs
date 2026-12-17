//! Browser egress run tickets (ACC-15 T1): the signed bearer
//! strings a browser presents to join a tunnel and the desktop
//! app presents to accept one. Verification is parse-the-JSON
//! then compare the HMAC in constant time, after the length —
//! never string equality against a freshly signed ticket.
//! TS source: packages/adapters/src/devices/transport/
//! browser-egress-ticket.ts.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;

use rakazo_contracts::browser_egress::{consent_proof_of, parse_hosts, valid_uuid};
use rakazo_contracts::computers::BrowserEgressConsentProof;
use rakazo_contracts::ids::Id;

/// `MAX_EGRESS_MESSAGE_BYTES` (L7): one tunnel frame at most.
pub const MAX_EGRESS_MESSAGE_BYTES: usize = 128 * 1024;

/// The browser ticket payload (`browserTicket`): what a browser
/// must present, host header aside.
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserEgressTicket {
    pub device_id: String,
    pub hosts: Vec<String>,
    pub revision: String,
    pub consent: BrowserEgressConsentProof,
    pub user_id: String,
    pub space_id: String,
    pub bot_id: String,
    pub run_id: String,
    pub fence: i64,
}

/// The desktop ticket payload (`desktopTicket`).
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopEgressTicket {
    pub id: String,
    pub address: String,
    pub expires_at_ms: i64,
}

/// A verified ticket, either kind.
#[derive(Clone, Debug, PartialEq)]
pub enum BrowserEgressGrant {
    Browser(BrowserEgressTicket),
    Desktop(DesktopEgressTicket),
}

/// What `route_for_run` hands a run (`BrowserEgressRoute`).
#[derive(Clone, Debug, PartialEq)]
pub struct BrowserEgressRoute {
    pub relay: String,
    pub hosts: Vec<String>,
    pub ticket: String,
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac accepts any key");
    mac.update(message);
    mac.finalize().into_bytes().into()
}

fn b64url(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Signs and verifies egress tickets under a forward secret
/// (hex text, as the relay derives it).
pub struct Tickets {
    key: [u8; 32],
}

impl Tickets {
    /// Two-stage derivation (T1): HMAC the domain word under the
    /// secret, then HMAC the empty message under that.
    pub fn new(forward_secret_hex: &str) -> Self {
        let stage = hmac_sha256(
            forward_secret_hex.as_bytes(),
            b"rakazo:paired-browser-egress:v1",
        );
        Self {
            key: hmac_sha256(&stage, b""),
        }
    }

    fn sign(&self, payload: &Value) -> String {
        let text = payload.to_string();
        let signature = hmac_sha256(&self.key, text.as_bytes());
        format!("{}.{}", b64url(text.as_bytes()), b64url(&signature))
    }

    /// The browser ticket for one run route.
    pub fn browser(&self, ticket: &BrowserEgressTicket) -> String {
        self.sign(&json!({
            "kind": "browser",
            "deviceId": ticket.device_id,
            "hosts": ticket.hosts,
            "revision": ticket.revision,
            "consent": {
                "expectedRevision": ticket.consent.expected_revision,
                "nonce": ticket.consent.nonce,
            },
            "userId": ticket.user_id,
            "spaceId": ticket.space_id,
            "botId": ticket.bot_id,
            "runId": ticket.run_id,
            "fence": ticket.fence,
        }))
    }

    /// The desktop ticket naming one invite.
    pub fn desktop(&self, ticket: &DesktopEgressTicket) -> String {
        self.sign(&json!({
            "kind": "desktop",
            "id": ticket.id,
            "address": ticket.address,
            "expiresAt": ticket.expires_at_ms,
        }))
    }

    /// Verifies a `Bearer` ticket header. Desktop tickets past
    /// their expiry never verify; browser tickets never expire.
    pub fn verify(&self, header: Option<&str>, now_ms: i64) -> Option<BrowserEgressGrant> {
        let supplied = header?.strip_prefix("Bearer ")?;
        let (encoded_payload, encoded_signature) = supplied.split_once('.')?;
        if encoded_payload.is_empty()
            || encoded_payload.len() > 7500
            || !encoded_payload
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || encoded_signature.len() != 43
            || !encoded_signature
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return None;
        }
        let signature = URL_SAFE_NO_PAD.decode(encoded_signature).ok()?;
        if signature.len() != 32 {
            return None;
        }
        let payload_bytes = URL_SAFE_NO_PAD.decode(encoded_payload).ok()?;
        let text = std::str::from_utf8(&payload_bytes).ok()?;
        let expected = hmac_sha256(&self.key, text.as_bytes());
        if !constant_time_eq(&expected, &signature) {
            return None;
        }
        let value: Value = serde_json::from_str(text).ok()?;
        parse_grant(&value, now_ms)
    }
}

fn id_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let text = object.get(key)?.as_str()?;
    Id::new(text).ok().map(|id| id.to_string())
}

fn parse_grant(value: &Value, now_ms: i64) -> Option<BrowserEgressGrant> {
    let object = value.as_object()?;
    match object.get("kind")?.as_str()? {
        "browser" => {
            let fence = object.get("fence")?.as_i64()?;
            if fence < 0 {
                return None;
            }
            Some(BrowserEgressGrant::Browser(BrowserEgressTicket {
                device_id: id_field(object, "deviceId")?,
                hosts: parse_hosts(object.get("hosts")?)?,
                revision: {
                    let text = object.get("revision")?.as_str()?;
                    if valid_uuid(text) {
                        text.to_string()
                    } else {
                        return None;
                    }
                },
                consent: consent_proof_of(object.get("consent")?)?,
                user_id: id_field(object, "userId")?,
                space_id: id_field(object, "spaceId")?,
                bot_id: id_field(object, "botId")?,
                run_id: id_field(object, "runId")?,
                fence,
            }))
        }
        "desktop" => {
            let expires = object.get("expiresAt")?.as_f64()?;
            if !expires.is_finite() || (expires as i64) <= now_ms {
                return None;
            }
            Some(BrowserEgressGrant::Desktop(DesktopEgressTicket {
                id: id_field(object, "id")?,
                address: id_field(object, "address")?,
                expires_at_ms: expires as i64,
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn browser_ticket() -> BrowserEgressTicket {
        BrowserEgressTicket {
            device_id: "dev-1".to_string(),
            hosts: vec!["www.example.com".to_string()],
            revision: "11111111-1111-4111-8111-111111111111".to_string(),
            consent: BrowserEgressConsentProof {
                expected_revision: None,
                nonce: "22222222-2222-4222-8222-222222222222".to_string(),
            },
            user_id: "user-1".to_string(),
            space_id: "space-1".to_string(),
            bot_id: "bot-1".to_string(),
            run_id: "run-1".to_string(),
            fence: 7,
        }
    }

    #[test]
    fn browser_ticket_round_trips_and_tampering_fails() {
        let secret = "ab".repeat(32);
        let tickets = Tickets::new(&secret);
        let signed = tickets.browser(&browser_ticket());
        let header = format!("Bearer {signed}");
        let grant = tickets.verify(Some(&header), 1_700_000_000_000).unwrap();
        assert_eq!(grant, BrowserEgressGrant::Browser(browser_ticket()));
        // Flip one payload character: the signature must fail.
        let mut flipped = signed.clone();
        let first = flipped.remove(0);
        flipped.insert(0, if first == 'A' { 'B' } else { 'A' });
        assert!(
            tickets
                .verify(Some(&format!("Bearer {flipped}")), 0)
                .is_none()
        );
        // Wrong secret, missing bearer, short signature, no dot.
        assert!(Tickets::new("cd").verify(Some(&header), 0).is_none());
        assert!(tickets.verify(Some(&signed), 0).is_none());
        assert!(tickets.verify(Some("Bearer abc.def"), 0).is_none());
        assert!(tickets.verify(Some("Bearer nodothere"), 0).is_none());
        assert!(tickets.verify(None, 0).is_none());
    }

    #[test]
    fn desktop_ticket_expires() {
        let tickets = Tickets::new("ab");
        let signed = tickets.desktop(&DesktopEgressTicket {
            id: "invite-1".to_string(),
            address: "http://127.0.0.1:3100".to_string(),
            expires_at_ms: 2_000,
        });
        let header = format!("Bearer {signed}");
        assert!(tickets.verify(Some(&header), 1_999).is_some());
        assert!(tickets.verify(Some(&header), 2_000).is_none());
        assert!(tickets.verify(Some(&header), 2_001).is_none());
    }

    #[test]
    fn node_fixture_verifies() {
        // Signed with node crypto by the TS two-stage HMAC over
        // the payload JSON below (fixture generated in the
        // ACC-15 build; secret is "ab" x 32 hex chars, clock 0).
        let signed = "eyJraW5kIjoiYnJvd3NlciIsImRldmljZUlkIjoiZGV2LTEiLCJob3N0cyI6WyJ3d3cuZXhhbXBsZS5jb20iXSwicmV2aXNpb24iOiIxMTExMTExMS0xMTExLTQxMTEtODExMS0xMTExMTExMTExMTEiLCJjb25zZW50Ijp7ImV4cGVjdGVkUmV2aXNpb24iOm51bGwsIm5vbmNlIjoiMjIyMjIyMjItMjIyMi00MjIyLTgyMjItMjIyMjIyMjIyMjIyIn0sInVzZXJJZCI6InVzZXItMSIsInNwYWNlSWQiOiJzcGFjZS0xIiwiYm90SWQiOiJib3QtMSIsInJ1bklkIjoicnVuLTEiLCJmZW5jZSI6N30.CkkAs6Ldlb9J0ENTzlaOauQoFvhlODfz0HPLrWEqXzs";
        let secret = "ab".repeat(32);
        let grant = Tickets::new(&secret)
            .verify(Some(&format!("Bearer {signed}")), 0)
            .expect("node-signed ticket verifies");
        assert_eq!(grant, BrowserEgressGrant::Browser(browser_ticket()));
    }
}
