//! BIL-11 acceptance (checkout concurrency):
//! `billing-checkout.postgres.test.ts` cases 1–6 —
//! one payable session, deletion claimed mid-opening,
//! cancellation races, lease lapse, customer swap,
//! live-customer replacement, first-checkout races.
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
use rakazo_adapters::billing::BillingProvider;
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::billing_pg::{BillingPg, merge_guarded};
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
        sqlx::query_scalar("SELECT 'billing_checkout_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_account(pool: &PgPool, org: &str, user: &str, email: &str) {
    seed_org(pool, org).await;
    seed_user(pool, user, email).await;
    seed_member(pool, org, user, "owner").await;
    seed_space(pool, &format!("space-{org}"), org).await;
}

fn emulator(model_credits: bool) -> Arc<BillingEmulator> {
    Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits,
        ..BillingEmulatorOptions::default()
    }))
}

fn stub_service(pool: PgPool, model_credits: bool) -> (Arc<StubProvider>, Arc<BillingEmulator>, BillingPg) {
    let emu = emulator(model_credits);
    let stub = Arc::new(StubProvider::new(emu.clone()));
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

// Case 1: concurrent monthly purchases open one
// checkout at a time for one customer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_purchases_one_at_a_time() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, _emu, svc) = stub_service(pool.clone(), true);
        stub.customer_gate.disarm();
        stub.checkout_gate.disarm();
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let (status, _body) = post_json(
            &app,
            "/rpc/billing/purchaseCredits",
            serde_json::json!({ "json": { "amountCents": 2000, "monthly": true } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let mut handles = Vec::new();
        for amount in [1000_i64 + 1000, 5000, 10000] {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/purchaseCredits",
                    serde_json::json!({ "json": { "amountCents": amount, "monthly": true } }),
                )
                .await
            }));
        }
        for handle in handles {
            let (status, body) = handle.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert_eq!(stub.max_in_flight.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(stub.customers_created.load(std::sync::atomic::Ordering::SeqCst), 1);
        let pending: bool = sqlx::query_scalar(
            r#"SELECT "pendingCreditCheckout" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(pending);
    })
    .await;
}

// Case 2: a deletion claimed while a checkout opens
// refuses every kind, leaving no payable session.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn deletion_claimed_while_opening() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1", "one@example.test").await;
        for (name, model_credits, uri, body) in [
            (
                "byok",
                true,
                "/rpc/billing/selectFunding",
                serde_json::json!({ "json": { "funding": "byok" } }),
            ),
            (
                "managed",
                false,
                "/rpc/billing/checkout",
                serde_json::json!({ "json": {} }),
            ),
            (
                "monthly",
                true,
                "/rpc/billing/purchaseCredits",
                serde_json::json!({ "json": { "amountCents": 2000, "monthly": true } }),
            ),
            (
                "onetime",
                true,
                "/rpc/billing/purchaseCredits",
                serde_json::json!({ "json": { "amountCents": 2000, "monthly": false } }),
            ),
        ] {
            let org = format!("org-{name}");
            seed_org(&pool, &org).await;
            seed_member(&pool, &org, "user_1", "owner").await;
            seed_space(&pool, &format!("space-{org}"), &org).await;
            let (stub, _emu, svc) = stub_service(pool.clone(), model_credits);
            let app = app_for(&svc, actor("user_1", &format!("space-{org}"), "one@example.test"));
            let pending = tokio::spawn({
                let app = app.clone();
                let uri = uri.to_owned();
                async move { post_json(&app, &uri, body).await }
            });
            stub.customer_gate.entered().await;
            sqlx::query(
                r#"UPDATE spaces SET "deletingAt" = now() WHERE id = $1"#,
            )
            .bind(format!("space-{org}"))
            .execute(&pool)
            .await
            .unwrap();
            stub.customer_gate.disarm();
            stub.checkout_gate.disarm();
            let (status, result_body) = bounded(pending).await.unwrap();
            assert_eq!(status, StatusCode::CONFLICT, "{name}: {result_body}");
            assert_eq!(
                result_body["message"], "Organization is being deleted",
                "{name}"
            );
            assert_eq!(stub.open_sessions(), 0, "{name}");
            // Emulator customer ids repeat per instance;
            // free the unique customerId for the next variant.
            sqlx::query("DELETE FROM billing_accounts")
                .execute(&pool)
                .await
                .unwrap();
        }
    })
    .await;
}

