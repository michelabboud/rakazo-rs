//! BIL-12 acceptance (routes): `accessGrants.*` admin
//! procedures, `billing/redeemCreditCode`, and the K1
//! `CREDIT_CODES` parse. Gated like the other `pg_*`
//! suites: DB cases are `#[ignore]`d until
//! `TEST_DATABASE_URL` is set.

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::BillingProvider;
use rakazo_api::auth_guard::ActorContext;
use rakazo_api::billing_pg::credit_codes::{CREDIT_CODES_MESSAGE, parse_credit_codes};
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
        sqlx::query_scalar("SELECT 'billing_grants_' || replace(gen_random_uuid()::text, '-', '')")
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

/// One organization with an owner space the actor can
/// resolve through `organization_for_member`.
async fn seed_account(pool: &PgPool, org: &str, user: &str, email: &str, verified: bool, role: &str) {
    seed_org(pool, org).await;
    seed_user(pool, user, email, verified).await;
    seed_member(pool, org, user, role).await;
    seed_space(pool, &format!("space-{org}"), org).await;
}

fn service(pool: PgPool) -> BillingPg {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
    let provider: Arc<dyn BillingProvider> = emu;
    BillingPg::new(pool, Some(provider), "https://app.example".to_owned())
        .with_credit_codes(
            parse_credit_codes("WELCOME10:10, LIMITED1:5:1").expect("test codes parse"),
        )
        .with_admin_emails(vec!["admin@example.test".to_owned()])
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
    merge_guarded(axum::Router::new(), &Some(service.clone()))
        .layer(Extension(ctx))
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
    let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, value)
}

