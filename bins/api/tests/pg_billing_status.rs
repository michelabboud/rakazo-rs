//! BIL-10 acceptance (status): `billing/status` in
//! its shapes, member/guest views, the once-only
//! grant application under concurrency, refusals,
//! the seat-plan price cache, refresh after checkout,
//! and referral claiming through status. Gated like
//! the other `pg_*` suites: `#[ignore]`d until
//! `TEST_DATABASE_URL` is set.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::to_bytes;
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingDescriptor, BillingError, BillingFuture, BillingPrice,
    BillingProvider, BillingSubscriptionSnapshot, WebhookOutcome,
};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::billing_pg::{BillingPg, merge_guarded};
use rakazo_contracts::billing::ByokTier;
use rakazo_contracts::ids::{Actor, Id};
use rakazo_db::billing::create_billing_account;

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// Run one test body against a fresh migrated throwaway
/// database, dropping it afterwards even on panic.
async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let options: PgConnectOptions = test_url().parse().expect("parse TEST_DATABASE_URL");
    let admin = PgPoolOptions::new().connect_with(options.clone()).await.unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'billing_status_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str, email: &str, verified: bool) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'Test User', $2, $3, now())"#,
    )
    .bind(id)
    .bind(email)
    .bind(verified)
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

async fn seed_account(
    pool: &PgPool,
    org: &str,
    user: &str,
    email: &str,
    verified: bool,
    role: &str,
) {
    seed_org(pool, org).await;
    seed_user(pool, user, email, verified).await;
    seed_member(pool, org, user, role).await;
    seed_space(pool, &format!("space-{org}"), org).await;
}

fn emulator(model_credits: bool) -> Arc<BillingEmulator> {
    Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits,
        ..BillingEmulatorOptions::default()
    }))
}

fn service(pool: PgPool, model_credits: bool) -> (Arc<BillingEmulator>, BillingPg) {
    let emu = emulator(model_credits);
    let provider: Arc<dyn BillingProvider> = emu.clone();
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned());
    (emu, service)
}

fn actor(user: &str, space: &str, email: &str) -> Actor {
    Actor {
        user_id: Id::new(user).unwrap(),
        space_id: Id::new(space).unwrap(),
        email: email.to_owned(),
        is_deployment_owner: false,
    }
}

