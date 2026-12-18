#![allow(dead_code, clippy::too_many_arguments)]

//! CON-11 acceptance: policy gates, superseded begins,
//! row reuse, competing polls (C8/C11/C12), hosted
//! links (B4/B9/E1), organization names (B6), poll
//! timing (C3), exactly-once recording, and reconnect
//! (O2-O5). Engine-level cases against the fake
//! connector; the routes share these engines.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::apps::fake::FakeConnector;
use rakazo_adapters::apps::provider::{
    AppConnector, AppContext, AppError, BeginSignInResult, ConnectorTraits,
};
use rakazo_adapters::apps::registry::ProviderRegistry;
use rakazo_adapters::apps::scope::ConnectionOwner;
use rakazo_adapters::apps::settings::IntegrationProviderSettings;
use rakazo_db::connections::ConnectionDeps;
use rakazo_db::connections::begin::{BeginRequest, begin_connection};
use rakazo_db::connections::complete::{
    complete_connection, reconnect_organization_connection,
};
use rakazo_db::provider_gate::ProviderGate;

#[path = "../../../bins/api/src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const ORIGIN: &str = "https://app.example.test";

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
    for user in [&fx.user, &fx.other] {
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'member', now())"#)
            .bind(format!("m_{user}"))
            .bind(&fx.org)
            .bind(user)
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

fn deps_with(pool: &PgPool, connector: Arc<dyn AppConnector>) -> ConnectionDeps {
    let mut settings = IntegrationProviderSettings::new(pool.clone(), Some(SECRET.to_string()));
    settings.with_fallbacks(HashMap::from([("composio".to_string(), connector.clone())]));
    let registry = ProviderRegistry::new(vec![connector]).with_default("composio");
    ConnectionDeps::with_parts(pool.clone(), ProviderGate::new(4), settings, registry)
}

fn fake_deps(pool: &PgPool, fake: &FakeConnector) -> ConnectionDeps {
    deps_with(pool, Arc::new(fake.clone()))
}

async fn insert_connection(
    pool: &PgPool,
    id: &str,
    space: Option<&str>,
    user: Option<&str>,
    org: Option<&str>,
    provider: &str,
    display: &str,
    status: &str,
    provider_ref: Option<&str>,
    metadata: Value,
) {
    sqlx::query(
        r#"INSERT INTO connections (id, "spaceId", "userId", "organizationId", "connectorId",
           provider, "displayName", status, "providerRef", metadata, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'composio', $5, $6, $7, $8, $9, now(), now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(org)
    .bind(provider)
    .bind(display)
    .bind(status)
    .bind(provider_ref)
    .bind(metadata)
    .execute(pool)
    .await
    .unwrap();
}

async fn row_state(pool: &PgPool, id: &str) -> (String, Option<String>, Value) {
    use sqlx::Row;
    let row = sqlx::query("SELECT status, \"providerRef\", metadata FROM connections WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap();
    (
        row.try_get("status").unwrap(),
        row.try_get("providerRef").ok().flatten(),
        row.try_get("metadata").unwrap(),
    )
}

async fn job_exists(pool: &PgPool, key: &str) -> bool {
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM rakazo_jobs WHERE key = $1")
        .bind(key)
        .fetch_one(pool)
        .await
        .unwrap();
    count > 0
}

fn begin_request() -> BeginRequest {
    BeginRequest {
        connector_id: Some("composio".to_string()),
        provider: "gmail".to_string(),
        display_name: "Mail".to_string(),
    }
}

/// A connector whose sign-in flips the Space policy to
/// blocked (B12's meanwhile), by direct SQL.
struct PolicyFlipConnector {
    inner: FakeConnector,
    pool: PgPool,
}

#[async_trait::async_trait]
impl AppConnector for PolicyFlipConnector {
    fn connector_id(&self) -> &str {
        self.inner.connector_id()
    }
    fn traits(&self) -> ConnectorTraits {
        self.inner.traits()
    }
    async fn begin_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, true, ARRAY['app:slack'], now())
               ON CONFLICT ("spaceId") DO UPDATE SET "restrictTools" = true,
                 "allowedTools" = ARRAY['app:slack'], "updatedAt" = now()"#,
        )
        .bind(&context.space_id)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::Unavailable(error.to_string()))?;
        self.inner.begin_sign_in(context, provider, redirect_url).await
    }
    async fn resolve_account_id_excluding(
        &self,
        context: &AppContext,
        provider: &str,
        reference: Option<&str>,
        exclude_ids: &[String],
    ) -> Result<Option<String>, AppError> {
        self.inner
            .resolve_account_id_excluding(context, provider, reference, exclude_ids)
            .await
    }

    async fn revoke_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        self.inner.revoke_ref(context, provider, reference).await
    }
}

