//! BIL-8 acceptance: billing accounts, access rules,
//! trials, seats, and the checkout lease. Cases mirror
//! `billing.test.ts`, `billing.postgres.test.ts`,
//! `byok-trial.postgres.test.ts`, and
//! `checkout-lease` tests. Gated like the other
//! `pg_*` suites: `#[ignore]`d until
//! `TEST_DATABASE_URL` is set; each test migrates a
//! fresh throwaway database and drops it afterwards.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tokio::sync::{Barrier, Notify};

use rakazo_adapters::billing::{BillingSubscriptionSnapshot, BillingSubscriptionStatus};
use rakazo_contracts::billing::{ByokInterval, ByokTier};
use rakazo_db::billing::{
    AccountError, CheckoutLeaseOptions, TrialPlan, UnderLease, active_free_tier,
    begin_snapshot, create_billing_account, extend_byok_free_period,
    extend_byok_trial_checkout, has_billing_access, has_model_access, is_owner_role,
    keep_organization_trial_use, member_has_model_access, needs_billing_portal,
    organization_for_member, organization_owner_had_trial, organization_owner_id, owner_had_trial,
    owned_billing_accounts, owned_organization_id, release_byok_trial_checkout,
    release_byok_trial_checkouts, replace_billing_customer, reserve_byok_trial_checkout,
    seat_count, space_has_model_access, with_checkout_lease, write_snapshot,
};
use sqlx::PgPool;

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
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'billing_accounts_' || replace(gen_random_uuid()::text, '-', '')")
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

