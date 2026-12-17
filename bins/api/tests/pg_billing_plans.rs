//! BIL-11 acceptance (owner actions): monthly credit
//! amounts, plan changes under concurrency, the lost
//! answer, the paid event mid-purchase, the refusal
//! matrix, and amount validation (cases 9–16).
//! Gated like the other `pg_*` suites.

#[path = "support/billing_stub.rs"]
mod billing_stub;

use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tower::ServiceExt;

use billing_stub::StubProvider;
use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingCreditCheckoutRequest, BillingProvider,
};
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::billing_pg::computer_usage::SandboxPricing;
use rakazo_api::billing_pg::{BillingPg, merge_guarded};
use rakazo_contracts::billing::{ByokInterval, ByokTier};
use rakazo_contracts::ids::{Actor, Id};
use rakazo_db::billing::create_billing_account;

struct StubSandbox;

impl SandboxPricing for StubSandbox {
    fn kind(&self) -> &str {
        "boat"
    }

    fn bills_while_running(&self, _kind: &str) -> bool {
        true
    }
}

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
        sqlx::query_scalar("SELECT 'billing_plans_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str, email: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'Test User', $2, true, now())"#,
    )
    .bind(id)
    .bind(email)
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

async fn seed_account(pool: &PgPool, org: &str, user: &str, email: &str, role: &str) {
    seed_org(pool, org).await;
    seed_user(pool, user, email).await;
    seed_member(pool, org, user, role).await;
    seed_space(pool, &format!("space-{org}"), org).await;
}

fn emulator(model_credits: bool) -> Arc<BillingEmulator> {
    Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits,
        ..BillingEmulatorOptions::default()
    }))
}

fn stub_service(
    pool: PgPool,
    model_credits: bool,
) -> (Arc<StubProvider>, Arc<BillingEmulator>, BillingPg) {
    let emu = emulator(model_credits);
    let stub = Arc::new(StubProvider::new(emu.clone()));
    stub.customer_gate.disarm();
    stub.checkout_gate.disarm();
    let provider: Arc<dyn BillingProvider> = stub.clone();
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned());
    (stub, emu, service)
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

async fn bounded<T>(future: T) -> T::Output
where
    T: std::future::Future,
{
    tokio::time::timeout(Duration::from_secs(60), future)
        .await
        .expect("test step timed out")
}