/// A connector whose sign-in revokes the reserved row
/// (a concurrent revoke between B3 and B11).
struct RevokeMidBeginConnector {
    inner: FakeConnector,
    pool: PgPool,
}

#[async_trait::async_trait]
impl AppConnector for RevokeMidBeginConnector {
    fn connector_id(&self) -> &str {
        self.inner.connector_id()
    }
    fn traits(&self) -> ConnectorTraits {
        self.inner.traits()
    }
    async fn begin_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        sqlx::query(
            "UPDATE connections SET status = 'revoked', \"updatedAt\" = clock_timestamp() \
             WHERE \"spaceId\" = $1 AND \"userId\" = $2 AND provider = $3 AND status = 'pending'",
        )
        .bind(&context.space_id)
        .bind(&context.user_id)
        .bind(provider)
        .execute(&self.pool)
        .await
        .map_err(|error| AppError::Unavailable(error.to_string()))?;
        self.inner.begin_sign_in(context, provider, redirect_url).await
    }

    async fn revoke_ref(
        &self,
        context: &AppContext,
        provider: &str,
        reference: &str,
    ) -> Result<(), AppError> {
        self.inner.revoke_ref(context, provider, reference).await
    }
}

/// Acceptance 1 (B1/B12/C13): a blocked app at begin,
/// blocked meanwhile, and refused at complete.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_policy_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "policy").await;
        let fake = FakeConnector::new("composio");
        let deps = fake_deps(&pool, &fake);

        // Blocked from the start: nothing is reserved.
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, true, ARRAY['app:slack'], now())"#,
        )
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        let blocked = begin_connection(&deps, &fx.space, &fx.user, &begin_request(), None, None, ORIGIN).await;
        assert!(matches!(blocked, Err(rakazo_db::connections::ConnectionError::ToolNotAllowed(_))), "{blocked:?}");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM connections WHERE \"spaceId\" = $1")
            .bind(&fx.space)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 0, "nothing reserved");
        assert!(fake.calls().is_empty(), "provider never called");

        // Blocked meanwhile (B12): the reserve stands,
        // the save fails, the row is marked failed.
        let fx2 = seed(&pool, "polflip").await;
        let flip = PolicyFlipConnector {
            inner: FakeConnector::new("composio"),
            pool: pool.clone(),
        };
        let deps_flip = deps_with(&pool, Arc::new(flip));
        let refused = begin_connection(&deps_flip, &fx2.space, &fx2.user, &begin_request(), None, None, ORIGIN).await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ToolNotAllowed(_))), "{refused:?}");
        let (row_id,): (String,) = sqlx::query_as("SELECT id FROM connections WHERE \"spaceId\" = $1")
            .bind(&fx2.space)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row_state(&pool, &row_id).await.0, "error");

        // Refused at complete (C13): row revoked, job left.
        sqlx::query("UPDATE connections SET \"providerRef\" = 'req-9' WHERE id = $1")
            .bind(&row_id)
            .execute(&pool)
            .await
            .unwrap();
        let done = complete_connection(&deps_flip, &fx2.space, &fx2.user, &row_id, None).await;
        assert!(matches!(done, Err(rakazo_db::connections::ConnectionError::ToolNotAllowed(_))), "{done:?}");
        let (status, reference, _) = row_state(&pool, &row_id).await;
        assert_eq!(status, "revoked");
        assert_eq!(reference.as_deref(), Some("req-9"));
        let key = format!(
            "connection.cleanup:{}",
            json!([fx2.space, fx2.user, "composio", "gmail", "req-9"])
        );
        assert!(job_exists(&pool, &key).await, "cleanup job: {key}");
    })
    .await;
}