fn app_for(service: &BillingPg, actor: Actor) -> axum::Router {
    let ctx = ActorContext {
        actor,
        session_id: Some("session_1".to_owned()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    merge_guarded(axum::Router::new(), &Some(service.clone())).layer(Extension(ctx))
}

async fn post_json(
    app: &axum::Router,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.unwrap();
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

async fn status_of(app: &axum::Router) -> serde_json::Value {
    let (status, body) = post_json(app, "/rpc/billing/status", serde_json::json!({ "json": {} })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["json"].clone()
}

// Case 6 (S2–S12): the status before signing up.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_before_signup() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let status = status_of(&app).await;
        assert_eq!(status["access"], false);
        assert_eq!(status["funding"], serde_json::Value::Null);
        assert_eq!(status["balanceUsd"], 0.0);
        assert_eq!(status["monthlyAmountCents"], serde_json::Value::Null);
        assert_eq!(status["byokPriceCents"], 1500);
        assert_eq!(status["byokInterval"], "month");
        assert_eq!(status["byokAnnualPriceCents"], 14400);
        assert_eq!(status["byokTier"], "standard");
        assert_eq!(status["byokFreeUntil"], serde_json::Value::Null);
        assert_eq!(status["canManage"], true);
        assert_eq!(status["canChangeMonthlyCredits"], true);
        assert_eq!(status["canChangeByokPlan"], true);
        assert_eq!(status["canRenewByokTrial"], true);
        assert_eq!(status["canEndTrial"], true);
        assert_eq!(status["creditPurchasesEnabled"], true);
        assert_eq!(status["trialAvailable"], true);
        assert_eq!(status["trialDays"], 7);
        assert_eq!(status["state"], "none");
        assert_eq!(status["price"], serde_json::Value::Null);
        assert_eq!(status["seats"], 1);
        assert_eq!(status["trialEndsAt"], serde_json::Value::Null);
        assert_eq!(status["currentPeriodEndsAt"], serde_json::Value::Null);
        assert_eq!(status["cancelAtPeriodEnd"], false);
        assert_eq!(status["hasCustomer"], false);
        assert_eq!(status["computerHoursLeft"], serde_json::Value::Null);
        assert_eq!(status["computerHoursResetAt"], serde_json::Value::Null);
        assert!(status.get("standardComputerHours").is_none());
        assert!(status.get("media").is_none());
        assert!(status.get("planUsage").is_none());
        assert!(status.get("freePeriodEnded").is_none());
        let tiers = status["byokTiers"].as_array().unwrap();
        assert_eq!(tiers.len(), 4);
        assert_eq!(tiers[0]["tier"], "standard");
        assert_eq!(tiers[0]["monthlyPriceCents"], 1500);
        assert_eq!(tiers[0]["annualPriceCents"], 14400);
        assert_eq!(tiers[0]["computerSize"], "standard");
        assert_eq!(tiers[0]["computerHours"], 25.0);
        assert!(tiers[0].get("computerSizeChoice").is_none());
        assert_eq!(tiers[1]["tier"], "pro");
        assert_eq!(tiers[1]["computerHours"], 100.0);
        assert_eq!(tiers[3]["tier"], "ultra");
        assert_eq!(tiers[3]["computerHours"], 600.0);
        let referral = &status["referral"];
        assert_eq!(referral["rewards"], 0);
        let url = referral["url"].as_str().unwrap();
        assert!(url.starts_with("https://app.example/sign-up?ref="), "{url}");
        assert_eq!(url.len(), "https://app.example/sign-up?ref=".len() + 8);
    })
    .await;
}

// Case 6 (continued): trial, cancelled trial, own-key
// month and year, monthly credits, free tier, free
// period ended, and past_due shapes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_shapes() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let insert_billing = |sql: &str| {
            let pool = pool.clone();
            let sql = sql.to_owned();
            async move {
                sqlx::query(sqlx::AssertSqlSafe(sql)).execute(&pool).await.unwrap();
            }
        };

        // Trial.
        insert_billing(
            r#"INSERT INTO billing_accounts
                 ("organizationId", "customerId", status, "trialEndsAt",
                  "currentPeriodStartsAt", "currentPeriodEndsAt", "updatedAt")
               VALUES ('org_1', 'cus_1', 'trialing', now() + interval '3 days',
                       now(), now() + interval '7 days', now())"#,
        )
        .await;
        let status = status_of(&app).await;
        assert_eq!(status["state"], "trialing");
        assert_eq!(status["access"], true);
        assert_eq!(status["hasCustomer"], true);
        assert_eq!(status["trialAvailable"], true);
        assert!(status["trialEndsAt"].as_str().is_some());

        // Cancelled trial.
        sqlx::query("UPDATE billing_accounts SET \"cancelAtPeriodEnd\" = true WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["cancelAtPeriodEnd"], true);

        // Own-key monthly plan.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET status = 'active', "cancelAtPeriodEnd" = false,
                      "byokTier" = 'pro', "byokPriceCents" = 4900, "byokInterval" = 'month',
                      "subscribedAt" = now() - interval '20 days'
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO model_credit_accounts ("organizationId", mode, "updatedAt")
               VALUES ('org_1', 'byok', now())
               ON CONFLICT ("organizationId") DO UPDATE SET mode = 'byok'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["access"], true);
        assert_eq!(status["funding"], "byok");
        assert_eq!(status["byokTier"], "pro");
        assert_eq!(status["byokPriceCents"], 4900);
        assert_eq!(status["byokInterval"], "month");
        assert_eq!(status["byokAnnualPriceCents"], 46800);
        assert_eq!(status["trialAvailable"], false);

        // Own-key yearly plan.
        sqlx::query("UPDATE billing_accounts SET \"byokInterval\" = 'year' WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["byokInterval"], "year");

        // Past due keeps the subscribed price visible.
        sqlx::query("UPDATE billing_accounts SET status = 'past_due' WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["state"], "past_due");
        assert_eq!(status["access"], false);
        assert_eq!(status["byokPriceCents"], 4900);
        assert_eq!(status["byokTier"], "pro");
    })
    .await;
}