fn day(text: &str) -> DateTime<Utc> {
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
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

async fn seed_member(pool: &PgPool, org: &str, user: &str, role: &str, created: DateTime<Utc>) {
    sqlx::query(
        r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5)"#,
    )
    .bind(format!("mem-{org}-{user}"))
    .bind(org)
    .bind(user)
    .bind(role)
    .bind(created.naive_utc())
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space(pool: &PgPool, space: &str, org: &str, is_default: bool, deleting: bool) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault", "deletingAt")
           VALUES ($1, $2, 'Space', now(), $3, $4)"#,
    )
    .bind(space)
    .bind(org)
    .bind(is_default)
    .bind(deleting.then(|| day("2030-01-01").naive_utc()))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space_member(pool: &PgPool, space: &str, org: &str, user: &str) {
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt")
           VALUES ($1, $2, $3, $4, now())"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

fn snapshot(subscription_id: &str, status: BillingSubscriptionStatus) -> BillingSubscriptionSnapshot {
    BillingSubscriptionSnapshot {
        credit_amount_cents: None,
        subscription_id: subscription_id.to_owned(),
        subscription_item_id: "si_1".to_owned(),
        price_id: "price_1".to_owned(),
        status,
        seats: 3,
        trial_ends_at: None,
        current_period_starts_at: Some(day("2030-01-01")),
        current_period_ends_at: Some(day("2030-02-01")),
        cancel_at_period_end: false,
        ended_at: None,
        paid_at: None,
        byok_plan: None,
        byok_price_cents: None,
        byok_interval: None,
        byok_tier: None,
        card_fingerprint: None,
        cancellation_reason: None,
        cancellation_comment: None,
    }
}

// Acceptance 1 (O1): owner and guest role rules.
#[test]
fn owner_roles() {
    assert!(is_owner_role("owner"));
    assert!(is_owner_role("admin,owner"));
    assert!(is_owner_role(" owner "));
    assert!(!is_owner_role("co-owner"));
    assert!(!is_owner_role("member"));
    assert!(!is_owner_role("guest"));
    assert!(!is_owner_role(""));
}

// Acceptance 3 (A1–A3): the access tables.
#[test]
fn access_tables() {
    let now = day("2030-01-15");
    let free_running = Some(now + ChronoDuration::days(10));
    let free_expired = Some(now - ChronoDuration::days(1));
    // A1.
    assert!(has_billing_access(Some("trialing")));
    assert!(has_billing_access(Some("active")));
    for status in [None, Some("past_due"), Some("unpaid"), Some("paused"), Some("canceled")] {
        assert!(!has_billing_access(status), "{status:?}");
    }
    assert!(needs_billing_portal(Some("past_due")));
    assert!(needs_billing_portal(Some("unpaid")));
    assert!(needs_billing_portal(Some("paused")));
    assert!(!needs_billing_portal(Some("active")));
    assert!(!needs_billing_portal(None));

    // A2: any status above × mode × balance × free period.
    // Access-granting statuses always allow.
    for status in ["trialing", "active"] {
        for mode in [None, Some("byok"), Some("credits")] {
            assert!(has_model_access(mode, 0, None, Some(status), now), "{mode:?} {status}");
        }
    }
    // Own-key mode: only a running free period (standard
    // tier is priced), never a balance, and not while the
    // portal is needed.
    assert!(has_model_access(Some("byok"), 0, free_running, None, now));
    assert!(has_model_access(Some("byok"), 0, free_running, Some("canceled"), now));
    assert!(!has_model_access(Some("byok"), 0, free_expired, None, now));
    assert!(!has_model_access(Some("byok"), 5_000_000, None, None, now));
    assert!(!has_model_access(Some("byok"), 0, free_running, Some("past_due"), now));
    assert!(!has_model_access(Some("byok"), 0, free_running, Some("unpaid"), now));
    assert!(!has_model_access(Some("byok"), 0, free_running, Some("paused"), now));
    // Credit mode and no mode: balance decides.
    assert!(has_model_access(Some("credits"), 1, None, None, now));
    assert!(has_model_access(None, 1, None, Some("past_due"), now));
    assert!(!has_model_access(Some("credits"), 0, free_running, None, now));
    assert!(!has_model_access(None, 0, None, None, now));
    assert!(!has_model_access(Some("credits"), 0, None, Some("canceled"), now));

    // A3: highest unexpired tier, byok-only, gated by
    // access and portal states.
    let tiers = vec![
        (ByokTier::Standard, now + ChronoDuration::days(30)),
        (ByokTier::Max, now + ChronoDuration::days(5)),
        (ByokTier::Ultra, now - ChronoDuration::days(1)),
    ];
    let active = active_free_tier(Some("byok"), &tiers, None, now).unwrap();
    assert_eq!(active.0, ByokTier::Max);
    assert_eq!(active.1, now + ChronoDuration::days(5));
    assert_eq!(active_free_tier(Some("credits"), &tiers, None, now), None);
    assert_eq!(active_free_tier(None, &tiers, None, now), None);
    assert_eq!(active_free_tier(Some("byok"), &tiers, Some("trialing"), now), None);
    assert_eq!(active_free_tier(Some("byok"), &tiers, Some("past_due"), now), None);
    assert_eq!(
        active_free_tier(Some("byok"), &tiers, Some("canceled"), now).map(|(t, _)| t),
        Some(ByokTier::Max)
    );
    assert_eq!(active_free_tier(Some("byok"), &[], None, now), None);
}

// Acceptance 2 (O2/O3): a guest pays from their own
// oldest live organization; leaving the space's
// organization ends that.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn guest_uses_own_organization() {
    with_database(|pool| async move {
        for org in ["org_host", "org_guest_old", "org_guest_new"] {
            seed_org(&pool, org).await;
        }
        seed_user(&pool, "user_guest").await;
        seed_user(&pool, "user_host").await;
        // The guest owns two organizations; the older
        // one's default space is being deleted.
        seed_member(&pool, "org_guest_old", "user_guest", "owner", day("2030-01-01")).await;
        seed_member(&pool, "org_guest_new", "user_guest", "owner", day("2030-01-02")).await;
        seed_member(&pool, "org_host", "user_guest", "guest", day("2030-01-03")).await;
        seed_member(&pool, "org_host", "user_host", "owner", day("2030-01-01")).await;
        seed_space(&pool, "space_old", "org_guest_old", true, true).await;
        seed_space(&pool, "space_new", "org_guest_new", true, false).await;
        seed_space(&pool, "space_host", "org_host", true, false).await;
        seed_space_member(&pool, "space_host", "org_host", "user_guest").await;

        assert_eq!(
            owned_organization_id(&pool, "user_guest").await.unwrap(),
            "org_guest_new"
        );
        assert_eq!(
            organization_for_member(&pool, "space_host", "user_guest").await.unwrap(),
            Some(("org_guest_new".to_owned(), true))
        );
        // The host is a member of the space's organization
        // and pays from it (membership is the member
        // table; space membership is not consulted here).
        assert_eq!(
            organization_for_member(&pool, "space_host", "user_host").await.unwrap(),
            Some(("org_host".to_owned(), true))
        );
        seed_space_member(&pool, "space_host", "org_host", "user_host").await;
        assert_eq!(
            organization_for_member(&pool, "space_host", "user_host").await.unwrap(),
            Some(("org_host".to_owned(), true))
        );
        // Unknown space and leaving the organization.
        assert_eq!(
            organization_for_member(&pool, "space_missing", "user_host").await.unwrap(),
            None
        );
        sqlx::query(r#"DELETE FROM "member" WHERE "organizationId" = 'org_host' AND "userId" = 'user_guest'"#)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(
            organization_for_member(&pool, "space_host", "user_guest").await.unwrap(),
            None
        );
        // No live owned organization: the isolation error.
        sqlx::query(r#"DELETE FROM "member" WHERE "userId" = 'user_host'"#)
            .execute(&pool)
            .await
            .unwrap();
        let missing = owned_organization_id(&pool, "user_host").await;
        assert!(
            matches!(missing, Err(AccountError::NotFound)),
            "{missing:?}"
        );
        assert_eq!(
            organization_owner_id(&pool, "org_guest_new").await.unwrap(),
            Some("user_guest".to_owned())
        );
    })
    .await;
}

// Acceptance 4 (C1): concurrent creates keep the first
// stored customer; both callers see it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn create_billing_account_concurrent() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        let first = {
            let pool = pool.clone();
            tokio::spawn(async move {
                create_billing_account(&pool, "org_1", "cus_first").await
            })
        };
        let second = {
            let pool = pool.clone();
            tokio::spawn(async move {
                create_billing_account(&pool, "org_1", "cus_second").await
            })
        };
        let a = first.await.unwrap().unwrap();
        let b = second.await.unwrap().unwrap();
        assert_eq!(a.customer_id, b.customer_id);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM billing_accounts WHERE \"organizationId\" = 'org_1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
        let again = create_billing_account(&pool, "org_1", "cus_third").await.unwrap();
        assert_eq!(again.customer_id, a.customer_id);
    })
    .await;
}

