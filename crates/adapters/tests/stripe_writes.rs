//! BIL-7 acceptance: Stripe writes, idempotent replay,
//! and the concurrency cases (W1–W20), ported from TS
//! `stripe-billing.test.ts` and `stripe-credits.test.ts`
//! write halves against the stateful stand-in.

#[path = "support/stripe_emulator.rs"]
mod stripe_emulator;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use rakazo_adapters::billing::stripe_client::STRIPE_API_VERSION;
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingByokPlan, BillingByokPlanChange, BillingCheckoutRequest,
    BillingCreditCheckoutRequest, BillingError, BillingProvider, HttpMethod, StripeBillingConfig,
    StripeBillingProvider, StripeClient,
};
use rakazo_contracts::billing::{ByokInterval, ByokTier};
use stripe_emulator::{Failure, RecordedRequest, StripeEmulator};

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

fn last_post(requests: &[RecordedRequest], path_prefix: &str) -> Option<RecordedRequest> {
    requests
        .iter()
        .rev()
        .find(|r| r.method == HttpMethod::Post && r.path.starts_with(path_prefix))
        .cloned()
}

fn seat_checkout(customer: &str, seats: i64, trial_days: Option<i64>) -> BillingCheckoutRequest {
    BillingCheckoutRequest {
        customer_id: customer.to_owned(),
        seats,
        trial_days,
        success_url: "https://app.example/success".to_owned(),
        cancel_url: "https://app.example/cancel".to_owned(),
    }
}

/// A seeded own-key subscription wire (TS fixture style).
fn byok_subscription(
    id: &str,
    customer: &str,
    status: &str,
    amount: i64,
    interval: &str,
    lookup_key: &str,
) -> Value {
    json!({
        "id": id,
        "customer": customer,
        "status": status,
        "created": 1700000000,
        "trial_end": null,
        "cancel_at_period_end": false,
        "cancel_at": null,
        "ended_at": null,
        "metadata": { "rakazo_plan": "byok" },
        "items": { "data": [{
            "id": "si_seed",
            "quantity": 1,
            "price": {
                "id": "price_seed",
                "unit_amount": amount,
                "lookup_key": lookup_key,
                "recurring": { "interval": interval, "interval_count": 1 }
            }
        }] }
    })
}

// TS stripe-billing.test.ts:60 (W3/W5).
#[tokio::test]
async fn checkout_shape_and_pinned_version() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("a@example.com".to_owned(), "org_1".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 3, Some(14)))
        .await
        .unwrap();
    let requests = emulator.requests();
    let created = last_post(&requests, "/v1/customers").unwrap();
    assert_eq!(created.form_get("email"), Some("a@example.com".to_owned()));
    assert_eq!(
        created.form_get("metadata[organization_id]"),
        Some("org_1".to_owned())
    );
    let session = last_post(&requests, "/v1/checkout/sessions").unwrap();
    assert_eq!(
        session.header("Stripe-Version"),
        Some(STRIPE_API_VERSION)
    );
    assert_eq!(
        session.form_get("subscription_data[billing_mode][type]"),
        Some("classic".to_owned())
    );
    assert_eq!(
        session.form_get("subscription_data[trial_period_days]"),
        Some("14".to_owned())
    );
    assert_eq!(
        session.form_get("line_items[0][price]"),
        Some("price_legacy".to_owned())
    );
    assert_eq!(
        session.form_get("line_items[0][quantity]"),
        Some("3".to_owned())
    );
}

// TS stripe-billing.test.ts:93 (W4).
#[tokio::test]
async fn refuses_second_checkout_while_held() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("b@example.com".to_owned(), "org_2".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 2, None))
        .await
        .unwrap();
    emulator.complete_checkout(&customer, None, "fp_1");
    let refused = provider
        .create_checkout(seat_checkout(&customer, 2, None))
        .await;
    assert!(matches!(refused, Err(BillingError::CheckoutCompleted)), "{refused:?}");
    provider
        .cancel_customer_subscriptions(customer.clone())
        .await
        .unwrap();
    let created = provider
        .create_checkout(seat_checkout(&customer, 2, None))
        .await
        .unwrap();
    assert!(!created.0.is_empty());
}

