#![allow(dead_code, clippy::too_many_arguments)]

//! CON-24 acceptance over the connections mount:
//! list visibility and health caching/sharing (L1-L4,
//! H1), catalog reconcile outcomes (D2, M2/M5/M6),
//! search immutability (D2), tools dedup (T1-T4), and
//! rename refusals (N1).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

use rakazo_adapters::apps::fake::FakeConnector;
use rakazo_adapters::apps::provider::{
    AppConnector, AppContext, AppError, ConnectorRoute, ConnectorTraits,
};
use rakazo_adapters::apps::registry::ProviderRegistry;
use rakazo_adapters::apps::settings::IntegrationProviderSettings;
use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_connections_pg::{ConnectionsPgState, router_with_guard};
use rakazo_contracts::ids::Actor;
use rakazo_contracts::integrations::ConnectionCatalogItem;
use rakazo_db::connections::ConnectionDeps;
use rakazo_db::provider_gate::ProviderGate;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const AUTH_SECRET: &str = "test-secret-for-pg-tests-only-0123456789";
const WEB_ORIGIN: &str = "https://app.example.test";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| (d.as_nanos() % 1_000_000_000) as u64)
            .unwrap_or(0)
    )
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
               VALUES ($1, $2, $3, $4, 'member', now()) ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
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
               VALUES ($1, $2, $3, $4, 'member', now()) ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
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
    provider: &str,
    display: &str,
    status: &str,
    provider_ref: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO connections (id, "spaceId", "userId", "organizationId", "connectorId",
           provider, "displayName", status, "providerRef", metadata, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'composio', $5, $6, $7, $8, '{}', now(), now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(org)
    .bind(provider)
    .bind(display)
    .bind(status)
    .bind(provider_ref)
    .execute(pool)
    .await
    .unwrap();
}

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
        space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
        email: format!("{user}@example.test"),
        is_deployment_owner: false,
    }
}

fn deps_with(pool: &PgPool, connector: Arc<dyn AppConnector>) -> Arc<ConnectionDeps> {
    let mut settings = IntegrationProviderSettings::new(pool.clone(), Some(AUTH_SECRET.to_string()));
    settings.with_fallbacks(HashMap::from([("composio".to_string(), connector.clone())]));
    let registry = ProviderRegistry::new(vec![connector]).with_default("composio");
    Arc::new(ConnectionDeps::with_parts(
        pool.clone(),
        ProviderGate::new(4),
        settings,
        registry,
    ))
}

fn mount(pool: &PgPool, fx: &Fx, connector: Arc<dyn AppConnector>) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, user, space) in [
        ("user-token", &fx.user, &fx.space),
        ("other-token", &fx.other, &fx.space),
        ("admin-token", &fx.admin, &fx.org_space),
        ("member-token", &fx.member, &fx.org_space),
    ] {
        tokens.insert(
            token.to_string(),
            ActorContext {
                actor: actor(user, space),
                session_id: Some(format!("session-{token}")),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    let mut state = ConnectionsPgState::new(
        pool.clone(),
        Some(AUTH_SECRET.to_string()),
        WEB_ORIGIN.to_string(),
    );
    state.deps = deps_with(pool, connector);
    router_with_guard(state, guard)
}

async fn post(app: &axum::Router, token: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "json": body }).to_string()))
        .expect("request builds");
    let response = app.clone().oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

fn gmail_item(connected: bool) -> ConnectionCatalogItem {
    ConnectionCatalogItem {
        connector_id: "composio".to_string(),
        slug: "gmail".to_string(),
        name: "Gmail".to_string(),
        description: None,
        logo: None,
        connected,
        no_auth: false,
        chat_app: None,
    }
}

