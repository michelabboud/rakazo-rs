//! BIL-9 acceptance (webhook): W1–W5 route behavior
//! (the twelve `billing-webhook.test.ts` cases), the
//! eightfold concurrent delivery, and the out-of-order
//! snapshot guard. Gated like the other `pg_*` suites.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use chrono::Utc;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingCreditCheckoutRequest, BillingCreditPurchase, BillingDescriptor, BillingError,
    BillingFuture, BillingPrice, BillingProvider, BillingSubscriptionSnapshot,
    WebhookOutcome,
};
use rakazo_api::auth_guard::{ActorContext, ActorResolver};
use rakazo_api::billing_pg::routes::public_routes;
use rakazo_api::billing_pg::BillingPg;
use rakazo_contracts::ids::{Actor, Id};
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
        sqlx::query_scalar("SELECT 'billing_webhook_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_space(pool: &PgPool, space: &str, org: &str) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), true)"#,
    )
    .bind(space)
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

/// Delegates to the emulator, with a one-shot failure
/// on the next snapshot read and a stubbed
/// payment-to-customer map.
struct StubProvider {
    inner: Arc<BillingEmulator>,
    fail_next_read: Arc<AtomicBool>,
    payment_customers: Arc<Mutex<HashMap<String, String>>>,
}

impl BillingProvider for StubProvider {
    fn describe(&self) -> BillingDescriptor {
        self.inner.describe()
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        self.inner.get_price()
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        let fail = self.fail_next_read.swap(false, Ordering::SeqCst);
        if fail {
            return Box::pin(async move {
                Err(BillingError::Request {
                    status: 500,
                    message: "provider unavailable".to_owned(),
                    error_type: None,
                })
            });
        }
        self.inner.get_customer_subscription(customer_id)
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<BillingCreditPurchase>> {
        self.inner.list_credit_purchases(customer_id)
    }

    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome {
        self.inner.parse_webhook(raw_body, signature_header)
    }

    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        let found = self.payment_customers.lock().unwrap().get(&payment_id).cloned();
        Box::pin(async move { Ok(found) })
    }

    fn create_customer<'a>(
        &'a self,
        email: String,
        organization_id: String,
    ) -> BillingFuture<'a, String> {
        self.inner.create_customer(email, organization_id)
    }

    fn create_credit_checkout<'a>(
        &'a self,
        input: BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        self.inner.create_credit_checkout(input)
    }

    fn update_seats<'a>(
        &'a self,
        customer_id: String,
        seats: i64,
    ) -> BillingFuture<'a, ()> {
        self.inner.update_seats(customer_id, seats)
    }

    fn end_byok_plans<'a>(&'a self, customer_id: String) -> BillingFuture<'a, ()> {
        self.inner.end_byok_plans(customer_id)
    }

    fn grant_balance_credit<'a>(
        &'a self,
        customer_id: String,
        amount_cents: i64,
        reference_id: String,
    ) -> BillingFuture<'a, ()> {
        self.inner.grant_balance_credit(customer_id, amount_cents, reference_id)
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        self.inner.cancel_customer_subscriptions(customer_id)
    }
}

fn stub_service(
    pool: PgPool,
) -> (Arc<BillingEmulator>, Arc<StubProvider>, BillingPg) {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
    let stub = Arc::new(StubProvider {
        inner: emu.clone(),
        fail_next_read: Arc::new(AtomicBool::new(false)),
        payment_customers: Arc::new(Mutex::new(HashMap::new())),
    });
    let provider: Arc<dyn BillingProvider> = stub.clone();
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned());
    (emu, stub, service)
}

async fn customer_for(pool: &PgPool, org: &str, provider: &dyn BillingProvider) -> String {
    let customer = provider
        .create_customer(format!("{org}@example.test"), org.to_owned())
        .await
        .unwrap();
    create_billing_account(pool, org, &customer).await.unwrap();
    customer
}

fn signed(emu: &BillingEmulator, body: &str) -> String {
    emu.sign_webhook(body, Utc::now().timestamp())
}