// W2: a replacement session opened while expiring does
// not spin the loop, and none stays open afterwards.
#[tokio::test]
async fn expire_open_checkouts_handles_replacement() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("c@example.com".to_owned(), "org_3".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, None))
        .await
        .unwrap();
    emulator.replace_on_next_expire(&customer);
    provider
        .expire_open_checkouts(customer.clone())
        .await
        .unwrap();
    assert!(emulator.open_sessions(&customer).is_empty());
    provider
        .expire_open_checkouts(customer.clone())
        .await
        .unwrap();
}

// TS stripe-billing.test.ts:511, :435, :464 (idempotency
// at the transport: replay, mismatch, 429 retryable).
#[tokio::test]
async fn idempotent_replay_mismatch_and_429() {
    let emulator = Arc::new(StripeEmulator::new());
    let client = StripeClient::new(
        SECRET.to_owned(),
        Some("https://api.stripe.com".to_owned()),
        Some(emulator.clone()),
        Some(Arc::new(|_delay: Duration| Box::pin(async {}))),
    );
    let params = json!({ "email": "d@example.com" });
    let first = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-1"))
        .await
        .unwrap();
    let replay = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-1"))
        .await
        .unwrap();
    assert_eq!(first["id"], replay["id"]);
    let mismatch = client
        .request(
            HttpMethod::Post,
            "/v1/customers",
            Some(&json!({ "email": "other@example.com" })),
            Some("key-1"),
        )
        .await;
    assert!(
        matches!(
            &mismatch,
            Err(BillingError::Request { status: 400, error_type: Some(t), .. }) if t == "idempotency_error"
        ),
        "{mismatch:?}"
    );
    // A recorded 500 replays without re-running the write:
    // the next unkeyed create still gets the second id.
    emulator.fail_next(Failure::new(500, "boom"));
    let failed = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-2"))
        .await;
    assert!(matches!(failed, Err(BillingError::Request { status: 500, .. })));
    let failed_again = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-2"))
        .await;
    assert!(matches!(failed_again, Err(BillingError::Request { status: 500, .. })));
    let fresh = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), None)
        .await
        .unwrap();
    assert_eq!(fresh["id"], "cus_fake_2");
    // 429 is not recorded: the same key may succeed after
    // (three queued 429s exhaust the client's retries).
    for _ in 0..3 {
        emulator.fail_next(Failure::new(429, "slow down"));
    }
    let throttled = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-3"))
        .await;
    assert!(matches!(throttled, Err(BillingError::Request { status: 429, .. })));
    let retried = client
        .request(HttpMethod::Post, "/v1/customers", Some(&params), Some("key-3"))
        .await
        .unwrap();
    assert_eq!(retried["id"], "cus_fake_3");
}

// TS stripe-billing.test.ts:267 (W12/W18).
#[tokio::test]
async fn end_trial_declined_card_keeps_trial() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("e@example.com".to_owned(), "org_5".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, Some(14)))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, Some("trialing"), "fp_1");
    emulator.decline_card(&sub);
    let result = provider.end_trial(customer.clone()).await;
    assert!(
        matches!(result, Err(BillingError::PaymentNotCompleted)),
        "{result:?}"
    );
    assert_eq!(emulator.subscription(&sub).unwrap()["status"], "trialing");
}

// TS stripe-billing.test.ts:284 (W12): a no-op without a
// running trial, and for a trial already canceling.
#[tokio::test]
async fn end_trial_only_when_trialing_not_canceling() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("f@example.com".to_owned(), "org_6".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, None))
        .await
        .unwrap();
    let active = emulator.complete_checkout(&customer, None, "fp_1");
    provider.end_trial(customer.clone()).await.unwrap();
    assert_eq!(emulator.subscription(&active).unwrap()["status"], "active");

    let customer2 = provider
        .create_customer("g@example.com".to_owned(), "org_7".to_owned())
        .await
        .unwrap();
    let trialing = "sub_trial_1";
    emulator.add_subscription(json!({
        "id": trialing,
        "customer": customer2,
        "status": "trialing",
        "created": 1700000001,
        "trial_end": 1700600000,
        "cancel_at_period_end": true,
        "cancel_at": null,
        "ended_at": null,
        "metadata": {},
        "items": { "data": [{
            "id": "si_trial",
            "quantity": 1,
            "price": { "id": "price_legacy", "unit_amount": 1200 }
        }] }
    }));
    provider.end_trial(customer2.clone()).await.unwrap();
    let requests = emulator.requests();
    assert!(
        !requests.iter().any(|r| {
            r.method == HttpMethod::Post
                && r.path == format!("/v1/subscriptions/{trialing}")
                && r.body.contains("trial_end")
        }),
        "canceling trial must not be ended"
    );
}

