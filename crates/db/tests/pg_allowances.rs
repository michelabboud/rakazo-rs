//! BIL-10 acceptance (allowances): the cases of
//! `sandbox-allowance.postgres.test.ts`, each with its
//! numbers, plus the A7 reset reasons and the A4
//! anniversary table (unit-tested in
//! `allowance_period.rs`). Gated like the other `pg_*`
//! suites: `#[ignore]`d until `TEST_DATABASE_URL` is
//! set; each test migrates a fresh throwaway database.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use rakazo_db::billing::{
    grant_computer_allowance, media_allowance_plan, sandbox_allowance_plan, sandbox_run_hours,
    sandbox_run_hours_by_computer, speech_allowance_plan,
};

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
        sqlx::query_scalar("SELECT 'allowances_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_org_space(pool: &PgPool, org: &str, space: &str) {
    sqlx::query(
        "INSERT INTO organization (id, name, slug, \"createdAt\") VALUES ($1, 'Org', $1, now())",
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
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

async fn set_model_credits(pool: &PgPool, enabled: bool) {
    sqlx::query(
        r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt")
           VALUES ('default', $1, now())
           ON CONFLICT (id) DO UPDATE SET "modelCreditsEnabled" = EXCLUDED."modelCreditsEnabled",
             "updatedAt" = now()"#,
    )
    .bind(enabled)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_billing_account(pool: &PgPool, org: &str, status: &str) {
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", status, "byokTier", "byokPriceCents",
              "byokInterval", "currentPeriodStartsAt", "currentPeriodEndsAt", "updatedAt")
           VALUES ($1, 'cus_1', $2, 'pro', 4000, 'month',
                   '2026-03-05'::timestamp, '2026-04-05'::timestamp, now())"#,
    )
    .bind(org)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

// Case 3 (A10): runs clipped to the window, open runs
// counted to now, other organizations excluded.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn run_hours_window() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_1", "space_1").await;
        seed_org_space(&pool, "org_2", "space_2").await;
        let insert = |computer: &str, kind: &str, size: Option<&str>, started: &str, ended: Option<&str>, space: &str| {
            let pool = pool.clone();
            let computer = computer.to_owned();
            let kind = kind.to_owned();
            let size = size.map(str::to_owned);
            let started = started.to_owned();
            let ended = ended.map(str::to_owned);
            let space = space.to_owned();
            async move {
                sqlx::query(
                    r#"INSERT INTO computer_runs
                         (id, "computerId", "spaceId", kind, size, "startedAt", "endedAt")
                       VALUES ($1, $2, $3, $4, $5, $6::timestamp, $7::timestamp)"#,
                )
                .bind(format!("run-{computer}-{started}"))
                .bind(&computer)
                .bind(&space)
                .bind(&kind)
                .bind(size.as_deref())
                .bind(&started)
                .bind(ended.as_deref())
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        // Started last month: only the hour after the month began counts.
        insert("a", "boat", None, "2026-02-28 22:00:00", Some("2026-03-01 01:00:00"), "space_1").await;
        insert("a", "boat", Some("standard"), "2026-03-02 00:00:00", Some("2026-03-02 02:00:00"), "space_1").await;
        // Still running: counts up to now.
        insert("b", "e2b", None, "2026-03-09 20:00:00", None, "space_1").await;
        // Ended before the month.
        insert("c", "boat", None, "2026-02-10 00:00:00", Some("2026-02-10 05:00:00"), "space_1").await;
        insert("d", "boat", None, "2026-03-02 00:00:00", Some("2026-03-02 09:00:00"), "space_2").await;

        let since = day("2026-03-01");
        let now = day("2026-03-10");
        let mut hours = sandbox_run_hours(&pool, "org_1", since, now).await.unwrap();
        hours.sort_by(|a, b| a.kind.cmp(&b.kind).then(a.size.cmp(&b.size)));
        assert_eq!(hours.len(), 3);
        assert_eq!((hours[0].kind.as_str(), hours[0].size.as_deref(), hours[0].hours), ("boat", None, 1.0));
        assert_eq!((hours[1].kind.as_str(), hours[1].size.as_deref(), hours[1].hours), ("boat", Some("standard"), 2.0));
        assert_eq!((hours[2].kind.as_str(), hours[2].size.as_deref(), hours[2].hours), ("e2b", None, 4.0));

        let mut by_computer = sandbox_run_hours_by_computer(&pool, "org_1", since, now).await.unwrap();
        by_computer.sort_by(|a, b| a.computer_id.cmp(&b.computer_id).then(a.size.cmp(&b.size)));
        assert_eq!(by_computer.len(), 3);
        assert_eq!(by_computer[0].computer_id, "a");
        assert_eq!(by_computer[0].hours, 1.0);
        assert_eq!(by_computer[1].computer_id, "a");
        assert_eq!(by_computer[1].hours, 2.0);
        assert_eq!(by_computer[2].computer_id, "b");
        assert_eq!(by_computer[2].hours, 4.0);
    })
    .await;
}

// Case 4 (A5/A8/A9): pro plan numbers, an operator
// grant counted in its period only, the audit row,
// and the next period without the grant.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn plan_and_operator_grant() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_1", "space_1").await;
        set_model_credits(&pool, true).await;
        seed_billing_account(&pool, "org_1", "active").await;
        let now = day("2026-03-10");
        let period_start = day("2026-03-05");

        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 2_000);
        assert_eq!(plan.extra_cents, 0);
        assert_eq!(plan.since, period_start);
        assert_eq!(plan.resets_at, Some(day("2026-04-05")));

        let speech = speech_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(speech.limit_micros, 9_800_000);
        assert_eq!(speech.since, period_start);

        let media = media_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(media.limit_micros, 1_000_000);
        assert_eq!(media.since, period_start);
        assert!(!media.trial);

        grant_computer_allowance(&pool, "org_1", 2_500).await.unwrap();
        // Granted during this period.
        sqlx::query(
            r#"UPDATE computer_allowance_grants SET "createdAt" = '2026-03-09'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let during = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(during.limit_cents, 4_500);
        assert_eq!(during.extra_cents, 2_500);

        let audit: (String, String, i64) = sqlx::query_as(
            r#"SELECT kind, "organizationId", "amountMicros"
                 FROM billing_audit_events
                WHERE source LIKE 'computer-allowance:%' AND "organizationId" = 'org_1'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(audit, ("computer_allowance_granted".to_owned(), "org_1".to_owned(), 0));

        // The next period renews without the grant.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET "currentPeriodStartsAt" = '2026-04-05'::timestamp,
                      "currentPeriodEndsAt" = '2026-05-05'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let next = sandbox_allowance_plan(&pool, "org_1", day("2026-04-10")).await.unwrap().unwrap();
        assert_eq!(next.limit_cents, 2_000);
        assert_eq!(next.extra_cents, 0);
    })
    .await;
}

