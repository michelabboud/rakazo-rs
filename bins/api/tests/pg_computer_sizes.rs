//! BIL-10 acceptance (computers): the usage page and
//! the size settings (C1–C9). Gated like the other
//! `pg_*` suites: `#[ignore]`d until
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
use rakazo_api::billing_pg::computer_usage::SandboxPricing;
use rakazo_api::billing_pg::{BillingPg, merge_guarded};
use rakazo_contracts::ids::{Actor, Id};

/// A sized provider kind that bills while running.
struct StubSandbox {
    kind: &'static str,
}

impl SandboxPricing for StubSandbox {
    fn kind(&self) -> &str {
        self.kind
    }

    fn bills_while_running(&self, _kind: &str) -> bool {
        true
    }
}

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
        sqlx::query_scalar("SELECT 'computer_sizes_' || replace(gen_random_uuid()::text, '-', '')")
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

/// One organization on the Pro plan (sizes up to large).
async fn seed_pro_org(pool: &PgPool, org: &str, user: &str, email: &str, role: &str) {
    seed_org(pool, org).await;
    seed_user(pool, user, email, true).await;
    seed_member(pool, org, user, role).await;
    seed_space(pool, &format!("space-{org}"), org).await;
    seed_space_member(pool, &format!("space-{org}"), org, user).await;
    sqlx::query(
        r#"INSERT INTO deployment_settings (id, "modelCreditsEnabled", "updatedAt")
           VALUES ('default', true, now())
           ON CONFLICT (id) DO UPDATE SET "modelCreditsEnabled" = true, "updatedAt" = now()"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO billing_accounts
             ("organizationId", "customerId", status, "byokTier", "byokPriceCents",
              "byokInterval", "currentPeriodStartsAt", "currentPeriodEndsAt", "updatedAt")
           VALUES ($1, 'cus_1', 'active', 'pro', 4900, 'month',
                   now() - interval '5 days', now() + interval '25 days', now())"#,
    )
    .bind(org)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_computer(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    kind: &str,
    size: &str,
    scope: &str,
) {
    sqlx::query(
        r#"INSERT INTO computers (id, "spaceId", "userId", kind, size, scope, "scopeKey", "homeKey", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, $1, $1, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(kind)
    .bind(size)
    .bind(scope)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bot(pool: &PgPool, id: &str, space: &str, user: &str, name: &str, computer: &str, archived: bool) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "computerId", "archivedAt", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, 'red', $5, $6, now(), now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(name)
    .bind(computer)
    .bind(archived.then(|| chrono::Utc::now().naive_utc()))
    .execute(pool)
    .await
    .unwrap();
}

fn service(pool: PgPool, sized: bool) -> BillingPg {
    let emu = Arc::new(BillingEmulator::new(BillingEmulatorOptions {
        model_credits: true,
        ..BillingEmulatorOptions::default()
    }));
    let provider: Arc<dyn BillingProvider> = emu;
    let service = BillingPg::new(pool, Some(provider), "https://app.example".to_owned());
    if sized {
        service.with_sandbox(Arc::new(StubSandbox { kind: "boat" }))
    } else {
        service
    }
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

// Case 13 (C1): the usage page names the current
// space's computers, sums the rest, and prices each
// kind and size.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn computer_usage_page() {
    with_database(|pool| async move {
        seed_pro_org(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_org(&pool, "org_2").await;
        seed_space(&pool, "space-org_2", "org_2").await;
        seed_computer(&pool, "comp-team", "space-org_1", "user_1", "boat", "standard", "team").await;
        seed_computer(&pool, "comp-ded", "space-org_1", "user_1", "boat", "large", "dedicated").await;
        seed_computer(&pool, "comp-e2b", "space-org_1", "user_1", "e2b", "standard", "dedicated").await;
        seed_computer(&pool, "comp-other", "space-org_2", "user_1", "boat", "standard", "team").await;
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
               VALUES ('space-org_1b', 'org_1', 'Space 2', now(), false)"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        seed_computer(&pool, "comp-second-space", "space-org_1b", "user_1", "boat", "standard", "team").await;
        seed_bot(&pool, "bot-team", "space-org_1", "user_1", "TeamBot", "comp-team", false).await;
        seed_bot(&pool, "bot-old", "space-org_1", "user_1", "ArchivedBot", "comp-ded", true).await;
        seed_bot(&pool, "bot-ded", "space-org_1", "user_1", "DedicatedBot", "comp-ded", false).await;
        sqlx::query(
            r#"UPDATE computers SET "memberBotId" = 'bot-ded' WHERE id = 'comp-ded'"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        let run = |id: &str, computer: &str, kind: &str, size: Option<&str>, hours: i64, space: &str| {
            let pool = pool.clone();
            let id = id.to_owned();
            let computer = computer.to_owned();
            let kind = kind.to_owned();
            let size = size.map(str::to_owned);
            let space = space.to_owned();
            async move {
                sqlx::query(
                    r#"INSERT INTO computer_runs
                         (id, "computerId", "spaceId", kind, size, "startedAt", "endedAt")
                       VALUES ($1, $2, $3, $4, $5,
                               now() - interval '2 days',
                               now() - interval '2 days' + ($6 || ' hours')::interval)"#,
                )
                .bind(&id)
                .bind(&computer)
                .bind(&space)
                .bind(&kind)
                .bind(size.as_deref())
                .bind(hours.to_string())
                .execute(&pool)
                .await
                .unwrap();
            }
        };
        run("run-team", "comp-team", "boat", Some("standard"), 2, "space-org_1").await;
        run("run-ded", "comp-ded", "boat", Some("large"), 1, "space-org_1").await;
        run("run-e2b", "comp-e2b", "e2b", None, 3, "space-org_1").await;
        run("run-other", "comp-other", "boat", Some("standard"), 5, "space-org_2").await;
        run("run-second", "comp-second-space", "boat", Some("standard"), 5, "space-org_1b").await;

        let svc = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));
        let (status, body) = post_json(
            &app,
            "/rpc/billing/computerUsage",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let usage = &body["json"];
        let computers = usage["computers"].as_array().unwrap();
        assert_eq!(computers.len(), 3);
        // e2b without a size prices at the flat 200k hour:
        // 3h * 200k / 50k shown hour = 12.
        assert_eq!(computers[0]["id"], "comp-e2b");
        assert_eq!(computers[0]["hours"], 12.0);
        let by_id: std::collections::HashMap<&str, &serde_json::Value> = computers
            .iter()
            .map(|computer| (computer["id"].as_str().unwrap(), computer))
            .collect();
        assert_eq!(by_id["comp-team"]["scope"], "team");
        assert_eq!(by_id["comp-team"]["botName"], serde_json::Value::Null);
        assert_eq!(by_id["comp-team"]["hours"], 2.0);
        assert_eq!(by_id["comp-ded"]["scope"], "dedicated");
        assert_eq!(by_id["comp-ded"]["botName"], "DedicatedBot");
        assert_eq!(by_id["comp-ded"]["hours"], 2.0);
        // The second space's computer counts in the
        // allowance but is not named here.
        assert_eq!(usage["otherHours"], 5.0);

        // A member is refused; another organization
        // sees an empty page.
        seed_user(&pool, "member_1", "member@example.test", true).await;
        seed_member(&pool, "org_1", "member_1", "member").await;
        let member_app = app_for(&svc, actor("member_1", "space-org_1", "member@example.test"));
        let (status, _body) = post_json(
            &member_app,
            "/rpc/billing/computerUsage",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        seed_user(&pool, "user_2", "two@example.test", true).await;
        seed_member(&pool, "org_2", "user_2", "owner").await;
        let other_app = app_for(&svc, actor("user_2", "space-org_2", "two@example.test"));
        let (status, body) = post_json(
            &other_app,
            "/rpc/billing/computerUsage",
            serde_json::json!({ "json": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // org_2 sees only its own computer; org_1's
        // runs are not counted.
        let computers = body["json"]["computers"].as_array().unwrap();
        assert_eq!(computers.len(), 1);
        assert_eq!(computers[0]["id"], "comp-other");
        assert_eq!(computers[0]["hours"], 5.0);
    })
    .await;
}

async fn computer_size(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT size FROM computers WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

// Cases 14–16 (C5–C9): concurrent account+space sets,
// another organization's space untouched, read-back.
// Plus the get/set surface (C4, C6, C7, C8).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn size_settings_flow() {
    with_database(|pool| async move {
        seed_pro_org(&pool, "org_1", "user_1", "one@example.test", "owner").await;
        seed_computer(&pool, "comp-1", "space-org_1", "user_1", "boat", "large", "team").await;
        let svc = service(pool.clone(), true);
        let app = app_for(&svc, actor("user_1", "space-org_1", "one@example.test"));

        // C6: a kept size shows, savedSize reads null.
        let (status, body) = post_json(
            &app,
            "/rpc/cloudComputers/size/get",
            serde_json::json!({ "json": { "scope": "account" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["savedSize"], serde_json::Value::Null);
        assert_eq!(body["json"]["size"], "large");
        assert_eq!(body["json"]["available"], serde_json::json!(["standard", "large"]));
        assert_eq!(body["json"]["canManage"], true);

        // C7: account size null is refused.
        let (status, body) = post_json(
            &app,
            "/rpc/cloudComputers/size/set",
            serde_json::json!({ "json": { "scope": "account", "size": null } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Choose a computer size");

        // C7: above the plan is refused.
        let (status, body) = post_json(
            &app,
            "/rpc/cloudComputers/size/set",
            serde_json::json!({ "json": { "scope": "account", "size": "xlarge" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["message"], "Your plan does not include this computer size");

        // Cases 14+16: concurrent account and space
        // sets; computers end at standard, both
        // choices stored, and read back after restart.
        let account_app = app.clone();
        let space_app = app.clone();
        let account_call = tokio::spawn(async move {
            post_json(
                &account_app,
                "/rpc/cloudComputers/size/set",
                serde_json::json!({ "json": { "scope": "account", "size": "large" } }),
            )
            .await
        });
        let space_call = tokio::spawn(async move {
            post_json(
                &space_app,
                "/rpc/cloudComputers/size/set",
                serde_json::json!({ "json": { "scope": "space", "size": "large" } }),
            )
            .await
        });
        let (account_result, space_result) = tokio::join!(account_call, space_call);
        assert_eq!(account_result.unwrap().0, StatusCode::OK);
        assert_eq!(space_result.unwrap().0, StatusCode::OK);
        assert_eq!(computer_size(&pool, "comp-1").await, "standard");
        let user_size: Option<String> =
            sqlx::query_scalar(r#"SELECT "computerSize" FROM "user" WHERE id = 'user_1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(user_size.as_deref(), Some("large"));
        let space_size: Option<String> =
            sqlx::query_scalar(r#"SELECT "computerSize" FROM spaces WHERE id = 'space-org_1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(space_size.as_deref(), Some("large"));

        // Read back through a fresh service (restart).
        let restarted = service(pool.clone(), true);
        let app2 = app_for(&restarted, actor("user_1", "space-org_1", "one@example.test"));
        let (status, body) = post_json(
            &app2,
            "/rpc/cloudComputers/size/get",
            serde_json::json!({ "json": { "scope": "account" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["savedSize"], "large");
        assert_eq!(body["json"]["size"], "large");
        let (status, body) = post_json(
            &app2,
            "/rpc/cloudComputers/size/get",
            serde_json::json!({ "json": { "scope": "space" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["savedSize"], "large");
        assert_eq!(body["json"]["canManage"], true);

        // C8: clearing the space size returns it to
        // the members' own.
        let (status, _body) = post_json(
            &app2,
            "/rpc/cloudComputers/size/set",
            serde_json::json!({ "json": { "scope": "space", "size": null } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let space_size: Option<String> =
            sqlx::query_scalar(r#"SELECT "computerSize" FROM spaces WHERE id = 'space-org_1'"#)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(space_size, None);

        // Case 15: another organization's space is
        // untouched (the actor is not its member).
        seed_org(&pool, "org_2").await;
        seed_space(&pool, "space-org_2", "org_2").await;
        seed_computer(&pool, "comp-2", "space-org_2", "user_1", "boat", "large", "team").await;
        let foreign_app = app_for(&svc, actor("user_1", "space-org_2", "one@example.test"));
        let (status, _body) = post_json(
            &foreign_app,
            "/rpc/cloudComputers/size/set",
            serde_json::json!({ "json": { "scope": "space", "size": "standard" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(computer_size(&pool, "comp-2").await, "large");
        let foreign_space_size: Option<String> = sqlx::query_scalar(
            r#"SELECT "computerSize" FROM spaces WHERE id = 'space-org_2'"#,
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(foreign_space_size, None);

        // C4: without a sized provider, get is null
        // and set is unavailable.
        let plain = service(pool.clone(), false);
        let unsized_app = app_for(&plain, actor("user_1", "space-org_1", "one@example.test"));
        let (status, body) = post_json(
            &unsized_app,
            "/rpc/cloudComputers/size/get",
            serde_json::json!({ "json": { "scope": "account" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"], serde_json::Value::Null);
        let (status, body) = post_json(
            &unsized_app,
            "/rpc/cloudComputers/size/set",
            serde_json::json!({ "json": { "scope": "account", "size": "large" } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["message"], "Computer size settings are unavailable");

        // A member sees a space setting they cannot manage.
        seed_user(&pool, "member_1", "member@example.test", true).await;
        seed_member(&pool, "org_1", "member_1", "member").await;
        let member_app = app_for(&svc, actor("member_1", "space-org_1", "member@example.test"));
        let (status, body) = post_json(
            &member_app,
            "/rpc/cloudComputers/size/get",
            serde_json::json!({ "json": { "scope": "space" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["canManage"], false);
    })
    .await;
}