/// Acceptance 2 (B11/B13/B15): a revoke between the
/// steps supersedes the begin; the leftover is removed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_superseded_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "super").await;
        let mut inner = FakeConnector::new("composio");
        inner.begin_sign_in_result = Some(BeginSignInResult {
            state: "req-1".to_string(),
            authorization_url: Some("https://provider.example.test/auth".to_string()),
            expires_at: None,
            requires_completion: true,
        });
        let connector = RevokeMidBeginConnector {
            inner: inner.clone(),
            pool: pool.clone(),
        };
        let deps = deps_with(&pool, Arc::new(connector));
        let outcome = begin_connection(&deps, &fx.space, &fx.user, &begin_request(), None, None, ORIGIN).await;
        assert!(matches!(outcome, Err(rakazo_db::connections::ConnectionError::NotFound)), "{outcome:?}");
        let (status, _, _) = row_state(&pool, row_id_of(&pool, &fx.space).await.as_str()).await;
        assert_eq!(status, "revoked", "the row stays as the revoke left it");
        assert!(
            inner.calls().iter().any(|call| call == "revokeRef:gmail:req-1"),
            "leftover removed directly: {:?}",
            inner.calls()
        );
    })
    .await;
}

async fn row_id_of(pool: &PgPool, space: &str) -> String {
    sqlx::query_scalar("SELECT id FROM connections WHERE \"spaceId\" = $1 ORDER BY \"createdAt\" DESC LIMIT 1")
        .bind(space)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Acceptance 3 (B5): a lone revoked/error row is reused;
/// with a connected or pending sibling it is not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_reuse_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reuse").await;
        let mut fake = FakeConnector::new("composio");
        fake.begin_sign_in_result = Some(BeginSignInResult {
            state: "acct-new".to_string(),
            authorization_url: None,
            expires_at: None,
            requires_completion: false,
        });
        let deps = fake_deps(&pool, &fake);

        let first = begin_connection(&deps, &fx.space, &fx.user, &begin_request(), None, None, ORIGIN).await.unwrap();
        assert_eq!(row_state(&pool, &first.connection_id).await.0, "connected");
        // Connected sibling: no reuse, a second row.
        let second = begin_connection(&deps, &fx.space, &fx.user, &begin_request(), None, None, ORIGIN).await.unwrap();
        assert_ne!(second.connection_id, first.connection_id);
        // Revoke the second; the first still blocks reuse.
        sqlx::query("UPDATE connections SET status = 'revoked' WHERE id = $1")
            .bind(&second.connection_id)
            .execute(&pool)
            .await
            .unwrap();
        let third = begin_connection(&deps, &fx.space, &fx.user, &begin_request(), None, None, ORIGIN).await.unwrap();
        assert_ne!(third.connection_id, second.connection_id);
        assert_ne!(third.connection_id, first.connection_id);

        // A lone revoked row (other user) is reused.
        insert_connection(&pool, "lonely", Some(&fx.space), Some(&fx.other), None, "gmail", "Mail", "revoked", Some("acct-old"), json!({})).await;
        let reused = begin_connection(&deps, &fx.space, &fx.other, &begin_request(), None, None, ORIGIN).await.unwrap();
        assert_eq!(reused.connection_id, "lonely");
        let (status, reference, metadata) = row_state(&pool, "lonely").await;
        assert_eq!(status, "connected");
        assert_eq!(reference.as_deref(), Some("acct-new"), "begin wrote its state");
        assert!(metadata.get("attempt").is_some());
    })
    .await;
}

/// Acceptance 4 (C8/C10): two pending rows finish in
/// either order, each holding its own account.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_competing_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "compete").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.resolve_account = true;
        fake.resolve_script.insert("req-a".to_string(), Some("acct-a".to_string()));
        fake.resolve_script.insert("req-b".to_string(), Some("acct-b".to_string()));
        let deps = fake_deps(&pool, &fake);
        for (id, reference) in [("rowA", "req-a"), ("rowB", "req-b")] {
            insert_connection(&pool, id, Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some(reference), json!({})).await;
        }
        let done_a = complete_connection(&deps, &fx.space, &fx.user, "rowA", None).await.unwrap();
        assert_eq!((done_a.status.as_str(), done_a.provider_ref.as_deref()), ("connected", Some("acct-a")));
        let done_b = complete_connection(&deps, &fx.space, &fx.user, "rowB", None).await.unwrap();
        assert_eq!((done_b.status.as_str(), done_b.provider_ref.as_deref()), ("connected", Some("acct-b")));

        // Reverse order, fresh rows for the other user.
        for (id, reference) in [("rowC", "req-a"), ("rowD", "req-b")] {
            insert_connection(&pool, id, Some(&fx.space), Some(&fx.other), None, "gmail", "Mail", "pending", Some(reference), json!({})).await;
        }
        let done_d = complete_connection(&deps, &fx.space, &fx.other, "rowD", None).await.unwrap();
        assert_eq!((done_d.status.as_str(), done_d.provider_ref.as_deref()), ("connected", Some("acct-b")));
        let done_c = complete_connection(&deps, &fx.space, &fx.other, "rowC", None).await.unwrap();
        assert_eq!((done_c.status.as_str(), done_c.provider_ref.as_deref()), ("connected", Some("acct-a")));
    })
    .await;
}