// Case 3: a cancellation racing an opening checkout
// leaves no payable session, whichever side runs first.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancellation_races_checkout() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, _emu, svc) = stub_service(pool.clone(), false);
        stub.customer_gate.disarm();
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let pending = tokio::spawn({
            let app = app.clone();
            async move {
                post_json(&app, "/rpc/billing/checkout", serde_json::json!({ "json": {} })).await
            }
        });
        stub.checkout_gate.entered().await;
        let canceling = tokio::spawn({
            let svc = svc.clone();
            async move { svc.cancel_organization_subscriptions("org_1", None).await }
        });
        // Either the cancellation is queued behind the
        // checkout's lease, or it already ran; releasing
        // the gate lets both finish.
        stub.checkout_gate.disarm();
        let (status, body) = bounded(pending).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        bounded(canceling).await.unwrap().unwrap();
        assert_eq!(stub.open_sessions(), 0);
    })
    .await;
}

// Case 4: the lease lapses and a cancellation takes it
// over; the late session is expired, busy error.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn lease_lapsed_session_expired() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, _emu, svc) = stub_service(pool.clone(), false);
        stub.customer_gate.disarm();
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let pending = tokio::spawn({
            let app = app.clone();
            async move {
                post_json(&app, "/rpc/billing/checkout", serde_json::json!({ "json": {} })).await
            }
        });
        stub.checkout_gate.entered().await;
        sqlx::query(
            r#"UPDATE leases SET "expiresAt" = now() - interval '1 second'
                WHERE key = 'billing-checkout:org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let canceling = tokio::spawn({
            let svc = svc.clone();
            async move { svc.cancel_organization_subscriptions("org_1", None).await }
        });
        stub.canceled.notified().await;
        stub.checkout_gate.disarm();
        let (status, body) = bounded(pending).await.unwrap();
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["message"], "Billing is busy; try again shortly");
        bounded(canceling).await.unwrap().unwrap();
        assert_eq!(stub.open_sessions(), 0);
    })
    .await;
}

// Case 3 (swap): a checkout holding the lease swaps
// the deleted customer; the waiting cancellation
// cancels the new customer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancellation_cancels_swapped_customer() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        stub.customer_gate.disarm();
        let provider: &dyn BillingProvider = emu.as_ref();
        let previous = provider
            .create_customer("one@example.test".to_owned(), "org_1".to_owned())
            .await
            .unwrap();
        create_billing_account(&pool, "org_1", &previous).await.unwrap();
        emu.delete_customer(&previous);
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
        let canceling = tokio::spawn({
            let svc = svc.clone();
            async move { svc.cancel_organization_subscriptions("org_1", None).await }
        });
        stub.checkout_gate.disarm();
        let (status, body) = bounded(pending).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        bounded(canceling).await.unwrap().unwrap();
        let stored: String = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_ne!(stored, previous);
        assert_eq!(stub.open_sessions(), 0);
    })
    .await;
}

// Case 5 (M3): the stored customer deleted at the
// provider is replaced once under concurrency.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn live_customer_replaced_once() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, emu, svc) = stub_service(pool.clone(), true);
        stub.customer_gate.disarm();
        stub.checkout_gate.disarm();
        let provider: &dyn BillingProvider = emu.as_ref();
        let previous = provider
            .create_customer("one@example.test".to_owned(), "org_1".to_owned())
            .await
            .unwrap();
        create_billing_account(&pool, "org_1", &previous).await.unwrap();
        emu.delete_customer(&previous);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/purchaseCredits",
                    serde_json::json!({ "json": { "amountCents": 2000, "monthly": true } }),
                )
                .await
            }));
        }
        for handle in handles {
            let (status, body) = bounded(handle).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert_eq!(stub.customers_created.load(std::sync::atomic::Ordering::SeqCst), 1);
        let stored: String = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_ne!(stored, previous);
    })
    .await;
}

// Case 6 (M2): two first checkouts store one customer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn first_checkout_one_customer() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test").await;
        let (stub, _emu, svc) = stub_service(pool.clone(), true);
        stub.customer_gate.disarm();
        stub.checkout_gate.disarm();
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let mut handles = Vec::new();
        for _ in 0..2 {
            let app = app.clone();
            handles.push(tokio::spawn(async move {
                post_json(
                    &app,
                    "/rpc/billing/purchaseCredits",
                    serde_json::json!({ "json": { "amountCents": 2000, "monthly": true } }),
                )
                .await
            }));
        }
        for handle in handles {
            let (status, body) = bounded(handle).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM billing_accounts WHERE "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    })
    .await;
}