// Acceptance 5+6 (Y1–Y4, C2): out-of-order syncs never
// overwrite newer data; subscribedAt/paidAt stick; a
// cleared snapshot and a replaced customer keep them.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn snapshot_ordering_and_customer_replace() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner", day("2030-01-01")).await;
        create_billing_account(&pool, "org_1", "cus_1").await.unwrap();

        let started_a = begin_snapshot(&pool).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        let started_b = begin_snapshot(&pool).await.unwrap();
        assert!(started_b > started_a);

        let mut snap_b = snapshot("sub_b", BillingSubscriptionStatus::Active);
        snap_b.paid_at = Some(day("2030-01-10"));
        snap_b.byok_plan = Some(true);
        snap_b.byok_price_cents = Some(4900);
        snap_b.byok_interval = Some(ByokInterval::Month);
        snap_b.byok_tier = Some(ByokTier::Pro);
        assert!(write_snapshot(&pool, "cus_1", started_b, Some(&snap_b)).await.unwrap());

        // The older sync writes nothing but still
        // reports the account exists (Y4).
        let snap_a = snapshot("sub_a", BillingSubscriptionStatus::Trialing);
        assert!(write_snapshot(&pool, "cus_1", started_a, Some(&snap_a)).await.unwrap());

        let stored = create_billing_account(&pool, "org_1", "cus_any").await.unwrap();
        assert_eq!(stored.subscription_id.as_deref(), Some("sub_b"));
        assert_eq!(stored.status.as_deref(), Some("active"));
        assert_eq!(stored.byok_price_cents, Some(4900));
        assert_eq!(stored.byok_tier.as_deref(), Some("pro"));
        assert_eq!(stored.byok_interval.as_deref(), Some("month"));
        // subscribedAt set once (to B's start); owner's trial marked.
        let stored_row = create_billing_account(&pool, "org_1", "cus_any").await.unwrap();
        assert_eq!(stored_row.subscribed_at.map(|d| d.timestamp_millis()), Some(started_b.timestamp_millis()));
        assert_eq!(stored_row.paid_at, Some(day("2030-01-10")));
        let trial_marked: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM "user"
                WHERE id = 'user_1' AND "billingTrialUsedAt" IS NOT NULL"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(trial_marked, 1);

        // A newer empty snapshot clears the columns but
        // keeps subscribedAt and paidAt (acceptance 6).
        tokio::time::sleep(Duration::from_millis(5)).await;
        let started_c = begin_snapshot(&pool).await.unwrap();
        assert!(write_snapshot(&pool, "cus_1", started_c, None).await.unwrap());
        let cleared = create_billing_account(&pool, "org_1", "cus_any").await.unwrap();
        assert_eq!(cleared.subscription_id, None);
        assert_eq!(cleared.subscribed_at.map(|d| d.timestamp_millis()), Some(started_b.timestamp_millis()));
        assert_eq!(cleared.paid_at, Some(day("2030-01-10")));

        // Unknown customer: false (Y4).
        assert!(!write_snapshot(&pool, "cus_missing", started_c, None).await.unwrap());

        // C2: replacing the customer clears snapshot
        // columns, keeps subscribedAt/paidAt; a stale
        // previous id leaves the row untouched.
        let replaced = replace_billing_customer(&pool, "org_1", "cus_1", "cus_2")
            .await
            .unwrap();
        assert_eq!(replaced.customer_id, "cus_2");
        assert_eq!(replaced.subscription_id, None);
        assert_eq!(replaced.synced_at, None);
        assert_eq!(replaced.subscribed_at.map(|d| d.timestamp_millis()), Some(started_b.timestamp_millis()));
        assert_eq!(replaced.paid_at, Some(day("2030-01-10")));
        let stale = replace_billing_customer(&pool, "org_1", "cus_1", "cus_3")
            .await
            .unwrap();
        assert_eq!(stale.customer_id, "cus_2");

        // Owned accounts list follows ownership.
        let owned = owned_billing_accounts(&pool, "user_1").await.unwrap();
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].customer_id, "cus_2");
    })
    .await;
}

