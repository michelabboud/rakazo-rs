//! ACC-25 db layer: own organizations, the leaving
//! spaces claim (candidates, resume, restore), the
//! owned-organization guard (C4), and claim renewal
//! and expiry (F1, F3). Gated like the other `pg_*`
//! suites: each test migrates a fresh throwaway
//! database and drops it afterwards.

use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use sqlx::PgPool;

use rakazo_db::account_deletion::{
    AccountDeletionError, assert_no_owned_organization_with_members, claim_leaving,
    expire_claims, full_memberships, own_organizations, renew_claims, restore_claims,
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
        sqlx::query_scalar("SELECT 'acct_del_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", "updatedAt")
           VALUES ($1, 'Test User', $2, true, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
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

async fn seed_member(pool: &PgPool, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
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

async fn seed_space(pool: &PgPool, space: &str, org: &str, created_at: &str, is_default: bool) {
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, $2, 'Space', $3::timestamp, $4)"#,
    )
    .bind(space)
    .bind(org)
    .bind(created_at)
    .bind(is_default)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space_member(pool: &PgPool, space: &str, org: &str, user: &str, role: &str) {
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, $5, now())"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(org)
    .bind(user)
    .bind(role)
    .execute(pool)
    .await
    .unwrap();
}

async fn claim_row(pool: &PgPool, space: &str) -> (Option<String>, Option<String>, bool) {
    let row: (Option<String>, Option<String>, Option<chrono::NaiveDateTime>) = sqlx::query_as(
        r#"SELECT "deletionClaimId", "deletionAttemptId", "deletingAt" FROM spaces WHERE id = $1"#,
    )
    .bind(space)
    .fetch_one(pool)
    .await
    .unwrap();
    (row.0, row.1, row.2.is_some())
}

// C2's organization sets: own (everyone else a guest),
// shared (a full member besides), guest-only.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn own_and_full_memberships() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_user(&pool, "user_3").await;
        for org in ["org_own", "org_shared", "org_guest"] {
            seed_org(&pool, org).await;
        }
        seed_member(&pool, "org_own", "user_1", "owner").await;
        seed_member(&pool, "org_own", "user_3", "guest").await;
        seed_member(&pool, "org_shared", "user_1", "owner").await;
        seed_member(&pool, "org_shared", "user_2", "member").await;
        seed_member(&pool, "org_guest", "user_1", "guest").await;

        let mut conn = pool.acquire().await.unwrap();
        let own = own_organizations(&mut conn, "user_1").await.unwrap();
        assert_eq!(own, vec!["org_own".to_owned()]);
        let full = full_memberships(&mut conn, "user_1").await.unwrap();
        assert_eq!(full.len(), 2);
        assert!(full.contains(&"org_own".to_owned()));
        assert!(full.contains(&"org_shared".to_owned()));
    })
    .await;
}

// C2/C3: the candidate sets, the claim stamps, and a
// stale earlier claim taken over on resume.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_candidates_and_resume() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_user(&pool, "user_3").await;
        for org in ["org_own", "org_other"] {
            seed_org(&pool, org).await;
        }
        seed_member(&pool, "org_own", "user_1", "owner").await;
        seed_member(&pool, "org_own", "user_3", "guest").await;
        seed_member(&pool, "org_other", "user_2", "owner").await;
        seed_member(&pool, "org_other", "user_1", "member").await;

        // Own org space with a guest: claimed.
        seed_space(&pool, "space_own_guest", "org_own", "2026-01-01", true).await;
        seed_space_member(&pool, "space_own_guest", "org_own", "user_1", "owner").await;
        seed_space_member(&pool, "space_own_guest", "org_own", "user_3", "guest").await;
        // Elsewhere, sole member: claimed.
        seed_space(&pool, "space_sole", "org_other", "2026-01-02", true).await;
        seed_space_member(&pool, "space_sole", "org_other", "user_1", "member").await;
        // Elsewhere, owner with a teammate: not claimed.
        seed_space(&pool, "space_owned_shared", "org_other", "2026-01-03", false).await;
        seed_space_member(&pool, "space_owned_shared", "org_other", "user_1", "owner").await;
        seed_space_member(&pool, "space_owned_shared", "org_other", "user_2", "member").await;
        // Elsewhere, plain member with a teammate: no candidate.
        seed_space(&pool, "space_plain", "org_other", "2026-01-04", false).await;
        seed_space_member(&pool, "space_plain", "org_other", "user_1", "member").await;
        seed_space_member(&pool, "space_plain", "org_other", "user_2", "member").await;

        let claims = claim_leaving(&pool, "user_1").await.unwrap();
        assert_eq!(claims.claim_id, "account-deletion:user_1");
        assert_eq!(
            claims.spaces,
            vec!["space_own_guest".to_owned(), "space_sole".to_owned()]
        );
        for space in &claims.spaces {
            let (claim, attempt, _) = claim_row(&pool, space).await;
            assert_eq!(claim.as_deref(), Some("account-deletion:user_1"));
            assert_eq!(attempt.as_deref(), Some(claims.attempt_id.as_str()));
        }
        let (claim, _, _) = claim_row(&pool, "space_owned_shared").await;
        assert_eq!(claim, None);

        // A fresh claim by this deletion still blocks: a
        // second attempt right now is refused (C3), and
        // backdating the claim makes it resumable, with
        // the takeover recorded.
        let again = claim_leaving(&pool, "user_1").await;
        assert!(
            matches!(again, Err(AccountDeletionError::InProgress)),
            "{again:?}"
        );
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = clock_timestamp() - interval '6 minutes'
               WHERE "deletionClaimId" = 'account-deletion:user_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let resumed = claim_leaving(&pool, "user_1").await.unwrap();
        assert_eq!(resumed.spaces.len(), 2);
        assert_eq!(resumed.taken_over.len(), 2);
        assert!(
            resumed
                .taken_over
                .iter()
                .all(|t| t.claim_id.as_deref() == Some("account-deletion:user_1"))
        );
        assert!(
            resumed
                .taken_over
                .iter()
                .all(|t| t.attempt_id.as_deref() == Some(claims.attempt_id.as_str()))
        );
    })
    .await;
}