async fn post_webhook(app: &axum::Router, signature: &str, body: String) -> axum::http::Response<axum::body::Body> {
    app.clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/v1/billing/webhook")
                .header("stripe-signature", signature)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

fn subscription_event(customer_id: &str) -> String {
    format!(
        r#"{{"type":"customer.subscription.updated","data":{{"object":{{"id":"sub_x","customer":"{customer_id}"}}}}}}"#
    )
}

// Acceptance 1 (W1–W4): the eight webhook cases.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn webhook_route_cases() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_1", "org_1").await;
        let (emu, stub, service) = stub_service(pool.clone());
        let app = public_routes(service.clone());
        let customer = customer_for(&pool, "org_1", stub.as_ref()).await;
        let body = subscription_event(&customer);

        // Bad signature: 400, nothing synced.
        let res = post_webhook(&app, "t=1,v1=fake", body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::BAD_REQUEST);
        let synced: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "syncedAt" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(synced, None);

        // Oversized: 413 before verification.
        let big = "x".repeat(512 * 1024 + 1);
        let res = post_webhook(&app, "t=1,v1=fake", big).await;
        assert_eq!(res.status(), axum::http::StatusCode::PAYLOAD_TOO_LARGE);

        // Ignored event type: 200.
        let ignored = r#"{"type":"account.updated","data":{"object":{"id":"acct_1"}}}"#;
        let res = post_webhook(&app, &signed(&emu, ignored), ignored.to_owned()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);

        // Verified customer event: syncs.
        let res = post_webhook(&app, &signed(&emu, &body), body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let synced: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "syncedAt" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(synced.is_some());

        // Payment event naming a known charge: syncs its
        // customer.
        stub.payment_customers
            .lock()
            .unwrap()
            .insert("ch_1".to_owned(), customer.clone());
        let dispute =
            r#"{"type":"charge.dispute.created","data":{"object":{"object":"dispute","charge":"ch_1"}}}"#;
        let res = post_webhook(&app, &signed(&emu, dispute), dispute.to_owned()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);

        // Payment belonging to nobody: acknowledged.
        let guest =
            r#"{"type":"charge.dispute.created","data":{"object":{"object":"dispute","charge":"ch_guest"}}}"#;
        let res = post_webhook(&app, &signed(&emu, guest), guest.to_owned()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);

        // Sync failure: 500 so the provider retries;
        // the next delivery completes (acceptance 4).
        stub.fail_next_read.store(true, Ordering::SeqCst);
        let res = post_webhook(&app, &signed(&emu, &body), body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["error"], "Sync failed");
        let res = post_webhook(&app, &signed(&emu, &body), body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
    })
    .await;
}

// Acceptance 1 (W5): the four return cases.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn return_route_cases() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_1", "org_1").await;
        let (emu, stub, service) = stub_service(pool.clone());
        let customer = customer_for(&pool, "org_1", stub.as_ref()).await;
        let _ = (&emu, &customer);
        let actor = Actor {
            user_id: Id::new("user_1").unwrap(),
            space_id: Id::new("space_1").unwrap(),
            email: "user_1@example.test".to_owned(),
            is_deployment_owner: false,
        };
        let mut actors = HashMap::new();
        actors.insert(
            "tok-good".to_owned(),
            ActorContext {
                actor: actor.clone(),
                session_id: Some("session_1".to_owned()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
        let service = service.with_actor_resolver(ActorResolver::static_map(actors));
        let app = public_routes(service);
        let get = |uri: &str, signed_in: bool| {
            let mut builder = axum::http::Request::builder().method("GET").uri(uri);
            if signed_in {
                builder = builder
                    .header("authorization", "Bearer tok-good")
                    .header("x-space-id", "space_1");
            }
            builder.body(axum::body::Body::empty()).unwrap()
        };

        // Signed in: syncs and returns to /app.
        let res = app.clone().oneshot(get("/api/v1/billing/return", true)).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(res.headers()["location"], "https://app.example/app");
        let synced: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "syncedAt" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(synced.is_some());

        // Mobile / exact: app callbacks, no session.
        for (uri, location) in [
            ("/api/v1/billing/return?client=mobile", "rakazo://billing"),
            (
                "/api/v1/billing/return?client=exact",
                "rakazo-exact://billing-checkout",
            ),
        ] {
            let res = app.clone().oneshot(get(uri, false)).await.unwrap();
            assert_eq!(res.status(), axum::http::StatusCode::SEE_OTHER);
            assert_eq!(res.headers()["location"], location);
        }

        // Signed out: the web origin.
        let res = app.clone().oneshot(get("/api/v1/billing/return", false)).await.unwrap();
        assert_eq!(res.status(), axum::http::StatusCode::SEE_OTHER);
        assert_eq!(res.headers()["location"], "https://app.example");
    })
    .await;
}