// TS stripe-billing.test.ts:308/:314/:321/:328 (W13).
#[tokio::test]
async fn end_byok_plans_schedules_and_swallows() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("h@example.com".to_owned(), "org_8".to_owned())
        .await
        .unwrap();
    emulator.add_subscription(byok_subscription(
        "sub_byok_1",
        &customer,
        "active",
        4900,
        "month",
        "rakazo_byok_monthly_4900",
    ));
    provider.end_byok_plans(customer.clone()).await.unwrap();
    assert_eq!(
        emulator.subscription("sub_byok_1").unwrap()["cancel_at_period_end"],
        true
    );
    // Already canceling: a second call issues no write.
    let writes = |emu: &StripeEmulator| {
        emu.requests()
            .iter()
            .filter(|r| {
                r.method == HttpMethod::Post && r.path == "/v1/subscriptions/sub_byok_1"
            })
            .count()
    };
    let before = writes(&emulator);
    provider.end_byok_plans(customer.clone()).await.unwrap();
    assert_eq!(writes(&emulator), before);

    // Ended mid-flight: the write fails invalid-request,
    // the fresh read shows ended, and the error swallows.
    let customer2 = provider
        .create_customer("i@example.com".to_owned(), "org_9".to_owned())
        .await
        .unwrap();
    emulator.add_subscription(byok_subscription(
        "sub_byok_2",
        &customer2,
        "active",
        4900,
        "month",
        "rakazo_byok_monthly_4900",
    ));
    emulator.end_on_next_write("sub_byok_2");
    provider.end_byok_plans(customer2).await.unwrap();
    assert_eq!(
        emulator.subscription("sub_byok_2").unwrap()["status"],
        "canceled"
    );
}

// TS stripe-billing.test.ts:340/:347/:354/:361 (W16).
#[tokio::test]
async fn update_seats_cases() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("j@example.com".to_owned(), "org_10".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 2, None))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, None, "fp_1");
    provider.update_seats(customer.clone(), 5).await.unwrap();
    let wire = emulator.subscription(&sub).unwrap();
    assert_eq!(wire["items"]["data"][0]["quantity"], 5);
    // Already at seats: no further write.
    let count_writes = |emu: &StripeEmulator| {
        emu.requests()
            .iter()
            .filter(|r| {
                r.method == HttpMethod::Post && r.path.contains("subscription_items")
            })
            .count()
    };
    let before = count_writes(&emulator);
    provider.update_seats(customer.clone(), 5).await.unwrap();
    assert_eq!(count_writes(&emulator), before);
    // Ended mid-flight: invalid-request swallows.
    emulator.end_on_next_write(&sub);
    provider.update_seats(customer.clone(), 9).await.unwrap();

    // A credit subscription in front: seats untouched.
    let customer2 = provider
        .create_customer("k@example.com".to_owned(), "org_11".to_owned())
        .await
        .unwrap();
    emulator.add_subscription(json!({
        "id": "sub_credit_1",
        "customer": customer2,
        "status": "active",
        "created": 1700000002,
        "trial_end": null,
        "cancel_at_period_end": false,
        "cancel_at": null,
        "ended_at": null,
        "metadata": { "rakazo_credit_cents": "1000" },
        "items": { "data": [{
            "id": "si_credit",
            "quantity": 1,
            "price": { "id": "price_credit", "unit_amount": 1000 }
        }] }
    }));
    let before = count_writes(&emulator);
    provider.update_seats(customer2, 7).await.unwrap();
    assert_eq!(count_writes(&emulator), before);
}