async fn user_trial_columns(pool: &PgPool, user: &str) -> (bool, bool, Option<String>) {
    let row = sqlx::query(
        r#"SELECT "billingTrialUsedAt", "byokTrialUsedAt", "byokTrialCheckoutOrganizationId"
             FROM "user" WHERE id = $1"#,
    )
    .bind(user)
    .fetch_one(pool)
    .await
    .unwrap();
    use sqlx::Row;
    (
        row.try_get::<Option<chrono::NaiveDateTime>, _>("billingTrialUsedAt").unwrap().is_some(),
        row.try_get::<Option<chrono::NaiveDateTime>, _>("byokTrialUsedAt").unwrap().is_some(),
        row.try_get("byokTrialCheckoutOrganizationId").unwrap(),
    )
}

// Acceptance 7 (T3): one owner, two organizations — one
// hold wins. Two owners, one used up — not reserved,
// and the partial hold stays until released (Traps).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reserve_byok_trial_races() {
    with_database(|pool| async move {
        for org in ["org_a", "org_b"] {
            seed_org(&pool, org).await;
        }
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_a", "user_1", "owner", day("2030-01-01")).await;
        seed_member(&pool, "org_b", "user_1", "owner", day("2030-01-01")).await;
        let first = {
            let pool = pool.clone();
            tokio::spawn(async move { reserve_byok_trial_checkout(&pool, "org_a").await })
        };
        let second = {
            let pool = pool.clone();
            tokio::spawn(async move { reserve_byok_trial_checkout(&pool, "org_b").await })
        };
        let a = first.await.unwrap().unwrap();
        let b = second.await.unwrap().unwrap();
        assert_ne!(a.is_some(), b.is_some(), "exactly one hold wins: {a:?} {b:?}");

        // Two owners, one has used the own-key trial.
        seed_org(&pool, "org_c").await;
        seed_user(&pool, "user_2").await;
        seed_user(&pool, "user_3").await;
        seed_member(&pool, "org_c", "user_2", "owner", day("2030-01-01")).await;
        seed_member(&pool, "org_c", "user_3", "owner", day("2030-01-01")).await;
        sqlx::query(r#"UPDATE "user" SET "byokTrialUsedAt" = now() WHERE id = 'user_2'"#)
            .execute(&pool)
            .await
            .unwrap();
        let refused = reserve_byok_trial_checkout(&pool, "org_c").await.unwrap();
        assert_eq!(refused, None);
        // The qualifying owner's partial hold remains.
        assert_eq!(user_trial_columns(&pool, "user_3").await.2, Some("org_c".to_owned()));
        assert!(organization_owner_had_trial(&pool, "org_c", TrialPlan::Byok).await.unwrap());
        release_byok_trial_checkouts(&pool, "org_c").await.unwrap();
        assert_eq!(user_trial_columns(&pool, "user_3").await.2, None);
        // No owner at all: not reserved.
        seed_org(&pool, "org_empty").await;
        assert_eq!(reserve_byok_trial_checkout(&pool, "org_empty").await.unwrap(), None);
    })
    .await;
}

