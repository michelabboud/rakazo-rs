//! ECP1 vectors (ORG-25 X1-X6): every entry of
//! `data/ecp1-vectors.json`, generated with node:crypto
//! from the protocol in TS.

use rakazo_auth::provider_protocol::{
    canonical_request, canonical_provider_origin, decode_base64url, encode_base64url,
    open_provider_payload, pairable_user_id, provider_pairing_string, provider_request_key,
    provider_response_key, seal_provider_payload, sign_provider_request, sign_provider_response,
    PayloadScope,
};
use serde_json::Value;

fn vectors() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/ecp1-vectors.json");
    let text = std::fs::read_to_string(path).expect("vectors file");
    serde_json::from_str(&text).expect("vectors parse")
}

fn from_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("hex byte"))
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn derived_keys_and_pairing() {
    let v = vectors();
    let master = from_hex(v["masterKeyHex"].as_str().unwrap());
    assert_eq!(to_hex(&provider_request_key(&master)), v["requestKeyHex"].as_str().unwrap());
    assert_eq!(to_hex(&provider_response_key(&master)), v["responseKeyHex"].as_str().unwrap());
    assert_eq!(encode_base64url(&master), v["masterKeyB64url"].as_str().unwrap());
    assert_eq!(
        provider_pairing_string(
            v["connectionId"].as_str().unwrap(),
            v["userId"].as_str().unwrap(),
            &master,
        ),
        v["pairingString"].as_str().unwrap()
    );
    assert!(pairable_user_id("user_01"));
    assert!(!pairable_user_id("has.dot"));
    assert!(!pairable_user_id(""));
}

#[test]
fn request_signatures() {
    let v = vectors();
    let master = from_hex(v["masterKeyHex"].as_str().unwrap());
    for req in v["requests"].as_array().unwrap() {
        let canonical = canonical_request(
            req["method"].as_str().unwrap(),
            req["path"].as_str().unwrap(),
            req["ts"].as_str().unwrap(),
            req["nonce"].as_str().unwrap(),
            req["body"].as_str().unwrap(),
        );
        assert_eq!(canonical, req["canonical"].as_str().unwrap(), "canonical {}", req["path"]);
        assert_eq!(
            sign_provider_request(&master, &canonical),
            req["sig"].as_str().unwrap(),
            "sig {}",
            req["path"]
        );
    }
}

#[test]
fn response_signatures_and_fixed_bodies() {
    let v = vectors();
    let master = from_hex(v["masterKeyHex"].as_str().unwrap());
    for res in v["responses"].as_array().unwrap() {
        let status = res["status"].as_u64().unwrap() as u16;
        assert_eq!(
            sign_provider_response(&master, res["requestNonce"].as_str().unwrap(), status, res["body"].as_str().unwrap().as_bytes()),
            res["sig"].as_str().unwrap(),
            "sig status {status}"
        );
    }
    // The fixed error bodies the vectors pin (X3/Q3 classes read them by status).
    let bodies = &v["constantBodies"];
    assert_eq!(bodies["unauthorized"], "{\"error\":\"unauthorized\"}");
    assert_eq!(bodies["notAvailable"], "{\"error\":\"not_available\"}");
    assert_eq!(bodies["rateLimited"], "{\"error\":\"rate_limited\"}");
    assert_eq!(bodies["unavailable"], "{\"error\":\"unavailable\"}");
    assert_eq!(bodies["badRequest"], "{\"error\":\"bad_request\"}");
    assert_eq!(bodies["notFound"], "{\"error\":\"not_found\"}");
}

#[test]
fn sealed_payloads_open_and_reseal() {
    let v = vectors();
    let master = from_hex(v["masterKeyHex"].as_str().unwrap());
    for enc in v["encryption"].as_array().unwrap() {
        let scope = PayloadScope {
            kind: enc["kind"].as_str().unwrap(),
            connection_id: enc["connectionId"].as_str().unwrap(),
            item_id: enc["itemId"].as_str().unwrap(),
            origin: enc["origin"].as_str().unwrap(),
            nonce: enc["nonce"].as_str().unwrap(),
        };
        let opened = open_provider_payload(&master, &scope, enc["payload"].as_str().unwrap())
            .expect("payload opens");
        assert_eq!(opened, enc["plaintext"].as_str().unwrap(), "open {}", enc["kind"]);
        let iv = from_hex(enc["iv"].as_str().unwrap());
        let resealed = seal_provider_payload(&master, &scope, enc["plaintext"].as_str().unwrap(), &iv)
            .expect("reseal");
        assert_eq!(resealed, enc["payload"].as_str().unwrap(), "seal {}", enc["kind"]);
        // One changed byte in the payload refuses it.
        let mut tampered = enc["payload"].as_str().unwrap().to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(open_provider_payload(&master, &scope, &tampered).is_err());
    }
}

#[test]
fn strict_base64url_and_canonical_origin() {
    assert_eq!(decode_base64url("AAEC"), Some(vec![0, 1, 2]));
    assert!(decode_base64url("AAEC=").is_none(), "padding refused");
    assert!(decode_base64url("AA E").is_none(), "space refused");
    assert_eq!(canonical_provider_origin("https://EXAMPLE.com:443").as_deref(), Some("https://example.com"));
    assert_eq!(canonical_provider_origin("https://second.example.com/").as_deref(), Some("https://second.example.com"));
    assert_eq!(canonical_provider_origin("http://127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080"));
    assert!(canonical_provider_origin("https://example.com/path").is_none());
    assert!(canonical_provider_origin("https://user@example.com").is_none());
    assert!(canonical_provider_origin("https://example.com/?q=1").is_none());
    assert!(canonical_provider_origin("ftp://example.com").is_none());
}
