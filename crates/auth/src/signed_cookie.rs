//! TS sources: Better Auth 1.7.30 signed cookies
//! (`packages/better-auth/src/cookies/index.ts` `setSessionCookie` via
//! better-call `setSignedCookie`, and
//! `packages/better-auth/src/plugins/bearer/index.ts`), as used by
//! ~/projects/rakazo/packages/auth/src/index.ts `withSignedSessionToken`
//! (lines 1165-1186) and `signedBearer = bearer({ requireSignature: true })`
//! in account-security.ts.
//!
//! Scheme (exact): the cookie value is `<value>.<signature>` where
//! `signature = base64url-no-pad(HMAC-SHA256(key = secret bytes,
//! data = value bytes))` — `@better-auth/utils/hmac`
//! `createHMAC("SHA-256", "base64urlnopad")`. The value may arrive
//! percent-encoded (`%3D` padding etc.); verification percent-decodes
//! first, mirroring the bearer plugin's `tryDecode`.
//!
//! Session presentation rules ported for the Wave-8 guard:
//! - Cookie: a signed value must verify (a tampered signature is *not*
//!   downgraded to its raw prefix); a dotless legacy raw value is accepted
//!   as-is so pre-signing cookies keep working during cutover.
//! - Bearer: TS `requireSignature: true` refuses dotless bearers; without
//!   a configured secret (dev/tests) the presented token is used raw.

use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// HMAC-SHA256 signature of `value` under `secret`, base64url-no-pad.
pub fn sign_value_signature(value: &str, secret: &str) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(value.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

/// Sign a value the Better Auth way: `<value>.<base64urlnopad HMAC>`.
pub fn sign_value(value: &str, secret: &str) -> String {
    format!("{value}.{}", sign_value_signature(value, secret))
}

/// Verify a signed value and return the unsigned value. Percent-decodes
/// first (cookie values may arrive encoded). The signature comparison is
/// constant-time over the normalized signature text (padding and the
/// standard-alphabet `+`/`/` spellings of the same bytes are accepted,
/// matching what a browser/cookie jar may hand back).
pub fn verify_signed_value(signed: &str, secret: &str) -> Option<String> {
    let decoded = percent_decode(signed);
    let (value, signature) = decoded.split_once('.')?;
    if value.is_empty() || signature.is_empty() {
        return None;
    }
    let expected = sign_value_signature(value, secret);
    let presented = normalize_signature(signature);
    if constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
        Some(value.to_owned())
    } else {
        None
    }
}

/// Sign a raw session token for the session cookie / bearer presentation.
pub fn sign_session_token(token: &str, secret: &str) -> String {
    sign_value(token, secret)
}

/// Verify a signed session token, returning the raw token.
pub fn verify_signed_session_token(signed: &str, secret: &str) -> Option<String> {
    verify_signed_value(signed, secret)
}

/// Resolve a *cookie* presentation to the raw token: signed values must
/// verify; dotless legacy raw values pass through (cutover tolerance).
/// With no secret configured the presentation is used as-is.
pub fn raw_token_from_cookie(presented: &str, secret: Option<&str>) -> Option<String> {
    let presented = presented.trim();
    if presented.is_empty() {
        return None;
    }
    let Some(secret) = secret else {
        return Some(presented.to_owned());
    };
    if presented.contains('.') || presented.contains('%') {
        // Signed (possibly percent-encoded): a bad signature is a hard
        // reject, never a fallback to the raw prefix.
        if let Some(raw) = verify_signed_value(presented, secret) {
            return Some(raw);
        }
        // `%` without a dot (e.g. a padded signature was stripped of its
        // dot by a mangling jar) cannot verify; dotless-but-encoded raw
        // legacy values still pass once decoded.
        let decoded = percent_decode(presented);
        return (!decoded.contains('.')).then_some(decoded);
    }
    Some(presented.to_owned())
}

/// Resolve a *bearer* presentation to the raw token. With a secret set,
/// TS `bearer({ requireSignature: true })` refuses dotless bearers: only
/// a verifiable signed value resolves. Without a secret, raw passes.
pub fn raw_token_from_bearer(presented: &str, secret: Option<&str>) -> Option<String> {
    let presented = presented.trim();
    if presented.is_empty() {
        return None;
    }
    let Some(secret) = secret else {
        return Some(presented.to_owned());
    };
    verify_signed_value(presented, secret)
}

/// Sign iff a secret is configured; otherwise the raw value (dev mode
/// before `BETTER_AUTH_SECRET` is set, matching the pre-Wave-8 shape).
pub fn sign_or_raw(value: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) if !secret.is_empty() => sign_value(value, secret),
        _ => value.to_owned(),
    }
}