/// Acceptance 5 (C9): the provider is down at resolve;
/// the poll answers the row as it is.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_provider_down_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "down").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.resolve_account = true;
        fake.resolve_error = Some(AppError::Unavailable("provider down".to_string()));
        let deps = fake_deps(&pool, &fake);
        insert_connection(&pool, "pend", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some("req-1"), json!({})).await;
        let row = complete_connection(&deps, &fx.space, &fx.user, "pend", None).await.unwrap();
        assert_eq!(row.status, "pending");
        assert_eq!(row.provider_ref.as_deref(), Some("req-1"));
    })
    .await;
}

/// Acceptance 6 (C11/C12/D1): the same account twice,
/// by id and by verified identity.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_duplicate_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "dup").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.resolve_account = true;
        fake.resolve_script.insert("req-2".to_string(), Some("acct-1".to_string()));
        fake.resolve_script.insert("req-3".to_string(), Some("acct-2".to_string()));
        let deps = fake_deps(&pool, &fake);
        insert_connection(&pool, "first", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "connected", Some("acct-1"), json!({})).await;
        insert_connection(&pool, "second", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some("req-2"), json!({})).await;
        let done = complete_connection(&deps, &fx.space, &fx.user, "second", None).await.unwrap();
        assert_eq!(done.id, "first", "C11 returns the holder row");
        assert_eq!(row_state(&pool, "second").await.0, "revoked");
        assert_eq!(row_state(&pool, "second").await.1.as_deref(), Some("acct-1"));

        // Same person, different account id (D1).
        let mut fake_id = fake.clone();
        fake_id.traits.identity_lookup = true;
        fake_id.identity_by_ref.insert("acct-2".to_string(), "same@example.test".to_string());
        fake_id.identity_by_ref.insert("acct-1".to_string(), "same@example.test".to_string());
        let deps_id = fake_deps(&pool, &fake_id);
        insert_connection(&pool, "third", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some("req-3"), json!({})).await;
        let done = complete_connection(&deps_id, &fx.space, &fx.user, "third", None).await.unwrap();
        assert_eq!(done.id, "first", "C12 returns the duplicate holder");
        assert_eq!(row_state(&pool, "third").await.0, "revoked");
        assert_eq!(row_state(&pool, "third").await.1.as_deref(), Some("acct-2"));
        let key = format!(
            "connection.cleanup:{}",
            json!([fx.space, fx.user, "composio", "gmail", "acct-2"])
        );
        assert!(job_exists(&pool, &key).await, "leftover job: {key}");
    })
    .await;
}

/// Downgrades the actor's organization role mid-begin.
struct RoleFlipConnector {
    inner: FakeConnector,
    pool: PgPool,
}

#[async_trait::async_trait]
impl AppConnector for RoleFlipConnector {
    fn connector_id(&self) -> &str {
        self.inner.connector_id()
    }
    fn traits(&self) -> ConnectorTraits {
        self.inner.traits()
    }
    async fn begin_sign_in(
        &self,
        context: &AppContext,
        provider: &str,
        redirect_url: &str,
    ) -> Result<BeginSignInResult, AppError> {
        sqlx::query("UPDATE \"member\" SET role = 'member' WHERE \"userId\" = $1 AND \"organizationId\" = $2")
            .bind(&context.user_id)
            .bind(context.organization_id.as_deref().unwrap_or(""))
            .execute(&self.pool)
            .await
            .map_err(|error| AppError::Unavailable(error.to_string()))?;
        self.inner.begin_sign_in(context, provider, redirect_url).await
    }
}

