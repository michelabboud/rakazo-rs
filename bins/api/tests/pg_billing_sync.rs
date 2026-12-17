//! BIL-9 acceptance (sync): U1–U4 provider selection
//! and S1–S10 subscription sync against the billing
//! emulator. Cases 5–10 of the BIL-9 plan. Gated like
//! the other `pg_*` suites: `#[ignore]`d until
//! `TEST_DATABASE_URL` is set.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingCheckoutRequest, BillingCreditCheckoutRequest,
    BillingProvider,
};
use rakazo_api::billing_pg::provider::{BillingProviderEnv, build_billing_pg, select_provider};
use rakazo_api::billing_pg::BillingPg;
use rakazo_contracts::billing::ByokTier;
use rakazo_db::billing::create_billing_account;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'billing_sync_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new().max_connections(8).connect_lazy_with(
        options.database(&dbname).options([("TimeZone", "UTC")]),
    );
    let check = tokio::spawn({
        let pool = pool.clone();
        async move {
            rakazo_db::migrate_all(&pool).await.unwrap();
            exercise(pool).await;
        }
    })
    .await;
    pool.close().await;
    sqlx::query(
        "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
         WHERE datname = $1 AND pid <> pg_backend_pid()",
    )
    .bind(&dbname)
    .execute(&admin)
    .await
    .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    check.unwrap();
}

async fn seed_org(pool: &PgPool, org: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Test User', $1 || '@example.test', now())"#,
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

fn emulator_service(pool: PgPool) -> (Arc<BillingEmulator>, BillingPg) {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
    let provider: Arc<dyn BillingProvider> = emu.clone();
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned());
    (emu, service)
}

async fn customer_for(pool: &PgPool, org: &str, provider: &dyn BillingProvider) -> String {
    let customer = provider
        .create_customer(format!("{org}@example.test"), org.to_owned())
        .await
        .unwrap();
    create_billing_account(pool, org, &customer).await.unwrap();
    customer
}