fn normalize_signature(signature: &str) -> String {
    signature
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

/// Minimal percent-decoding for cookie values (`%XX`); malformed escapes
/// are kept literally, mirroring the TS `tryDecode` fallback.
pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    // Same construction as `sessions::constant_time_eq` (kept local so
    // this module does not depend on session-token internals).
    let mut diff = (a.len() ^ b.len()) as u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    let tail = if a.len() > b.len() {
        &a[b.len()..]
    } else {
        &b[a.len()..]
    };
    for byte in tail {
        diff |= *byte;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    // HMAC-SHA256(key = 0x0b * 20, "Hi There"), RFC 4231 test case 1,
    // base64url-no-pad (computed independently with Python hmac).
    const RFC4231_SIG: &str = "sDRMYdjbOFNcqK_OrwvxK4gdwgDJgz2nJuk3bC4yz_c";
    // HMAC-SHA256(key = "test-secret-0123456789abcdef", "abcTOKEN").
    const RAKAZO_SIG: &str = "ChfxFv3Pnf-811wnFoQk0cunJtEDFfC_Ba1miCFUCgI";

    #[test]
    fn sign_matches_rfc4231_vector() {
        let key = "\u{0b}".repeat(20);
        assert_eq!(sign_value_signature("Hi There", &key), RFC4231_SIG);
        assert_eq!(
            sign_value("Hi There", &key),
            format!("Hi There.{RFC4231_SIG}")
        );
    }

    #[test]
    fn sign_matches_rakazo_secret_vector() {
        let signed = sign_session_token("abcTOKEN", "test-secret-0123456789abcdef");
        assert_eq!(signed, format!("abcTOKEN.{RAKAZO_SIG}"));
        assert_eq!(
            verify_signed_session_token(&signed, "test-secret-0123456789abcdef"),
            Some("abcTOKEN".to_owned())
        );
    }

    #[test]
    fn tamper_is_rejected() {
        let secret = "test-secret-0123456789abcdef";
        let signed = sign_session_token("abcTOKEN", secret);
        // Flipped signature character.
        let mut bad = signed.clone();
        bad.replace_range(signed.len() - 1.., "A");
        if bad == signed {
            bad.replace_range(signed.len() - 1.., "B");
        }
        assert_eq!(verify_signed_session_token(&bad, secret), None);
        // Tampered value with the original signature.
        assert_eq!(
            verify_signed_session_token(&signed.replace("abcTOKEN", "evilTOKEN"), secret),
            None
        );
        // Wrong secret.
        assert_eq!(verify_signed_session_token(&signed, "wrong-secret"), None);
        // Missing signature / empty parts.
        assert_eq!(verify_signed_session_token("abcTOKEN", secret), None);
        assert_eq!(verify_signed_session_token(".abc", secret), None);
        assert_eq!(verify_signed_session_token("abc.", secret), None);
        assert_eq!(verify_signed_session_token("", secret), None);
    }

    #[test]
    fn padded_and_percent_encoded_signatures_verify() {
        let secret = "test-secret-0123456789abcdef";
        let signed = sign_session_token("token", secret);
        // Padded spelling (`%3D` for `=` seen in the mobile cookie jar).
        let padded = format!("{signed}=");
        assert_eq!(
            verify_signed_session_token(&padded, secret),
            Some("token".to_owned())
        );
        let encoded = signed.replace('=', "%3D");
        let encoded = format!("{encoded}%3D");
        assert_eq!(
            verify_signed_session_token(&encoded, secret),
            Some("token".to_owned())
        );
    }

    #[test]
    fn cookie_accepts_signed_and_legacy_raw_but_not_tampered() {
        let secret_str = "test-secret-0123456789abcdef";
        let secret = Some(secret_str);
        let signed = sign_session_token("rawtok", secret_str);
        assert_eq!(
            raw_token_from_cookie(&signed, secret),
            Some("rawtok".to_owned())
        );
        // Legacy raw cookie (pre-signing) still resolves.
        assert_eq!(
            raw_token_from_cookie("rawtok", secret),
            Some("rawtok".to_owned())
        );
        // Tampered signed cookie: no fallback to the raw prefix.
        assert_eq!(raw_token_from_cookie(&format!("{signed}X"), secret), None);
        assert_eq!(raw_token_from_cookie("", secret), None);
        // No secret configured: presentation used as-is.
        assert_eq!(
            raw_token_from_cookie("rawtok", None),
            Some("rawtok".to_owned())
        );
    }

    #[test]
    fn bearer_requires_signature_when_secret_set() {
        let secret_str = "test-secret-0123456789abcdef";
        let secret = Some(secret_str);
        let signed = sign_session_token("rawtok", secret_str);
        assert_eq!(
            raw_token_from_bearer(&signed, secret),
            Some("rawtok".to_owned())
        );
        // TS requireSignature: a raw bearer is refused.
        assert_eq!(raw_token_from_bearer("rawtok", secret), None);
        assert_eq!(raw_token_from_bearer(&format!("{signed}X"), secret), None);
        // Legacy mode without a secret accepts the raw bearer.
        assert_eq!(
            raw_token_from_bearer("rawtok", None),
            Some("rawtok".to_owned())
        );
    }

    #[test]
    fn sign_or_raw_falls_back_without_secret() {
        assert_eq!(sign_or_raw("tok", None), "tok");
        assert_eq!(sign_or_raw("tok", Some("")), "tok");
        let signed = sign_or_raw("tok", Some("secret"));
        assert!(signed.starts_with("tok."));
        assert_eq!(
            verify_signed_session_token(&signed, "secret"),
            Some("tok".to_owned())
        );
    }
}
