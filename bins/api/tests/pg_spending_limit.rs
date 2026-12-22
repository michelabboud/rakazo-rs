#![allow(clippy::too_many_arguments)]

//! BIL-15 acceptance (procedure half): set, get and
//! payments over Postgres — persistence across a
//! restart, the none-period restart rule, person
//! isolation, validation, and the 50-row cap.

use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{Duration, NaiveDateTime, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use rakazo_api::auth_guard::ActorContext;
use rakazo_api::spending_pg::router_pg;
use rakazo_contracts::ids::{Actor, Id};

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
        sqlx::query_scalar("SELECT 'spending_api_' || replace(gen_random_uuid()::text, '-', '')")
            .fetch_one(&admin)
            .await
            .unwrap();
    sqlx::query(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{dbname}\"")))
        .execute(&admin)
        .await
        .unwrap();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_lazy_with(options.database(&dbname).options([("TimeZone", "UTC")]));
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

async fn seed_user(pool: &PgPool, id: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Spending User', $2, true, 'UTC', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_space_member_bot(pool: &PgPool, tag: &str, user: &str) -> (String, String) {
    let space = format!("space_{tag}_{}", nonce());
    let bot = format!("bot_{tag}_{}", nonce());
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt")
           VALUES ('org-spending-api', 'Org', 'org-spending-api', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, 'org-spending-api', 'Space', now(), false) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, 'org-spending-api', $2, 'member', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("mem-{user}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, 'org-spending-api', $3, 'member', now())"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(&space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'Botty', 'blue', now(), now())"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    (space, bot)
}

async fn seed_payment(
    pool: &PgPool,
    id: &str,
    user: &str,
    space: &str,
    bot: &str,
    amount: i64,
    at: NaiveDateTime,
) {
    sqlx::query(
        r#"INSERT INTO payments (id, "operationKey", "userId", "spaceId", "botId", "threadId", site, amount, currency, "createdAt")
           VALUES ($1, $2, $3, $4, $5, 'thread-1', 'shop.example', $6, 'usd', $7)"#,
    )
    .bind(id)
    .bind(format!("op-{id}"))
    .bind(user)
    .bind(space)
    .bind(bot)
    .bind(amount as i32)
    .bind(at)
    .execute(pool)
    .await
    .unwrap();
}

fn app_for(pool: &PgPool, user: &str, space: &str) -> Router {
    let ctx = ActorContext {
        actor: Actor {
            user_id: Id::new(user).unwrap(),
            space_id: Id::new(space).unwrap(),
            email: "spending@example.test".to_owned(),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".to_owned()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    };
    router_pg(pool.clone()).layer(Extension(ctx))
}

async fn post(app: &Router, path: &str, input: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({ "json": input })).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn set_get_restart_and_period_restart() {
    let _url = test_url();
    with_database(|pool| async move {
        let user = format!("u_api_{}", nonce());
        seed_user(&pool, &user).await;
        let (space, bot) = seed_space_member_bot(&pool, "api", &user).await;
        let app = app_for(&pool, &user, &space);

        // Test 12: set, get, restart (fresh router on
        // the same pool), get again.
        let (status, body) = post(
            &app,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 1000, "currency": "usd", "period": "day" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["limit"]["amount"], 1000, "{body}");
        let app2 = app_for(&pool, &user, &space);
        let (status, body) = post(&app2, "/rpc/spendingLimit/get", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["limit"]["amount"], 1000, "{body}");
        assert_eq!(body["json"]["shown"], true, "{body}");

        // Test 13: switching to `none` restarts the
        // count; switching away and back restarts
        // again; changing only the amount does not.
        let an_hour_ago = (Utc::now() - Duration::hours(1)).naive_utc();
        seed_payment(&pool, "pay-old", &user, &space, &bot, 40, an_hour_ago).await;
        let (status, body) = post(
            &app,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 1000, "currency": "usd", "period": "none" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["spent"], 0, "{body}");
        let (_, body) = post(
            &app,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 1000, "currency": "usd", "period": "month" } }),
        )
        .await;
        assert_eq!(body["json"]["spent"], 40, "{body}");
        let (_, body) = post(
            &app,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 1000, "currency": "usd", "period": "none" } }),
        )
        .await;
        assert_eq!(body["json"]["spent"], 0, "{body}");
        seed_payment(&pool, "pay-new", &user, &space, &bot, 5, Utc::now().naive_utc()).await;
        let (_, body) = post(&app, "/rpc/spendingLimit/get", json!({})).await;
        assert_eq!(body["json"]["spent"], 5, "{body}");
        let (_, body) = post(
            &app,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 2000, "currency": "usd", "period": "none" } }),
        )
        .await;
        assert_eq!(body["json"]["spent"], 5, "{body}");
        assert_eq!(body["json"]["limit"]["amount"], 2000, "{body}");

        // Removing the limit: spent reads 0.
        let (_, body) = post(&app, "/rpc/spendingLimit/set", json!({ "limit": null })).await;
        assert_eq!(body["json"]["limit"], Value::Null, "{body}");
        assert_eq!(body["json"]["spent"], 0, "{body}");
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn isolation_former_member_validation_and_cap() {
    let _url = test_url();
    with_database(|pool| async move {
        let user_a = format!("u_a_{}", nonce());
        let user_b = format!("u_b_{}", nonce());
        seed_user(&pool, &user_a).await;
        seed_user(&pool, &user_b).await;
        let (space, bot) = seed_space_member_bot(&pool, "iso", &user_a).await;
        let app_a = app_for(&pool, &user_a, &space);
        let app_b = app_for(&pool, &user_b, &space);

        post(
            &app_a,
            "/rpc/spendingLimit/set",
            json!({ "limit": { "amount": 500, "currency": "eur", "period": "week" } }),
        )
        .await;
        seed_payment(&pool, "pay-a", &user_a, &space, &bot, 12, Utc::now().naive_utc()).await;

        // Test 14: the other person sees none of it.
        let (status, body) = post(&app_b, "/rpc/spendingLimit/get", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["limit"], Value::Null, "{body}");
        assert_eq!(body["json"]["spent"], 0, "{body}");
        let (_, body) = post(&app_b, "/rpc/spendingLimit/payments", json!({})).await;
        assert_eq!(body["json"], json!([]), "{body}");

        // Own payments name the bot while a member.
        let (_, body) = post(&app_a, "/rpc/spendingLimit/payments", json!({})).await;
        assert_eq!(body["json"][0]["botName"], "Botty", "{body}");
        assert_eq!(body["json"][0]["amount"], 12, "{body}");

        // A former member still sees the payments, the
        // bot unnamed.
        sqlx::query(r#"DELETE FROM space_members WHERE "userId" = $1"#)
            .bind(&user_a)
            .execute(&pool)
            .await
            .unwrap();
        let (_, body) = post(&app_a, "/rpc/spendingLimit/payments", json!({})).await;
        assert_eq!(body["json"][0]["botName"], Value::Null, "{body}");

        // Signed out: UNAUTHORIZED.
        let anon = router_pg(pool.clone());
        let (status, body) = post(&anon, "/rpc/spendingLimit/get", json!({})).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["code"], "UNAUTHORIZED", "{body}");

        // Test 15: validation.
        for bad in [
            json!({ "limit": { "amount": 0, "currency": "usd", "period": "day" } }),
            json!({ "limit": { "amount": 100000001, "currency": "usd", "period": "day" } }),
            json!({ "limit": { "amount": 1.5, "currency": "usd", "period": "day" } }),
            json!({ "limit": { "amount": 10, "currency": "jpy", "period": "day" } }),
            json!({ "limit": { "amount": 10, "currency": "usd", "period": "day", "x": 1 } }),
            json!({ "limit": { "amount": 10, "currency": "usd", "period": "day" }, "x": 1 }),
        ] {
            let (status, body) = post(&app_a, "/rpc/spendingLimit/set", bad.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
            let message = body["message"].as_str().unwrap_or("");
            assert!(
                message.contains("spendingLimit.set input is invalid"),
                "{bad}: {body}"
            );
        }

        // Test 16: more than 50 payments come back as
        // the newest 50, id descending within a second.
        let base = Utc::now().naive_utc();
        for i in 0..55 {
            let at = base + Duration::seconds(i);
            seed_payment(&pool, &format!("pay-{i:02}"), &user_b, &space, &bot, 1, at).await;
        }
        // Two rows share the newest second: id breaks the tie.
        seed_payment(&pool, "pay-zz", &user_b, &space, &bot, 1, base + Duration::seconds(54)).await;
        let (_, body) = post(&app_b, "/rpc/spendingLimit/payments", json!({})).await;
        let rows = body["json"].as_array().unwrap();
        assert_eq!(rows.len(), 50, "{body:.200}");
        assert_eq!(rows[0]["id"], "pay-zz", "{body:.200}");
        assert_eq!(rows[1]["id"], "pay-54", "{body:.200}");
    })
    .await;
}
