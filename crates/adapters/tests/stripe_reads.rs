//! BIL-6 acceptance: Stripe reads, signed events, and the
//! transport rules (H1–H9, W1–W5, R1–R9, C1–C7, L1, X1),
//! ported from TS `stripe-billing.test.ts`,
//! `stripe-credits.test.ts`, and
//! `stripe-plan-payments.test.ts` read halves, plus the
//! plan's added cases 4–8. Write-side cases (checkouts,
//! seats, cancel, portal, balance credit) belong to BIL-7.

#[path = "support/stripe_emulator.rs"]
mod stripe_emulator;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::DateTime;
use serde_json::{Value, json};

use rakazo_adapters::billing::stripe_client::encode_stripe_form;
use rakazo_adapters::billing::stripe_reads::{
    billing_config_from_env, byok_tier_of, map_stripe_subscription_status,
};
use rakazo_adapters::billing::{
    BillingCreditPurchase, BillingError, BillingInterval, BillingPlanPayment, BillingPrice,
    BillingProvider, BillingSubscriptionStatus, HttpMethod, StripeBillingConfig,
    StripeBillingProvider, StripeClient, WebhookOutcome, parse_stripe_webhook,
    sign_stripe_webhook,
};
use stripe_emulator::{Failure, StripeEmulator};

const SECRET: &str = "sk_test_fixture";
const WHSEC: &str = "whsec_fixture";

fn setup() -> (Arc<StripeEmulator>, StripeBillingProvider, Arc<Mutex<Vec<u64>>>) {
    let emulator = Arc::new(StripeEmulator::new());
    let sleeps = Arc::new(Mutex::new(Vec::<u64>::new()));
    let recorded = sleeps.clone();
    let provider = StripeBillingProvider::new(StripeBillingConfig {
        secret_key: SECRET.to_owned(),
        webhook_secret: WHSEC.to_owned(),
        price_id: Some("price_legacy".to_owned()),
        api_base: Some("https://api.stripe.com".to_owned()),
        transport: Some(emulator.clone()),
        sleep: Some(Arc::new(move |delay: Duration| {
            recorded.lock().unwrap().push(delay.as_millis() as u64);
            Box::pin(async {})
        })),
        now: None,
    });
    (emulator, provider, sleeps)
}

fn price_fixture() -> Value {
    json!({
        "id": "price_legacy",
        "unit_amount": 1200,
        "currency": "usd",
        "recurring": { "interval": "month", "interval_count": 1 }
    })
}

