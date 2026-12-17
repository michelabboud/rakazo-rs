//! Signed Stripe events (BIL-6, W1–W5): verify the
//! `stripe-signature` header over the raw body bytes and
//! extract the customer — or the disputed charge — to
//! re-sync. TS source:
//! `packages/adapters/src/providers/billing/stripe/stripe-billing.ts`
//! (`parseStripeWebhook`, `signStripeWebhook`).
//!
//! The parser keeps no state: the same event twice gives
//! the same answer; the guarantee that a repeat grants
//! nothing belongs to the ledger (BIL-2) and the webhook
//! route (BIL-9).

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

const WEBHOOK_TOLERANCE_SECONDS: f64 = 300.0;

const SYNC_EVENT_TYPES: &[&str] = &[
    "checkout.session.completed",
    "checkout.session.async_payment_succeeded",
    "customer.deleted",
    "invoice.paid",
    "invoice.payment_failed",
    "charge.refunded",
    "charge.dispute.created",
    "charge.dispute.closed",
    "charge.dispute.funds_withdrawn",
    "charge.dispute.funds_reinstated",
];

/// What a signed event names: the customer to re-sync, the
/// disputed payment to resolve, or nothing (`Ignored`).
/// `NotAuthentic` is TS `null`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WebhookOutcome {
    Customer(String),
    Payment(String),
    Ignored,
    NotAuthentic,
}

/// `stripe-signature` header value for `body` at
/// `timestamp` (seconds).
pub fn sign_stripe_webhook(secret: &str, body: &[u8], timestamp: i64) -> String {
    format!("t={timestamp},v1={}", sign(secret, timestamp as f64, body))
}

fn sign(secret: &str, timestamp: f64, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac accepts any key length");
    mac.update(format!("{}.", format_js_number(timestamp)).as_bytes());
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Verify a Stripe-signed webhook and extract the customer,
/// or disputed charge, to re-sync.
pub fn parse_stripe_webhook(
    secret: &str,
    raw_body: &[u8],
    signature_header: Option<&str>,
    now_ms: i64,
) -> WebhookOutcome {
    let header = signature_header.unwrap_or("");
    let mut timestamp: Option<f64> = None;
    let mut signatures: Vec<&str> = Vec::new();
    for part in header.split(',') {
        let mut split = part.split('=');
        let key = split.next().unwrap_or("");
        let value = split.next().unwrap_or("");
        match key {
            "t" if timestamp.is_none() => {
                timestamp = Some(js_number(value));
            }
            "v1" => signatures.push(value),
            _ => {}
        }
    }
    let Some(timestamp) = timestamp else {
        return WebhookOutcome::NotAuthentic;
    };
    if !timestamp.is_finite() {
        return WebhookOutcome::NotAuthentic;
    }
    if (now_ms as f64 / 1000.0 - timestamp).abs() > WEBHOOK_TOLERANCE_SECONDS {
        return WebhookOutcome::NotAuthentic;
    }
    let expected = sign(secret, timestamp, raw_body);
    let authentic = signatures
        .iter()
        .any(|candidate| constant_time_eq(candidate.as_bytes(), expected.as_bytes()));
    if !authentic {
        return WebhookOutcome::NotAuthentic;
    }

    let Ok(event) = serde_json::from_slice::<Value>(raw_body) else {
        return WebhookOutcome::Ignored;
    };
    let event_type = event
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !SYNC_EVENT_TYPES.contains(&event_type)
        && !event_type.starts_with("customer.subscription.")
    {
        return WebhookOutcome::Ignored;
    }
    let object = event
        .get("data")
        .and_then(|data| data.get("object"))
        .cloned()
        .unwrap_or(Value::Null);
    let customer_value = if object.get("object").and_then(Value::as_str) == Some("customer") {
        object.get("id")
    } else {
        object.get("customer")
    };
    let customer_id = match customer_value {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::Object(_)) => customer_value
            .and_then(|value| value.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        _ => None,
    };
    if let Some(customer_id) = customer_id {
        return WebhookOutcome::Customer(customer_id);
    }
    // A dispute names only its charge.
    if object.get("object").and_then(Value::as_str) == Some("dispute")
        && let Some(charge) = object.get("charge").and_then(Value::as_str)
    {
        return WebhookOutcome::Payment(charge.to_owned());
    }
    WebhookOutcome::Ignored
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// JS `Number(string)` for the header timestamp.
fn js_number(value: &str) -> f64 {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        return i64::from_str_radix(hex, 16).map(|n| n as f64).unwrap_or(f64::NAN);
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

/// JS template-string formatting of a number: integers
/// without a fraction, shortest round-trip otherwise.
fn format_js_number(value: f64) -> String {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        return format!("{}", value as i64);
    }
    format!("{value}")
}