/// A synced own-key subscription at the emulator.
#[allow(clippy::too_many_arguments)]
async fn byok_customer(
    pool: &PgPool,
    emu: &Arc<BillingEmulator>,
    svc: &BillingPg,
    org: &str,
    email: &str,
    tier: ByokTier,
    amount_cents: i64,
    interval: Option<ByokInterval>,
    trial_days: Option<i64>,
) -> String {
    let provider: &dyn BillingProvider = emu.as_ref();
    let customer = provider
        .create_customer(email.to_owned(), org.to_owned())
        .await
        .unwrap();
    create_billing_account(pool, org, &customer).await.unwrap();
    provider
        .create_byok_checkout(BillingByokCheckoutRequest {
            customer_id: customer.clone(),
            amount_cents,
            interval,
            tier: Some(tier),
            trial_days,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emu.complete_byok_checkout(&customer, "fp_byok");
    svc.sync(&customer).await.unwrap();
    customer
}

/// A synced monthly-credit subscription at the emulator.
async fn monthly_customer(
    pool: &PgPool,
    emu: &Arc<BillingEmulator>,
    svc: &BillingPg,
    org: &str,
    email: &str,
    amount_cents: i64,
) -> String {
    let provider: &dyn BillingProvider = emu.as_ref();
    let customer = provider
        .create_customer(email.to_owned(), org.to_owned())
        .await
        .unwrap();
    create_billing_account(pool, org, &customer).await.unwrap();
    provider
        .create_credit_checkout(BillingCreditCheckoutRequest {
            customer_id: customer.clone(),
            amount_cents,
            monthly: true,
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emu.complete_credit_checkout(&customer, "fp_credit");
    svc.sync(&customer).await.unwrap();
    customer
}

async fn stored_amount(pool: &PgPool, org: &str) -> Option<i64> {
    let row: Option<Option<i32>> = sqlx::query_scalar(
        r#"SELECT "creditAmountCents" FROM billing_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap();
    row.flatten().map(i64::from)
}

// Case 9 (N1/N2/Y5): monthly amounts, expected-amount
// conflicts, the missing-subscription conflict.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn monthly_credit_amounts() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_account(&pool, "org_2", "user_2", "two@example.test", "owner").await;
        let (_stub, emu, svc) = stub_service(pool.clone(), true);
        monthly_customer(&pool, &emu, &svc, "org_1", "one@example.test", 5000).await;
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_2",
            "two@example.test",
            ByokTier::Standard,
            1500,
            None,
            None,
        )
        .await;
        let app1 = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let app2 = app_for(&svc, actor("user_2", "space-org_2", "two@example.test"));

        let (status, body) = post_json(
            &app1,
            "/rpc/billing/setMonthlyCredits",
            serde_json::json!({ "json": { "amountCents": 10000 } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(stored_amount(&pool, "org_1").await, Some(10000));

        // Expected amount no longer matches.
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/setMonthlyCredits",
            serde_json::json!({ "json": { "amountCents": 2000, "expectedAmountCents": 5000 } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["message"],
            "Your monthly credits changed. Check the current amount and try again."
        );
        assert_eq!(stored_amount(&pool, "org_1").await, Some(10000));

        // Matching expected amount goes through.
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/setMonthlyCredits",
            serde_json::json!({ "json": { "amountCents": 2000, "expectedAmountCents": 10000 } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // No monthly subscription at the provider.
        let (status, body) = post_json(
            &app2,
            "/rpc/billing/setMonthlyCredits",
            serde_json::json!({ "json": { "amountCents": 2000 } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "No monthly credit subscription");
    })
    .await;
}

// Case 12 (N1): two changes from one expected amount —
// one wins, the other conflicts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn monthly_amount_concurrent_expected() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        let (_stub, emu, svc) = stub_service(pool.clone(), true);
        monthly_customer(&pool, &emu, &svc, "org_1", "one@example.test", 5000).await;
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let mut handles = Vec::new();
        for amount in [10000_i64, 2000] {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/setMonthlyCredits",
                    serde_json::json!({ "json": { "amountCents": amount, "expectedAmountCents": 5000 } }),
                )
                .await
            }));
        }
        let mut oks = 0;
        let mut conflicts = 0;
        for handle in handles {
            let (status, _body) = bounded(handle).await.unwrap();
            match status {
                StatusCode::OK => oks += 1,
                StatusCode::CONFLICT => conflicts += 1,
                other => panic!("unexpected {other}"),
            }
        }
        assert_eq!((oks, conflicts), (1, 1));
    })
    .await;
}

// Case 9 (Y1–Y4): yearly switch, tier changes with
// quote checks, trial renewal.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn plan_changes_happy_paths() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_account(&pool, "org_2", "user_2", "two@example.test", "owner").await;
        let (_stub, emu, svc) = stub_service(pool.clone(), true);
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_1",
            "one@example.test",
            ByokTier::Standard,
            1500,
            None,
            None,
        )
        .await;
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_2",
            "two@example.test",
            ByokTier::Standard,
            1500,
            None,
            Some(7),
        )
        .await;
        let app1 = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let app2 = app_for(&svc, actor("user_2", "space-org_2", "two@example.test"));

        // Yearly switch with the exact quote.
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/switchToYearly",
            serde_json::json!({ "json": { "quote": {
                "tier": "standard", "interval": "month", "state": "active",
                "amountCents": 1500, "nextAmountCents": 14400 } } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["byokInterval"], "year");
        assert_eq!(body["json"]["byokPriceCents"], 14400);

        // Already yearly: conflict without quote text;
        // with a stale quote the review text.
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/switchToYearly",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "No own-key plan to change");
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/switchToYearly",
            serde_json::json!({ "json": { "quote": {
                "tier": "standard", "interval": "month", "state": "active",
                "amountCents": 1500, "nextAmountCents": 14400 } } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Your plan changed. Review it and try again.");

        // Tier change with a wrong next amount conflicts.
        let (status, _) = post_json(
            &app1,
            "/rpc/billing/changeTier",
            serde_json::json!({ "json": { "tier": "pro", "quote": {
                "tier": "standard", "interval": "year", "state": "active",
                "amountCents": 14400, "nextAmountCents": 4900 } } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/changeTier",
            serde_json::json!({ "json": { "tier": "pro" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["byokTier"], "pro");
        assert_eq!(body["json"]["byokPriceCents"], 46800);

        // Cancelled trial renews to active: cancel at
        // period end at the provider, then sync it in.
        let customer2: String = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = 'org_2'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        {
            let provider: &dyn BillingProvider = emu.as_ref();
            provider.end_byok_plans(customer2.clone()).await.unwrap();
            svc.sync(&customer2).await.unwrap();
        }
        let (status, body) = post_json(
            &app2,
            "/rpc/billing/renewTrial",
            serde_json::json!({ "json": { "tier": "standard", "interval": "month" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Renewing clears the cancel flag; the trial
        // itself keeps running (TS/Stripe behavior).
        assert_eq!(body["json"]["state"], "trialing");
        assert_eq!(body["json"]["cancelAtPeriodEnd"], false);
    })
    .await;
}

// Cases 10+11 (Y5): concurrent plan changes — one
// wins, the rest conflict without charging again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_plan_changes() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_account(&pool, "org_2", "user_2", "two@example.test", "owner").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_1",
            "one@example.test",
            ByokTier::Standard,
            1500,
            None,
            None,
        )
        .await;
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_2",
            "two@example.test",
            ByokTier::Pro,
            4900,
            None,
            None,
        )
        .await;
        let quote = serde_json::json!({
            "tier": "standard", "interval": "month", "state": "active",
            "amountCents": 1500, "nextAmountCents": 14400
        });
        let app1 = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let mut handles = Vec::new();
        for _ in 0..5 {
            let app = app1.clone();
            let quote = quote.clone();
            handles.push(tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/switchToYearly",
                    serde_json::json!({ "json": { "quote": quote } }),
                )
                .await
            }));
        }
        let mut oks = 0;
        let mut conflicts = 0;
        for handle in handles {
            let (status, _body) = bounded(handle).await.unwrap();
            match status {
                StatusCode::OK => oks += 1,
                StatusCode::CONFLICT => conflicts += 1,
                other => panic!("unexpected {other}"),
            }
        }
        assert_eq!((oks, conflicts), (1, 4));
        assert_eq!(stub.change_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Up and down at once, both quoted against the
        // current Pro plan: exactly one lands; the
        // loser conflicts on the stale quote (Y4) and
        // the provider is charged once.
        let app2 = app_for(&svc, actor("user_2", "space-org_2", "two@example.test"));
        let up_quote = serde_json::json!({
            "tier": "pro", "interval": "month", "state": "active",
            "amountCents": 4900, "nextAmountCents": 9900
        });
        let down_quote = serde_json::json!({
            "tier": "pro", "interval": "month", "state": "active",
            "amountCents": 4900, "nextAmountCents": 1500
        });
        let up = {
            let app = app2.clone();
            tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/changeTier",
                    serde_json::json!({ "json": { "tier": "max", "quote": up_quote } }),
                )
                .await
            })
        };
        let down = tokio::spawn(async move {
            post_json(
                &app2,
                "/rpc/billing/changeTier",
                serde_json::json!({ "json": { "tier": "standard", "quote": down_quote } }),
            )
            .await
        });
        let mut oks = 0;
        let mut conflicts = 0;
        for handle in [up, down] {
            let (status, _body) = bounded(handle).await.unwrap();
            match status {
                StatusCode::OK => oks += 1,
                StatusCode::CONFLICT => conflicts += 1,
                other => panic!("unexpected {other}"),
            }
        }
        assert_eq!((oks, conflicts), (1, 1));
        assert_eq!(stub.change_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    })
    .await;
}

