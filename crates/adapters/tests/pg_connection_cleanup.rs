#![allow(dead_code, clippy::too_many_arguments)]

//! CON-12 acceptance: revoke sharing rules and failure
//! endings (R1-R9), cleanup outcomes (D1-D6), hosted
//! settling (H1-H4), organization deletion cleanup
//! (X1-X4), and TS-equal job keys (J1). The worker
//! handler cases live in the worker's own suite.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::apps::fake::FakeConnector;
use rakazo_adapters::apps::provider::{AppConnector, AppError};
use rakazo_adapters::apps::registry::ProviderRegistry;
use rakazo_adapters::apps::scope::{
    CleanupJobSpec, CleanupOutcome, ConnectionCleanup, ConnectionOwner, lock_scope,
};
use rakazo_adapters::apps::settings::IntegrationProviderSettings;
use rakazo_db::connections::ConnectionDeps;
use rakazo_db::connections::cleanup_engine::{
    clean_organization_connections, drop_leftover_authorization, retry_connection_cleanup,
};
use rakazo_db::connections::revoke::revoke_connection;
use rakazo_db::provider_gate::ProviderGate;
use rakazo_db::queue::{Job, PgJobQueue};

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "test-secret-for-pg-tests-only-0123456789";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    rakazo_auth::generate_session_token()
        .expect("nonce")
        .chars()
        .take(8)
        .collect()
}

async fn add_user(pool: &PgPool, user: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, email, name, "emailVerified", "createdAt", "updatedAt")
           VALUES ($1, $2, $1, true, now(), now())"#,
    )
    .bind(user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

struct Fx {
    user: String,
    other: String,
    space: String,
    org: String,
    org_space: String,
    admin: String,
    member: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        user: format!("user_{tag}_{run}"),
        other: format!("other_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        org: format!("org_{tag}_{run}"),
        org_space: format!("ospace_{tag}_{run}"),
        admin: format!("admin_{tag}_{run}"),
        member: format!("member_{tag}_{run}"),
    };
    sqlx::query(r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, 'S', false)"#)
        .bind(&fx.space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name, "isDefault") VALUES ($1, $2, 'S', true)"#)
        .bind(&fx.org_space)
        .bind(&fx.org)
        .execute(pool)
        .await
        .unwrap();
    for user in [&fx.user, &fx.other, &fx.admin, &fx.member] {
        add_user(pool, user).await;
    }
    for (user, role) in [(&fx.user, "member"), (&fx.other, "member")] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("m_{user}"))
            .bind(&fx.org)
            .bind(user)
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now())
               ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
        )
        .bind(format!("sm_{user}"))
        .bind(&fx.space)
        .bind(&fx.org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    for (user, role) in [(&fx.admin, "admin"), (&fx.member, "member")] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("m_{user}"))
            .bind(&fx.org)
            .bind(user)
            .bind(role)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'member', now())
               ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
        )
        .bind(format!("sm_{user}"))
        .bind(&fx.org_space)
        .bind(&fx.org)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
    }
    fx
}