// C3: a fresh claim by another deletion refuses, and
// the claims taken before it are given back.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn claim_conflict_restores() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_org(&pool, "org_own").await;
        seed_org(&pool, "org_other").await;
        seed_member(&pool, "org_own", "user_1", "owner").await;
        seed_member(&pool, "org_other", "user_2", "owner").await;
        seed_space(&pool, "space_free", "org_own", "2026-01-01", true).await;
        seed_space_member(&pool, "space_free", "org_own", "user_1", "owner").await;
        seed_space(&pool, "space_held", "org_own", "2026-01-02", false).await;
        seed_space_member(&pool, "space_held", "org_own", "user_1", "owner").await;
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = now(),
               "deletionClaimId" = 'account-deletion:user_2',
               "deletionAttemptId" = 'attempt_2'
               WHERE id = 'space_held'"#,
        )
        .execute(&pool)
        .await
        .unwrap();

        let result = claim_leaving(&pool, "user_1").await;
        assert!(
            matches!(result, Err(AccountDeletionError::InProgress)),
            "{result:?}"
        );
        let (claim, attempt, _) = claim_row(&pool, "space_free").await;
        assert_eq!(claim, None, "the earlier claim was given back");
        assert_eq!(attempt, None);
        let (claim, _, _) = claim_row(&pool, "space_held").await;
        assert_eq!(claim.as_deref(), Some("account-deletion:user_2"));
    })
    .await;
}

// C4: an owned organization with full members and no
// other owner refuses; a second owner or guests pass.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn owned_organization_guard() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_user(&pool, "user_2").await;
        seed_user(&pool, "user_3").await;
        seed_org(&pool, "org_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_member(&pool, "org_1", "user_2", "member").await;
        seed_member(&pool, "org_1", "user_3", "guest").await;

        let mut conn = pool.acquire().await.unwrap();
        let refused = assert_no_owned_organization_with_members(&mut conn, "user_1").await;
        assert!(
            matches!(refused, Err(AccountDeletionError::OwnedOrganizationHasMembers)),
            "{refused:?}"
        );

        sqlx::query("UPDATE member SET role = 'owner' WHERE \"userId\" = 'user_2'")
            .execute(&pool)
            .await
            .unwrap();
        drop(conn);
        let mut conn = pool.acquire().await.unwrap();
        assert_no_owned_organization_with_members(&mut conn, "user_1")
            .await
            .unwrap();
    })
    .await;
}

// F1/F2/F3 at the db level: renewal refreshes and
// refuses once another claim holds a space; restore
// gives back only this attempt's; expire stamps 1970.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn renew_restore_expire() {
    with_database(|pool| async move {
        seed_user(&pool, "user_1").await;
        seed_org(&pool, "org_1").await;
        seed_member(&pool, "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_a", "org_1", "2026-01-01", true).await;
        seed_space_member(&pool, "space_a", "org_1", "user_1", "owner").await;
        seed_space(&pool, "space_b", "org_1", "2026-01-02", false).await;
        seed_space_member(&pool, "space_b", "org_1", "user_1", "owner").await;

        let claims = claim_leaving(&pool, "user_1").await.unwrap();
        sqlx::query(
            r#"UPDATE spaces SET "deletingAt" = clock_timestamp() - interval '6 minutes'
               WHERE "deletionClaimId" = 'account-deletion:user_1'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(renew_claims(&pool, &claims, &[]).await.unwrap());
        let fresh: bool = sqlx::query_scalar(
            r#"SELECT "deletingAt" > clock_timestamp() - interval '1 minute'
               FROM spaces WHERE id = 'space_a'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(fresh);

        // Another claim on one space: renewal refuses.
        sqlx::query(
            r#"UPDATE spaces SET "deletionClaimId" = 'account-deletion:user_2',
               "deletionAttemptId" = 'attempt_2' WHERE id = 'space_b'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        assert!(!renew_claims(&pool, &claims, &[]).await.unwrap());
        // Released spaces stop counting.
        assert!(
            renew_claims(&pool, &claims, &["space_b".to_owned()])
                .await
                .unwrap()
        );

        // Restore gives back this attempt's takeover
        // state only where the row still carries it.
        sqlx::query(
            r#"UPDATE spaces SET "deletionClaimId" = 'account-deletion:user_1',
               "deletionAttemptId" = 'attempt_2' WHERE id = 'space_b'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        restore_claims(&pool, &claims.claim_id, &claims.attempt_id, &claims.taken_over)
            .await
            .unwrap();
        let (claim_a, _, _) = claim_row(&pool, "space_a").await;
        assert_eq!(
            claim_a, None,
            "space_a restored to its pre-claim state (both taken_over rows were null-claim)"
        );

        // Expire stamps this claim+attempt with the epoch.
        sqlx::query(
            r#"UPDATE spaces SET "deletionClaimId" = NULL, "deletionAttemptId" = NULL,
               "deletingAt" = NULL WHERE id = 'space_b'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let again = claim_leaving(&pool, "user_1").await.unwrap();
        expire_claims(&pool, &again.claim_id, &again.attempt_id).await.unwrap();
        let epoch: bool = sqlx::query_scalar(
            r#"SELECT "deletingAt" = '1970-01-01 00:00:00'::timestamp
               FROM spaces WHERE id = 'space_a'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(epoch);
    })
    .await;
}