// Case 13 (Y5): the answer is lost after the provider
// applied the change; the retry sees the new plan and
// does not charge again.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn plan_change_lost_answer() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_1",
            "one@example.test",
            ByokTier::Standard,
            1500,
            None,
            None,
        )
        .await;
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        stub.change_fail_after_apply
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, _body) = post_json(
            &app,
            "/rpc/billing/switchToYearly",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(stub.change_calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        let (status, body) = post_json(
            &app,
            "/rpc/billing/switchToYearly",
            serde_json::json!({ "json": { "quote": {
                "tier": "standard", "interval": "month", "state": "active",
                "amountCents": 1500, "nextAmountCents": 14400 } } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Your plan changed. Review it and try again.");
        assert_eq!(stub.change_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    })
    .await;
}

// Case 9 (Y4/E1/portal/F1/F2): smaller-allowance
// conflict, endTrial (charged and uncharged), portal,
// seat conflicts, selectFunding guards.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn plan_guards_and_portal() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_account(&pool, "org_2", "user_2", "two@example.test", "owner").await;
        seed_account(&pool, "org_3", "user_3", "three@example.test", "owner").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        let svc = svc.with_sandbox(Arc::new(StubSandbox));
        let pro_customer = byok_customer(
            &pool,
            &emu,
            &svc,
            "org_1",
            "one@example.test",
            ByokTier::Pro,
            4900,
            None,
            None,
        )
        .await;
        byok_customer(
            &pool,
            &emu,
            &svc,
            "org_2",
            "two@example.test",
            ByokTier::Standard,
            1500,
            None,
            Some(7),
        )
        .await;
        let app1 = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let app2 = app_for(&svc, actor("user_2", "space-org_2", "two@example.test"));

        // Portal for a stored customer; missing account 404.
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/portal",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["json"]["url"].as_str().is_some());
        let app3 = app_for(&svc, actor("user_3", "space-org_3", "three@example.test"));
        let (status, body) = post_json(
            &app3,
            "/rpc/billing/portal",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["message"], "No billing account");

        // endTrial happy path, then uncharged refusal.
        let (status, body) = post_json(
            &app2,
            "/rpc/billing/endTrial",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["state"], "active");

        // Uncharged card: the provider refuses and the
        // caller gets the 402 text (E2).
        stub.end_trial_uncharged
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, body) = post_json(
            &app2,
            "/rpc/billing/endTrial",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{body}");
        assert_eq!(body["message"], "The card was not charged");
        stub.end_trial_uncharged
            .store(false, std::sync::atomic::Ordering::SeqCst);

        // Smaller allowance: Pro -> Standard with this
        // period's computer use beyond Standard's 500¢.
        stub.period_backdate_days.store(31, std::sync::atomic::Ordering::SeqCst);
        sqlx::query(
            r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt")
               VALUES ('default', true, now())
               ON CONFLICT (id) DO UPDATE SET "modelCreditsEnabled" = true"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computers (id, "spaceId", "userId", kind, size, scope, "scopeKey", "homeKey", "updatedAt")
               VALUES ('comp-1', 'space-org_1', 'user_1', 'boat', 'xlarge', 'team', 'comp-1', 'comp-1', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computer_runs (id, "computerId", "spaceId", kind, size, "startedAt", "endedAt")
               VALUES ('run-1', 'comp-1', 'space-org_1', 'boat', 'xlarge',
                       now() - interval '30 hours', now() - interval '1 hour')"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        // Sync with backdated period so the run is in-period.
        svc.sync(&pro_customer).await.unwrap();
        let (status, body) = post_json(
            &app1,
            "/rpc/billing/changeTier",
            serde_json::json!({ "json": { "tier": "standard" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["message"],
            "This month's computer use is more than the smaller plan includes"
        );

        // selectFunding guards.
        monthly_customer(&pool, &emu, &svc, "org_3", "three@example.test", 5000).await;
        let (status, body) = post_json(
            &app3,
            "/rpc/billing/selectFunding",
            serde_json::json!({ "json": { "funding": "byok" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["message"],
            "Cancel monthly credits in Billing before switching to your API key."
        );
        sqlx::query(
            r#"UPDATE billing_accounts SET "cancelAtPeriodEnd" = true WHERE "organizationId" = 'org_3'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let (status, body) = post_json(
            &app3,
            "/rpc/billing/selectFunding",
            serde_json::json!({ "json": { "funding": "credits" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mode: Option<String> = sqlx::query_scalar(
            r#"SELECT mode FROM model_credit_accounts WHERE "organizationId" = 'org_3'"#,
        )
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        assert_eq!(mode.as_deref(), Some("credits"));
    })
    .await;
}

// Case 14 (P1/S2): the paid event arrives five times
// while the purchase is still opening; credits land
// once and the pending flag is consistent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paid_event_during_purchase() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        stub.customer_gate.disarm();
        // checkout_gate stays armed: the opening pauses.
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let pending = tokio::spawn({
            let app = app.clone();
            async move {
                post_json(
                    &app,
                    "/rpc/billing/purchaseCredits",
                    serde_json::json!({ "json": { "amountCents": 2000, "monthly": false } }),
                )
                .await
            }
        });
        stub.checkout_gate.entered().await;
        let customer: String = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        emu.complete_credit_checkout(&customer, "fp_paid");
        for _ in 0..5 {
            svc.sync(&customer).await.unwrap();
        }
        stub.checkout_gate.disarm();
        let (status, body) = bounded(pending).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let balance: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(balance, 2000 * 10_000);
        let lots: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM model_credit_lots WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(lots, 1);
        let pending_flag: bool = sqlx::query_scalar(
            r#"SELECT "pendingCreditCheckout" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(pending_flag);
    })
    .await;
}

// Case 15: the refusal matrix over the nine owner
// procedures — member, no organization, signed out,
// billing off.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn refusal_matrix() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "owner_1", "owner@example.test", "owner").await;
        seed_user(&pool, "member_1", "member@example.test").await;
        seed_member(&pool, "org_1", "member_1", "member").await;
        seed_user(&pool, "outsider_1", "outsider@example.test").await;
        let (_stub, _emu, svc) = stub_service(pool.clone(), true);
        let off = BillingPg::new(pool.clone(), None, "https://app.example".to_owned());
        let procedures: [(&str, serde_json::Value); 9] = [
            ("/rpc/billing/checkout", serde_json::json!({ "json": {} })),
            (
                "/rpc/billing/selectFunding",
                serde_json::json!({ "json": { "funding": "credits" } }),
            ),
            (
                "/rpc/billing/purchaseCredits",
                serde_json::json!({ "json": { "amountCents": 2000, "monthly": true } }),
            ),
            (
                "/rpc/billing/setMonthlyCredits",
                serde_json::json!({ "json": { "amountCents": 2000 } }),
            ),
            ("/rpc/billing/portal", serde_json::json!({ "json": {} })),
            ("/rpc/billing/endTrial", serde_json::json!({ "json": {} })),
            ("/rpc/billing/switchToYearly", serde_json::json!({ "json": {} })),
            (
                "/rpc/billing/changeTier",
                serde_json::json!({ "json": { "tier": "pro" } }),
            ),
            (
                "/rpc/billing/renewTrial",
                serde_json::json!({ "json": { "tier": "pro", "interval": "month" } }),
            ),
        ];
        let member_app = app_for(&svc, actor("member_1", "space-org_1", "member@example.test"));
        let outsider_app = app_for(
            &svc,
            actor("outsider_1", "space-org_1", "outsider@example.test"),
        );
        let signed_out = merge_guarded(axum::Router::new(), &Some(svc.clone()));
        let off_app = app_for(&off, actor("owner_1", "space-org_1", "owner@example.test"));
        for (uri, body) in &procedures {
            let (status, _) = post_json(&member_app, uri, body.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "member {uri}");
            let (status, _) = post_json(&outsider_app, uri, body.clone()).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "outsider {uri}");
            let (status, _) = post_json(&signed_out, uri, body.clone()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "signed out {uri}");
            let (status, result) = post_json(&off_app, uri, body.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "off {uri}: {result}");
            assert_eq!(result["message"], "Billing is not enabled", "off {uri}");
        }
    })
    .await;
}

// Case 16: amounts that are not sold and unknown tiers
// are validation refusals; retired $30 still passes.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn amount_and_tier_validation() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        let (_stub, emu, svc) = stub_service(pool.clone(), true);
        monthly_customer(&pool, &emu, &svc, "org_1", "one@example.test", 5000).await;
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        for amount in [0_i64, 1000, 2500, -500, 12345] {
            let (status, _body) = post_json(
                &app,
                "/rpc/billing/purchaseCredits",
                serde_json::json!({ "json": { "amountCents": amount, "monthly": true } }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "purchaseCredits {amount}");
            let (status, _body) = post_json(
                &app,
                "/rpc/billing/setMonthlyCredits",
                serde_json::json!({ "json": { "amountCents": amount } }),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "setMonthlyCredits {amount}");
        }
        // Retired $30 is still a requestable amount.
        let (status, body) = post_json(
            &app,
            "/rpc/billing/setMonthlyCredits",
            serde_json::json!({ "json": { "amountCents": 3000 } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Unknown tier text fails input parsing.
        let (status, _body) = post_json(
            &app,
            "/rpc/billing/checkout",
            serde_json::json!({ "json": { "tier": "gold" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _body) = post_json(
            &app,
            "/rpc/billing/changeTier",
            serde_json::json!({ "json": { "tier": "gold" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    })
    .await;
}