#[allow(clippy::too_many_arguments)]
async fn insert_connection(
    pool: &PgPool,
    id: &str,
    space: Option<&str>,
    user: Option<&str>,
    org: Option<&str>,
    connector: &str,
    provider: &str,
    status: &str,
    provider_ref: Option<&str>,
    metadata: Value,
) {
    sqlx::query(
        r#"INSERT INTO connections (id, "spaceId", "userId", "organizationId", "connectorId",
           provider, "displayName", status, "providerRef", metadata, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $10, $7, $8, $9, now(), now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(org)
    .bind(connector)
    .bind(provider)
    .bind(status)
    .bind(provider_ref)
    .bind(metadata)
    .bind(format!("{provider}-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

fn deps_with_fake(pool: &PgPool, fake: &FakeConnector) -> ConnectionDeps {
    let connector: Arc<dyn AppConnector> = Arc::new(fake.clone());
    let mut settings = IntegrationProviderSettings::new(pool.clone(), Some(SECRET.to_string()));
    settings.with_fallbacks(HashMap::from([("composio".to_string(), connector.clone())]));
    let registry = ProviderRegistry::new(vec![connector]).with_default("composio");
    ConnectionDeps::with_parts(
        pool.clone(),
        ProviderGate::new(4),
        settings,
        registry,
    )
}

async fn status_of(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM connections WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn ref_of(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar("SELECT \"providerRef\" FROM connections WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn job_key_row(pool: &PgPool, key: &str) -> Option<(i32, chrono::NaiveDateTime)> {
    sqlx::query("SELECT attempts, run_at FROM rakazo_jobs WHERE key = $1")
        .bind(key)
        .fetch_optional(pool)
        .await
        .unwrap()
        .map(|row| {
            use sqlx::Row;
            (
                row.try_get("attempts").unwrap_or_default(),
                row.try_get("run_at").unwrap_or_default(),
            )
        })
}

fn personal(fx: &Fx) -> ConnectionCleanup {
    ConnectionCleanup {
        space_id: fx.space.clone(),
        user_id: fx.user.clone(),
        connector_id: "composio".to_string(),
        provider: "gmail".to_string(),
        ..Default::default()
    }
}

/// Acceptance 1-3: shared account refs, slug siblings,
/// and the unclear/pre-delete failure endings.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_revoke_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "revoke").await;
        let fake = FakeConnector::new("composio");
        let deps = deps_with_fake(&pool, &fake);

        // Case 1: two rows, one account.
        insert_connection(&pool, "row1", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-1"), json!({})).await;
        insert_connection(&pool, "row2", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-1"), json!({})).await;
        let first = revoke_connection(&deps, &fx.space, &fx.user, "row1").await.unwrap();
        assert!(first.uncertain.is_none() && first.had_snapshot);
        assert_eq!(status_of(&pool, "row1").await, "revoked");
        assert!(
            !fake.calls().iter().any(|call| call.starts_with("revokeRef")),
            "{:?}",
            fake.calls()
        );
        revoke_connection(&deps, &fx.space, &fx.user, "row2").await.unwrap();
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.as_str() == "revokeRef:gmail:acct-1")
                .count(),
            1
        );

        // Case 2: slug ref with a pending sibling.
        insert_connection(&pool, "row3", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("gmail"), json!({})).await;
        insert_connection(&pool, "row4", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "pending", Some("gmail"), json!({})).await;
        revoke_connection(&deps, &fx.space, &fx.user, "row3").await.unwrap();
        assert_eq!(status_of(&pool, "row3").await, "revoked");
        assert_eq!(
            fake.calls()
                .iter()
                .filter(|call| call.starts_with("revokeRef"))
                .count(),
            1,
            "the slug revoke made no provider call"
        );

        // Case 3a: unclear post-delete timeout.
        let mut fake_uncertain = fake.clone();
        fake_uncertain.revoke_error = Some(AppError::Uncertain("timed out".to_string()));
        let deps_uncertain = deps_with_fake(&pool, &fake_uncertain);
        insert_connection(&pool, "row5", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-9"), json!({})).await;
        let outcome = revoke_connection(&deps_uncertain, &fx.space, &fx.user, "row5").await.unwrap();
        assert!(outcome.uncertain.is_some());
        assert_eq!(status_of(&pool, "row5").await, "revoked");
        let key = format!(
            "connection.cleanup:{}",
            json!([fx.space, fx.user, "composio", "gmail", "acct-9"])
        );
        assert!(job_key_row(&pool, &key).await.is_some(), "cleanup job written: {key}");

        // Case 3b: pre-delete failure restores the row.
        let mut fake_pre = fake.clone();
        fake_pre.revoke_error = Some(AppError::BeforeDelete("list failed".to_string()));
        let deps_pre = deps_with_fake(&pool, &fake_pre);
        insert_connection(&pool, "row6", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-10"), json!({})).await;
        let error = revoke_connection(&deps_pre, &fx.space, &fx.user, "row6").await;
        assert!(matches!(error, Err(rakazo_db::connections::ConnectionError::Provider(_))), "{error:?}");
        assert_eq!(status_of(&pool, "row6").await, "connected");
        let key10 = format!(
            "connection.cleanup:{}",
            json!([fx.space, fx.user, "composio", "gmail", "acct-10"])
        );
        assert!(job_key_row(&pool, &key10).await.is_none());
    })
    .await;
}

/// Acceptance 4-5: organization roles, and a role lost
/// while the revoke waits for its scope lock.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_revoke_role_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "roles").await;
        let fake = FakeConnector::new("composio");
        let deps = deps_with_fake(&pool, &fake);
        insert_connection(&pool, "orgrow", None, None, Some(&fx.org), "composio", "gmail", "connected", Some("acct-org"), json!({})).await;

        // A plain member of the organization is refused.
        let refused = revoke_connection(&deps, &fx.org_space, &fx.member, "orgrow").await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{refused:?}");
        assert_eq!(status_of(&pool, "orgrow").await, "connected");

        // An admin of the space's organization revokes it.
        revoke_connection(&deps, &fx.org_space, &fx.admin, "orgrow").await.unwrap();
        assert_eq!(status_of(&pool, "orgrow").await, "revoked");
        assert!(fake.calls().iter().any(|call| call == "revokeRef:gmail:acct-org"));

        // Another person of the same space cannot see a
        // personal row: ok with no snapshot, row untouched.
        insert_connection(&pool, "prow", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-p"), json!({})).await;
        let invisible = revoke_connection(&deps, &fx.space, &fx.other, "prow").await.unwrap();
        assert!(!invisible.had_snapshot);
        assert_eq!(status_of(&pool, "prow").await, "connected");

        // Case 5: the role is taken while the lock is held.
        insert_connection(&pool, "orgrow2", None, None, Some(&fx.org), "composio", "gmail", "connected", Some("acct-org2"), json!({})).await;
        let holder_deps = deps_with_fake(&pool, &fake);
        let mut holder = holder_deps.pool.begin().await.unwrap();
        let shared_owner = ConnectionOwner::shared(&fx.org_space, &fx.admin, &fx.org);
        lock_scope(&mut holder, &shared_owner, "composio", "gmail").await.unwrap();
        let revoke_deps = deps_with_fake(&pool, &fake);
        let space = fx.org_space.clone();
        let admin = fx.admin.clone();
        let task = tokio::spawn(async move {
            revoke_connection(&revoke_deps, &space, &admin, "orgrow2").await
        });
        tokio::time::sleep(Duration::from_millis(600)).await;
        sqlx::query("UPDATE \"member\" SET role = 'member' WHERE \"userId\" = $1")
            .bind(&fx.admin)
            .execute(&pool)
            .await
            .unwrap();
        holder.commit().await.unwrap();
        let outcome = task.await.unwrap();
        assert!(matches!(outcome, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{outcome:?}");
        assert_eq!(status_of(&pool, "orgrow2").await, "connected");
        assert!(!fake.calls().iter().any(|call| call.contains("acct-org2")));
    })
    .await;
}

/// Acceptance 6-8: undecided siblings, busy scope, and
/// the direct attempt retiring its backup job.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_cleanup_outcome_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "cleanup").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.revoke_unreferenced = true;
        let fake_arc: Arc<dyn AppConnector> = Arc::new(fake.clone());
        let deps = deps_with_fake(&pool, &fake);

        // Case 6 (D3): pending sibling without a ref.
        insert_connection(&pool, "keep", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "connected", Some("acct-keep"), json!({})).await;
        insert_connection(&pool, "pend", Some(&fx.space), Some(&fx.user), None, "composio", "gmail", "pending", None, json!({})).await;
        let outcome = drop_leftover_authorization(&deps, fake_arc.clone(), &personal(&fx), "test")
            .await
            .unwrap();
        assert_eq!(outcome, CleanupOutcome::Undecided);
        assert!(!fake.calls().iter().any(|call| call.starts_with("revokeUnreferenced")));

        // An error row without a ref does not block.
        sqlx::query("UPDATE connections SET status = 'error' WHERE id = 'pend'")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = drop_leftover_authorization(&deps, fake_arc.clone(), &personal(&fx), "test")
            .await
            .unwrap();
        assert_eq!(outcome, CleanupOutcome::Done);
        assert!(fake.calls().iter().any(|call| call == "revokeUnreferenced:gmail:acct-keep"));

        // Case 8 (D5): backup job exists, direct attempt
        // retires it in its transaction; a later job stays.
        let mut cleanup = personal(&fx);
        cleanup.reference = Some("acct-7".to_string());
        let key = rakazo_adapters::apps::scope::cleanup_job_key(&cleanup);
        let queue = PgJobQueue::new(pool.clone());
        let spec = CleanupJobSpec::cleanup(cleanup.clone(), Some(chrono::Utc::now() + chrono::Duration::seconds(62)));
        queue.enqueue(&rakazo_db::connections::job_from_spec(&spec)).await.unwrap();
        assert!(job_key_row(&pool, &key).await.is_some());
        let outcome = drop_leftover_authorization(&deps, fake_arc.clone(), &cleanup, "test")
            .await
            .unwrap();
        assert_eq!(outcome, CleanupOutcome::Done);
        assert!(fake.calls().iter().any(|call| call == "revokeRef:gmail:acct-7"));
        assert!(job_key_row(&pool, &key).await.is_none(), "backup job retired");
        queue.enqueue(&rakazo_db::connections::job_from_spec(&spec)).await.unwrap();
        assert!(job_key_row(&pool, &key).await.is_some(), "later job stays");

        // Case 7 (D5 busy): the scope is held elsewhere.
        let mut holder = pool.begin().await.unwrap();
        let owner = ConnectionOwner::personal(&fx.space, &fx.user);
        lock_scope(&mut holder, &owner, "composio", "gmail").await.unwrap();
        let mut busy_cleanup = personal(&fx);
        busy_cleanup.reference = Some("acct-busy".to_string());
        let started = Instant::now();
        let outcome = drop_leftover_authorization(&deps, fake_arc.clone(), &busy_cleanup, "test")
            .await
            .unwrap();
        assert_eq!(outcome, CleanupOutcome::Busy);
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        holder.rollback().await.unwrap();
    })
    .await;
}

/// Acceptance 9 (H1-H4): settling a cancelled hosted
/// sign-in.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_hosted_settle_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hosted").await;
        let past = "2020-01-01T00:00:00.000Z";
        let future = "2999-01-01T00:00:00.000Z";

        let mut fake = FakeConnector::new("composio");
        fake.traits.before_sign_in = true;
        fake.before_sign_in_accounts = Some(vec!["a".to_string(), "b".to_string()]);
        let deps = deps_with_fake(&pool, &fake);
        let hosted_payload = |connection_id: &str| ConnectionCleanup {
            space_id: fx.org_space.clone(),
            user_id: fx.admin.clone(),
            organization_id: Some(fx.org.clone()),
            connector_id: "composio".to_string(),
            provider: "gmail".to_string(),
            connection_id: Some(connection_id.to_string()),
            ..Default::default()
        };

        // Before the end: conflict, ref untouched.
        insert_connection(&pool, "h1", None, None, Some(&fx.org), "composio", "gmail", "revoked", Some("gmail"), json!({"priorAccountIds": ["a"], "expiresAt": future})).await;
        let early = retry_connection_cleanup(&deps, &hosted_payload("h1"), false).await;
        assert!(matches!(early, Err(rakazo_db::connections::cleanup_engine::CleanupJobError::Failed(ref message)) if message.contains("expire")), "{early:?}");
        assert_eq!(ref_of(&pool, "h1").await.as_deref(), Some("gmail"));

        // Exactly one new account: revoked, ref cleared.
        insert_connection(&pool, "h2", None, None, Some(&fx.org), "composio", "gmail", "revoked", Some("gmail"), json!({"priorAccountIds": ["a"], "expiresAt": past})).await;
        let settled = retry_connection_cleanup(&deps, &hosted_payload("h2"), false).await.unwrap();
        assert_eq!(settled, CleanupOutcome::Done);
        assert!(fake.calls().iter().any(|call| call == "revokeRef:gmail:b"));
        assert_eq!(ref_of(&pool, "h2").await, None, "H4 clears the ref");

        // Two new accounts: ambiguous, nothing removed.
        let mut fake_two = fake.clone();
        fake_two.before_sign_in_accounts = Some(vec!["a".to_string(), "b".to_string(), "c".to_string()]);
        let deps_two = deps_with_fake(&pool, &fake_two);
        insert_connection(&pool, "h3", None, None, Some(&fx.org), "composio", "gmail", "revoked", Some("gmail"), json!({"priorAccountIds": ["a"], "expiresAt": past})).await;
        let before_two = fake_two.calls().iter().filter(|call| call.starts_with("revokeRef")).count();
        retry_connection_cleanup(&deps_two, &hosted_payload("h3"), false).await.unwrap();
        assert_eq!(
            fake_two.calls().iter().filter(|call| call.starts_with("revokeRef")).count(),
            before_two,
            "two new accounts revoke nothing"
        );
        assert_eq!(ref_of(&pool, "h3").await, None);

        // The one new account is in use by an active row.
        insert_connection(&pool, "h4", None, None, Some(&fx.org), "composio", "gmail", "revoked", Some("gmail"), json!({"priorAccountIds": ["a"], "expiresAt": past})).await;
        insert_connection(&pool, "h4keep", None, None, Some(&fx.org), "composio", "gmail", "connected", Some("b"), json!({})).await;
        let before_four = fake.calls().iter().filter(|call| call.starts_with("revokeRef")).count();
        retry_connection_cleanup(&deps, &hosted_payload("h4"), false).await.unwrap();
        assert_eq!(
            fake.calls().iter().filter(|call| call.starts_with("revokeRef")).count(),
            before_four,
            "the new account is in use: {:?}",
            fake.calls()
        );
    })
    .await;
}