// Case 6 (S3): monthly credits — funding, balance,
// price, and plan usage from the current period's lots.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_monthly_credits() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        sqlx::query(
            r#"INSERT INTO billing_accounts
                 ("organizationId", "customerId", status, "creditAmountCents",
                  "currentPeriodStartsAt", "currentPeriodEndsAt", "updatedAt")
               VALUES ('org_1', 'cus_1', 'active', 5000,
                       now() - interval '10 days', now() + interval '20 days', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO model_credit_accounts
                 ("organizationId", mode, "balanceMicros", "updatedAt")
               VALUES ('org_1', 'credits', 2500000000, now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO model_credit_lots
                 (id, "organizationId", "amountMicros", "availableMicros", "expiresAt")
               VALUES ('lot_1', 'org_1', 5000000000, 2500000000, now() + interval '20 days')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["access"], true);
        assert_eq!(status["funding"], "credits");
        assert_eq!(status["balanceUsd"], 2500.0);
        assert_eq!(status["monthlyAmountCents"], 5000);
        assert_eq!(status["price"]["amount"], 5000);
        assert_eq!(status["price"]["currency"], "usd");
        assert_eq!(status["price"]["interval"], "month");
        assert_eq!(status["price"]["intervalCount"], 1);
        assert_eq!(status["planUsage"]["usedPercent"], 50.0);
        assert_eq!(status["planUsage"]["extraUsd"], 0.0);
        assert!(status["planUsage"]["resetsAt"].as_str().is_some());
    })
    .await;
}

// Case 6 (S5/S7): a named free tier, and a free period
// that has ended.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_free_tier_and_ended() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        sqlx::query(
            r#"INSERT INTO model_credit_accounts
                 ("organizationId", mode, "byokFreeUntil", "updatedAt")
               VALUES ('org_1', 'byok', now() + interval '2 days', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO free_byok_tiers ("organizationId", tier, "expiresAt")
               VALUES ('org_1', 'max', now() + interval '1 day')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["access"], true);
        assert_eq!(status["byokTier"], "max");
        assert_eq!(status["byokPriceCents"], 9900);
        assert_eq!(status["byokInterval"], "month");
        assert_eq!(status["trialAvailable"], false);
        assert!(status["byokFreeUntil"].as_str().is_some());

        // Free period ended: no access, the flag shows,
        // the date reads null.
        sqlx::query(
            r#"UPDATE model_credit_accounts
                  SET "byokFreeUntil" = now() - interval '1 day'
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM free_byok_tiers WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();
        let status = status_of(&app).await;
        assert_eq!(status["access"], false);
        assert_eq!(status["freePeriodEnded"], true);
        assert_eq!(status["byokFreeUntil"], serde_json::Value::Null);
        assert_eq!(status["trialAvailable"], false);
    })
    .await;
}

// Case 7: members get no owner fields; a guest sees
// their own organization.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_member_and_guest() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "owner_1", "owner@example.test", true, "owner").await;
        seed_user(&pool, "member_1", "member@example.test", true).await;
        seed_member(&pool, "org_1", "member_1", "member").await;
        // A guest of org_1 who owns org_2.
        seed_account(&pool, "org_2", "guest_1", "guest@example.test", true, "owner").await;
        seed_member(&pool, "org_1", "guest_1", "guest").await;
        sqlx::query(
            r#"INSERT INTO billing_accounts ("organizationId", "customerId", status, "updatedAt")
               VALUES ('org_2', 'cus_2', 'active', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let (_emu, svc) = service(pool.clone(), true);

        let member_app = app_for(&svc, actor("member_1", "space-org_1", "member@example.test"));
        let status = status_of(&member_app).await;
        assert_eq!(status["canManage"], false);
        assert!(status.get("canChangeMonthlyCredits").is_none());
        assert!(status.get("canChangeByokPlan").is_none());
        assert!(status.get("canRenewByokTrial").is_none());
        assert!(status.get("canEndTrial").is_none());
        assert_eq!(status["referral"], serde_json::Value::Null);

        let guest_app = app_for(&svc, actor("guest_1", "space-org_1", "guest@example.test"));
        let status = status_of(&guest_app).await;
        assert_eq!(status["state"], "active");
        assert_eq!(status["canManage"], true);
    })
    .await;
}