// Acceptance 8 (T4): an older hold cannot release or
// extend a newer one; an expired foreign hold frees
// the trial.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn trial_hold_release_and_extend() {
    with_database(|pool| async move {
        seed_org(&pool, "org_a").await;
        seed_org(&pool, "org_b").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_a", "user_1", "owner", day("2030-01-01")).await;
        seed_member(&pool, "org_b", "user_1", "owner", day("2030-01-01")).await;

        let hold1 = reserve_byok_trial_checkout(&pool, "org_a").await.unwrap().unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        // Same organization renews its own hold.
        let hold2 = reserve_byok_trial_checkout(&pool, "org_a").await.unwrap().unwrap();
        assert!(hold2.expires_at > hold1.expires_at);
        release_byok_trial_checkout(&pool, "org_a", hold1).await.unwrap();
        let (_, _, org_after_stale_release) = user_trial_columns(&pool, "user_1").await;
        assert_eq!(org_after_stale_release, Some("org_a".to_owned()));
        // Extending with the stale hold does nothing;
        // with the current one it moves the expiry out.
        extend_byok_trial_checkout(&pool, "org_a", hold1).await.unwrap();
        let stored: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "byokTrialCheckoutExpiresAt" FROM "user" WHERE id = 'user_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(stored.map(|v| v.and_utc()), Some(hold2.expires_at));
        extend_byok_trial_checkout(&pool, "org_a", hold2).await.unwrap();
        let extended: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "byokTrialCheckoutExpiresAt" FROM "user" WHERE id = 'user_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(extended.unwrap().and_utc() > hold2.expires_at);
        // After extending, the old hold is itself stale:
        // releasing it leaves the extended hold in place.
        release_byok_trial_checkout(&pool, "org_a", hold2).await.unwrap();
        assert_eq!(user_trial_columns(&pool, "user_1").await.2, Some("org_a".to_owned()));
        release_byok_trial_checkouts(&pool, "org_a").await.unwrap();
        assert_eq!(user_trial_columns(&pool, "user_1").await.2, None);

        // An expired hold of another organization can
        // be taken over.
        sqlx::query(
            r#"UPDATE "user"
                SET "byokTrialCheckoutOrganizationId" = 'org_b',
                    "byokTrialCheckoutExpiresAt" = now() - interval '1 hour'
              WHERE id = 'user_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(!owner_had_trial(&pool, "user_1", TrialPlan::Byok, Some("org_a")).await.unwrap());
        let taken = reserve_byok_trial_checkout(&pool, "org_a").await.unwrap();
        assert!(taken.is_some());
        // While org_a holds it, org_b sees the trial used.
        assert!(owner_had_trial(&pool, "user_1", TrialPlan::Byok, Some("org_b")).await.unwrap());
        assert!(!owner_had_trial(&pool, "user_1", TrialPlan::Byok, Some("org_a")).await.unwrap());
        assert!(!owner_had_trial(&pool, "user_1", TrialPlan::Managed, None).await.unwrap());
    })
    .await;
}

// Acceptance 9 (T6): concurrent 30-day grants add up
// to 60 days; the tier grant projects onto byokFreeUntil.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn extend_free_period_concurrent() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner", day("2030-01-01")).await;
        rakazo_db::billing::credit_account(&pool, "org_1").await.unwrap();
        let before = Utc::now();
        let first = {
            let pool = pool.clone();
            tokio::spawn(async move { extend_byok_free_period(&pool, "org_1", 30, None).await })
        };
        let second = {
            let pool = pool.clone();
            tokio::spawn(async move { extend_byok_free_period(&pool, "org_1", 30, None).await })
        };
        first.await.unwrap().unwrap();
        second.await.unwrap().unwrap();
        let until: Option<DateTime<Utc>> = {
            let row = sqlx::query(r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = 'org_1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
            use sqlx::Row;
            row.try_get::<Option<chrono::NaiveDateTime>, _>("byokFreeUntil")
                .unwrap()
                .map(|v| v.and_utc())
        };
        let until = until.unwrap();
        let days = (until - before).num_hours() as f64 / 24.0;
        assert!((59.0..=61.0).contains(&days), "expected ~60 days, got {days}");
        // The owners' own-key trial is used up (T5/T6).
        assert!(user_trial_columns(&pool, "user_1").await.1);
        assert!(owner_had_trial(&pool, "user_1", TrialPlan::Byok, None).await.unwrap());

        // Tier grant on a fresh organization: the tier
        // row is created and byokFreeUntil rises to its
        // end (the only grant, so it is later).
        seed_org(&pool, "org_2").await;
        rakazo_db::billing::credit_account(&pool, "org_2").await.unwrap();
        extend_byok_free_period(&pool, "org_2", 10, Some(ByokTier::Pro)).await.unwrap();
        let (tier_end, free_until): (DateTime<Utc>, DateTime<Utc>) = {
            let tier_row = sqlx::query(
                r#"SELECT "expiresAt" FROM free_byok_tiers
                    WHERE "organizationId" = 'org_2' AND tier = 'pro'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            use sqlx::Row;
            let account_row = sqlx::query(
                r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = 'org_2'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            (
                tier_row.try_get::<chrono::NaiveDateTime, _>("expiresAt").unwrap().and_utc(),
                account_row
                    .try_get::<chrono::NaiveDateTime, _>("byokFreeUntil")
                    .unwrap()
                    .and_utc(),
            )
        };
        assert_eq!(free_until, tier_end);
        // A shorter tier extension does not lower it.
        extend_byok_free_period(&pool, "org_2", 1, Some(ByokTier::Pro)).await.unwrap();
        let free_until_after: DateTime<Utc> = {
            let row = sqlx::query(
                r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = 'org_2'"#,
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            use sqlx::Row;
            row.try_get::<chrono::NaiveDateTime, _>("byokFreeUntil").unwrap().and_utc()
        };
        assert!(free_until_after > free_until);
    })
    .await;
}

// Acceptance 10 (O5): seats never below one; guests do
// not count.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn seat_counts() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        assert_eq!(seat_count(&pool, "org_1").await.unwrap(), 1);
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_user(&pool, "user_3").await;
        seed_member(&pool, "org_1", "user_1", "owner", day("2030-01-01")).await;
        assert_eq!(seat_count(&pool, "org_1").await.unwrap(), 1);
        seed_member(&pool, "org_1", "user_2", "guest", day("2030-01-01")).await;
        assert_eq!(seat_count(&pool, "org_1").await.unwrap(), 1);
        seed_member(&pool, "org_1", "user_3", "member", day("2030-01-01")).await;
        assert_eq!(seat_count(&pool, "org_1").await.unwrap(), 2);
    })
    .await;
}