async fn complete_byok(emu: &BillingEmulator, provider: &dyn BillingProvider, customer: &str) -> String {
    provider
        .create_byok_checkout(BillingByokCheckoutRequest {
            customer_id: customer.to_owned(),
            amount_cents: 1500,
            interval: None,
            tier: Some(ByokTier::Standard),
            trial_days: None,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emu.complete_byok_checkout(customer, "fp_byok")
}

async fn complete_monthly(
    emu: &BillingEmulator,
    provider: &dyn BillingProvider,
    customer: &str,
    amount: i64,
) -> rakazo_adapters::billing::BillingCreditPurchase {
    provider
        .create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: customer.to_owned(),
            amount_cents: amount,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emu.complete_credit_checkout(customer, "fp_credit")
}

async fn stored_mode(pool: &PgPool, org: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT mode FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

// Acceptance 9 (U1/U2): exact configuration errors.
#[test]
fn provider_selection_errors() {
    let base = BillingProviderEnv {
        api_host: "127.0.0.1".to_owned(),
        ..Default::default()
    };
    let only_secret = BillingProviderEnv {
        stripe_secret_key: Some("sk_test_x".to_owned()),
        ..base.clone()
    };
    assert_eq!(
        select_provider(&only_secret).unwrap_err(),
        "Stripe billing is partially configured; set STRIPE_WEBHOOK_SECRET"
    );
    let only_webhook = BillingProviderEnv {
        stripe_webhook_secret: Some("whsec_x".to_owned()),
        ..base.clone()
    };
    assert_eq!(
        select_provider(&only_webhook).unwrap_err(),
        "Stripe billing is partially configured; set STRIPE_SECRET_KEY"
    );
    let only_price = BillingProviderEnv {
        stripe_price_id: Some("price_x".to_owned()),
        ..base.clone()
    };
    assert_eq!(
        select_provider(&only_price).unwrap_err(),
        "Stripe billing is partially configured; set STRIPE_SECRET_KEY, STRIPE_WEBHOOK_SECRET"
    );
    let emulator_remote = BillingProviderEnv {
        billing_emulator: true,
        api_host: "0.0.0.0".to_owned(),
        ..base
    };
    assert_eq!(
        select_provider(&emulator_remote).unwrap_err(),
        "BILLING_EMULATOR requires API_HOST to be a loopback host"
    );
}

// Acceptance 5 (S6): a paid own-key plan flips the
// funding; a newer stored subscription is not
// overruled by the flip.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn byok_start_flips_mode_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        let (emu, service) = emulator_service(pool.clone());
        let provider = service.provider().unwrap().clone();
        let customer = customer_for(&pool, "org_1", provider.as_ref()).await;
        rakazo_db::billing::credit_account(&pool, "org_1").await.unwrap();
        let byok_sub = complete_byok(&emu, provider.as_ref(), &customer).await;
        service.sync(&customer).await.unwrap();
        assert_eq!(stored_mode(&pool, "org_1").await.as_deref(), Some("byok"));
        let stored_sub: Option<String> = sqlx::query_scalar(
            r#"SELECT "subscriptionId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_sub.as_deref(), Some(byok_sub.as_str()));

        // A newer sync already stored another
        // subscription: the flip for the provider's
        // (older) one must not fire.
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'credits' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let future = rakazo_db::billing::begin_snapshot(&pool).await.unwrap()
            + chrono::Duration::seconds(60);
        let live = provider
            .get_customer_subscription(customer.clone())
            .await
            .unwrap()
            .unwrap();
        rakazo_db::billing::write_snapshot(&pool, &customer, future, Some(&live))
            .await
            .unwrap();
        sqlx::query(
            "UPDATE billing_accounts SET \"subscriptionId\" = 'sub_newer' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        service.sync(&customer).await.unwrap();
        assert_eq!(stored_mode(&pool, "org_1").await.as_deref(), Some("credits"));
        let stored_sub: Option<String> = sqlx::query_scalar(
            r#"SELECT "subscriptionId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_sub.as_deref(), Some("sub_newer"));
    })
    .await;
}

// Acceptance 6 (S1/S2): the first credit purchase sets
// the mode; an explicit own-key choice stays.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn credit_purchase_sets_mode_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        let (emu, service) = emulator_service(pool.clone());
        let provider = service.provider().unwrap().clone();
        let customer = customer_for(&pool, "org_1", provider.as_ref()).await;
        rakazo_db::billing::credit_account(&pool, "org_1").await.unwrap();
        complete_monthly(&emu, provider.as_ref(), &customer, 2000).await;
        service.sync(&customer).await.unwrap();
        assert_eq!(stored_mode(&pool, "org_1").await.as_deref(), Some("credits"));
        let pending: bool = sqlx::query_scalar(
            r#"SELECT "pendingCreditCheckout" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!pending);

        // The owner explicitly chooses own-key; a later
        // monthly grant (new purchase) must not flip it.
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'byok' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        provider
            .cancel_customer_subscriptions(customer.clone())
            .await
            .unwrap();
        complete_monthly(&emu, provider.as_ref(), &customer, 5000).await;
        service.sync(&customer).await.unwrap();
        assert_eq!(stored_mode(&pool, "org_1").await.as_deref(), Some("byok"));
    })
    .await;
}

// Acceptance 7 (S7): starting monthly credits ends the
// own-key plan at the period end, once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn credits_start_end_byok_plan() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        let (emu, service) = emulator_service(pool.clone());
        let provider = service.provider().unwrap().clone();
        let customer = customer_for(&pool, "org_1", provider.as_ref()).await;
        rakazo_db::billing::credit_account(&pool, "org_1").await.unwrap();
        let byok_sub = complete_byok(&emu, provider.as_ref(), &customer).await;
        service.sync(&customer).await.unwrap();
        assert!(!emu.subscription_snapshot(&byok_sub).unwrap().cancel_at_period_end);
        complete_monthly(&emu, provider.as_ref(), &customer, 2000).await;
        service.sync(&customer).await.unwrap();
        assert!(emu.subscription_snapshot(&byok_sub).unwrap().cancel_at_period_end);
    })
    .await;
}