// TS stripe-billing.test.ts:368/:377/:384 (W17).
#[tokio::test]
async fn cancel_cases() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("l@example.com".to_owned(), "org_12".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, None))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, None, "fp_1");
    emulator.set_status(&customer, "past_due");
    provider
        .cancel_customer_subscriptions(customer.clone())
        .await
        .unwrap();
    assert_eq!(emulator.subscription(&sub).unwrap()["status"], "canceled");

    // Open checkouts expire first.
    let customer2 = provider
        .create_customer("m@example.com".to_owned(), "org_13".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer2, 1, None))
        .await
        .unwrap();
    assert_eq!(emulator.open_sessions(&customer2).len(), 1);
    provider
        .cancel_customer_subscriptions(customer2.clone())
        .await
        .unwrap();
    assert!(emulator.open_sessions(&customer2).is_empty());

    // Ended mid-flight on the delete: swallowed.
    let customer3 = provider
        .create_customer("n@example.com".to_owned(), "org_14".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer3, 1, None))
        .await
        .unwrap();
    let sub3 = emulator.complete_checkout(&customer3, None, "fp_3");
    emulator.end_on_next_write(&sub3);
    provider
        .cancel_customer_subscriptions(customer3)
        .await
        .unwrap();
    assert_eq!(emulator.subscription(&sub3).unwrap()["status"], "canceled");
}

// TS stripe-billing.test.ts:392 (W19) and :413 (W20).
#[tokio::test]
async fn grant_balance_credit_once_and_portal() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("o@example.com".to_owned(), "org_15".to_owned())
        .await
        .unwrap();
    provider
        .grant_balance_credit(customer.clone(), 2500, "ref_1".to_owned())
        .await
        .unwrap();
    provider
        .grant_balance_credit(customer.clone(), 2500, "ref_1".to_owned())
        .await
        .unwrap();
    let all_requests = emulator.requests();
    let txs: Vec<&RecordedRequest> = all_requests
        .iter()
        .filter(|r| r.method == HttpMethod::Post && r.path.contains("balance_transactions"))
        .collect();
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].form_get("amount"), Some("-2500".to_owned()));
    assert_eq!(
        txs[0].header("Idempotency-Key"),
        Some("rakazo-balance-ref_1")
    );
    provider
        .grant_balance_credit(customer.clone(), 1000, "ref_2".to_owned())
        .await
        .unwrap();
    let url = provider
        .create_portal(customer.clone(), "https://app.example/back".to_owned())
        .await
        .unwrap();
    assert!(url.contains(&customer), "{url}");
    let portal = last_post(&emulator.requests(), "/v1/billing_portal/sessions").unwrap();
    assert_eq!(portal.form_get("customer"), Some(customer.clone()));
    assert_eq!(
        portal.form_get("return_url"),
        Some("https://app.example/back".to_owned())
    );
}

fn credit_checkout(customer: &str, amount: i64, monthly: bool) -> BillingCreditCheckoutRequest {
    BillingCreditCheckoutRequest {
        customer_id: customer.to_owned(),
        amount_cents: amount,
        monthly,
        success_url: "https://app.example/success".to_owned(),
        cancel_url: "https://app.example/cancel".to_owned(),
    }
}

