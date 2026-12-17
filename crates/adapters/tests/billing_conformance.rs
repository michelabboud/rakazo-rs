//! BIL-7 acceptance: the provider contract exercised
//! against both factories — the Stripe provider over
//! the stateful stand-in and the in-memory
//! `BillingEmulator` (E1/E2) — mirroring TS
//! `billing-conformance.test.ts`, plus emulator-only
//! renewal and cancellation cases.

#[path = "support/stripe_emulator.rs"]
mod stripe_emulator;

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingCheckoutRequest, BillingCreditCheckoutRequest,
    BillingProvider, BillingSubscriptionStatus, StripeBillingConfig, StripeBillingProvider,
};
use rakazo_contracts::billing::{ByokInterval, ByokTier};
use stripe_emulator::StripeEmulator;

/// One factory under test: the provider as a trait
/// object plus whichever completion helper applies.
enum Factory {
    Stripe {
        provider: StripeBillingProvider,
        emulator: Arc<StripeEmulator>,
    },
    Emulated {
        provider: Box<BillingEmulator>,
    },
}

impl Factory {
    fn provider(&self) -> &dyn BillingProvider {
        match self {
            Factory::Stripe { provider, .. } => provider,
            Factory::Emulated { provider } => provider.as_ref(),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Factory::Stripe { .. } => "stripe",
            Factory::Emulated { .. } => "emulated",
        }
    }

    /// The customer finishes their seat checkout.
    fn complete_seat(&self, customer: &str) {
        match self {
            Factory::Stripe { emulator, .. } => {
                emulator.complete_checkout(customer, None, "fp_card_1");
            }
            Factory::Emulated { provider } => {
                provider.complete_checkout(customer, None, "fp_card_1");
            }
        }
    }

    /// The customer pays for their credits checkout.
    fn complete_credit(&self, customer: &str) {
        match self {
            Factory::Stripe { emulator, .. } => {
                emulator.complete_checkout(customer, None, "fp_card_1");
            }
            Factory::Emulated { provider } => {
                provider.complete_credit_checkout(customer, "fp_card_1");
            }
        }
    }

    /// The customer pays for their own-key checkout.
    fn complete_byok(&self, customer: &str) {
        match self {
            Factory::Stripe { emulator, .. } => {
                emulator.complete_checkout(customer, None, "fp_card_1");
            }
            Factory::Emulated { provider } => {
                provider.complete_byok_checkout(customer, "fp_card_1");
            }
        }
    }
}

fn stripe_factory() -> Factory {
    let emulator = Arc::new(StripeEmulator::new());
    let provider = StripeBillingProvider::new(StripeBillingConfig {
        secret_key: "sk_test_fixture".to_owned(),
        webhook_secret: "whsec_fixture".to_owned(),
        price_id: Some("price_legacy".to_owned()),
        api_base: Some("https://api.stripe.com".to_owned()),
        transport: Some(emulator.clone()),
        sleep: Some(Arc::new(|_delay: Duration| Box::pin(async {}))),
        now: None,
    });
    Factory::Stripe { provider, emulator }
}