// Case 4 (A6): a cancelled trial keeps only its
// operator grant; a lapsed plan falls back to the
// granted-credit pool, and grants from paid periods
// stay spent.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn cancelled_trial_and_granted_pool() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_1", "space_1").await;
        set_model_credits(&pool, true).await;
        seed_billing_account(&pool, "org_1", "trialing").await;
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET "cancelAtPeriodEnd" = true,
                      "currentPeriodStartsAt" = '2026-06-01'::timestamp,
                      "currentPeriodEndsAt" = '2026-06-15'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computer_allowance_grants (id, "organizationId", "amountCents", "createdAt")
               VALUES ('g-cancel', 'org_1', 1000, '2026-06-03'::timestamp)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", day("2026-06-05")).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 1_000);
        assert_eq!(plan.extra_cents, 1_000);
        assert_eq!(plan.resets_at, None);

        // The plan lapses into granted credit.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET status = 'canceled', "cancelAtPeriodEnd" = false,
                      "byokTier" = NULL, "byokPriceCents" = NULL,
                      "creditAmountCents" = NULL,
                      "currentPeriodStartsAt" = '2026-07-01'::timestamp,
                      "currentPeriodEndsAt" = '2026-08-01'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO access_grants (id, email, "creditCents", "organizationId", "appliedAt")
               VALUES ('grant-pool', 'pool@example.test', 5000, 'org_1', '2026-01-01'::timestamp)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computer_allowance_grants (id, "organizationId", "amountCents", "createdAt")
               VALUES ('g-pool', 'org_1', 300, '2026-08-02'::timestamp)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", day("2026-08-05")).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 1_000 + 300);
        assert_eq!(plan.extra_cents, 300);
        assert_eq!(plan.since, day("2026-01-01"));
        assert_eq!(plan.resets_at, None);

        // A plan that stopped mid-period still has a
        // future end; a grant after it stopped counts.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET "currentPeriodStartsAt" = '2026-08-01'::timestamp,
                      "currentPeriodEndsAt" = '2026-09-01'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO computer_allowance_grants (id, "organizationId", "amountCents", "createdAt")
               VALUES ('g-pool-2', 'org_1', 200, '2026-08-10'::timestamp)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", day("2026-08-12")).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 1_000 + 500);
        assert_eq!(plan.extra_cents, 500);

        // A lapsed yearly plan renewed monthly, so only
        // grants from its last month still count.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET "byokInterval" = 'year',
                      "currentPeriodStartsAt" = '2026-01-20'::timestamp,
                      "currentPeriodEndsAt" = '2027-01-20'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", day("2026-08-25")).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 1_000);
        assert_eq!(plan.extra_cents, 0);
    })
    .await;
}

