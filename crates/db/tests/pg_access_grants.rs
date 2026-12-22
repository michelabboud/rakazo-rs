//! BIL-12 acceptance (storage half): access grants,
//! application on signup, and credit-code claim rows.
//! Cases mirror `access-grants` behavior in
//! `apps/api/src/auth/access-grants.ts`. Gated like
//! the other `pg_*` suites: `#[ignore]`d until
//! `TEST_DATABASE_URL` is set; each test migrates a
//! fresh throwaway database and drops it afterwards.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::{PgPool, Row};

use rakazo_db::billing::{
    AccountError, access_grants_for_email, apply_access_grants, create_access_grant,
    credit_code_claims, credit_code_row, insert_credit_code_row, list_access_grants,
    revoke_access_grant,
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
        sqlx::query_scalar("SELECT 'access_grants_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str, email: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt")
           VALUES ($1, 'Test User', $2, now())"#,
    )
    .bind(id)
    .bind(email)
    .execute(pool)
    .await
    .unwrap();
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

async fn balance_micros(pool: &PgPool, org: &str) -> Option<i64> {
    sqlx::query_scalar(
        r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn byok_free_until(pool: &PgPool, org: &str) -> Option<DateTime<Utc>> {
    let row = sqlx::query(
        r#"SELECT "byokFreeUntil" FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap()?;
    row.try_get::<Option<chrono::NaiveDateTime>, _>("byokFreeUntil")
        .unwrap()
        .map(|value| value.and_utc())
}

async fn mode_of(pool: &PgPool, org: &str) -> Option<String> {
    sqlx::query_scalar(
        r#"SELECT mode FROM model_credit_accounts WHERE "organizationId" = $1"#,
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .unwrap()
    .flatten()
}

// Case 1 (G2/G3): a created grant is pending, carries
// the creator's email, and leads the admin list.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn create_grant_is_pending_and_listed() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        let grant = create_access_grant(&pool, "new@example.test", 2500, 1, None, Some("admin_1"))
            .await
            .unwrap();
        assert!(grant.id.starts_with("grant_"));
        assert_eq!(grant.email, "new@example.test");
        assert_eq!(grant.credit_cents, 2500);
        assert_eq!(grant.free_months, 1);
        assert_eq!(grant.applied_at, None);
        assert_eq!(grant.revoked_at, None);
        assert_eq!(grant.organization_id, None);
        assert_eq!(grant.created_by_email.as_deref(), Some("admin@example.test"));

        let listed = list_access_grants(&pool).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, grant.id);

        let by_email = access_grants_for_email(&pool, "new@example.test")
            .await
            .unwrap();
        assert_eq!(by_email.len(), 1);
        assert_eq!(by_email[0].id, grant.id);
    })
    .await;
}

// Case 2 (G3): revoking a pending grant stamps it;
// revoking again returns the revoked row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn revoke_pending_grant() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        let grant = create_access_grant(&pool, "new@example.test", 100, 0, None, Some("admin_1"))
            .await
            .unwrap();
        let revoked = revoke_access_grant(&pool, &grant.id).await.unwrap();
        assert!(revoked.revoked_at.is_some());
        let again = revoke_access_grant(&pool, &grant.id).await.unwrap();
        assert!(again.revoked_at.is_some());
        assert!(again.revoked_at.unwrap() >= revoked.revoked_at.unwrap());
        assert_eq!(again.applied_at, None);
    })
    .await;
}

// Case 3 (G3): an applied grant cannot be revoked, and
// an unknown id is reported, not silently accepted.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn revoke_applied_or_unknown_grant() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_1").await;
        let grant = create_access_grant(&pool, "new@example.test", 100, 0, None, Some("admin_1"))
            .await
            .unwrap();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        let error = revoke_access_grant(&pool, &grant.id).await.unwrap_err();
        assert!(
            matches!(&error, AccountError::Message(message) if message == "Already applied"),
            "{error:?}"
        );
        let missing = revoke_access_grant(&pool, "grant_missing").await.unwrap_err();
        assert!(
            matches!(&missing, AccountError::Message(message) if message == "Grant not found"),
            "{missing:?}"
        );
    })
    .await;
}

// Case 4 (G5): applying funds the credits through the
// purchase ledger under `grant_<id>`, stamps the grant,
// sets credit mode, and grows the free period.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn apply_funds_credits_and_free_months() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_1").await;
        let grant = create_access_grant(&pool, "new@example.test", 2500, 2, None, Some("admin_1"))
            .await
            .unwrap();
        let before = Utc::now();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        assert_eq!(balance_micros(&pool, "org_1").await, Some(2500 * 10_000));
        let source: String = sqlx::query_scalar(
            "SELECT source FROM model_credit_entries WHERE \"organizationId\" = $1",
        )
        .bind("org_1")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(source, format!("purchase:grant_{}", grant.id));
        let applied = access_grants_for_email(&pool, "new@example.test").await.unwrap();
        assert!(applied[0].applied_at.is_some());
        assert_eq!(applied[0].organization_id.as_deref(), Some("org_1"));
        assert_eq!(mode_of(&pool, "org_1").await.as_deref(), Some("credits"));
        let until = byok_free_until(&pool, "org_1").await.unwrap();
        assert!(until >= before + ChronoDuration::days(59));
        assert!(until <= Utc::now() + ChronoDuration::days(61));
    })
    .await;
}