// A4 over the database: space and member access,
// including the guest redirect to their own organization.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn model_access_from_database() {
    with_database(|pool| async move {
        for org in ["org_host", "org_guest"] {
            seed_org(&pool, org).await;
        }
        seed_user(&pool, "user_host").await;
        seed_user(&pool, "user_guest").await;
        seed_member(&pool, "org_host", "user_host", "owner", day("2030-01-01")).await;
        seed_member(&pool, "org_host", "user_guest", "guest", day("2030-01-01")).await;
        seed_member(&pool, "org_guest", "user_guest", "owner", day("2030-01-01")).await;
        seed_space(&pool, "space_host", "org_host", true, false).await;
        seed_space(&pool, "space_guest", "org_guest", true, false).await;
        seed_space_member(&pool, "space_host", "org_host", "user_host").await;
        seed_space_member(&pool, "space_host", "org_host", "user_guest").await;

        // Nothing stored: no access.
        assert!(!space_has_model_access(&pool, "space_host").await.unwrap());
        assert!(!space_has_model_access(&pool, "space_missing").await.unwrap());
        assert!(!member_has_model_access(&pool, "space_host", "user_host").await.unwrap());
        assert!(!member_has_model_access(&pool, "space_host", "user_guest").await.unwrap());
        assert!(!member_has_model_access(&pool, "space_host", "user_outside").await.unwrap());

        // Credits in the host organization: the host has
        // access, the guest follows their own (none).
        rakazo_db::billing::credit_account(&pool, "org_host").await.unwrap();
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'credits', \"balanceMicros\" = 5 WHERE \"organizationId\" = 'org_host'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(space_has_model_access(&pool, "space_host").await.unwrap());
        assert!(member_has_model_access(&pool, "space_host", "user_host").await.unwrap());
        assert!(!member_has_model_access(&pool, "space_host", "user_guest").await.unwrap());

        // The guest's own organization gains a running
        // free own-key period: the guest now has access
        // in the host space, the host space itself does
        // not change.
        rakazo_db::billing::credit_account(&pool, "org_guest").await.unwrap();
        sqlx::query(
            "UPDATE model_credit_accounts SET mode = 'byok', \"byokFreeUntil\" = now() + interval '5 days' WHERE \"organizationId\" = 'org_guest'",
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(member_has_model_access(&pool, "space_host", "user_guest").await.unwrap());
        assert!(space_has_model_access(&pool, "space_guest").await.unwrap());
    })
    .await;
}