fn subscription(
    id: &str,
    status: &str,
    created: i64,
) -> Value {
    json!({
        "id": id,
        "status": status,
        "created": created,
        "items": { "data": [{ "id": "si_1", "price": { "id": "price_legacy" } }] }
    })
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// TS stripe-billing.test.ts:52 (H2).
#[test]
fn form_encoding_nested_keys_omit_nulls() {
    let encoded = encode_stripe_form(&json!({
        "a": [{ "price": "p", "quantity": 2 }],
        "b": { "c": null },
        "d": true,
    }));
    assert_eq!(
        percent_decode(&encoded),
        "a[0][price]=p&a[0][quantity]=2&d=true"
    );
}

// TS stripe-billing.test.ts:287 (R3).
#[test]
fn status_mapping_collapses_to_the_neutral_set() {
    for status in ["trialing", "active", "past_due", "incomplete", "unpaid", "paused"] {
        assert_eq!(
            map_stripe_subscription_status(status).as_str(),
            status,
            "{status}"
        );
    }
    for status in ["canceled", "incomplete_expired"] {
        assert_eq!(
            map_stripe_subscription_status(status),
            BillingSubscriptionStatus::Canceled
        );
    }
}

// TS stripe-billing.test.ts:605, :616, :625 (H9).
#[test]
fn config_from_env_rules() {
    assert!(billing_config_from_env(None, None, None).unwrap().is_none());
    let full = billing_config_from_env(Some(" sk_test_fake "), Some("whsec_fake"), Some("price_fake"))
        .unwrap()
        .expect("complete config");
    assert_eq!(full.secret_key, "sk_test_fake");
    assert_eq!(full.price_id.as_deref(), Some("price_fake"));

    let no_price = billing_config_from_env(Some("sk_test_fake"), Some("whsec_fake"), None)
        .unwrap()
        .expect("credits without legacy price");
    assert!(no_price.price_id.is_none());

    let partial = billing_config_from_env(Some("sk_test_fake"), None, None)
        .unwrap_err()
        .to_string();
    assert!(partial.contains("STRIPE_WEBHOOK_SECRET"), "{partial}");
    let only_price = billing_config_from_env(None, None, Some("price_fake"))
        .unwrap_err()
        .to_string();
    assert!(only_price.contains("STRIPE_SECRET_KEY"), "{only_price}");
    assert!(only_price.contains("STRIPE_WEBHOOK_SECRET"), "{only_price}");

    // Blank counts as missing; all-blank is disabled, not partial.
    assert!(billing_config_from_env(Some("  "), Some(""), None)
        .unwrap()
        .is_none());
}

// TS :555, :567, :593 and added cases 4, 5, 6 (W1–W5).
#[test]
fn webhook_signing_and_parsing() {
    let now_ms: i64 = 1_800_000_000_000;
    let t = now_ms / 1000;

    // :555 customer.deleted names the customer.
    let body = br#"{"type":"customer.deleted","data":{"object":{"id":"cus_1","object":"customer","deleted":true}}}"#;
    let header = sign_stripe_webhook(WHSEC, body, t);
    assert_eq!(
        parse_stripe_webhook(WHSEC, body, Some(&header), now_ms),
        WebhookOutcome::Customer("cus_1".to_owned())
    );

    // :567 a dispute names its charge.
    let body = br#"{"type":"charge.dispute.closed","data":{"object":{"id":"dp_1","object":"dispute","charge":"ch_1","status":"lost"}}}"#;
    let header = sign_stripe_webhook(WHSEC, body, t);
    assert_eq!(
        parse_stripe_webhook(WHSEC, body, Some(&header), now_ms),
        WebhookOutcome::Payment("ch_1".to_owned())
    );

    // :593 any matching v1 is enough; malformed JSON is Ignored.
    let body = b"not json";
    let valid = sign_stripe_webhook(WHSEC, body, t);
    let mixed = format!("t={t},v1=deadbeef,{}", valid.split(',').nth(1).unwrap());
    assert_eq!(
        parse_stripe_webhook(WHSEC, body, Some(&mixed), now_ms),
        WebhookOutcome::Ignored
    );
    assert_eq!(
        parse_stripe_webhook("whsec_other", body, Some(&mixed), now_ms),
        WebhookOutcome::NotAuthentic
    );

    // Added 4: outside the 300 s window either way is not
    // authentic; inside it is.
    let body = br#"{"type":"invoice.paid","data":{"object":{"customer":"cus_1"}}}"#;
    for (offset, authentic) in [(-301i64, false), (301, false), (-299, true), (299, true)] {
        let header = sign_stripe_webhook(WHSEC, body, t + offset);
        let outcome = parse_stripe_webhook(WHSEC, body, Some(&header), now_ms);
        if authentic {
            assert_eq!(
                outcome,
                WebhookOutcome::Customer("cus_1".to_owned()),
                "offset {offset}"
            );
        } else {
            assert_eq!(outcome, WebhookOutcome::NotAuthentic, "offset {offset}");
        }
    }

    // Added 5: one changed byte breaks the signature, and a
    // non-UTF-8 body still verifies (then is Ignored as not
    // JSON) because the signature covers the raw bytes.
    let header = sign_stripe_webhook(WHSEC, body, t);
    let mut tampered = body.to_vec();
    *tampered.last_mut().unwrap() = b'X';
    assert_eq!(
        parse_stripe_webhook(WHSEC, &tampered, Some(&header), now_ms),
        WebhookOutcome::NotAuthentic
    );
    let raw: &[u8] = b"\xff\xfe{}";
    let header = sign_stripe_webhook(WHSEC, raw, t);
    assert_eq!(
        parse_stripe_webhook(WHSEC, raw, Some(&header), now_ms),
        WebhookOutcome::Ignored
    );

    // Added 6: the same event twice gives the same result.
    let body = br#"{"type":"customer.subscription.updated","data":{"object":{"customer":{"id":"cus_9"}}}}"#;
    let header = sign_stripe_webhook(WHSEC, body, t);
    let first = parse_stripe_webhook(WHSEC, body, Some(&header), now_ms);
    let second = parse_stripe_webhook(WHSEC, body, Some(&header), now_ms);
    assert_eq!(first, second);
    assert_eq!(first, WebhookOutcome::Customer("cus_9".to_owned()));

    // Types outside the sync set are Ignored even when named.
    let body = br#"{"type":"payment_intent.succeeded","data":{"object":{"customer":"cus_1"}}}"#;
    let header = sign_stripe_webhook(WHSEC, body, t);
    assert_eq!(
        parse_stripe_webhook(WHSEC, body, Some(&header), now_ms),
        WebhookOutcome::Ignored
    );

    // A dispute without a charge names nothing.
    let body = br#"{"type":"charge.dispute.created","data":{"object":{"object":"dispute","status":"needs_response"}}}"#;
    let header = sign_stripe_webhook(WHSEC, body, t);
    assert_eq!(
        parse_stripe_webhook(WHSEC, body, Some(&header), now_ms),
        WebhookOutcome::Ignored
    );
}

// R7 tier naming (TS byokTierOf).
#[test]
fn byok_tier_names() {
    assert_eq!(byok_tier_of(Some("rakazo_byok_pro_monthly_4900")), rakazo_contracts::billing::ByokTier::Pro);
    assert_eq!(byok_tier_of(Some("rakazo_byok_max_yearly_94800")), rakazo_contracts::billing::ByokTier::Max);
    assert_eq!(byok_tier_of(Some("rakazo_byok_ultra_monthly_19900")), rakazo_contracts::billing::ByokTier::Ultra);
    assert_eq!(byok_tier_of(Some("rakazo_byok_monthly_1500")), rakazo_contracts::billing::ByokTier::Standard);
    assert_eq!(byok_tier_of(Some("rakazo_byok_yearly_14400")), rakazo_contracts::billing::ByokTier::Standard);
    assert_eq!(byok_tier_of(None), rakazo_contracts::billing::ByokTier::Standard);
}

// --- Transport (H1–H9) through get_price and the client. ---

#[tokio::test]
async fn get_price_reads_and_requires_the_price_id() {
    let (emulator, provider, _) = setup();
    emulator.route("/v1/prices/price_legacy", price_fixture());
    let price = provider.get_price().await.unwrap();
    assert_eq!(
        price,
        BillingPrice {
            amount: 1200,
            currency: "usd".to_owned(),
            interval: BillingInterval::Month,
            interval_count: 1,
        }
    );

    let (emulator2, _, _) = setup();
    let mut config_price = StripeBillingConfig::new(SECRET.to_owned(), WHSEC.to_owned());
    config_price.transport = Some(emulator2.clone());
    let bare = StripeBillingProvider::new(config_price);
    let error = bare.get_price().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Legacy subscription price is not configured"
    );
    assert!(emulator2.requests().is_empty());
}