/// Acceptance 11 (X1-X4) and 10 (J1 keys): organization
/// deletion cleanup, its failing app, and a lost lease.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_org_cleanup_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "orgclean").await;
        let owner = ConnectionOwner::shared(&fx.org_space, &fx.admin, &fx.org);

        // gmail: one account row + one expired hosted row.
        // slack: one account row whose immediate removal fails.
        insert_connection(&pool, "g1", None, None, Some(&fx.org), "composio", "gmail", "connected", Some("acct-g1"), json!({})).await;
        insert_connection(&pool, "g2", None, None, Some(&fx.org), "composio", "gmail", "pending", Some("gmail"), json!({"priorAccountIds": ["a"], "expiresAt": "2020-01-01T00:00:00.000Z"})).await;
        insert_connection(&pool, "s1", None, None, Some(&fx.org), "composio", "slack", "connected", Some("acct-s1"), json!({})).await;

        let mut fake = FakeConnector::new("composio");
        fake.revoke_error = Some(AppError::Uncertain("provider down".to_string()));
        // The fake fails every revoke; gmail's immediate
        // attempt failing is fine too (its job retires to
        // now), so assert rows/jobs, not call counts here.
        let deps = deps_with_fake(&pool, &fake);
        rakazo_db::leases::with_lease(
            &pool,
            &format!("org-delete-{}", nonce()),
            Duration::from_secs(60),
            || async { Ok(true) },
            |lease| async move {
                clean_organization_connections(&deps, &owner, &lease).await
            },
        )
        .await
        .unwrap();

        // X4: every row of every app is revoked.
        for id in ["g1", "g2", "s1"] {
            assert_eq!(status_of(&pool, id).await, "revoked", "{id}");
        }
        // X2: the hosted row got its job at its end (past).
        let hosted_key = "connection.hosted-sign-in-cleanup:g2";
        assert!(job_key_row(&pool, hosted_key).await.is_some(), "hosted job: {hosted_key}");
        // X3: failed immediate attempts left jobs due now.
        for reference in ["acct-g1", "acct-s1"] {
            let key = format!(
                "connection.organization-cleanup:{}",
                json!([fx.org, "composio", if reference == "acct-g1" { "gmail" } else { "slack" }, reference])
            );
            let (attempts, run_at) = job_key_row(&pool, &key)
                .await
                .unwrap_or_else(|| panic!("job for {reference}: {key}"));
            assert_eq!(attempts, 0);
            let due_soon = (chrono::Utc::now() + chrono::Duration::seconds(30)).naive_utc();
            assert!(run_at <= due_soon, "{key} run_at {run_at}");
        }

        // X1: a lease lost before the first provider stops
        // the deletion with nothing revoked.
        let fx2 = seed(&pool, "orglost").await;
        let owner2 = ConnectionOwner::shared(&fx2.org_space, &fx2.admin, &fx2.org);
        insert_connection(&pool, "x1", None, None, Some(&fx2.org), "composio", "gmail", "connected", Some("acct-x1"), json!({})).await;
        let lost_deps = deps_with_fake(&pool, &fake);
        let lease_key = format!("org-delete-{}", nonce());
        let outcome =
            rakazo_db::leases::with_lease(
                &pool,
                &lease_key,
                Duration::from_secs(60),
                || async { Ok(true) },
                |lease| {
                    let pool = pool.clone();
                    let deps = lost_deps;
                    let owner = owner2.clone();
                    let key = lease_key.clone();
                    async move {
                        sqlx::query("UPDATE leases SET \"expiresAt\" = now() - interval '1 second' WHERE \"key\" = $1")
                            .bind(&key)
                            .execute(&pool)
                            .await?;
                        clean_organization_connections(&deps, &owner, &lease).await
                    }
                },
            )
            .await;
        assert!(matches!(outcome, Err(rakazo_db::connections::ConnectionError::Lease(_))), "{outcome:?}");
        assert_eq!(status_of(&pool, "x1").await, "connected");

        // Acceptance 10 (J1): keys equal the TS strings
        // for a quote and a non-ASCII letter in the app.
        let payload = ConnectionCleanup {
            space_id: "s\"1".to_string(),
            user_id: "u-ü".to_string(),
            connector_id: "composio".to_string(),
            provider: "gm\"ailü".to_string(),
            ..Default::default()
        };
        let spec = CleanupJobSpec::cleanup(payload, None);
        let queue = PgJobQueue::new(pool.clone());
        queue
            .enqueue(&rakazo_db::connections::job_from_spec(&spec))
            .await
            .unwrap();
        let expected = "connection.cleanup:[\"s\\\"1\",\"u-ü\",\"composio\",\"gm\\\"ailü\",null]";
        let row: Option<String> = sqlx::query_scalar("SELECT key FROM rakazo_jobs WHERE key = $1")
            .bind(expected)
            .fetch_optional(&pool)
            .await
            .unwrap();
        assert_eq!(row.as_deref(), Some(expected));
        let max_attempts: i32 =
            sqlx::query_scalar("SELECT max_attempts FROM rakazo_jobs WHERE key = $1")
                .bind(expected)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(max_attempts, 125);
    })
    .await;
}

#[allow(dead_code)]
fn _unused(_job: Job) {}