// Acceptance 8 (S9): seat counts follow membership for
// seat plans only; guests never count.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn seats_follow_membership() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        let (emu, service) = emulator_service(pool.clone());
        let provider = service.provider().unwrap().clone();
        let customer = customer_for(&pool, "org_1", provider.as_ref()).await;
        provider
            .create_checkout(BillingCheckoutRequest {
                customer_id: customer.clone(),
                seats: 1,
                trial_days: None,
                success_url: "https://app.example/success".to_owned(),
                cancel_url: "https://app.example/cancel".to_owned(),
            })
            .await
            .unwrap();
        emu.complete_checkout(&customer, None, "fp_seats");
        service.sync(&customer).await.unwrap();
        let stored_seats: Option<i32> = sqlx::query_scalar(
            r#"SELECT seats FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_seats, Some(1));

        seed_user(&pool, "user_2").await;
        seed_member(&pool, "org_1", "user_2", "member").await;
        service.sync(&customer).await.unwrap();
        let live = provider.get_customer_subscription(customer.clone()).await.unwrap().unwrap();
        assert_eq!(live.seats, 2);
        let stored_seats: Option<i32> = sqlx::query_scalar(
            r#"SELECT seats FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_seats, Some(2));

        // A guest joining does not change the count.
        seed_user(&pool, "user_3").await;
        seed_member(&pool, "org_1", "user_3", "guest").await;
        service.sync(&customer).await.unwrap();
        let live = provider.get_customer_subscription(customer.clone()).await.unwrap().unwrap();
        assert_eq!(live.seats, 2);

        // A credit organization never takes seat updates.
        seed_org(&pool, "org_2").await;
        seed_user(&pool, "user_4").await;
        seed_member(&pool, "org_2", "user_4", "owner").await;
        let customer2 = customer_for(&pool, "org_2", provider.as_ref()).await;
        complete_monthly(&emu, provider.as_ref(), &customer2, 2000).await;
        service.sync(&customer2).await.unwrap();
        seed_user(&pool, "user_5").await;
        seed_member(&pool, "org_2", "user_5", "member").await;
        service.sync(&customer2).await.unwrap();
        let live = provider.get_customer_subscription(customer2).await.unwrap().unwrap();
        assert_eq!(live.seats, 1);
    })
    .await;
}

// Acceptance 10 (U3/U4): restart from on to off flips
// the deployment flag; with billing off the claim
// procedure answers NOT_FOUND.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn restart_on_to_off() {
    with_database(|pool| async move {
        let emulator_env = BillingProviderEnv {
            billing_emulator: true,
            api_host: "127.0.0.1".to_owned(),
            ..Default::default()
        };
        let on = build_billing_pg(pool.clone(), &emulator_env, "https://app.example".to_owned())
            .await
            .unwrap();
        assert!(on.enabled());
        assert!(on.model_credits());
        let flag: bool = sqlx::query_scalar(
            r#"SELECT "modelCreditsEnabled" FROM deployment_settings WHERE id = 'default'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(flag);

        let off = build_billing_pg(
            pool.clone(),
            &BillingProviderEnv::default(),
            "https://app.example".to_owned(),
        )
        .await
        .unwrap();
        assert!(!off.enabled());
        let flag: bool = sqlx::query_scalar(
            r#"SELECT "modelCreditsEnabled" FROM deployment_settings WHERE id = 'default'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!flag);

        // U3: the claim procedure answers NOT_FOUND.
        use tower::ServiceExt;
        let app = rakazo_api::billing_pg::router(off);
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/rpc/billing/claimReferral")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"json":{"code":"abcd2345"}}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "NOT_FOUND");
        assert_eq!(body["message"], "Billing is not enabled");
    })
    .await;
}

#[allow(dead_code)]
fn _unused(_: DateTime<Utc>) {}