async fn status_of(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM connections WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// List visibility (L1): a personal+space+org mix; the two
/// persons must not see each other's personal rows, and
/// the org member sees the org rows but only while the
/// admin flag holds; plus rename refusals (N1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_lists_visibility() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lists_vis").await;
        let fake = Arc::new(FakeConnector::new("composio"));
        let app = mount(&pool, &fx, fake.clone());
        insert_connection(&pool, "la", Some(&fx.space), Some(&fx.user), None, "gmail", "Alpha Personal", "connected", Some("acct-a")).await;
        insert_connection(&pool, "lb", Some(&fx.space), Some(&fx.other), None, "gmail", "Beta Personal", "connected", Some("acct-b")).await;
        insert_connection(&pool, "lorg", None, None, Some(&fx.org), "gmail", "Org Gmail", "connected", Some("acct-org")).await;
        insert_connection(&pool, "lorg2", None, None, Some(&fx.org), "gmail", "Org Second", "connected", Some("acct-org2")).await;

        let (_, a_view) = post(&app, "user-token", "/rpc/connections/list", json!(null)).await;
        let a_ids: Vec<&str> = a_view["json"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(a_ids.contains(&"la"), "A sees own space row: {a_view}");
        assert!(a_ids.contains(&"lorg"), "A sees the org row: {a_view}");
        assert!(!a_ids.contains(&"lb"), "A must not see B's personal row: {a_view}");

        let (_, member_view) = post(&app, "member-token", "/rpc/connections/list", json!(null)).await;
        let member_ids: Vec<&str> = member_view["json"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|row| row["id"].as_str()).collect())
            .unwrap_or_default();
        assert!(member_ids.contains(&"lorg"), "member sees org row: {member_view}");
        let org_row = &member_view["json"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "lorg")
            .expect("org row");
        assert_eq!(
            org_row["manageable"], false,
            "member read-only view of another person's org connection: {member_view}"
        );

        // Rename: taken org-scoped name, then member refusal.
        let (status, _) = post(
            &app,
            "admin-token",
            "/rpc/connections/rename",
            json!({ "connectionId": "lorg", "displayName": "Org Second" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        let (status, _) = post(
            &app,
            "member-token",
            "/rpc/connections/rename",
            json!({ "connectionId": "lorg", "displayName": "Renamed" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, view) = post(
            &app,
            "user-token",
            "/rpc/connections/rename",
            json!({ "connectionId": "la", "displayName": "Renamed Alpha" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(view["json"]["displayName"], "Renamed Alpha");
    })
    .await;
}

/// Health sharing (H1): 50 concurrent lists cause one
/// provider reference request; an updatedAt bump forces
/// a recheck (H2). Timeout (L4): a hanging provider
/// answers under 5s with the stored states.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_lists_health() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lists_health").await;
        let mut fake = FakeConnector::new("composio");
        fake.connected_refs = Some(vec!["acct-1".to_string()]);
        let fake = Arc::new(fake);
        let app = mount(&pool, &fx, fake.clone());
        insert_connection(&pool, "h1", None, None, Some(&fx.org), "gmail", "Health Org", "connected", Some("acct-1")).await;

        let mut tasks = Vec::new();
        for _ in 0..50 {
            let app = app.clone();
            tasks.push(tokio::spawn(async move {
                post(&app, "admin-token", "/rpc/connections/list", json!(null)).await
            }));
        }
        for task in tasks {
            let (status, view) = task.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{view}");
        }
        let provider_calls = fake
            .calls()
            .iter()
            .filter(|call| call.as_str() == "listConnectedRefs")
            .count();
        assert_eq!(provider_calls, 1, "50 concurrent lists share one recheck");

        sqlx::query(r#"UPDATE connections SET "updatedAt" = now() + interval '2 seconds' WHERE id = 'h1'"#)
            .execute(&pool)
            .await
            .unwrap();
        let (_, _) = post(&app, "admin-token", "/rpc/connections/list", json!(null)).await;
        let provider_calls = fake
            .calls()
            .iter()
            .filter(|call| call.as_str() == "listConnectedRefs")
            .count();
        assert_eq!(provider_calls, 2, "updatedAt bump forces a recheck");
    })
    .await;
}

/// Hang wrapper: delegates everything except the
/// reference list, which sleeps past the health bound.
struct HangConnector {
    inner: FakeConnector,
}

#[async_trait::async_trait]
impl AppConnector for HangConnector {
    fn connector_id(&self) -> &str {
        self.inner.connector_id()
    }
    async fn catalog(
        &self,
        ctx: &AppContext,
    ) -> Result<Vec<ConnectionCatalogItem>, AppError> {
        self.inner.catalog(ctx).await
    }
    async fn list_connected_refs(
        &self,
        _ctx: &AppContext,
    ) -> Result<Option<Vec<String>>, AppError> {
        tokio::time::sleep(Duration::from_secs(10)).await;
        Ok(Some(vec![]))
    }
    async fn list_reconnect_refs(
        &self,
        ctx: &AppContext,
    ) -> Result<Vec<String>, AppError> {
        self.inner.list_reconnect_refs(ctx).await
    }
    fn traits(&self) -> ConnectorTraits {
        self.inner.traits()
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_lists_timeout() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lists_hang").await;
        let mut fake = FakeConnector::new("composio");
        fake.catalog_items = vec![gmail_item(false)];
        let hang = Arc::new(HangConnector { inner: fake });
        let app = mount(&pool, &fx, hang);
        insert_connection(&pool, "t1", Some(&fx.space), Some(&fx.user), None, "gmail", "Hang Personal", "connected", Some("acct-1")).await;

        let started = Instant::now();
        let (status, view) = post(&app, "user-token", "/rpc/connections/list", json!(null)).await;
        let elapsed = started.elapsed();
        assert_eq!(status, StatusCode::OK, "{view}");
        assert!(elapsed < Duration::from_secs(5), "hang answers fast: {elapsed:?}");
        let row = &view["json"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == "t1")
            .expect("stored row present");
        assert_eq!(row["status"], "connected", "stored state used: {view}");
        assert!(row.get("manageable").is_none(), "optimistic on timeout omits the flag: {view}");
    })
    .await;
}

/// Catalog reconcile (D2/M2/M5/M6): a pending row with a
/// live ref connects; a tool-blocked app stays pending
/// (M5); a dead ref errors only that person's row; a
/// search changes no row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_lists_reconcile() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lists_rec").await;
        let mut fake = FakeConnector::new("composio");
        fake.catalog_items = vec![gmail_item(true)];
        fake.connected_refs = Some(vec!["acct-1".to_string()]);
        fake.reconnect_refs = vec!["dead-1".to_string()];
        let fake = Arc::new(fake);
        let app = mount(&pool, &fx, fake.clone());
        insert_connection(&pool, "r1", Some(&fx.space), Some(&fx.user), None, "gmail", "Recon Personal", "pending", Some("acct-1")).await;

        let (_, view) = post(&app, "user-token", "/rpc/connections/catalog", json!({})).await;
        assert_eq!(status_of(&pool, "r1").await, "connected", "live ref connects: {view}");

        // Blocked app gate: restrict tools to slack only,
        // a fresh pending row must stay pending (M5).
        sqlx::query(
            r#"INSERT INTO space_policies ("spaceId", "restrictTools", "allowedTools", "updatedAt")
               VALUES ($1, true, ARRAY['app:slack'], now())"#,
        )
        .bind(&fx.space)
        .execute(&pool)
        .await
        .unwrap();
        insert_connection(&pool, "r2", Some(&fx.space), Some(&fx.user), None, "gmail", "Blocked Personal", "pending", Some("acct-1")).await;
        let (_, view) = post(&app, "user-token", "/rpc/connections/catalog", json!({})).await;
        assert_eq!(status_of(&pool, "r2").await, "pending", "blocked app stays pending (M5): {view}");

        // Dead ref: A's row errors; B's same-ref row untouched.
        sqlx::query(r#"DELETE FROM space_policies WHERE "spaceId" = $1"#)
            .bind(&fx.space)
            .execute(&pool)
            .await
            .unwrap();
        insert_connection(&pool, "r3", Some(&fx.space), Some(&fx.user), None, "gmail", "Dead Personal", "connected", Some("dead-1")).await;
        insert_connection(&pool, "r4", Some(&fx.space), Some(&fx.other), None, "gmail", "Other Dead", "connected", Some("dead-1")).await;
        let (_, view) = post(&app, "user-token", "/rpc/connections/catalog", json!({})).await;
        assert_eq!(status_of(&pool, "r3").await, "error", "dead ref errors own row: {view}");
        assert_eq!(status_of(&pool, "r4").await, "connected", "other person's same-ref row unchanged: {view}");

        // Search changes nothing.
        insert_connection(&pool, "r5", Some(&fx.space), Some(&fx.user), None, "gmail", "Search Personal", "pending", Some("acct-1")).await;
        let (status, view) = post(
            &app,
            "user-token",
            "/rpc/connections/catalog",
            json!({ "query": "gma" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        assert_eq!(status_of(&pool, "r5").await, "pending", "search changes no row: {view}");
    })
    .await;
}

/// Tools normalization (acceptance 8): duplicate names
/// collapse, readOnly-false sticky, batch/catalog-control
/// skipped in request order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_connection_lists_tools() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "lists_tools").await;
        let mut fake = FakeConnector::new("composio");
        let mut send_ro = FakeConnector::tool("GMAIL_SEND_EMAIL");
        send_ro.read_only = Some(true);
        let mut send_rw = FakeConnector::tool("GMAIL_SEND_EMAIL");
        send_rw.read_only = Some(false);
        let mut control = FakeConnector::tool("COMPOSIO_MANAGE_CONNECTIONS");
        control.route = Some(Box::new(ConnectorRoute {
            connector_id: "composio".to_string(),
            tool_name: "__catalog_search".to_string(),
            resource_id: None,
            resource_revision: None,
            connection_id: None,
            catalog_group: None,
            app_resource_uri: None,
        }));
        fake.tools = vec![
            send_ro,
            send_rw,
            FakeConnector::tool("GMAIL_FETCH_EMAILS"),
            control,
        ];
        insert_connection(&pool, "t1", Some(&fx.space), Some(&fx.user), None, "gmail", "Tools Personal", "connected", Some("acct-1")).await;
        let fake = Arc::new(fake);
        let app = mount(&pool, &fx, fake);
        let (status, view) = post(
            &app,
            "user-token",
            "/rpc/connections/tools",
            json!({ "connectorId": "composio", "provider": "gmail" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{view}");
        let tools = view["json"].as_array().expect("tools array");
        assert_eq!(tools.len(), 2, "dedup plus control skip: {view}");
        assert_eq!(tools[0]["name"], "GMAIL_SEND_EMAIL");
        assert_eq!(tools[0]["readOnly"], false, "readOnly-false sticky: {view}");
        assert_eq!(tools[1]["name"], "GMAIL_FETCH_EMAILS");
        assert_eq!(tools[1]["readOnly"], true);
    })
    .await;
}