// TS retry table (:444–509) through get_price (H4, H5).
#[tokio::test]
async fn transport_retry_rules() {
    let cases: Vec<(Vec<Failure>, usize, Vec<u64>, bool)> = vec![
        (
            vec![Failure::new(429, "Too many requests")],
            2,
            vec![500],
            true,
        ),
        (
            vec![
                Failure::new(429, "slow").header("Retry-After", "2"),
                Failure::new(503, "busy").header("Retry-After", "60"),
            ],
            3,
            vec![2000, 5000],
            true,
        ),
        (
            vec![Failure::new(400, "lock").header("Stripe-Should-Retry", "true")],
            2,
            vec![500],
            true,
        ),
        (
            vec![Failure::new(500, "boom").header("Stripe-Should-Retry", "false")],
            1,
            vec![],
            false,
        ),
        (vec![Failure::new(400, "bad")], 1, vec![], false),
        (
            (0..5).map(|_| Failure::new(429, "Too many requests")).collect(),
            3,
            vec![500, 1000],
            false,
        ),
    ];
    for (failures, attempts, sleeps, ok) in cases {
        let (emulator, provider, recorded) = setup();
        emulator.route("/v1/prices/price_legacy", price_fixture());
        for failure in failures {
            emulator.fail_next(failure);
        }
        let succeeded = provider.get_price().await.is_ok();
        assert_eq!(succeeded, ok);
        assert_eq!(emulator.requests().len(), attempts);
        assert_eq!(*recorded.lock().unwrap(), sleeps);
    }
}

// TS :529 (H7) and added case 8: the secret key never
// appears in error text or Debug output.
#[tokio::test]
async fn errors_and_debug_hide_the_secret_key() {
    let (emulator, provider, _) = setup();
    emulator.route("/v1/prices/price_legacy", price_fixture());
    emulator.fail_next(Failure::new(400, format!("Bad key {SECRET} rejected")));
    let error = provider.get_price().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Stripe request failed (400): Bad key [redacted] rejected"
    );
    assert!(!format!("{error:?}").contains(SECRET));
    let debug = format!("{provider:?}");
    assert!(!debug.contains(SECRET), "{debug}");
    assert!(!debug.contains(WHSEC), "{debug}");
}

// H6: an oversized 2xx answer is Invalid Stripe response.
#[tokio::test]
async fn oversized_response_is_invalid() {
    let (emulator, provider, _) = setup();
    emulator.route("/v1/prices/price_legacy", price_fixture());
    emulator.oversized_next_response();
    let error = provider.get_price().await.unwrap_err();
    assert_eq!(error.to_string(), "Invalid Stripe response");
}

// H7: resource_missing on customer maps to CustomerNotFound.
#[tokio::test]
async fn customer_missing_maps_to_not_found() {
    let (emulator, provider, _) = setup();
    emulator.route("/v1/prices/price_legacy", price_fixture());
    emulator.fail_next(
        Failure::new(404, "No such customer")
            .error_type("invalid_request_error")
            .code("resource_missing")
            .param("customer"),
    );
    let error = provider.get_price().await.unwrap_err();
    assert!(matches!(error, BillingError::CustomerNotFound));
}

