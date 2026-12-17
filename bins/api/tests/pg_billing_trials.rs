//! BIL-11 acceptance (trials): the one trial per
//! person across two organizations, hold release on
//! failure, and a restart mid-checkout (cases 7, 8,
//! 17). The reservation semantics themselves are
//! BIL-8's (`pg_billing_accounts`); these cover the
//! checkout paths that use them. Gated like the
//! other `pg_*` suites.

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
        sqlx::query_scalar("SELECT 'billing_trials_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_member(pool: &PgPool, org: &str, user: &str) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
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

async fn seed_owned_org(pool: &PgPool, org: &str, user: &str) {
    seed_org(pool, org).await;
    seed_member(pool, org, user).await;
    seed_space(pool, &format!("space-{org}"), org).await;
}

fn stub_service(
    pool: PgPool,
) -> (Arc<StubProvider>, Arc<BillingEmulator>, BillingPg) {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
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

async fn hold_org(pool: &PgPool, user: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT "byokTrialCheckoutOrganizationId" FROM "user" WHERE id = $1"#,
    )
    .bind(user)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

// Case 7: one owner, two organizations, concurrent
// own-key checkouts — exactly one carries the trial.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn one_trial_two_orgs() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1", "one@example.test").await;
        seed_owned_org(&pool, "org_a", "user_1").await;
        seed_owned_org(&pool, "org_b", "user_1").await;
        let (stub, _emu, svc) = stub_service(pool.clone());
        let app_a = app_for(&svc, actor("user_1", "space-org_a", "one@example.test"));
        let app_b = app_for(&svc, actor("user_1", "space-org_b", "one@example.test"));
        let first = tokio::spawn({
            let app = app_a.clone();
            async move { post_json(&app, "/rpc/billing/checkout", serde_json::json!({ "json": {} })).await }
        });
        let second = tokio::spawn({
            let app = app_b.clone();
            async move { post_json(&app, "/rpc/billing/checkout", serde_json::json!({ "json": {} })).await }
        });
        for handle in [first, second] {
            let (status, body) = bounded(handle).await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        let trials = stub.byok_trial_days.lock().unwrap().clone();
        assert_eq!(trials.len(), 2);
        assert_eq!(trials.iter().filter(|days| days.is_some()).count(), 1);
        assert_eq!(trials.iter().find(|days| days.is_some()), Some(&Some(7)));
    })
    .await;
}

// Case 8 (K3): a failed session creation releases
// exactly this attempt's hold; a completed checkout
// answers the manage conflict.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn hold_released_on_failure() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1", "one@example.test").await;
        seed_owned_org(&pool, "org_a", "user_1").await;
        let (stub, emu, svc) = stub_service(pool.clone());
        let app = app_for(&svc, actor("user_1", "space-org_a", "one@example.test"));
        stub.create_byok_fails
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (status, _body) = post_json(
            &app,
            "/rpc/billing/checkout",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(hold_org(&pool, "user_1").await, None);

        // A completed checkout: complete one at the
        // emulator, sync it in, then open another.
        let (status, body) = post_json(
            &app,
            "/rpc/billing/checkout",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let customer: String = sqlx::query_scalar(
            r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = 'org_a'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        emu.complete_byok_checkout(&customer, "fp_done");
        svc.sync(&customer).await.unwrap();
        let (status, body) = post_json(
            &app,
            "/rpc/billing/checkout",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["message"],
            "Manage your existing subscription in Billing"
        );
    })
    .await;
}

// Case 17: a restart inside K3 — the hold stays until
// its expiry, so the other organization gets no trial.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn restart_mid_checkout_keeps_hold() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1", "one@example.test").await;
        seed_owned_org(&pool, "org_a", "user_1").await;
        seed_owned_org(&pool, "org_b", "user_1").await;
        let (stub, _emu, svc) = stub_service(pool.clone());
        stub.customer_gate.disarm();
        // Only the first opening pauses inside the
        // provider call, hold reserved; the restarted
        // service's opening proceeds.
        stub.checkout_gate.arm_first();
        let app_a = app_for(&svc, actor("user_1", "space-org_a", "one@example.test"));
        let pending = tokio::spawn({
            let app = app_a.clone();
            async move { post_json(&app, "/rpc/billing/checkout", serde_json::json!({ "json": {} })).await }
        });
        stub.checkout_gate.entered().await;
        assert_eq!(hold_org(&pool, "user_1").await.as_deref(), Some("org_a"));

        // "Restart": a fresh service over the same
        // database and provider.
        let restarted = {
            let provider: Arc<dyn BillingProvider> = stub.clone();
            BillingPg::new(pool.clone(), Some(provider), "https://app.example".to_owned())
        };
        let app_b = app_for(&restarted, actor("user_1", "space-org_b", "one@example.test"));
        let (status, body) = bounded(post_json(
            &app_b,
            "/rpc/billing/checkout",
            serde_json::json!({ "json": {} }),
        ))
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // org_b's opening recorded first, without a trial.
        let trials = stub.byok_trial_days.lock().unwrap().clone();
        assert_eq!(trials, vec![None]);

        stub.checkout_gate.disarm();
        let (status, body) = bounded(pending).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let trials = stub.byok_trial_days.lock().unwrap().clone();
        assert_eq!(trials, vec![None, Some(7)]);
    })
    .await;
}
