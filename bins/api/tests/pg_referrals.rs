//! BIL-9 acceptance (referrals): F1–F9 codes, claims,
//! and settlement outcomes against the billing
//! emulator, ported from `referrals.postgres.test.ts`.
//! The BIL-10-only surfaces of that suite (status
//! trial days, funding selection) are covered there;
//! here they appear as `invited()` and direct emulator
//! checkouts. Gated like the other `pg_*` suites.

use std::sync::Arc;

use chrono::Utc;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::billing::emulator::{BillingEmulator, BillingEmulatorOptions};
use rakazo_adapters::billing::{
    BillingByokCheckoutRequest, BillingCreditCheckoutRequest, BillingProvider,
};
use rakazo_api::billing_pg::BillingPg;
use rakazo_contracts::billing::{ByokInterval, ByokTier};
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
        sqlx::query_scalar("SELECT 'referrals_' || replace(gen_random_uuid()::text, '-', '')")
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

struct TestOrg {
    org: String,
    user: String,
    space: String,
}

async fn new_organization(pool: &PgPool, name: &str) -> TestOrg {
    let org = format!("org-{name}");
    let user = format!("user-{name}");
    let space = format!("space-{name}");
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Test User', $1 || '@example.test', now())"#,
    )
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("mem-{org}"))
    .bind(&org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', now(), true)"#,
    )
    .bind(&space)
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("sm-{space}"))
    .bind(&space)
    .bind(&org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    TestOrg { org, user, space }
}

async fn add_member(pool: &PgPool, org: &str, user: &str, role: &str) {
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

fn service(pool: PgPool) -> (Arc<BillingEmulator>, BillingPg) {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
    let provider: Arc<dyn BillingProvider> = emu.clone();
    (
        emu.clone(),
        BillingPg::new(pool, Some(provider), "https://app.example".to_owned()),
    )
}

async fn customer_for(
    pool: &PgPool,
    org: &str,
    provider: &dyn BillingProvider,
) -> String {
    let customer = provider
        .create_customer(format!("{org}@example.test"), org.to_owned())
        .await
        .unwrap();
    create_billing_account(pool, org, &customer).await.unwrap();
    customer
}

/// TS `startTrial`: an own-key trial checkout completed
/// with `fingerprint`, then synced.
async fn start_trial(
    pool: &PgPool,
    service: &BillingPg,
    emu: &BillingEmulator,
    org: &TestOrg,
    fingerprint: &str,
) -> String {
    let provider = service.provider().unwrap().clone();
    let customer = customer_for(pool, &org.org, provider.as_ref()).await;
    provider
        .create_byok_checkout(BillingByokCheckoutRequest {
            customer_id: customer.clone(),
            amount_cents: 1500,
            interval: Some(ByokInterval::Month),
            tier: Some(ByokTier::Standard),
            trial_days: Some(14),
            success_url: "https://app.example/success".to_owned(),
            cancel_url: "https://app.example/cancel".to_owned(),
        })
        .await
        .unwrap();
    emu.complete_byok_checkout(&customer, fingerprint);
    service.sync(&customer).await.unwrap();
    customer
}

async fn invite_code(pool: &PgPool, org: &str) -> String {
    rakazo_db::billing::referral_code_for(pool, org).await.unwrap()
}

async fn referral_count(pool: &PgPool, org: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM referrals WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn rewards(service: &BillingPg, org: &str) -> i64 {
    service
        .referrals()
        .status(org, true)
        .await
        .unwrap()
        .unwrap()
        .rewards
}

// Acceptance 11 (F1/F2): every owner gets the same
// invite link; stable across calls; non-owners get none.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn status_link_stable() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "early").await;
        let (_emu, service) = service(pool.clone());
        let first = service
            .referrals()
            .status(&referrer.org, true)
            .await
            .unwrap()
            .unwrap();
        assert!(first.url.starts_with("https://app.example/sign-up?ref="));
        assert_eq!(first.rewards, 0);
        let second = service
            .referrals()
            .status(&referrer.org, true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first, second);
        assert!(
            service
                .referrals()
                .status(&referrer.org, false)
                .await
                .unwrap()
                .is_none()
        );
    })
    .await;
}

// Acceptance 12 (F9): invited organizations are marked;
// strangers are not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn invited_marker() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "trial-referrer").await;
        let friend = new_organization(&pool, "trial-friend").await;
        let stranger = new_organization(&pool, "trial-stranger").await;
        let (_emu, service) = service(pool.clone());
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        assert!(service.referrals().invited(&friend.org).await.unwrap());
        assert!(!service.referrals().invited(&stranger.org).await.unwrap());
        assert!(!service.referrals().invited(&referrer.org).await.unwrap());
    })
    .await;
}