/// Acceptance 7 (B10/O-roles): organization roles at
/// begin, complete, reconnect, and lost between steps.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_org_role_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "orgroles").await;
        let fake = FakeConnector::new("composio");
        let deps = fake_deps(&pool, &fake);

        // A plain member cannot begin for the organization.
        let refused = begin_connection(
            &deps,
            &fx.org_space,
            &fx.member,
            &begin_request(),
            Some(fx.org.clone()),
            None,
            ORIGIN,
        )
        .await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{refused:?}");

        // Nor complete or reconnect an organization row.
        insert_connection(&pool, "orgpend", None, None, Some(&fx.org), "gmail", "Mail", "pending", Some("req-1"), json!({})).await;
        let refused = complete_connection(&deps, &fx.org_space, &fx.member, "orgpend", None).await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{refused:?}");
        let refused = reconnect_organization_connection(&deps, &fx.org_space, &fx.member, "orgpend", ORIGIN).await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{refused:?}");

        // Role lost between the steps (B10): the second
        // transaction refuses; the row is marked failed.
        let flip = RoleFlipConnector {
            inner: FakeConnector::new("composio"),
            pool: pool.clone(),
        };
        let deps_flip = deps_with(&pool, Arc::new(flip));
        let refused = begin_connection(
            &deps_flip,
            &fx.org_space,
            &fx.admin,
            &begin_request(),
            Some(fx.org.clone()),
            None,
            ORIGIN,
        )
        .await;
        assert!(matches!(refused, Err(rakazo_db::connections::ConnectionError::ForbiddenOrganization)), "{refused:?}");
        let (row_id,): (String,) = sqlx::query_as(
            "SELECT id FROM connections WHERE \"organizationId\" = $1 AND provider = 'gmail' AND id <> 'orgpend'",
        )
        .bind(&fx.org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(row_state(&pool, &row_id).await.0, "error", "marked failed after B10 refusal");
    })
    .await;
}

async fn org_begin(
    deps: &ConnectionDeps,
    fx: &Fx,
) -> rakazo_db::connections::ConnectionResult<rakazo_db::connections::begin::BeginOutcome> {
    begin_connection(
        deps,
        &fx.org_space,
        &fx.admin,
        &begin_request(),
        Some(fx.org.clone()),
        None,
        ORIGIN,
    )
    .await
}

/// Acceptance 8 (B4/B9/E1): hosted links block, expire,
/// and keep their baseline.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_hosted_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "hosted11").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.before_sign_in = true;
        fake.before_sign_in_accounts = Some(vec!["a".to_string()]);
        fake.begin_sign_in_result = Some(BeginSignInResult {
            state: "gmail".to_string(),
            authorization_url: Some("https://provider.example.test/hosted".to_string()),
            expires_at: Some("2999-01-01T00:00:00.000Z".to_string()),
            requires_completion: false,
        });
        let deps = fake_deps(&pool, &fake);
        let first = org_begin(&deps, &fx).await.unwrap();
        assert_eq!(row_state(&pool, &first.connection_id).await.0, "pending");
        let (_, reference, metadata) = row_state(&pool, &first.connection_id).await;
        assert_eq!(reference.as_deref(), Some("gmail"));
        assert_eq!(metadata["priorAccountIds"], json!(["a"]));

        // Still open: the next begin is refused.
        let blocked = org_begin(&deps, &fx).await;
        assert!(matches!(blocked, Err(rakazo_db::connections::ConnectionError::Conflict(ref message)) if message.contains("pending sign-in")), "{blocked:?}");

        // The end has passed: expiry retires the row and
        // its hosted job, and the new begin proceeds.
        sqlx::query("UPDATE connections SET metadata = metadata || '{\"expiresAt\":\"2020-01-01T00:00:00.000Z\"}'::jsonb WHERE id = $1")
            .bind(&first.connection_id)
            .execute(&pool)
            .await
            .unwrap();
        let second = org_begin(&deps, &fx).await.unwrap();
        assert_ne!(second.connection_id, first.connection_id);
        assert_eq!(row_state(&pool, &first.connection_id).await.0, "revoked");
        assert_eq!(row_state(&pool, &first.connection_id).await.1, None, "settled ref cleared");
        let hosted_key = format!("connection.hosted-sign-in-cleanup:{}", first.connection_id);
        assert!(job_exists(&pool, &hosted_key).await, "hosted job: {hosted_key}");

        // An account appears between: it belongs to the
        // still-open attempt (expiry refuses, complete
        // claims it).
        sqlx::query("UPDATE connections SET metadata = metadata || '{\"expiresAt\":\"2020-01-01T00:00:00.000Z\"}'::jsonb WHERE id = $1")
            .bind(&second.connection_id)
            .execute(&pool)
            .await
            .unwrap();
        let mut fake2 = fake.clone();
        fake2.before_sign_in_accounts = Some(vec!["a".to_string(), "b".to_string()]);
        fake2.traits.resolve_account = true;
        fake2.resolve_for_null = Some(Some("b".to_string()));
        let deps2 = fake_deps(&pool, &fake2);
        let blocked = org_begin(&deps2, &fx).await;
        assert!(matches!(blocked, Err(rakazo_db::connections::ConnectionError::Conflict(_))), "{blocked:?}");
        assert_eq!(row_state(&pool, &second.connection_id).await.0, "pending");
        let done = complete_connection(&deps2, &fx.org_space, &fx.admin, &second.connection_id, None).await.unwrap();
        assert_eq!((done.status.as_str(), done.provider_ref.as_deref()), ("connected", Some("b")));
    })
    .await;
}