// Case 5 (G5): a credits-only grant leaves the free
// period untouched.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn credits_only_grant_skips_free_period() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_1").await;
        sqlx::query(
            r#"INSERT INTO model_credit_accounts ("organizationId", "byokFreeUntil", "updatedAt")
               VALUES ('org_1', now() + interval '10 days', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let until_before = byok_free_until(&pool, "org_1").await.unwrap();
        create_access_grant(&pool, "new@example.test", 500, 0, None, Some("admin_1"))
            .await
            .unwrap();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        assert_eq!(balance_micros(&pool, "org_1").await, Some(500 * 10_000));
        assert_eq!(byok_free_until(&pool, "org_1").await, Some(until_before));
    })
    .await;
}

// Case 6 (G5): a free-months-only grant writes no
// credit lot and sets byok mode.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn free_months_only_grant() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_1").await;
        create_access_grant(&pool, "new@example.test", 0, 1, Some("pro"), Some("admin_1"))
            .await
            .unwrap();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        assert_eq!(balance_micros(&pool, "org_1").await, Some(0));
        let entries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM model_credit_entries WHERE \"organizationId\" = $1",
        )
        .bind("org_1")
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(entries, 0);
        assert_eq!(mode_of(&pool, "org_1").await.as_deref(), Some("byok"));
        let tier_expiry: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
            r#"SELECT "expiresAt" FROM free_byok_tiers WHERE "organizationId" = $1 AND tier = 'pro'"#,
        )
        .bind("org_1")
        .fetch_optional(&pool)
        .await
        .unwrap()
        .flatten();
        let expiry = tier_expiry.expect("tier grant row").and_utc();
        assert!(expiry > Utc::now() + ChronoDuration::days(28));
        assert!(expiry <= Utc::now() + ChronoDuration::days(31));
    })
    .await;
}

// Case 7 (G5): a brand-new signup with a free-months
// grant gets the account row and thirty days.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn new_signup_free_months_grant() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_new").await;
        assert_eq!(balance_micros(&pool, "org_new").await, None);
        create_access_grant(&pool, "new@example.test", 0, 1, None, Some("admin_1"))
            .await
            .unwrap();
        let before = Utc::now();
        apply_access_grants(&pool, "org_new", "new@example.test").await.unwrap();
        let until = byok_free_until(&pool, "org_new").await.unwrap();
        assert!(until >= before + ChronoDuration::days(29));
        assert!(until <= Utc::now() + ChronoDuration::days(31));
    })
    .await;
}

// Case 8 (G4): claim rows count every redemption and
// a repeat insert for the same email is refused.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn credit_code_claim_rows() {
    with_database(|pool| async move {
        seed_org(&pool, "org_1").await;
        assert!(insert_credit_code_row(&pool, "a@example.test", "CODEAAAA", 1000, "org_1")
            .await
            .unwrap());
        assert!(insert_credit_code_row(&pool, "b@example.test", "CODEAAAA", 1000, "org_1")
            .await
            .unwrap());
        assert!(!insert_credit_code_row(&pool, "a@example.test", "CODEAAAA", 1000, "org_1")
            .await
            .unwrap());
        assert_eq!(credit_code_claims(&pool, "CODEAAAA").await.unwrap(), 2);
        let row = credit_code_row(&pool, "a@example.test", "CODEAAAA")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.credit_cents, 1000);
        assert_eq!(row.code.as_deref(), Some("CODEAAAA"));
        assert_eq!(
            credit_code_row(&pool, "c@example.test", "CODEAAAA").await.unwrap(),
            None
        );
    })
    .await;
}

// Case 9 (G5): applying twice does not fund twice.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn double_apply_is_idempotent() {
    with_database(|pool| async move {
        seed_user(&pool, "admin_1", "admin@example.test").await;
        seed_org(&pool, "org_1").await;
        create_access_grant(&pool, "new@example.test", 700, 0, None, Some("admin_1"))
            .await
            .unwrap();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        apply_access_grants(&pool, "org_1", "new@example.test").await.unwrap();
        assert_eq!(balance_micros(&pool, "org_1").await, Some(700 * 10_000));
        let applied = access_grants_for_email(&pool, "new@example.test").await.unwrap();
        assert!(applied[0].applied_at.is_some());
    })
    .await;
}