// Case 4 (A8): granted credit without a plan brings
// its speech share, spent since the first grant.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn speech_granted_pool() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_2", "space_2").await;
        set_model_credits(&pool, true).await;
        sqlx::query(
            r#"INSERT INTO access_grants (id, email, "creditCents", "organizationId", "appliedAt")
               VALUES ('grant-a', 'first@example.test', 3000, 'org_2', '2026-02-01'::timestamp),
                      ('grant-b', 'second@example.test', 2000, 'org_2', '2026-03-02'::timestamp)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let speech = speech_allowance_plan(&pool, "org_2", day("2026-03-10")).await.unwrap().unwrap();
        assert_eq!(speech.limit_micros, 10_000_000);
        assert_eq!(speech.since, day("2026-02-01"));
    })
    .await;
}

// Case 5 (A7): every reason resetsAt is null, and the
// yearly anniversary is the reset when it renews.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn resets_at_reasons() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_1", "space_1").await;
        set_model_credits(&pool, true).await;
        seed_billing_account(&pool, "org_1", "active").await;
        let now = day("2026-03-10");

        // Base zero: nothing renews.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET status = 'canceled', "byokTier" = NULL, "byokPriceCents" = NULL,
                      "creditAmountCents" = NULL
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 0);
        assert_eq!(plan.resets_at, None);

        // A plain trial resets nothing either.
        sqlx::query(
            "UPDATE billing_accounts SET status = 'trialing' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.limit_cents, 100);
        assert_eq!(plan.resets_at, None);

        // A live plan cancelling at its period end
        // renews nothing.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET status = 'active', "byokTier" = 'pro', "byokPriceCents" = 4000,
                      "cancelAtPeriodEnd" = true
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.resets_at, None);

        // Free tier ending before the reset: no reset;
        // ending after it: the reset stands.
        sqlx::query(
            r#"UPDATE billing_accounts SET "cancelAtPeriodEnd" = false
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
        sqlx::query(
            r#"INSERT INTO free_byok_tiers ("organizationId", tier, "expiresAt")
               VALUES ('org_1', 'pro', '2026-03-20'::timestamp)
               ON CONFLICT ("organizationId", tier)
               DO UPDATE SET "expiresAt" = EXCLUDED."expiresAt""#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "UPDATE billing_accounts SET status = 'canceled' WHERE \"organizationId\" = 'org_1'",
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.resets_at, None);
        sqlx::query(
            r#"UPDATE free_byok_tiers SET "expiresAt" = '2026-05-20'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", now).await.unwrap().unwrap();
        assert_eq!(plan.resets_at, Some(day("2026-04-01")));

        // Yearly: the next monthly anniversary resets.
        sqlx::query(
            r#"UPDATE billing_accounts
                  SET status = 'active', "byokInterval" = 'year',
                      "currentPeriodStartsAt" = '2026-01-20'::timestamp,
                      "currentPeriodEndsAt" = '2027-01-20'::timestamp
                WHERE "organizationId" = 'org_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query("DELETE FROM free_byok_tiers WHERE \"organizationId\" = 'org_1'")
            .execute(&pool)
            .await
            .unwrap();
        let plan = sandbox_allowance_plan(&pool, "org_1", day("2026-03-10")).await.unwrap().unwrap();
        assert_eq!(plan.resets_at, Some(day("2026-03-20")));
        assert_eq!(plan.since, day("2026-02-20"));
    })
    .await;
}

// Case 1 (A1): model credits off means no limit.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn settings_off_no_limit() {
    with_database(|pool| async move {
        seed_org_space(&pool, "org_1", "space_1").await;
        seed_billing_account(&pool, "org_1", "active").await;
        let now = day("2026-03-10");
        // No settings row at all.
        assert_eq!(sandbox_allowance_plan(&pool, "org_1", now).await.unwrap(), None);
        assert_eq!(speech_allowance_plan(&pool, "org_1", now).await.unwrap(), None);
        assert_eq!(media_allowance_plan(&pool, "org_1", now).await.unwrap(), None);
        set_model_credits(&pool, false).await;
        assert_eq!(sandbox_allowance_plan(&pool, "org_1", now).await.unwrap(), None);
    })
    .await;
}