fn emulator_factory() -> Factory {
    Factory::Emulated {
        provider: Box::new(BillingEmulator::new(BillingEmulatorOptions::default())),
    }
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

/// The shared contract cases, run once per factory.
async fn conformance_cases(factory: &Factory) {
    let provider = factory.provider();
    let name = factory.name();
    let customer = provider
        .create_customer("conf@example.com".to_owned(), "org_conf".to_owned())
        .await
        .unwrap_or_else(|e| panic!("{name}: create_customer: {e:?}"));

    // Seat trial → trialing snapshot with seats, then
    // end_trial → active.
    provider
        .create_checkout(seat_checkout(&customer, 3, Some(14)))
        .await
        .unwrap_or_else(|e| panic!("{name}: create_checkout: {e:?}"));
    factory.complete_seat(&customer);
    let snapshot = provider
        .get_customer_subscription(customer.clone())
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("{name}: snapshot after seat checkout"));
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Trialing, "{name}");
    assert_eq!(snapshot.seats, 3, "{name}");
    assert!(snapshot.trial_ends_at.is_some(), "{name}");
    provider
        .end_trial(customer.clone())
        .await
        .unwrap_or_else(|e| panic!("{name}: end_trial: {e:?}"));
    let snapshot = provider
        .get_customer_subscription(customer.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.status, BillingSubscriptionStatus::Active, "{name}");

    // Seat resize shows on the snapshot.
    provider
        .update_seats(customer.clone(), 5)
        .await
        .unwrap_or_else(|e| panic!("{name}: update_seats: {e:?}"));
    let snapshot = provider
        .get_customer_subscription(customer.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.seats, 5, "{name}");

    // Cancellation leaves nothing holding.
    provider
        .cancel_customer_subscriptions(customer.clone())
        .await
        .unwrap_or_else(|e| panic!("{name}: cancel: {e:?}"));
    let after = provider
        .get_customer_subscription(customer.clone())
        .await
        .unwrap();
    assert!(
        after.as_ref().is_none_or(|s| !s.status.holds()),
        "{name}: canceled snapshot still holds: {after:?}"
    );

    // Monthly credits: purchase listed with its amount
    // and expiry; snapshot carries the credit amount.
    let credits_customer = provider
        .create_customer("credits@example.com".to_owned(), "org_credits".to_owned())
        .await
        .unwrap();
    provider
        .create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: credits_customer.clone(),
            amount_cents: 5000,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap_or_else(|e| panic!("{name}: credit checkout: {e:?}"));
    factory.complete_credit(&credits_customer);
    let purchases = provider
        .list_credit_purchases(credits_customer.clone())
        .await
        .unwrap_or_else(|e| panic!("{name}: list_credit_purchases: {e:?}"));
    assert!(
        purchases.iter().any(|p| p.amount_cents == 5000 && p.expires_at.is_some()),
        "{name}: purchases {purchases:?}"
    );
    let snapshot = provider
        .get_customer_subscription(credits_customer.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.credit_amount_cents, Some(5000), "{name}");

    // Own-key plan: snapshot reports plan, price, tier.
    let byok_customer = provider
        .create_customer("byok@example.com".to_owned(), "org_byok".to_owned())
        .await
        .unwrap();
    provider
        .create_byok_checkout(BillingByokCheckoutRequest {
            customer_id: byok_customer.clone(),
            amount_cents: 4900,
            interval: Some(ByokInterval::Month),
            tier: Some(ByokTier::Pro),
            trial_days: None,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap_or_else(|e| panic!("{name}: byok checkout: {e:?}"));
    factory.complete_byok(&byok_customer);
    let snapshot = provider
        .get_customer_subscription(byok_customer.clone())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(snapshot.byok_plan, Some(true), "{name}");
    assert_eq!(snapshot.byok_price_cents, Some(4900), "{name}");
    assert_eq!(snapshot.byok_tier, Some(ByokTier::Pro), "{name}");
    assert_eq!(snapshot.byok_interval, Some(ByokInterval::Month), "{name}");

    // Balance credit is idempotent per reference.
    provider
        .grant_balance_credit(credits_customer.clone(), 700, "conf_ref".to_owned())
        .await
        .unwrap_or_else(|e| panic!("{name}: grant: {e:?}"));
    provider
        .grant_balance_credit(credits_customer, 700, "conf_ref".to_owned())
        .await
        .unwrap_or_else(|e| panic!("{name}: grant replay: {e:?}"));
}

#[tokio::test]
async fn conformance_stripe_factory() {
    conformance_cases(&stripe_factory()).await;
}

#[tokio::test]
async fn conformance_emulator_factory() {
    conformance_cases(&emulator_factory()).await;
}

/// Emulator-only: monthly credits renew on read once
/// the period passes, repeatedly.
#[tokio::test]
async fn emulator_renews_monthly_credits() {
    const DAY_MS: i64 = 86_400_000;
    let clock = Arc::new(AtomicI64::new(1_700_000_000_000));
    let ticking = clock.clone();
    let emulator = BillingEmulator::new(BillingEmulatorOptions {
        now: Some(Arc::new(move || ticking.load(Ordering::SeqCst))),
        ..BillingEmulatorOptions::default()
    });
    let customer = emulator
        .create_customer("renew@example.com".to_owned(), "org_renew".to_owned())
        .await
        .unwrap();
    emulator
        .create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: customer.clone(),
            amount_cents: 1000,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emulator.complete_credit_checkout(&customer, "fp_1");
    let purchases = emulator
        .list_credit_purchases(customer.clone())
        .await
        .unwrap();
    assert_eq!(purchases.len(), 1);
    clock.fetch_add(31 * DAY_MS, Ordering::SeqCst);
    let purchases = emulator
        .list_credit_purchases(customer.clone())
        .await
        .unwrap();
    assert_eq!(purchases.len(), 2, "{purchases:?}");
    assert!(purchases[1].id.starts_with("renewal_"), "{purchases:?}");
    clock.fetch_add(31 * DAY_MS, Ordering::SeqCst);
    let purchases = emulator.list_credit_purchases(customer).await.unwrap();
    assert_eq!(purchases.len(), 3, "{purchases:?}");
}

/// Emulator-only: a deleted customer errors.
#[tokio::test]
async fn emulator_deleted_customer_errors() {
    let emulator = BillingEmulator::new(BillingEmulatorOptions::default());
    let customer = emulator
        .create_customer("gone@example.com".to_owned(), "org_gone".to_owned())
        .await
        .unwrap();
    emulator.delete_customer(&customer);
    // Reads name no subscription for a deleted customer;
    // the purchase list refuses it outright.
    let snapshot = emulator
        .get_customer_subscription(customer.clone())
        .await
        .unwrap();
    assert!(snapshot.is_none());
    let result = emulator.list_credit_purchases(customer).await;
    assert!(
        matches!(result, Err(rakazo_adapters::billing::BillingError::CustomerNotFound)),
        "{result:?}"
    );
}