// Added case 7 (H5) and TS :419 adapted to the client:
// a connection that breaks mid-POST is not sent again, and
// the idempotency key is fresh per call, shared across its
// retries, and absent on GET/DELETE.
#[tokio::test]
async fn post_break_is_not_resent_and_idempotency_keys() {
    let emulator = Arc::new(StripeEmulator::new());
    let sleeps = Arc::new(Mutex::new(Vec::<u64>::new()));
    let recorded = sleeps.clone();
    let client = StripeClient::new(
        SECRET.to_owned(),
        Some("https://api.stripe.com".to_owned()),
        Some(emulator.clone()),
        Some(Arc::new(move |delay: Duration| {
            recorded.lock().unwrap().push(delay.as_millis() as u64);
            Box::pin(async {})
        })),
    );
    emulator.route("/v1/customers", json!({ "id": "cus_1" }));

    emulator.break_next_request();
    let error = client
        .request(
            HttpMethod::Post,
            "/v1/customers",
            Some(&json!({ "email": "a@example.com" })),
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, BillingError::Transport(_)), "{error:?}");
    assert_eq!(emulator.requests().len(), 1, "the broken POST was not resent");

    client
        .request(
            HttpMethod::Post,
            "/v1/customers",
            Some(&json!({ "email": "a@example.com" })),
            None,
        )
        .await
        .unwrap();
    client
        .request(
            HttpMethod::Post,
            "/v1/customers",
            Some(&json!({ "email": "b@example.com" })),
            None,
        )
        .await
        .unwrap();
    let all_requests = emulator.requests();
    let posts: Vec<&stripe_emulator::RecordedRequest> = all_requests
        .iter()
        .filter(|r| r.method == HttpMethod::Post)
        .collect();
    let key_of = |r: &stripe_emulator::RecordedRequest| {
        r.header("idempotency-key").expect("POST carries a key").to_owned()
    };
    assert_ne!(key_of(posts[1]), key_of(posts[2]), "fresh key per call");

    // One retry replays the same key.
    emulator.fail_next(Failure::new(429, "slow down"));
    client
        .request(
            HttpMethod::Post,
            "/v1/customers",
            Some(&json!({ "email": "c@example.com" })),
            None,
        )
        .await
        .unwrap();
    let requests = emulator.requests();
    let last_two = &requests[requests.len() - 2..];
    assert_eq!(key_of(&last_two[0]), key_of(&last_two[1]));
    assert_eq!(*sleeps.lock().unwrap(), vec![500]);

    // GET carries no idempotency key.
    emulator.route("/v1/prices/price_legacy", price_fixture());
    client
        .request(HttpMethod::Get, "/v1/prices/price_legacy", None, None)
        .await
        .unwrap();
    assert!(emulator
        .requests()
        .last()
        .unwrap()
        .header("idempotency-key")
        .is_none());
}

// --- Subscription reads (R2–R9). ---

// TS :149: a newer ended subscription must not hide one
// that can still resume.
#[tokio::test]
async fn pick_prefers_resumable_over_newer_ended() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [
            subscription("sub_unpaid", "unpaid", 100),
            subscription("sub_ended", "incomplete_expired", 200),
        ], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .expect("a subscription");
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Unpaid);
}

// TS :158: every page of subscriptions is read.
#[tokio::test]
async fn subscriptions_read_every_page() {
    let (emulator, provider, _) = setup();
    emulator.set_page_size(2);
    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [
            subscription("sub_1", "active", 1),
            subscription("sub_2", "canceled", 2),
            subscription("sub_3", "canceled", 3),
            subscription("sub_4", "canceled", 4),
            subscription("sub_5", "incomplete", 5),
        ], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .expect("a subscription");
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Active);
    let calls = emulator
        .requests()
        .iter()
        .filter(|r| r.path == "/v1/subscriptions")
        .count();
    assert_eq!(calls, 3, "pages of 2, 2, 1");
}