// Case 8 (S1): eight status calls at once apply one
// pending grant once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_applies_grant_once() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        rakazo_db::billing::create_access_grant(&pool, "one@example.test", 700, 0, None, Some("user_1"))
            .await
            .unwrap();
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                let (status, _body) = post_json(
                    &app,
                    "/rpc/billing/status",
                    serde_json::json!({ "json": {} }),
                )
                .await;
                status
            }));
        }
        for handle in handles {
            assert_eq!(handle.await.unwrap(), StatusCode::OK);
        }
        let balance: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(balance, 700 * 10_000);
    })
    .await;
}

// Case 9: former member FORBIDDEN, signed out 401,
// billing off NOT_FOUND.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_refusals() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let former = app_for(&svc, actor("former_1", "space-org_1", "former@example.test"));
        let (status, body) = post_json(
            &former,
            "/rpc/billing/status",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "FORBIDDEN");

        let signed_out = merge_guarded(axum::Router::new(), &Some(svc.clone()));
        let (status, _body) = post_json(
            &signed_out,
            "/rpc/billing/status",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let off = BillingPg::new(pool.clone(), None, "https://app.example".to_owned());
        let off_app = app_for(&off, actor("user_1", "space-org_1", "one@example.test"));
        let (status, body) = post_json(
            &off_app,
            "/rpc/billing/status",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "Billing is not enabled");
    })
    .await;
}

/// A provider counting `get_price` calls and able to
/// fail them (case 10).
struct CountingProvider {
    inner: Arc<BillingEmulator>,
    price_calls: Arc<AtomicUsize>,
    fail_price: Arc<AtomicBool>,
}

impl BillingProvider for CountingProvider {
    fn describe(&self) -> BillingDescriptor {
        self.inner.describe()
    }

    fn get_price<'a>(&'a self) -> BillingFuture<'a, BillingPrice> {
        self.price_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_price.load(Ordering::SeqCst) {
            return Box::pin(async {
                Err(BillingError::Request {
                    status: 500,
                    message: "price down".to_owned(),
                    error_type: None,
                })
            });
        }
        self.inner.get_price()
    }

    fn get_customer_subscription<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Option<BillingSubscriptionSnapshot>> {
        self.inner.get_customer_subscription(customer_id)
    }

    fn list_credit_purchases<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, Vec<rakazo_adapters::billing::BillingCreditPurchase>> {
        self.inner.list_credit_purchases(customer_id)
    }

    fn parse_webhook(&self, raw_body: &[u8], signature_header: Option<&str>) -> WebhookOutcome {
        self.inner.parse_webhook(raw_body, signature_header)
    }

    fn customer_for_payment<'a>(
        &'a self,
        payment_id: String,
    ) -> BillingFuture<'a, Option<String>> {
        self.inner.customer_for_payment(payment_id)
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
        input: rakazo_adapters::billing::BillingCreditCheckoutRequest,
    ) -> BillingFuture<'a, (String, String)> {
        self.inner.create_credit_checkout(input)
    }

    fn update_seats<'a>(&'a self, customer_id: String, seats: i64) -> BillingFuture<'a, ()> {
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
        self.inner
            .grant_balance_credit(customer_id, amount_cents, reference_id)
    }

    fn cancel_customer_subscriptions<'a>(
        &'a self,
        customer_id: String,
    ) -> BillingFuture<'a, ()> {
        self.inner.cancel_customer_subscriptions(customer_id)
    }
}

