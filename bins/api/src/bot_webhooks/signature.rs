//! Sender proofs for the webhook receivers (MEM-21 W5/W6):
//! TS `webhook-signature.ts` (Standard Webhooks) plus the
//! constant-time bearer comparison from
//! `packages/core/src/node/secrets-guard.ts`.

use base64::Engine;
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// How far a signed delivery's timestamp may sit from the
/// server clock, either way (TS
/// `WEBHOOK_SIGNATURE_TOLERANCE_SECONDS`).
pub const WEBHOOK_SIGNATURE_TOLERANCE_SECONDS: i64 = 5 * 60;

/// Constant-time string equality (TS `timingSafeStringEqual`):
/// a length mismatch answers false before any byte compares.
pub fn timing_safe_string_equal(supplied: Option<&str>, expected: &str) -> bool {
    let candidate = supplied.unwrap_or("");
    let (actual, candidate) = (expected.as_bytes(), candidate.as_bytes());
    if actual.len() != candidate.len() {
        return false;
    }
    let mut difference = 0u8;
    for (want, got) in actual.iter().zip(candidate.iter()) {
        difference |= want ^ got;
    }
    difference == 0
}

/// Constant-time bearer comparison (TS `hasValidBearerToken`):
/// a case-insensitive `Bearer ` prefix, then the token itself.
pub fn has_valid_bearer_token(authorization: Option<&str>, expected_token: &str) -> bool {
    let supplied = authorization.and_then(|header| {
        header
            .get(..7)
            .filter(|prefix| prefix.eq_ignore_ascii_case("bearer "))
            .map(|_| &header[7..])
    });
    timing_safe_string_equal(supplied, expected_token)
}

fn hmac_sha256(secret: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(secret).expect("a key of any size is accepted");
    for part in parts {
        mac.update(part);
    }
    mac.finalize().into_bytes().into()
}

/// Checks a Standard Webhooks signature: `v1,` + base64
/// HMAC-SHA256 of `{id}.{timestamp}.{body}`, keyed with the
/// secret's own bytes. Any listed `v1,` signature may match;
/// every one is compared. A stale or future timestamp fails
/// (TS `hasValidWebhookSignature`).
pub fn has_valid_webhook_signature(
    id: Option<&str>,
    timestamp: Option<&str>,
    signature: Option<&str>,
    secret: &str,
    raw: &[u8],
    now_seconds: i64,
) -> bool {
    let (Some(id), Some(timestamp), Some(signature)) = (id, timestamp, signature) else {
        return false;
    };
    if timestamp.is_empty()
        || timestamp.len() > 12
        || !timestamp.bytes().all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let Ok(stamp) = timestamp.parse::<i64>() else {
        return false;
    };
    if (now_seconds - stamp).abs() > WEBHOOK_SIGNATURE_TOLERANCE_SECONDS {
        return false;
    }
    let expected = hmac_sha256(
        secret.as_bytes(),
        &[format!("{id}.{timestamp}.").as_bytes(), raw],
    );
    let mut valid = false;
    for entry in signature.split(' ') {
        let Some(encoded) = entry.strip_prefix("v1,") else {
            continue;
        };
        let Ok(candidate) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            continue;
        };
        if candidate.len() == expected.len() {
            let mut difference = 0u8;
            for (want, got) in expected.iter().zip(candidate.iter()) {
                difference |= want ^ got;
            }
            if difference == 0 {
                valid = true;
            }
        }
    }
    valid
}