// Acceptance 13 (F3): own code, post-subscription
// claim, and unknown code all write nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claims_ignored_cases() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "ignored").await;
        let (emu, service) = service(pool.clone());
        let _ = start_trial(&pool, &service, &emu, &referrer, "fp_ref").await;
        let code = invite_code(&pool, &referrer.org).await;
        service
            .referrals()
            .claim(&referrer.org, &code, &referrer.user)
            .await
            .unwrap();
        let late = new_organization(&pool, "late").await;
        let _ = start_trial(&pool, &service, &emu, &late, "fp_late").await;
        service
            .referrals()
            .claim(&late.org, &code, &late.user)
            .await
            .unwrap();
        let unknown = new_organization(&pool, "unknown").await;
        service
            .referrals()
            .claim(&unknown.org, "not-a-code", &unknown.user)
            .await
            .unwrap();
        for org in [&referrer.org, &late.org, &unknown.org] {
            assert_eq!(referral_count(&pool, org).await, 0, "{org}");
        }
        assert_eq!(
            emu.balance_credit_cents(
                &sqlx::query_scalar::<_, String>(
                    r#"SELECT "customerId" FROM billing_accounts WHERE "organizationId" = $1"#,
                )
                .bind(&referrer.org)
                .fetch_one(&pool)
                .await
                .unwrap()
            ),
            0
        );
    })
    .await;
}

// Acceptance 14 (F3): belonging to the referrer blocks
// the claim; sharing only a teammate does not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_membership_guards() {
    with_database(|pool| async move {
        let owner = new_organization(&pool, "self-referrer").await;
        let second = new_organization(&pool, "self-second").await;
        let (_emu, service) = service(pool.clone());
        add_member(&pool, &second.org, &owner.user, "owner").await;
        service
            .referrals()
            .claim(&second.org, &invite_code(&pool, &owner.org).await, &owner.user)
            .await
            .unwrap();
        assert_eq!(referral_count(&pool, &second.org).await, 0);

        let referrer = new_organization(&pool, "shared-referrer").await;
        let friend = new_organization(&pool, "shared-friend").await;
        let teammate = new_organization(&pool, "shared-teammate").await;
        add_member(&pool, &referrer.org, &teammate.user, "member").await;
        add_member(&pool, &friend.org, &teammate.user, "member").await;
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        assert!(service.referrals().invited(&friend.org).await.unwrap());
    })
    .await;
}

// Acceptance 15 (F4/F7 balance): a friend paying with
// a new card rewards the subscribed referrer's balance,
// once, surviving a re-sync.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn balance_reward_once() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "referrer").await;
        let (emu, service) = service(pool.clone());
        let referrer_customer = start_trial(&pool, &service, &emu, &referrer, "fp_ref").await;
        let friend = new_organization(&pool, "friend").await;
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        let friend_customer = start_trial(&pool, &service, &emu, &friend, "fp_friend").await;
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 1500);
        service.sync(&friend_customer).await.unwrap();
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 1500);
        assert_eq!(rewards(&service, &referrer.org).await, 1);
    })
    .await;
}

// Acceptance 16 (F4/F5 declined): the referrer's own
// card and a reused card decide declined; another
// friend still pays.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn declined_cards() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "self").await;
        let (emu, service) = service(pool.clone());
        let referrer_customer = start_trial(&pool, &service, &emu, &referrer, "shared-card").await;
        let code = invite_code(&pool, &referrer.org).await;
        for (name, fingerprint) in [
            ("same-card", "shared-card"),
            ("first", "reused-card"),
            ("reused", "reused-card"),
        ] {
            let friend = new_organization(&pool, name).await;
            service
                .referrals()
                .claim(&friend.org, &code, &friend.user)
                .await
                .unwrap();
            let _ = start_trial(&pool, &service, &emu, &friend, fingerprint).await;
        }
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 1500);
        assert_eq!(rewards(&service, &referrer.org).await, 1);
    })
    .await;
}

// Acceptance 17 (F6): an unsubscribed referrer's free
// period grows by exactly one month.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn free_period_reward() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "free").await;
        let (emu, service) = service(pool.clone());
        rakazo_db::billing::credit_account(&pool, &referrer.org).await.unwrap();
        let free_until = Utc::now() + chrono::Duration::days(5);
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'byok', \"byokFreeUntil\" = $2 WHERE \"organizationId\" = $1",
        )
        .bind(&referrer.org)
        .bind(free_until.naive_utc())
        .execute(&pool)
        .await
        .unwrap();
        let friend = new_organization(&pool, "free-friend").await;
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        let _ = start_trial(&pool, &service, &emu, &friend, "fp_friend").await;
        let stored: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&referrer.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        let stored = stored.unwrap().and_utc();
        let expected = free_until + chrono::Duration::days(30);
        assert!(
            (stored - expected).num_milliseconds().abs() < 2_000,
            "{stored:?} vs {expected:?}"
        );
        assert_eq!(rewards(&service, &referrer.org).await, 1);
    })
    .await;
}