// TS :294, :316, :329 (R6, R9): paidAt counts only invoices
// that charged something; the first paid invoice counts
// for a subscription that stopped granting access.
#[tokio::test]
async fn paid_at_rules() {
    let (emulator, provider, _) = setup();
    let sub_with_invoice = |status: &str, invoice_status: &str, total: i64| {
        json!({
            "id": "sub_1", "status": status, "created": 1,
            "latest_invoice": {
                "status": invoice_status, "total": total,
                "status_transitions": { "paid_at": 1720000000 }
            },
            "items": { "data": [{ "id": "si_1", "price": { "id": "price_legacy" } }] }
        })
    };

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [sub_with_invoice("trialing", "paid", 0)], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.paid_at.is_none(), "a free trial invoice is no payment");

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [sub_with_invoice("active", "paid", 0)], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.paid_at.is_none());

    // Canceled after a failed renewal: the first paid
    // invoice still counts (R6 fallback through R9).
    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [sub_with_invoice("canceled", "open", 500)], "has_more": false }),
    );
    emulator.route(
        "/v1/invoices",
        json!({ "data": [
            { "id": "in_1", "total": 1200, "status_transitions": { "paid_at": 1720000000 } },
            { "id": "in_2", "total": 0, "status_transitions": { "paid_at": 1710000000 } },
        ], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Canceled);
    assert_eq!(
        snapshot.paid_at,
        DateTime::from_timestamp(1_720_000_000, 0)
    );

    // first_payment_at directly: earliest positive paid.
    let first = provider
        .first_payment_at("sub_1".to_owned())
        .await
        .unwrap();
    assert_eq!(first, DateTime::from_timestamp(1_720_000_000, 0));
}

// TS :342 read half (fingerprint), :368 (cancel_at),
// :381 (survey answer).
#[tokio::test]
async fn snapshot_card_cancel_and_survey_fields() {
    let (emulator, provider, _) = setup();
    let base = |extra: Value| {
        let mut sub = subscription("sub_1", "active", 1);
        sub.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        sub
    };

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [base(json!({
            "default_payment_method": { "card": { "fingerprint": "fp_card_1" } }
        }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.card_fingerprint.as_deref(), Some("fp_card_1"));

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [base(json!({ "default_payment_method": "pm_1" }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert!(snapshot.card_fingerprint.is_none());

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [base(json!({ "cancel_at": 1_900_000_000, "status": "unpaid" }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Unpaid);
    assert!(snapshot.cancel_at_period_end);

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [base(json!({
            "cancel_at_period_end": true,
            "cancellation_details": { "feedback": "too_expensive", "comment": " Pricey " }
        }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.cancellation_reason,
        Some(rakazo_contracts::billing::BillingCancellationReason::TooExpensive)
    );
    assert_eq!(snapshot.cancellation_comment.as_deref(), Some("Pricey"));

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [base(json!({
            "cancellation_details": { "feedback": "a_new_reason", "comment": "  " }
        }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.cancellation_reason,
        Some(rakazo_contracts::billing::BillingCancellationReason::Other)
    );
    assert!(snapshot.cancellation_comment.is_none());
}

// TS :401 read half: a deleted customer has no live
// subscription (the tolerant list answer).
#[tokio::test]
async fn deleted_customer_reads_none() {
    let (emulator, provider, _) = setup();
    emulator.delete_customer("cus_gone");
    let snapshot = provider
        .get_customer_subscription("cus_gone".to_owned())
        .await
        .unwrap();
    assert!(snapshot.is_none());
}

// TS credits :379 (R7): the byok snapshot reports the
// price the plan was bought at, its interval, and tier.
#[tokio::test]
async fn byok_snapshot_fields() {
    let (emulator, provider, _) = setup();
    let byok_sub = |price: Value| {
        json!({
            "id": "sub_byok", "status": "active", "created": 1,
            "metadata": { "rakazo_plan": "byok" },
            "items": { "data": [{ "id": "si_byok", "quantity": 1, "price": price }] }
        })
    };
    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [byok_sub(json!({
            "id": "price_old", "unit_amount": 12000,
            "recurring": { "interval": "year" }
        }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.byok_plan, Some(true));
    assert_eq!(snapshot.byok_price_cents, Some(12000));
    assert_eq!(snapshot.byok_interval, Some(rakazo_contracts::billing::ByokInterval::Year));
    assert_eq!(
        snapshot.byok_tier,
        Some(rakazo_contracts::billing::ByokTier::Standard)
    );

    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [byok_sub(json!({
            "id": "price_pro", "unit_amount": 4900,
            "lookup_key": "rakazo_byok_pro_monthly_4900",
            "recurring": { "interval": "month" }
        }))], "has_more": false }),
    );
    let snapshot = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.byok_tier,
        Some(rakazo_contracts::billing::ByokTier::Pro)
    );
    assert_eq!(snapshot.byok_price_cents, Some(4900));
    assert_eq!(snapshot.byok_interval, Some(rakazo_contracts::billing::ByokInterval::Month));
}

// R5: a subscription without items cannot form a snapshot.
#[tokio::test]
async fn subscription_without_items_errors() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/subscriptions",
        json!({ "data": [{
            "id": "sub_empty", "status": "active", "created": 1,
            "items": { "data": [] }
        }], "has_more": false }),
    );
    let error = provider
        .get_customer_subscription("cus_1".to_owned())
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Stripe subscription has no items");
}

// --- Credit purchases (C1–C7). ---

fn purchase(id: &str, amount_cents: i64) -> BillingCreditPurchase {
    BillingCreditPurchase {
        id: id.to_owned(),
        amount_cents,
        disputed_cents: None,
        expires_at: None,
    }
}

// TS credits :421 read half: retired amounts are no longer
// sold but what was paid for them still counts.
#[tokio::test]
async fn credit_purchases_count_retired_amounts() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/charges",
        json!({ "data": [{
            "id": "ch_retired", "payment_intent": "pi_retired", "currency": "usd",
            "paid": true, "captured": true, "disputed": false,
            "amount": 50000, "amount_refunded": 0
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/checkout/sessions",
        json!({ "data": [{
            "id": "cs_retired", "mode": "payment", "payment_status": "paid",
            "currency": "usd", "amount_total": 50000, "payment_intent": "pi_retired",
            "metadata": { "rakazo_credit_cents": "50000" }
        }], "has_more": false }),
    );
    let purchases = provider
        .list_credit_purchases("cus_fixture".to_owned())
        .await
        .unwrap();
    assert_eq!(purchases, vec![purchase("cs_retired", 50000)]);
}

// TS credits :467: only settled payments count, refunds
// deduct, legacy invoices (no subscription metadata) skip.
#[tokio::test]
async fn credit_purchases_only_settled_net_of_refunds() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/charges",
        json!({ "data": [{
            "id": "ch_1", "payment_intent": "pi_1", "currency": "usd",
            "paid": true, "captured": true, "disputed": false,
            "amount": 2000, "amount_refunded": 500
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/checkout/sessions",
        json!({ "data": [
            { "id": "cs_1", "mode": "payment", "payment_status": "paid", "currency": "usd",
              "amount_total": 2000, "payment_intent": "pi_1",
              "metadata": { "rakazo_credit_cents": "2000" } },
            { "id": "cs_unpaid", "mode": "payment", "payment_status": "unpaid", "currency": "usd",
              "amount_total": 2000, "payment_intent": "pi_2",
              "metadata": { "rakazo_credit_cents": "2000" } },
        ], "has_more": false }),
    );
    emulator.route(
        "/v1/invoices",
        json!({ "data": [{
            "id": "in_legacy", "currency": "usd", "amount_paid": 1200,
            "billing_reason": "subscription_cycle",
            "lines": { "data": [{
                "amount": 1000, "period": { "end": 2_000_000_000 },
                "parent": { "type": "subscription_item_details",
                            "subscription_item_details": { "subscription": "sub_credit_fixture" } }
            }] },
            "parent": null
        }], "has_more": false }),
    );
    let purchases = provider
        .list_credit_purchases("cus_fixture".to_owned())
        .await
        .unwrap();
    assert_eq!(purchases, vec![purchase("cs_1", 1500)]);
}

// TS credits :537: only the credit subscription's own
// lines count, and its checkout session does not double.
#[tokio::test]
async fn credit_purchases_monthly_subscription_periods() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/charges",
        json!({ "data": [{
            "id": "ch_1", "payment_intent": "pi_1", "currency": "usd",
            "paid": true, "captured": true, "disputed": false,
            "amount": 1000, "amount_refunded": 0
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/checkout/sessions",
        json!({ "data": [{
            "id": "cs_monthly", "mode": "subscription", "payment_status": "paid",
            "currency": "usd", "amount_total": 1000, "payment_intent": null,
            "metadata": { "rakazo_credit_cents": "1000" }
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/invoices",
        json!({ "data": [{
            "id": "in_1", "currency": "usd", "amount_paid": 1000,
            "billing_reason": "subscription_cycle",
            "lines": { "data": [
                { "amount": 1000, "period": { "end": 2_000_000_000 },
                  "parent": { "type": "subscription_item_details",
                              "subscription_item_details": { "subscription": "sub_credit_fixture" } } },
                { "amount": 2000, "period": { "end": 2_100_000_000 },
                  "parent": { "type": "invoice_item_details" } },
                { "amount": 3000, "period": { "end": 2_200_000_000i64 },
                  "parent": { "type": "subscription_item_details",
                              "subscription_item_details": { "subscription": "sub_other" } } },
            ] },
            "parent": { "subscription_details": {
                "subscription": "sub_credit_fixture",
                "metadata": { "rakazo_credit_cents": "1000" }
            } }
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/invoice_payments",
        json!({ "data": [{ "id": "inpay_1", "payment": { "payment_intent": "pi_1" } }], "has_more": false }),
    );
    let purchases = provider
        .list_credit_purchases("cus_fixture".to_owned())
        .await
        .unwrap();
    assert_eq!(
        purchases,
        vec![BillingCreditPurchase {
            expires_at: Some("2033-05-18T03:33:20.000Z".to_owned()),
            ..purchase("in_1", 1000)
        }]
    );
}

// TS credits :696: a prorated upgrade grants only what
// was actually collected, once per invoice (C6).
#[tokio::test]
async fn credit_purchases_prorated_upgrade_grants_collected() {
    let (emulator, provider, _) = setup();
    emulator.route(
        "/v1/charges",
        json!({ "data": [{
            "id": "ch_upgrade", "payment_intent": "pi_upgrade", "currency": "usd",
            "paid": true, "captured": true, "disputed": false,
            "amount": 999, "amount_refunded": 0
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/invoices",
        json!({ "data": [{
            "id": "in_upgrade", "currency": "usd", "amount_paid": 999,
            "billing_reason": "subscription_update",
            "lines": { "data": [
                { "amount": -1001, "period": { "end": 2_000_000_000 },
                  "parent": { "type": "subscription_item_details",
                              "subscription_item_details": { "subscription": "sub_credit_fixture" } } },
                { "amount": 2000, "period": { "end": 2_000_000_000 },
                  "parent": { "type": "subscription_item_details",
                              "subscription_item_details": { "subscription": "sub_credit_fixture" } } },
            ] },
            "parent": { "subscription_details": {
                "subscription": "sub_credit_fixture",
                "metadata": { "rakazo_credit_cents": "2000" }
            } }
        }], "has_more": false }),
    );
    emulator.route(
        "/v1/invoice_payments",
        json!({ "data": [{ "id": "inpay_upgrade", "payment": { "payment_intent": "pi_upgrade" } }], "has_more": false }),
    );
    let purchases = provider
        .list_credit_purchases("cus_fixture".to_owned())
        .await
        .unwrap();
    assert_eq!(
        purchases,
        vec![BillingCreditPurchase {
            expires_at: Some("2033-05-18T03:33:20.000Z".to_owned()),
            ..purchase("in_upgrade", 999)
        }]
    );
}

// TS credits :760 table: only the model portion is
// credited — tax, refunds, other items, and discounts
// (all but the last row) reduce the grant.
#[tokio::test]
async fn credit_purchases_model_portion_only() {
    let cases: Vec<(i64, i64, i64, Option<i64>, i64)> = vec![
        (1100, 0, 0, None, 1000),
        (1100, 550, 0, None, 500),
        (3000, 0, 2000, None, 1000),
        (800, 0, 0, Some(200), 800),
    ];
    for (paid, refund, other, discount, expected) in cases {
        let (emulator, provider, _) = setup();
        emulator.route(
            "/v1/charges",
            json!({ "data": [{
                "id": "ch_credit", "payment_intent": "pi_credit", "currency": "usd",
                "paid": true, "captured": true, "disputed": false,
                "amount": paid, "amount_refunded": refund
            }], "has_more": false }),
        );
        let discount_json = match discount {
            Some(amount) => json!([{ "amount": amount }]),
            None => Value::Null,
        };
        emulator.route(
            "/v1/invoices",
            json!({ "data": [{
                "id": "in_credit", "currency": "usd", "amount_paid": paid,
                "billing_reason": "subscription_cycle",
                "parent": { "subscription_details": {
                    "subscription": "sub_credit",
                    "metadata": { "rakazo_credit_cents": "1000" }
                } },
                "lines": { "data": [
                    { "amount": 1000, "discount_amounts": discount_json,
                      "period": { "end": 2_000_000_000 },
                      "parent": { "type": "subscription_item_details",
                                  "subscription_item_details": { "subscription": "sub_credit" } } },
                    { "amount": other, "period": { "end": 2_000_000_000 },
                      "parent": { "type": "invoice_item_details" } },
                ] }
            }], "has_more": false }),
        );
        emulator.route(
            "/v1/invoice_payments",
            json!({ "data": [{ "id": "inpay_credit", "payment": { "payment_intent": "pi_credit" } }], "has_more": false }),
        );
        let purchases = provider
            .list_credit_purchases("cus_fixture".to_owned())
            .await
            .unwrap();
        assert_eq!(
            purchases,
            vec![BillingCreditPurchase {
                expires_at: Some("2033-05-18T03:33:20.000Z".to_owned()),
                ..purchase("in_credit", expected)
            }],
            "paid={paid} refund={refund} other={other} discount={discount:?}"
        );
    }
}

// TS credits :878: open disputes hold credits, won ones
// keep them, lost ones drop them; inquiries hold nothing.
#[tokio::test]
async fn credit_purchases_dispute_outcomes() {
    let (emulator, provider, _) = setup();
    let cases: Vec<(&str, &str, i64, i64)> = vec![
        ("open", "needs_response", 2000, 0),
        ("review", "under_review", 2000, 0),
        ("inquiry", "warning_needs_response", 2000, 0),
        ("won", "won", 2000, 0),
        ("lost", "lost", 2000, 0),
        ("partial", "needs_response", 1000, 500),
    ];
    let charges: Vec<Value> = cases
        .iter()
        .map(|(id, _, _, refunded)| {
            json!({
                "id": id, "payment_intent": format!("pi_{id}"), "currency": "usd",
                "paid": true, "captured": true, "disputed": true,
                "amount": 2000, "amount_refunded": refunded
            })
        })
        .collect();
    emulator.route("/v1/charges", json!({ "data": charges, "has_more": false }));
    let sessions: Vec<Value> = cases
        .iter()
        .map(|(id, _, _, _)| {
            json!({
                "id": format!("cs_{id}"), "mode": "payment", "payment_status": "paid",
                "currency": "usd", "amount_total": 2000,
                "payment_intent": format!("pi_{id}"),
                "metadata": { "rakazo_credit_cents": "2000" }
            })
        })
        .collect();
    emulator.route("/v1/checkout/sessions", json!({ "data": sessions, "has_more": false }));
    for (id, status, amount, _) in &cases {
        emulator.route(
            &format!("/v1/disputes?{id}"),
            json!({ "data": [{ "id": format!("dp_{id}"), "amount": amount, "status": status }], "has_more": false }),
        );
    }
    let purchases = provider
        .list_credit_purchases("cus_fixture".to_owned())
        .await
        .unwrap();
    let with_disputed = |id: &str, amount: i64, disputed: i64| BillingCreditPurchase {
        disputed_cents: Some(disputed),
        ..purchase(id, amount)
    };
    assert_eq!(
        purchases,
        vec![
            with_disputed("cs_open", 2000, 2000),
            with_disputed("cs_review", 2000, 2000),
            purchase("cs_inquiry", 2000),
            purchase("cs_won", 2000),
            purchase("cs_lost", 0),
            with_disputed("cs_partial", 1500, 1000),
        ]
    );
}

// --- Plan payments (L1): TS stripe-plan-payments.test.ts. ---

#[tokio::test]
async fn plan_payments_before_tax_excluding_credits() {
    let (emulator, provider, _) = setup();
    let plan = json!({ "subscription_details": { "metadata": { "rakazo_plan": "byok" } } });
    emulator.route(
        "/v1/invoices",
        json!({ "data": [
            { "id": "in_plan", "currency": "usd", "amount_paid": 1650,
              "total_taxes": [{ "amount": 150 }], "created": 1_799_000_000, "parent": plan },
            { "id": "in_trial", "currency": "usd", "amount_paid": 0,
              "created": 1_799_000_000, "parent": plan },
            { "id": "in_monthly_credits", "currency": "usd", "amount_paid": 2000,
              "created": 1_799_000_000,
              "parent": { "subscription_details": { "metadata": { "rakazo_credit_cents": "2000" } } } },
            { "id": "in_credit_top_up", "currency": "usd", "amount_paid": 2000,
              "created": 1_799_000_000, "parent": null },
        ], "has_more": false }),
    );
    let since = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    let payments = provider
        .list_plan_payments("cus_fixture".to_owned(), since)
        .await
        .unwrap();
    assert_eq!(
        payments,
        vec![BillingPlanPayment {
            invoice_id: "in_plan".to_owned(),
            amount_cents: 1500,
            currency: "usd".to_owned(),
            created_at: DateTime::from_timestamp(1_799_000_000, 0).unwrap(),
            reversed: false,
        }]
    );
    assert!(emulator
        .requests()
        .iter()
        .all(|r| r.query_param("created[gte]").as_deref() == Some("1790000000")));
}

#[tokio::test]
async fn plan_payments_reversed_only_when_every_payment_reversed() {
    let (emulator, provider, _) = setup();
    let plan = json!({ "subscription_details": { "metadata": { "rakazo_plan": "byok" } } });
    let invoice = |id: &str| {
        json!({ "id": id, "currency": "usd", "amount_paid": 1500,
                "created": 1_799_000_000, "parent": plan.clone() })
    };
    emulator.route(
        "/v1/invoices",
        json!({ "data": [
            invoice("in_refunded"), invoice("in_disputed"), invoice("in_kept"),
            invoice("in_partly"), invoice("in_dispute_won"), invoice("in_dispute_open"),
        ], "has_more": false }),
    );
    emulator.route(
        "/v1/charges",
        json!({ "data": [
            { "id": "ch_1", "payment_intent": "pi_refunded", "disputed": false, "refunded": true },
            { "id": "ch_2", "payment_intent": "pi_disputed", "disputed": true, "refunded": false },
            { "id": "ch_3", "payment_intent": "pi_kept", "disputed": false, "refunded": false },
            { "id": "ch_4", "payment_intent": "pi_partly_refunded", "disputed": false, "refunded": true },
            { "id": "ch_5", "payment_intent": "pi_partly_kept", "disputed": false, "refunded": false },
            { "id": "ch_6", "payment_intent": "pi_won", "disputed": true, "refunded": false },
            { "id": "ch_7", "payment_intent": "pi_open", "disputed": true, "refunded": false },
        ], "has_more": false }),
    );
    for (scope, status) in [
        ("pi_disputed", "lost"),
        ("pi_won", "won"),
        ("pi_open", "under_review"),
    ] {
        emulator.route(
            &format!("/v1/disputes?{scope}"),
            json!({ "data": [{ "id": "dp_x", "status": status }], "has_more": false }),
        );
    }
    for (invoice_id, intents) in [
        ("in_refunded", vec!["pi_refunded"]),
        ("in_disputed", vec!["pi_disputed"]),
        ("in_kept", vec!["pi_kept"]),
        ("in_partly", vec!["pi_partly_refunded", "pi_partly_kept"]),
        ("in_dispute_won", vec!["pi_won"]),
        ("in_dispute_open", vec!["pi_open"]),
    ] {
        let payments: Vec<Value> = intents
            .iter()
            .map(|intent| json!({ "id": format!("ip_{intent}"), "payment": { "payment_intent": intent } }))
            .collect();
        emulator.route(
            &format!("/v1/invoice_payments?{invoice_id}"),
            json!({ "data": payments, "has_more": false }),
        );
    }
    let since = DateTime::from_timestamp(1_790_000_000, 0).unwrap();
    let payments = provider
        .list_plan_payments("cus_fixture".to_owned(), since)
        .await
        .unwrap();
    let pairs: Vec<(&str, bool)> = payments
        .iter()
        .map(|p| (p.invoice_id.as_str(), p.reversed))
        .collect();
    assert_eq!(
        pairs,
        vec![
            ("in_refunded", true),
            ("in_disputed", true),
            ("in_kept", false),
            ("in_partly", false),
            ("in_dispute_won", false),
            ("in_dispute_open", false),
        ]
    );
}

// TS :579 (X1): the customer behind a disputed charge.
#[tokio::test]
async fn customer_for_payment_reads() {
    let (emulator, provider, _) = setup();
    emulator.route("/v1/charges/ch_1", json!({ "customer": "cus_1" }));
    emulator.route("/v1/charges/ch_guest", json!({ "customer": null }));
    emulator.route("/v1/charges/ch_obj", json!({ "customer": { "id": "cus_2" } }));
    assert_eq!(
        provider.customer_for_payment("ch_1".to_owned()).await.unwrap(),
        Some("cus_1".to_owned())
    );
    assert_eq!(
        provider.customer_for_payment("ch_guest".to_owned()).await.unwrap(),
        None
    );
    assert_eq!(
        provider.customer_for_payment("ch_obj".to_owned()).await.unwrap(),
        Some("cus_2".to_owned())
    );
}