/// Acceptance 9 (B6): organization names number, and the
/// label cut keeps whole characters.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_name_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "names").await;
        let fake = FakeConnector::new("composio");
        let deps = fake_deps(&pool, &fake);
        insert_connection(&pool, "n1", None, None, Some(&fx.org), "gmail", "Mail", "connected", Some("acct-1"), json!({})).await;
        let begun = begin_connection(&deps, &fx.org_space, &fx.admin, &begin_request(), Some(fx.org.clone()), None, ORIGIN).await.unwrap();
        let name: String = sqlx::query_scalar("SELECT \"displayName\" FROM connections WHERE id = $1")
            .bind(&begun.connection_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name, "Mail 2");
        let begun3 = begin_connection(&deps, &fx.org_space, &fx.admin, &begin_request(), Some(fx.org.clone()), None, ORIGIN).await.unwrap();
        let name3: String = sqlx::query_scalar("SELECT \"displayName\" FROM connections WHERE id = $1")
            .bind(&begun3.connection_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(name3, "Mail 3");

        // Label cutting at UTF-16 boundaries.
        let long = format!("{}😀rest", "a".repeat(79));
        let labeled = rakazo_db::connections::connection_label_from(&long, "gmail", "");
        assert_eq!(labeled.encode_utf16().count(), 79, "astral char dropped at the cut");
        let labeled2 = rakazo_db::connections::connection_label_from(&long, "gmail", " 2");
        assert_eq!(labeled2.encode_utf16().count(), 80);
        assert!(labeled2.ends_with(" 2"));
        assert_eq!(
            rakazo_db::connections::connection_label_from("  ", "gmail", ""),
            "gmail"
        );
    })
    .await;
}

/// Acceptance 10 (C3): a poll while the scope is locked
/// answers the row unchanged, inside its 2-second wait.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_poll_locked_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "polllock").await;
        let fake = FakeConnector::new("composio");
        let deps = fake_deps(&pool, &fake);
        insert_connection(&pool, "pend", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some("req-1"), json!({})).await;
        let mut holder = pool.begin().await.unwrap();
        let owner = ConnectionOwner::personal(&fx.space, &fx.user);
        rakazo_adapters::apps::scope::lock_scope(&mut holder, &owner, "composio", "gmail")
            .await
            .unwrap();
        let started = Instant::now();
        let row = complete_connection(&deps, &fx.space, &fx.user, "pend", None).await.unwrap();
        let elapsed = started.elapsed();
        holder.rollback().await.unwrap();
        assert_eq!((row.status.as_str(), row.provider_ref.as_deref()), ("pending", Some("req-1")));
        assert!(elapsed < Duration::from_secs(3), "poll answered in {elapsed:?}");
    })
    .await;
}