// Acceptance 18 (F6/F8 concurrency): two friends
// settling together extend two months in total.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_friends_settle() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "concurrent").await;
        let (emu, service) = service(pool.clone());
        let code = invite_code(&pool, &referrer.org).await;
        let friend_a = new_organization(&pool, "concurrent-a").await;
        let friend_b = new_organization(&pool, "concurrent-b").await;
        for friend in [&friend_a, &friend_b] {
            service
                .referrals()
                .claim(&friend.org, &code, &friend.user)
                .await
                .unwrap();
        }
        rakazo_db::billing::credit_account(&pool, &referrer.org).await.unwrap();
        let provider = service.provider().unwrap().clone();
        let mut customers = Vec::new();
        for (friend, fingerprint) in [(&friend_a, "fp_a"), (&friend_b, "fp_b")] {
            let customer = customer_for(&pool, &friend.org, provider.as_ref()).await;
            provider
                .create_byok_checkout(BillingByokCheckoutRequest {
                    customer_id: customer.clone(),
                    amount_cents: 1500,
                    interval: Some(ByokInterval::Month),
                    tier: Some(ByokTier::Standard),
                    trial_days: Some(14),
                    success_url: "https://app.example/success".to_owned(),
                    cancel_url: "https://app.example/cancel".to_owned(),
                })
                .await
                .unwrap();
            emu.complete_byok_checkout(&customer, fingerprint);
            customers.push(customer);
        }
        let before = Utc::now();
        let mut syncs = tokio::task::JoinSet::new();
        for customer in &customers {
            let service = service.clone();
            let customer = customer.clone();
            syncs.spawn(async move { service.sync(&customer).await });
        }
        while let Some(joined) = syncs.join_next().await {
            joined.unwrap().unwrap();
        }
        let stored: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&referrer.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        let until = stored.unwrap().and_utc();
        assert!(
            until >= before + chrono::Duration::days(60) - chrono::Duration::seconds(5),
            "{until:?}"
        );
        assert_eq!(rewards(&service, &referrer.org).await, 2);
    })
    .await;
}

// Acceptance 19 (F7/F8): a reward interrupted by a
// restart finishes without granting twice; a decided
// balance outcome survives a funding change (20).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn interrupted_reward_finishes_once() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "restart-referrer").await;
        let (emu, service) = service(pool.clone());
        let referrer_customer = start_trial(&pool, &service, &emu, &referrer, "fp_ref").await;
        let friend = new_organization(&pool, "restart-friend").await;
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        let friend_customer = start_trial(&pool, &service, &emu, &friend, "fp_friend").await;
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 1500);
        sqlx::query(
            r#"UPDATE referrals SET "rewardedAt" = NULL WHERE "organizationId" = $1"#,
        )
        .bind(&friend.org)
        .execute(&pool)
        .await
        .unwrap();
        service.sync(&friend_customer).await.unwrap();
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 1500);
        assert_eq!(rewards(&service, &referrer.org).await, 1);

        // Decided outcome: completes as balance even
        // after the referrer moves to credits.
        let decided_referrer = new_organization(&pool, "decided-referrer").await;
        let referrer_customer2 =
            start_trial(&pool, &service, &emu, &decided_referrer, "fp_ref2").await;
        let decided_friend = new_organization(&pool, "decided-friend").await;
        service
            .referrals()
            .claim(
                &decided_friend.org,
                &invite_code(&pool, &decided_referrer.org).await,
                &decided_friend.user,
            )
            .await
            .unwrap();
        let provider = service.provider().unwrap().clone();
        let friend_customer2 =
            customer_for(&pool, &decided_friend.org, provider.as_ref()).await;
        provider
            .create_byok_checkout(BillingByokCheckoutRequest {
                customer_id: friend_customer2.clone(),
                amount_cents: 1500,
                interval: Some(ByokInterval::Month),
                tier: Some(ByokTier::Standard),
                trial_days: Some(14),
                success_url: "https://app.example/success".to_owned(),
                cancel_url: "https://app.example/cancel".to_owned(),
            })
            .await
            .unwrap();
        emu.complete_byok_checkout(&friend_customer2, "decided-card");
        sqlx::query(
            r#"UPDATE referrals SET outcome = 'balance', "cardFingerprint" = 'decided-card'
                WHERE "organizationId" = $1"#,
        )
        .bind(&decided_friend.org)
        .execute(&pool)
        .await
        .unwrap();
        rakazo_db::billing::credit_account(&pool, &decided_referrer.org).await.unwrap();
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'credits' WHERE \"organizationId\" = $1",
        )
        .bind(&decided_referrer.org)
        .execute(&pool)
        .await
        .unwrap();
        service.sync(&friend_customer2).await.unwrap();
        assert_eq!(emu.balance_credit_cents(&referrer_customer2), 1500);
        assert_eq!(rewards(&service, &decided_referrer.org).await, 1);
    })
    .await;
}