async fn balance_micros(pool: &PgPool, org: &str) -> Option<i64> {
    sqlx::query_scalar(
        r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap()
}

// Case 9 (K1): the environment list parses strictly and
// every malformation gets the one refusal text.
#[test]
fn credit_codes_parse_is_strict() {
    let codes = parse_credit_codes("WELCOME10:10, codebbbb:2.50:3").unwrap();
    assert_eq!(codes.len(), 2);
    assert_eq!(codes[0].code, "WELCOME10");
    assert_eq!(codes[0].credit_cents, 1000);
    assert_eq!(codes[0].max_claims, None);
    assert_eq!(codes[1].code, "CODEBBBB");
    assert_eq!(codes[1].credit_cents, 250);
    assert_eq!(codes[1].max_claims, Some(3));
    assert_eq!(parse_credit_codes("").unwrap(), vec![]);
    for bad in [
        "AB:10",
        "CODEAAAA:0",
        "CODEAAAA:10.005",
        "CODEAAAA:10:0",
        "CODEAAAA:10:01",
        "CODEAAAA",
        "CODEAAAA:10,codeaaaa:5",
        "CODE AAA:10",
        "CODEAAAA:10000",
    ] {
        assert_eq!(
            parse_credit_codes(bad),
            Err(CREDIT_CODES_MESSAGE.to_owned()),
            "spec {bad:?}"
        );
    }
}

// Cases 5+7 (A1–A3 routes): only a verified admin may
// list, create, and revoke; validation texts match TS.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn admin_grant_routes() {
    with_database(|pool| async move {
        seed_account(&pool, "org_admin", "admin_1", "admin@example.test", true, "owner").await;
        seed_account(&pool, "org_user", "user_1", "user@example.test", true, "owner").await;
        let svc = service(pool.clone());
        let admin_app = app_for(
            &svc,
            actor("admin_1", "space-org_admin", "admin@example.test"),
        );
        let user_app = app_for(
            &svc,
            actor("user_1", "space-org_user", "user@example.test"),
        );

        let (status, body) = post_json(
            &user_app,
            "/rpc/accessGrants/list",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "FORBIDDEN");
        assert_eq!(body["message"], "Admins only");

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/create",
            serde_json::json!({ "json": { "email": "New@Example.Test", "creditCents": 0, "freeMonths": 0 } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Grant credits, free months, or both");

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/create",
            serde_json::json!({ "json": { "email": "not-an-email", "creditCents": 500 } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body["message"],
            "accessGrants.create input is invalid: email is not valid"
        );

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/create",
            serde_json::json!({ "json": { "email": "New@Example.Test", "creditCents": 500, "freeMonths": 1 } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let grant = &body["json"];
        assert_eq!(grant["email"], "new@example.test");
        assert_eq!(grant["status"], "pending");
        assert_eq!(grant["createdBy"], "admin@example.test");
        assert_eq!(grant["creditCents"], 500);
        let grant_id = grant["id"].as_str().unwrap().to_owned();

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/list",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"][0]["id"], grant_id);

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/codes",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"][0]["code"], "WELCOME10");
        assert_eq!(body["json"][0]["claims"], 0);
        assert_eq!(
            body["json"][0]["url"],
            "https://app.example/redeem/WELCOME10"
        );

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/revoke",
            serde_json::json!({ "json": { "id": grant_id } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["status"], "revoked");

        let (status, body) = post_json(
            &admin_app,
            "/rpc/accessGrants/revoke",
            serde_json::json!({ "json": { "id": "grant_missing" } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "Grant not found");
    })
    .await;
}

// Case 10 (R1–R5): redemption credits once per account,
// refuses unverified mail, non-owners, exhausted codes,
// and unknown codes with the TS error texts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn redeem_credit_code_routes() {
    with_database(|pool| async move {
        seed_account(&pool, "org_1", "user_1", "one@example.test", true, "owner").await;
        seed_account(&pool, "org_2", "user_2", "two@example.test", false, "owner").await;
        seed_account(&pool, "org_3", "user_3", "three@example.test", true, "owner").await;
        seed_account(&pool, "org_4", "user_4", "four@example.test", true, "member").await;
        let svc = service(pool.clone());
        let redeem = |svc: &BillingPg, user: &str, org: &str, email: &str| {
            app_for(svc, actor(user, &format!("space-{org}"), email))
        };
        let one = redeem(&svc, "user_1", "org_1", "one@example.test");
        let two = redeem(&svc, "user_2", "org_2", "two@example.test");
        let three = redeem(&svc, "user_3", "org_3", "three@example.test");
        let four = redeem(&svc, "user_4", "org_4", "four@example.test");

        // Unknown code.
        let (status, body) = post_json(
            &one,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "NOPE1234" } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["code"], "CREDIT_CODE_INVALID");
        assert_eq!(body["message"], "That code isn't valid");

        // Non-owner of the managed organization.
        let (status, body) = post_json(
            &four,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "WELCOME10" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["message"], "Forbidden");

        // Unverified email cannot redeem.
        let (status, body) = post_json(
            &two,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "WELCOME10" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["code"], "CREDIT_CODE_EMAIL_UNVERIFIED");
        assert_eq!(body["message"], "Verify your email to redeem a code");

        // Happy path, case-insensitive code.
        let (status, body) = post_json(
            &one,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "welcome10" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["json"]["creditCents"], 1000);
        assert_eq!(balance_micros(&pool, "org_1").await, Some(1000 * 10_000));

        // Second redemption by the same account.
        let (status, body) = post_json(
            &one,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "WELCOME10" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "CREDIT_CODE_REDEEMED");
        assert_eq!(body["message"], "You already redeemed this code");
        assert_eq!(balance_micros(&pool, "org_1").await, Some(1000 * 10_000));

        // The one-claim code: first claim wins, second is used up.
        let (status, _body) = post_json(
            &three,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "LIMITED1" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(balance_micros(&pool, "org_3").await, Some(500 * 10_000));
        seed_user(&pool, "user_5", "five@example.test", true).await;
        seed_org(&pool, "org_5").await;
        seed_member(&pool, "org_5", "user_5", "owner").await;
        seed_space(&pool, "space-org_5", "org_5").await;
        let five = redeem(&svc, "user_5", "org_5", "five@example.test");
        let (status, body) = post_json(
            &five,
            "/rpc/billing/redeemCreditCode",
            serde_json::json!({ "json": { "code": "LIMITED1" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "CREDIT_CODE_USED_UP");
        assert_eq!(body["message"], "This code has been fully redeemed");
    })
    .await;
}