/// Acceptance 11 (C14/C15): twenty polls at the
/// connecting moment record the connection once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_poll_fanout_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "fanout").await;
        let mut fake = FakeConnector::new("composio");
        fake.traits.resolve_account = true;
        fake.resolve_script.insert("req-x".to_string(), Some("acct-x".to_string()));
        let deps = Arc::new(fake_deps(&pool, &fake));
        insert_connection(&pool, "pend", Some(&fx.space), Some(&fx.user), None, "gmail", "Mail", "pending", Some("req-x"), json!({})).await;
        let mut tasks = Vec::new();
        for _ in 0..20 {
            let deps = deps.clone();
            let space = fx.space.clone();
            let user = fx.user.clone();
            tasks.push(tokio::spawn(async move {
                complete_connection(&deps, &space, &user, "pend", None).await
            }));
        }
        for task in tasks {
            let row = task.await.unwrap().unwrap();
            assert_eq!(row.status, "connected");
        }
        let recorded: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM security_events WHERE type = 'credential.created' \
               AND metadata ->> 'connectionId' = 'pend'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recorded, 1, "exactly one creation event");
    })
    .await;
}

/// Acceptance 12 (O2-O5): organization reconnect.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_sign_in_reconnect_cases() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "reconnect").await;

        // Healthy: the provider still lists the ref.
        let mut healthy = FakeConnector::new("composio");
        healthy.connected_refs = Some(vec!["acct-1".to_string()]);
        let deps = fake_deps(&pool, &healthy);
        insert_connection(&pool, "chealthy", None, None, Some(&fx.org), "gmail", "Mail", "connected", Some("acct-1"), json!({})).await;
        let outcome = reconnect_organization_connection(&deps, &fx.org_space, &fx.admin, "chealthy", ORIGIN).await.unwrap();
        assert_eq!(outcome.connection_id, "chealthy");
        assert!(outcome.authorization_url.is_none());
        assert!(!healthy.calls().iter().any(|call| call.starts_with("beginSignIn")));

        // Dead: begins again on the same row; the old
        // authorization's job is written in the transaction.
        let mut dead = FakeConnector::new("composio");
        dead.connected_refs = Some(Vec::new());
        dead.begin_sign_in_result = Some(BeginSignInResult {
            state: "acct-2".to_string(),
            authorization_url: Some("https://provider.example.test/again".to_string()),
            expires_at: None,
            requires_completion: true,
        });
        let deps_dead = fake_deps(&pool, &dead);
        insert_connection(&pool, "cdead", None, None, Some(&fx.org), "gmail", "Work", "connected", Some("acct-1"), json!({})).await;
        let outcome = reconnect_organization_connection(&deps_dead, &fx.org_space, &fx.admin, "cdead", ORIGIN).await.unwrap();
        assert_eq!(outcome.connection_id, "cdead");
        assert_eq!(outcome.authorization_url.as_deref(), Some("https://provider.example.test/again"));
        let (status, reference, _) = row_state(&pool, "cdead").await;
        assert_eq!((status.as_str(), reference.as_deref()), ("pending", Some("acct-2")));
        let key = format!(
            "connection.organization-cleanup:{}",
            json!([fx.org, "composio", "gmail", "acct-1"])
        );
        assert!(job_exists(&pool, &key).await, "replaced cleanup job: {key}");

        // Pending reconnect finishes first (O3).
        let mut pend_fake = FakeConnector::new("composio");
        pend_fake.traits.resolve_account = true;
        pend_fake.resolve_script.insert("req-9".to_string(), Some("acct-9".to_string()));
        let deps_pend = fake_deps(&pool, &pend_fake);
        insert_connection(&pool, "cpend", None, None, Some(&fx.org), "gmail", "Chat", "pending", Some("req-9"), json!({})).await;
        let outcome = reconnect_organization_connection(&deps_pend, &fx.org_space, &fx.admin, "cpend", ORIGIN).await.unwrap();
        assert!(outcome.authorization_url.is_none());
        assert_eq!(row_state(&pool, "cpend").await.0, "connected");

        // Revoked: not found.
        sqlx::query("UPDATE connections SET status = 'revoked' WHERE id = 'cpend'")
            .execute(&pool)
            .await
            .unwrap();
        let gone = reconnect_organization_connection(&deps_pend, &fx.org_space, &fx.admin, "cpend", ORIGIN).await;
        assert!(matches!(gone, Err(rakazo_db::connections::ConnectionError::NotFound)), "{gone:?}");
    })
    .await;
}