// Case 10 (S13): the seat-plan price is read once per
// hour; an error gives null.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn seat_plan_price_cached() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let calls = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let counting = Arc::new(CountingProvider {
            inner: emulator(false),
            price_calls: calls.clone(),
            fail_price: fail.clone(),
        });
        let provider: Arc<dyn BillingProvider> = counting;
        let svc = BillingPg::new(pool.clone(), Some(provider), "https://app.example".to_owned());
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));

        let status = status_of(&app).await;
        assert_eq!(status["price"]["amount"], 1000);
        assert_eq!(status["seats"], 1);
        assert_eq!(status["state"], "none");
        assert!(status.get("funding").is_none());
        let again = status_of(&app).await;
        assert_eq!(again["price"]["amount"], 1000);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A failing price reads null (fresh service,
        // empty cache).
        fail.store(true, Ordering::SeqCst);
        let failing = BillingPg::new(
            pool.clone(),
            Some(Arc::new(CountingProvider {
                inner: emulator(false),
                price_calls: calls.clone(),
                fail_price: fail.clone(),
            }) as Arc<dyn BillingProvider>),
            "https://app.example".to_owned(),
        );
        let failing_app = app_for(&failing, actor("user_1", "space-org_1", "one@example.test"));
        let status = status_of(&failing_app).await;
        assert_eq!(status["price"], serde_json::Value::Null);
    })
    .await;
}

// Case 11 (S14): refresh after a paid checkout shows
// access.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refresh_after_checkout() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        let (emu, svc) = service(pool.clone(), true);
        let provider: &dyn BillingProvider = emu.as_ref();
        let customer = provider
            .create_customer("one@example.test".to_owned(), "org_1".to_owned())
            .await
            .unwrap();
        create_billing_account(&pool, "org_1", &customer).await.unwrap();
        provider
            .create_byok_checkout(BillingByokCheckoutRequest {
                customer_id: customer.clone(),
                amount_cents: 1500,
                interval: None,
                tier: Some(ByokTier::Standard),
                trial_days: None,
                success_url: "https://app.example/success".to_owned(),
                cancel_url: "https://app.example/cancel".to_owned(),
            })
            .await
            .unwrap();
        emu.complete_byok_checkout(&customer, "fp_refresh");

        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let (status_code, body) = post_json(
            &app,
            "/rpc/billing/refresh",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status_code, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["access"], true);
        assert_eq!(body["json"]["state"], "active");
        assert_eq!(body["json"]["byokTier"], "standard");
    })
    .await;
}

// Case 12 (S1): a referral code carried by status is
// claimed before the status reads.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_claims_referral_code() {
    with_database(|pool| async move {
        seed_account(&pool, "org_ref", "ref_1", "ref@example.test", true, "owner").await;
        seed_account(&pool, "org_new", "new_1", "new@example.test", true, "owner").await;
        let (_emu, svc) = service(pool.clone(), true);
        let referral = svc
            .referrals()
            .status("org_ref", true)
            .await
            .unwrap()
            .unwrap();
        let code = referral
            .url
            .rsplit('=')
            .next()
            .unwrap()
            .to_owned();
        assert_eq!(code.len(), 8);

        let app = app_for(&svc, actor("new_1", "space-org_new", "new@example.test"));
        let (status_code, body) = post_json(
            &app,
            "/rpc/billing/status",
            serde_json::json!({ "json": { "referralCode": code } }),
        )
        .await;
        assert_eq!(status_code, StatusCode::OK, "{body}");
        let claimed: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM referrals
                WHERE "organizationId" = 'org_new' AND "referrerOrganizationId" = 'org_ref'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(claimed, 1);

        // An over-long code is refused before any read.
        let (status_code, body) = post_json(
            &app,
            "/rpc/billing/status",
            serde_json::json!({ "json": { "referralCode": "x".repeat(65) } }),
        )
        .await;
        assert_eq!(status_code, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "billing.status input is invalid: referralCode must be 1 to 64 characters"
        );
    })
    .await;
}