// Acceptance 2: the same paid event eight times at
// once funds one purchase; the referral reward lands
// once beside it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_deliveries_fund_once() {
    with_database(|pool| async move {
        seed_org(&pool, "org_referrer").await;
        seed_user(&pool, "user_referrer").await;
        seed_member(&pool, "org_referrer", "user_referrer", "owner").await;
        seed_org(&pool, "org_friend").await;
        seed_user(&pool, "user_friend").await;
        seed_member(&pool, "org_friend", "user_friend", "owner").await;
        let (emu, stub, service) = stub_service(pool.clone());
        let app = public_routes(service.clone());
        let referrer_customer = customer_for(&pool, "org_referrer", stub.as_ref()).await;
        let friend_customer = customer_for(&pool, "org_friend", stub.as_ref()).await;
        // The friend buys monthly credits; the referrer
        // has no subscription, so the reward is a free
        // month (F6) applied once.
        let code = rakazo_db::billing::referral_code_for(&pool, "org_referrer")
            .await
            .unwrap();
        service
            .referrals()
            .claim("org_friend", &code, "user_friend")
            .await
            .unwrap();
        rakazo_db::billing::credit_account(&pool, "org_friend").await.unwrap();
        stub.create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: friend_customer.clone(),
            amount_cents: 2000,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
        emu.complete_credit_checkout(&friend_customer, "fp_friend");

        let body = subscription_event(&friend_customer);
        let signature = signed(&emu, &body);
        let mut deliveries = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let app = app.clone();
            let signature = signature.clone();
            let body = body.clone();
            deliveries.spawn(async move { post_webhook(&app, &signature, body).await });
        }
        while let Some(joined) = deliveries.join_next().await {
            let response = joined.unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
        }
        let balance: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = 'org_friend'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(balance, 2000 * 10_000);
        let rewarded: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "rewardedAt" FROM referrals WHERE "organizationId" = 'org_friend'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(rewarded.is_some());
        let free_days = sqlx::query_scalar::<_, Option<chrono::NaiveDateTime>>(
            r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = 'org_referrer'"#,
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        let free_until = free_days.expect("referrer free period");
        let days = (free_until.and_utc() - Utc::now()).num_days();
        assert!((29..=31).contains(&days), "free days {days}");
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 0);
    })
    .await;
}

// Acceptance 3 (Y2): an older snapshot finishing last
// changes nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn out_of_order_snapshot_loses() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        let (emu, stub, service) = stub_service(pool.clone());
        let app = public_routes(service.clone());
        let customer = customer_for(&pool, "org_1", stub.as_ref()).await;
        stub.create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: customer.clone(),
            amount_cents: 2000,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
        let sub = emu.complete_credit_checkout(&customer, "fp_1");
        let body = subscription_event(&customer);
        let res = post_webhook(&app, &signed(&emu, &body), body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);

        // A newer sync (started later) already landed a
        // snapshot carrying a later subscription id.
        let future = rakazo_db::billing::begin_snapshot(&pool).await.unwrap()
            + chrono::Duration::seconds(60);
        let mut newer = stub
            .get_customer_subscription(customer.clone())
            .await
            .unwrap()
            .unwrap();
        newer.subscription_id = "sub_newer".to_owned();
        rakazo_db::billing::write_snapshot(&pool, &customer, future, Some(&newer))
            .await
            .unwrap();

        // The provider's older snapshot now ends last,
        // through a fresh delivery.
        let res = post_webhook(&app, &signed(&emu, &body), body).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let stored_sub: Option<String> = sqlx::query_scalar(
            r#"SELECT "subscriptionId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored_sub.as_deref(), Some("sub_newer"));
        assert_ne!(stored_sub.as_deref(), Some(sub.id.as_str()));
    })
    .await;
}