// T7: keep_organization_trial_use marks owners before
// the billing rows go.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn keep_trial_use_before_delete() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        seed_user(&pool, "user_1").await;
        seed_member(&pool, "org_1", "user_1", "owner", day("2030-01-01")).await;
        create_billing_account(&pool, "org_1", "cus_1").await.unwrap();
        sqlx::query(
            "UPDATE billing_accounts SET \"subscribedAt\" = now() WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        rakazo_db::billing::credit_account(&pool, "org_1").await.unwrap();
        sqlx::query(
            "UPDATE model_credit_accounts SET \"byokFreeUntil\" = now() + interval '3 days' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        keep_organization_trial_use(&pool, "org_1").await.unwrap();
        let (billing, byok, _) = user_trial_columns(&pool, "user_1").await;
        assert!(billing);
        assert!(byok);
        // History alone now answers the trial questions.
        assert!(owner_had_trial(&pool, "user_1", TrialPlan::Managed, None).await.unwrap());
        assert!(owner_had_trial(&pool, "user_1", TrialPlan::Byok, None).await.unwrap());
    })
    .await;
}

fn lease_options(term_ms: u64, poll_ms: u64, wait_ms: u64) -> CheckoutLeaseOptions {
    CheckoutLeaseOptions {
        term: Duration::from_millis(term_ms),
        poll: Duration::from_millis(poll_ms),
        wait: Duration::from_millis(wait_ms),
    }
}

async fn expire_lease_row(pool: &PgPool, organization_id: &str) {
    sqlx::query(
        "UPDATE leases SET \"expiresAt\" = now() - interval '1 second' WHERE \"key\" = $1",
    )
    .bind(format!("billing-checkout:{organization_id}"))
    .execute(pool)
    .await
    .unwrap();
}

// Acceptance 11 (L1): same organization serializes,
// different organizations run side by side.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkout_lease_serializes_per_organization() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let holder = {
            let pool = pool.clone();
            let order = order.clone();
            tokio::spawn(async move {
                with_checkout_lease(
                    &pool,
                    "org_1",
                    lease_options(5_000, 25, 5_000),
                    move |_under: &UnderLease| {
                        let order = order.clone();
                        async move {
                            order.lock().unwrap().push("a-in");
                            tokio::time::sleep(Duration::from_millis(300)).await;
                            order.lock().unwrap().push("a-out");
                            Ok::<(), AccountError>(())
                        }
                    },
                    |()| async { Ok::<(), AccountError>(()) },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        let order_b = order.clone();
        with_checkout_lease(
            &pool,
            "org_1",
            lease_options(5_000, 25, 5_000),
            move |_under: &UnderLease| {
                let order = order_b.clone();
                async move {
                    order.lock().unwrap().push("b-in");
                    Ok::<(), AccountError>(())
                }
            },
            |()| async { Ok::<(), AccountError>(()) },
        )
        .await
        .unwrap();
        holder.await.unwrap().unwrap();
        assert_eq!(*order.lock().unwrap(), vec!["a-in", "a-out", "b-in"]);

        // Two organizations inside at once (barrier).
        seed_org(&pool, "org_2").await;
        let barrier = Arc::new(Barrier::new(2));
        let run = |org: &'static str, pool: PgPool, barrier: Arc<Barrier>| async move {
            with_checkout_lease(
                &pool,
                org,
                lease_options(5_000, 25, 5_000),
                move |_under: &UnderLease| {
                    let barrier = barrier.clone();
                    async move {
                        barrier.wait().await;
                        Ok::<(), AccountError>(())
                    }
                },
                |()| async { Ok::<(), AccountError>(()) },
            )
            .await
        };
        let both = tokio::time::timeout(
            Duration::from_secs(5),
            async {
                tokio::join!(
                    run("org_1", pool.clone(), barrier.clone()),
                    run("org_2", pool.clone(), barrier.clone())
                )
            },
        )
        .await
        .expect("different organizations must run side by side");
        both.0.unwrap();
        both.1.unwrap();
    })
    .await;
}