// Acceptance 21 (F4/F7 credits): a credits-mode
// referrer is paid in model credits, never balance.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn credits_referrer_paid_in_credits() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "credits-ref").await;
        let (emu, service) = service(pool.clone());
        let provider = service.provider().unwrap().clone();
        let referrer_customer = customer_for(&pool, &referrer.org, provider.as_ref()).await;
        rakazo_db::billing::credit_account(&pool, &referrer.org).await.unwrap();
        provider
            .create_credit_checkout(BillingCreditCheckoutRequest {
                customer_id: referrer_customer.clone(),
                amount_cents: 2000,
                monthly: true,
                success_url: "https://app.example/success".to_owned(),
                cancel_url: "https://app.example/cancel".to_owned(),
            })
            .await
            .unwrap();
        emu.complete_credit_checkout(&referrer_customer, "fp_refcredits");
        service.sync(&referrer_customer).await.unwrap();
        let before: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&referrer.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        let friend = new_organization(&pool, "credits-friend").await;
        service
            .referrals()
            .claim(&friend.org, &invite_code(&pool, &referrer.org).await, &friend.user)
            .await
            .unwrap();
        let _ = start_trial(&pool, &service, &emu, &friend, "fp_friend").await;
        let after: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&referrer.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(after - before, 1500 * 10_000);
        assert_eq!(emu.balance_credit_cents(&referrer_customer), 0);
        assert_eq!(rewards(&service, &referrer.org).await, 1);
    })
    .await;
}

// Acceptance 17 (F3 route): signed-out is 401; a
// non-owner member gets {ok:true} and writes nothing;
// an owner claims.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_route_cases() {
    with_database(|pool| async move {
        let referrer = new_organization(&pool, "route-referrer").await;
        let friend = new_organization(&pool, "route-friend").await;
        let (_emu, service) = service(pool.clone());
        let code = invite_code(&pool, &referrer.org).await;
        let body = format!(r#"{{"json":{{"code":"{code}"}}}}"#);
        let claim = |app: axum::Router, body: String| async move {
            app.oneshot(
                axum::http::Request::builder()
                    .method("POST")
                    .uri("/rpc/billing/claimReferral")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap()
        };

        // Signed out: 401.
        let app = rakazo_api::billing_pg::router(service.clone());
        let res = claim(app, body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(referral_count(&pool, &friend.org).await, 0);

        // Non-owner member of the friend organization.
        let member = new_organization(&pool, "route-member-person").await;
        add_member(&pool, &friend.org, &member.user, "member").await;
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
               VALUES ($1, $2, $3, $4, now())
               ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
        )
        .bind(format!("sm-{}-{}", friend.space, member.user))
        .bind(&friend.space)
        .bind(&friend.org)
        .bind(&member.user)
        .execute(&pool)
        .await
        .unwrap();
        let app = rakazo_api::billing_pg::router(service.clone())
            .layer(axum::Extension(
                rakazo_api::auth_guard::ActorContext {
                    actor: rakazo_contracts::ids::Actor {
                        user_id: rakazo_contracts::ids::Id::new(member.user.as_str()).unwrap(),
                        space_id: rakazo_contracts::ids::Id::new(friend.space.as_str()).unwrap(),
                        email: "member@example.test".to_owned(),
                        is_deployment_owner: false,
                    },
                    session_id: None,
                    space_paused: Some(false),
                    user_labs: vec![],
                    browser_session_cookie: None,
                    native_session_id: None,
                },
            ));
        let res = claim(app, body.clone()).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let payload: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(payload["json"]["ok"], true);
        assert_eq!(referral_count(&pool, &friend.org).await, 0);

        // The owner claims for real.
        let app = rakazo_api::billing_pg::router(service)
            .layer(axum::Extension(
                rakazo_api::auth_guard::ActorContext {
                    actor: rakazo_contracts::ids::Actor {
                        user_id: rakazo_contracts::ids::Id::new(friend.user.as_str()).unwrap(),
                        space_id: rakazo_contracts::ids::Id::new(friend.space.as_str()).unwrap(),
                        email: "friend@example.test".to_owned(),
                        is_deployment_owner: false,
                    },
                    session_id: None,
                    space_paused: Some(false),
                    user_labs: vec![],
                    browser_session_cookie: None,
                    native_session_id: None,
                },
            ));
        let res = claim(app, body).await;
        assert_eq!(res.status(), axum::http::StatusCode::OK);
        assert_eq!(referral_count(&pool, &friend.org).await, 1);
    })
    .await;
}
