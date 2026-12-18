//! AWS Signature Version 4 signing, built from `hmac` + `sha2`
//! (no AWS crate). Canonical rules per the AWS SigV4 spec: the
//! path is encoded once segment by segment (`/` stays), query
//! pairs sort by encoded name, signed headers are lowercased
//! names with single-trimmed values, and the payload hash is the
//! real SHA-256 of the part.

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("hmac accepts any key length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The payload hash of an empty body.
pub const EMPTY_PAYLOAD_HASH: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// URI-encode one component: unreserved bytes pass, everything
/// else becomes uppercase `%XX`. Slashes stay only when
/// `keep_slash` (canonical paths, never query values).
pub fn uri_encode(value: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b'/' if keep_slash => out.push('/'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The canonical URI: each segment encoded once, separators kept.
/// An empty path canonicalizes to `/`.
pub fn canonical_uri(path: &str) -> String {
    if path.is_empty() {
        return "/".to_owned();
    }
    path.split('/')
        .map(|segment| uri_encode(segment, false))
        .collect::<Vec<_>>()
        .join("/")
}

/// The canonical query string: pairs sorted by encoded name (then
/// value), joined as `name=value`; a valueless pair keeps its `=`.
pub fn canonical_query(params: &[(String, String)]) -> String {
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(name, value)| (uri_encode(name, false), uri_encode(value, false)))
        .collect();
    encoded.sort();
    encoded
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Long date in SigV4 form (`20150830T123600Z`).
pub fn amz_date(moment: chrono::DateTime<chrono::Utc>) -> String {
    moment.format("%Y%m%dT%H%M%SZ").to_string()
}

/// The signer for one credential set and region.
pub struct Signer {
    access_key_id: String,
    secret_access_key: String,
    region: String,
    service: String,
}

impl Signer {
    pub fn new(access_key_id: &str, secret_access_key: &str, region: &str, service: &str) -> Self {
        Self {
            access_key_id: access_key_id.to_owned(),
            secret_access_key: secret_access_key.to_owned(),
            region: region.to_owned(),
            service: service.to_owned(),
        }
    }

    /// The `Authorization` header value for one request. `host`
    /// is signed as given; `extra_headers` are signed alongside
    /// `host`, `x-amz-content-sha256` and `x-amz-date`.
    #[allow(clippy::too_many_arguments)]
    pub fn authorization(
        &self,
        method: &str,
        host: &str,
        path: &str,
        query: &[(String, String)],
        payload_hash: &str,
        date: &str,
        extra_headers: &[(String, String)],
    ) -> String {
        self.authorization_ex(
            method,
            host,
            path,
            query,
            payload_hash,
            date,
            extra_headers,
            true,
        )
    }

    /// As [`Signer::authorization`], with the option to leave the
    /// payload-hash header unsigned (the AWS documentation's IAM
    /// example signs without it; S3 requests always sign it).
    #[allow(clippy::too_many_arguments)]
    pub fn authorization_ex(
        &self,
        method: &str,
        host: &str,
        path: &str,
        query: &[(String, String)],
        payload_hash: &str,
        date: &str,
        extra_headers: &[(String, String)],
        sign_payload_hash: bool,
    ) -> String {
        let mut headers: Vec<(String, String)> = vec![
            ("host".to_owned(), host.to_owned()),
            ("x-amz-date".to_owned(), date.to_owned()),
        ];
        if sign_payload_hash {
            headers.push(("x-amz-content-sha256".to_owned(), payload_hash.to_owned()));
        }
        headers.extend(
            extra_headers
                .iter()
                .map(|(name, value)| (name.to_lowercase(), value.trim().to_owned())),
        );
        headers.sort();
        let canonical_headers = headers
            .iter()
            .map(|(name, value)| format!("{name}:{value}\n"))
            .collect::<String>();
        let signed_headers = headers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical_request = format!(
            "{method}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
            canonical_uri(path),
            canonical_query(query),
        );
        let date_stamp = &date[..8];
        let scope = format!("{date_stamp}/{}/{}/aws4_request", self.region, self.service);
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let signature = hex_bytes(&hmac(
            &self.signing_key(date_stamp),
            string_to_sign.as_bytes(),
        ));
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.access_key_id,
        )
    }

    fn signing_key(&self, date_stamp: &str) -> Vec<u8> {
        let k_date = hmac(
            format!("AWS4{}", self.secret_access_key).as_bytes(),
            date_stamp.as_bytes(),
        );
        let k_region = hmac(&k_date, self.region.as_bytes());
        let k_service = hmac(&k_region, self.service.as_bytes());
        hmac(&k_service, b"aws4_request")
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