// TS stripe-credits.test.ts:35/:59/:76 (W6/W14).
#[tokio::test]
async fn credits_checkout_forms() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("p@example.com".to_owned(), "org_16".to_owned())
        .await
        .unwrap();
    provider
        .create_credit_checkout(credit_checkout(&customer, 1000, true))
        .await
        .unwrap();
    let prices = emulator.created_prices();
    let monthly_price = prices
        .iter()
        .find(|p| p["lookup_key"] == "rakazo_monthly_credits_1000")
        .expect("monthly price created");
    let session = last_post(&emulator.requests(), "/v1/checkout/sessions").unwrap();
    assert_eq!(session.form_get("mode"), Some("subscription".to_owned()));
    assert_eq!(
        session.form_get("line_items[0][price]"),
        monthly_price["id"].as_str().map(str::to_owned)
    );
    assert_eq!(
        session.form_get("subscription_data[metadata][rakazo_credit_cents]"),
        Some("1000".to_owned())
    );
    assert!(session.form_get("subscription_data[trial_period_days]").is_none());

    let customer2 = provider
        .create_customer("q@example.com".to_owned(), "org_17".to_owned())
        .await
        .unwrap();
    provider
        .create_credit_checkout(credit_checkout(&customer2, 2000, false))
        .await
        .unwrap();
    let session = last_post(&emulator.requests(), "/v1/checkout/sessions").unwrap();
    assert_eq!(session.form_get("mode"), Some("payment".to_owned()));
    assert_eq!(
        session.form_get("payment_intent_data[metadata][rakazo_credit_cents]"),
        Some("2000".to_owned())
    );
    assert_eq!(
        session.form_get("invoice_creation[enabled]"),
        Some("true".to_owned())
    );
    assert_eq!(
        session.form_get("line_items[0][price_data][unit_amount]"),
        Some("2000".to_owned())
    );
    assert_eq!(
        session.form_get("payment_method_options[card][request_three_d_secure]"),
        Some("any".to_owned())
    );
}

// TS stripe-credits.test.ts:408 (W6/W7 guards).
#[tokio::test]
async fn invalid_credit_amount_no_wire_call() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("r@example.com".to_owned(), "org_18".to_owned())
        .await
        .unwrap();
    let before = emulator.requests().len();
    let result = provider
        .create_credit_checkout(credit_checkout(&customer, 0, true))
        .await;
    assert!(
        matches!(&result, Err(BillingError::Message(m)) if m == "Invalid credit amount"),
        "{result:?}"
    );
    let result = provider.set_monthly_credits(customer.clone(), -5).await;
    assert!(matches!(result, Err(BillingError::Message(_))));
    assert_eq!(emulator.requests().len(), before);
}

// TS stripe-credits.test.ts:638/:660/:672 (W7).
#[tokio::test]
async fn set_monthly_credits_resize() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("s@example.com".to_owned(), "org_19".to_owned())
        .await
        .unwrap();
    let no_monthly = provider.set_monthly_credits(customer.clone(), 2000).await;
    assert!(matches!(no_monthly, Err(BillingError::NoMonthlyCredits)));
    provider
        .create_credit_checkout(credit_checkout(&customer, 1000, true))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, None, "fp_1");
    provider
        .set_monthly_credits(customer.clone(), 2000)
        .await
        .unwrap();
    let wire = emulator.subscription(&sub).unwrap();
    assert_eq!(wire["metadata"]["rakazo_credit_cents"], "2000");
    assert_eq!(
        wire["items"]["data"][0]["price"]["id"],
        emulator
            .created_prices()
            .iter()
            .find(|p| p["lookup_key"] == "rakazo_monthly_credits_2000")
            .unwrap()["id"]
    );
    // Downgrade: proration_behavior none on the wire.
    provider
        .set_monthly_credits(customer.clone(), 1000)
        .await
        .unwrap();
    let update = last_post(&emulator.requests(), &format!("/v1/subscriptions/{sub}")).unwrap();
    assert_eq!(
        update.form_get("proration_behavior"),
        Some("none".to_owned())
    );
    // Declined card on upgrade: PaymentNotCompleted.
    emulator.decline_card(&sub);
    let declined = provider.set_monthly_credits(customer.clone(), 3000).await;
    assert!(
        matches!(declined, Err(BillingError::PaymentNotCompleted)),
        "{declined:?}"
    );
}

fn byok_checkout(
    customer: &str,
    amount: i64,
    interval: Option<ByokInterval>,
    tier: Option<ByokTier>,
    trial_days: Option<i64>,
) -> BillingByokCheckoutRequest {
    BillingByokCheckoutRequest {
        customer_id: customer.to_owned(),
        amount_cents: amount,
        interval,
        tier,
        trial_days,
        success_url: "https://app.example/success".to_owned(),
        cancel_url: "https://app.example/cancel".to_owned(),
    }
}