// Acceptance 11 (L1/L2): after the lease lapses and
// another holder takes over, the first holder's write
// answers busy and lands nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkout_lease_lapse_blocks_first_holder() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        create_billing_account(&pool, "org_1", "cus_1").await.unwrap();
        let started = Arc::new(Notify::new());
        let go = Arc::new(Notify::new());
        let holder = {
            let pool = pool.clone();
            let started = started.clone();
            let go = go.clone();
            tokio::spawn(async move {
                with_checkout_lease(
                    &pool,
                    "org_1",
                    lease_options(10_000, 25, 5_000),
                    move |under: &UnderLease| {
                        let started = started.clone();
                        let go = go.clone();
                        let under = under.clone();
                        async move {
                            started.notify_one();
                            go.notified().await;
                            under
                                .run(async |tx: &mut sqlx::PgConnection| {
                                    sqlx::query(
                                        "UPDATE billing_accounts SET seats = 111 WHERE \"organizationId\" = 'org_1'",
                                    )
                                    .execute(&mut *tx)
                                    .await?;
                                    Ok::<(), AccountError>(())
                                })
                                .await
                        }
                    },
                    |()| async { Ok::<(), AccountError>(()) },
                )
                .await
            })
        };
        started.notified().await;
        expire_lease_row(&pool, "org_1").await;
        // The second holder takes the lapsed lease and
        // writes.
        with_checkout_lease(
            &pool,
            "org_1",
            lease_options(10_000, 25, 5_000),
            |under: &UnderLease| {
                let under = under.clone();
                async move {
                    under
                        .run(async |tx: &mut sqlx::PgConnection| {
                            sqlx::query(
                                "UPDATE billing_accounts SET seats = 222 WHERE \"organizationId\" = 'org_1'",
                            )
                            .execute(&mut *tx)
                            .await?;
                            Ok::<(), AccountError>(())
                        })
                        .await
                }
            },
            |()| async { Ok::<(), AccountError>(()) },
        )
        .await
        .unwrap();
        go.notify_one();
        let first_result = holder.await.unwrap();
        assert!(
            matches!(first_result, Err(AccountError::Busy)),
            "{first_result:?}"
        );
        let seats: i32 = sqlx::query_scalar(
            "SELECT seats FROM billing_accounts WHERE \"organizationId\" = 'org_1'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(seats, 222);
    })
    .await;
}

// Acceptance 12 (L3): discard runs when the lease was
// taken over during the work.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkout_lease_discard_on_takeover() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        let wrote = Arc::new(Notify::new());
        let go = Arc::new(Notify::new());
        let discarded = Arc::new(Mutex::new(Vec::<String>::new()));
        let holder = {
            let pool = pool.clone();
            let wrote = wrote.clone();
            let go = go.clone();
            let discarded = discarded.clone();
            tokio::spawn(async move {
                with_checkout_lease(
                    &pool,
                    "org_1",
                    lease_options(10_000, 25, 5_000),
                    move |under: &UnderLease| {
                        let wrote = wrote.clone();
                        let go = go.clone();
                        let under = under.clone();
                        async move {
                            under
                                .run(async |tx: &mut sqlx::PgConnection| {
                                    sqlx::query("SELECT 1").execute(&mut *tx).await?;
                                    Ok::<(), AccountError>(())
                                })
                                .await?;
                            wrote.notify_one();
                            go.notified().await;
                            Ok::<String, AccountError>("session_a".to_owned())
                        }
                    },
                    move |token: String| {
                        let discarded = discarded.clone();
                        async move {
                            discarded.lock().unwrap().push(token);
                            Ok::<(), AccountError>(())
                        }
                    },
                )
                .await
            })
        };
        wrote.notified().await;
        expire_lease_row(&pool, "org_1").await;
        with_checkout_lease(
            &pool,
            "org_1",
            lease_options(10_000, 25, 5_000),
            |_under: &UnderLease| async { Ok::<(), AccountError>(()) },
            |()| async { Ok::<(), AccountError>(()) },
        )
        .await
        .unwrap();
        go.notify_one();
        let result = holder.await.unwrap();
        assert!(matches!(result, Err(AccountError::Busy)), "{result:?}");
        assert_eq!(*discarded.lock().unwrap(), vec!["session_a".to_owned()]);
    })
    .await;
}

// Acceptance 13 (L1/L4): busy after the waiting
// deadline, with the exact error.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn checkout_lease_busy_after_deadline() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        let holder = {
            let pool = pool.clone();
            tokio::spawn(async move {
                with_checkout_lease(
                    &pool,
                    "org_1",
                    lease_options(10_000, 25, 5_000),
                    |_under: &UnderLease| async {
                        tokio::time::sleep(Duration::from_millis(3_000)).await;
                        Ok::<(), AccountError>(())
                    },
                    |()| async { Ok::<(), AccountError>(()) },
                )
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = tokio::time::Instant::now();
        let result: Result<(), AccountError> = with_checkout_lease(
            &pool,
            "org_1",
            lease_options(10_000, 50, 400),
            |_under: &UnderLease| async { Ok::<(), AccountError>(()) },
            |()| async { Ok::<(), AccountError>(()) },
        )
        .await;
        let elapsed = started.elapsed();
        let error = result.expect_err("contender must be busy");
        assert!(matches!(error, AccountError::Busy), "{error:?}");
        assert_eq!(error.to_string(), "Billing is busy; try again shortly");
        assert_eq!(error.code(), Some("CONFLICT"));
        assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
        holder.await.unwrap().unwrap();
    })
    .await;
}