// TS stripe-credits.test.ts:112/:123/:136 (W9/W15).
#[tokio::test]
async fn byok_checkout_and_tiers() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("t@example.com".to_owned(), "org_20".to_owned())
        .await
        .unwrap();
    provider
        .create_byok_checkout(byok_checkout(&customer, 4900, None, None, Some(7)))
        .await
        .unwrap();
    let session = last_post(&emulator.requests(), "/v1/checkout/sessions").unwrap();
    assert_eq!(
        session.form_get("subscription_data[trial_period_days]"),
        Some("7".to_owned())
    );
    assert_eq!(
        session.form_get("subscription_data[metadata][rakazo_plan]"),
        Some("byok".to_owned())
    );
    let prices = emulator.created_prices();
    assert!(prices.iter().any(|p| p["lookup_key"] == "rakazo_byok_monthly_4900"));

    let customer2 = provider
        .create_customer("u@example.com".to_owned(), "org_21".to_owned())
        .await
        .unwrap();
    provider
        .create_byok_checkout(byok_checkout(
            &customer2,
            49000,
            Some(ByokInterval::Year),
            None,
            None,
        ))
        .await
        .unwrap();
    assert!(
        emulator
            .created_prices()
            .iter()
            .any(|p| p["lookup_key"] == "rakazo_byok_yearly_49000")
    );

    let customer3 = provider
        .create_customer("v@example.com".to_owned(), "org_22".to_owned())
        .await
        .unwrap();
    provider
        .create_byok_checkout(byok_checkout(
            &customer3,
            4900,
            Some(ByokInterval::Month),
            Some(ByokTier::Pro),
            None,
        ))
        .await
        .unwrap();
    let prices = emulator.created_prices();
    let pro = prices
        .iter()
        .find(|p| p["lookup_key"] == "rakazo_byok_pro_monthly_4900")
        .expect("pro price created");
    assert_eq!(pro["product"]["name"], "Rakazo own-key plan (Pro)");
}

// TS stripe-credits.test.ts:155/:233/:312 (W10/W11).
#[tokio::test]
async fn change_byok_plan_wire() {
    let (emulator, provider, _sleeps) = setup();
    let customer = provider
        .create_customer("w@example.com".to_owned(), "org_23".to_owned())
        .await
        .unwrap();
    emulator.add_subscription(byok_subscription(
        "sub_byok_1",
        &customer,
        "active",
        4900,
        "month",
        "rakazo_byok_monthly_4900",
    ));
    let change = BillingByokPlanChange {
        from: BillingByokPlan {
            tier: ByokTier::Standard,
            interval: ByokInterval::Month,
            amount_cents: 4900,
        },
        to: BillingByokPlan {
            tier: ByokTier::Standard,
            interval: ByokInterval::Year,
            amount_cents: 49000,
        },
        resume: false,
    };
    let moved = provider
        .change_byok_plan(customer.clone(), "sub_byok_1".to_owned(), change)
        .await
        .unwrap();
    assert!(moved);
    let prices = emulator.created_prices();
    let yearly = prices
        .iter()
        .find(|p| p["lookup_key"] == "rakazo_byok_yearly_49000")
        .unwrap();
    assert_eq!(
        emulator.subscription("sub_byok_1").unwrap()["items"]["data"][0]["price"]["id"],
        yearly["id"]
    );
    // Wrong `from` amount: no charge, false.
    let wrong = BillingByokPlanChange {
        from: BillingByokPlan {
            tier: ByokTier::Standard,
            interval: ByokInterval::Month,
            amount_cents: 9999,
        },
        resume: false,
        ..change
    };
    let moved = provider
        .change_byok_plan(customer.clone(), "sub_byok_1".to_owned(), wrong)
        .await
        .unwrap();
    assert!(!moved);
    // A live credit subscription also blocks the move.
    emulator.add_subscription(json!({
        "id": "sub_credit_9",
        "customer": customer,
        "status": "active",
        "created": 1700000009,
        "trial_end": null,
        "cancel_at_period_end": false,
        "cancel_at": null,
        "ended_at": null,
        "metadata": { "rakazo_credit_cents": "1000" },
        "items": { "data": [{
            "id": "si_credit9",
            "quantity": 1,
            "price": { "id": "price_credit", "unit_amount": 1000 }
        }] }
    }));
    let customer = emulator
        .subscription("sub_byok_1")
        .unwrap()["customer"]
        .as_str()
        .unwrap()
        .to_owned();
    let moved = provider
        .change_byok_plan(customer, "sub_byok_1".to_owned(), change)
        .await
        .unwrap();
    assert!(!moved);
}

// Concurrency 1: two seat checkouts both succeed; only
// the latest stays payable.
#[tokio::test]
async fn concurrent_checkouts_leave_latest_payable() {
    let (emulator, provider, _sleeps) = setup();
    let provider = Arc::new(provider);
    let customer = provider
        .create_customer("x@example.com".to_owned(), "org_24".to_owned())
        .await
        .unwrap();
    let first = provider.create_checkout(seat_checkout(&customer, 1, None));
    let second = provider.create_checkout(seat_checkout(&customer, 2, None));
    let (a, b) = tokio::join!(first, second);
    a.unwrap();
    b.unwrap();
    assert_eq!(emulator.open_sessions(&customer).len(), 1);
}

// Concurrency 2: two end_trial calls bill once.
#[tokio::test]
async fn concurrent_end_trial_bills_once() {
    let (emulator, provider, _sleeps) = setup();
    let provider = Arc::new(provider);
    let customer = provider
        .create_customer("y@example.com".to_owned(), "org_25".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, Some(14)))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, Some("trialing"), "fp_1");
    let t1 = provider.end_trial(customer.clone());
    let t2 = provider.end_trial(customer.clone());
    let (a, b) = tokio::join!(t1, t2);
    a.unwrap();
    b.unwrap();
    assert_eq!(emulator.subscription(&sub).unwrap()["status"], "active");
    // The free trial invoice plus exactly one paid bill.
    assert_eq!(emulator.invoices_for(&sub).len(), 2);
}

// Concurrency 3: two cancels both succeed.
#[tokio::test]
async fn concurrent_cancels_both_succeed() {
    let (emulator, provider, _sleeps) = setup();
    let provider = Arc::new(provider);
    let customer = provider
        .create_customer("z@example.com".to_owned(), "org_26".to_owned())
        .await
        .unwrap();
    provider
        .create_checkout(seat_checkout(&customer, 1, None))
        .await
        .unwrap();
    let sub = emulator.complete_checkout(&customer, None, "fp_1");
    let c1 = provider.cancel_customer_subscriptions(customer.clone());
    let c2 = provider.cancel_customer_subscriptions(customer.clone());
    let (a, b) = tokio::join!(c1, c2);
    a.unwrap();
    b.unwrap();
    assert_eq!(emulator.subscription(&sub).unwrap()["status"], "canceled");
}

// Concurrency 4: two monthly-price resolutions both
// yield usable checkouts.
#[tokio::test]
async fn concurrent_monthly_price_creates_usable_checkouts() {
    let (emulator, provider, _sleeps) = setup();
    let provider = Arc::new(provider);
    let customer = provider
        .create_customer("aa@example.com".to_owned(), "org_27".to_owned())
        .await
        .unwrap();
    let first = provider.create_credit_checkout(credit_checkout(&customer, 1000, true));
    let second = provider.create_credit_checkout(credit_checkout(&customer, 1000, true));
    let (a, b) = tokio::join!(first, second);
    a.unwrap();
    b.unwrap();
    assert!(
        emulator
            .created_prices()
            .iter()
            .any(|p| p["lookup_key"] == "rakazo_monthly_credits_1000")
    );
}

// Concurrency 5: two grants with one reference credit once.
#[tokio::test]
async fn concurrent_grant_same_reference_credits_once() {
    let (emulator, provider, _sleeps) = setup();
    let provider = Arc::new(provider);
    let customer = provider
        .create_customer("ab@example.com".to_owned(), "org_28".to_owned())
        .await
        .unwrap();
    let g1 = provider.grant_balance_credit(customer.clone(), 1500, "ref_race".to_owned());
    let g2 = provider.grant_balance_credit(customer.clone(), 1500, "ref_race".to_owned());
    let (a, b) = tokio::join!(g1, g2);
    a.unwrap();
    b.unwrap();
    let txs = emulator.balance_transactions(&customer);
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0]["amount"], -1500);
}
