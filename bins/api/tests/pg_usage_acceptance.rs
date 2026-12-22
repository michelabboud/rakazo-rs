#![allow(clippy::too_many_arguments)]

//! BIL-4 acceptance over Postgres: `usage/list`,
//! `usage/summary` and `usage/breakdown` put the
//! caller's own customer rows through the null rules
//! (U1-U4), the cross-space window and filters
//! (B1-B10), with signed-out refusal. Day borders are
//! computed in Rust from the member's time zone (B3).

use axum::Extension;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::{DateTime, NaiveDateTime, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use tower::ServiceExt;

use rakazo_api::auth_guard::ActorContext;
use rakazo_api::rpc_usage_pg::router_pg;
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
    let admin = PgPoolOptions::new()
        .connect_with(options.clone())
        .await
        .unwrap();
    let dbname: String =
        sqlx::query_scalar("SELECT 'usage_reads_' || replace(gen_random_uuid()::text, '-', '')")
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

async fn seed_user(pool: &PgPool, id: &str, timezone: &str) {
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "emailVerified", timezone, "updatedAt")
           VALUES ($1, 'Usage User', $2, true, $3, now())"#,
    )
    .bind(id)
    .bind(format!("{id}@example.test"))
    .bind(timezone)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_member(pool: &PgPool, space: &str, user: &str) {
    sqlx::query(
        r#"INSERT INTO organization (id, name, slug, "createdAt")
           VALUES ('org-1', 'Org', 'org-1', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault")
           VALUES ($1, 'org-1', 'Space', now(), false) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1, 'org-1', $2, 'member', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("mem-org-1-{user}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, 'org-1', $3, 'member', now())"#,
    )
    .bind(format!("sm-{space}-{user}"))
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

#[derive(Clone, Default)]
struct UsageSeed {
    bot_id: Option<String>,
    run_id: Option<String>,
    parent_run_id: Option<String>,
    operation_kind: Option<String>,
    funding: Option<String>,
    input: Option<i64>,
    output: Option<i64>,
    total: Option<i64>,
    cost: Option<f64>,
}

async fn seed_usage(
    pool: &PgPool,
    id: &str,
    space: &str,
    user: &str,
    provider: &str,
    model: &str,
    at: NaiveDateTime,
    seed: UsageSeed,
) {
    sqlx::query(
        r#"INSERT INTO usage_records
           (id, "spaceId", "botId", "userId", "runId", "parentRunId", provider, model,
            "inputTokens", "outputTokens", "totalTokens", "costUsd", "operationKind",
            "fundingSource", "createdAt")
           VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)"#,
    )
    .bind(id)
    .bind(space)
    .bind(seed.bot_id.as_deref())
    .bind(user)
    .bind(seed.run_id.as_deref())
    .bind(seed.parent_run_id.as_deref())
    .bind(provider)
    .bind(model)
    .bind(seed.input)
    .bind(seed.output)
    .bind(seed.total)
    .bind(seed.cost)
    .bind(seed.operation_kind.as_deref().unwrap_or("answer"))
    .bind(seed.funding.as_deref().unwrap_or("customer"))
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
            email: "usage@example.test".to_owned(),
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

fn day_at(days_ago: i64, hour: u32) -> NaiveDateTime {
    let now = Utc::now().naive_utc();
    let midnight = now.date().and_hms_opt(0, 0, 0).unwrap();
    midnight - chrono::Duration::days(days_ago) + chrono::Duration::hours(hour as i64)
}

fn full(input: i64, output: i64, total: i64, cost: f64) -> UsageSeed {
    UsageSeed {
        input: Some(input),
        output: Some(output),
        total: Some(total),
        cost: Some(cost),
        ..Default::default()
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn list_caps_at_newest_hundred_own_customer_rows() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        seed_user(&pool, "user-2", "UTC").await;
        seed_member(&pool, "space-1", "user-1").await;
        seed_member(&pool, "space-2", "user-1").await;
        // 105 own rows, then noise that must stay out.
        for index in 0..105 {
            let at = day_at(0, 0) + chrono::Duration::seconds(index * 60);
            seed_usage(
                &pool,
                &format!("row-{index:03}"),
                "space-1",
                "user-1",
                "anthropic",
                "claude",
                at,
                full(1, 1, 2, 0.5),
            )
            .await;
        }
        seed_usage(
            &pool,
            "row-other-user",
            "space-1",
            "user-2",
            "anthropic",
            "claude",
            day_at(0, 23),
            full(9, 9, 18, 9.0),
        )
        .await;
        seed_usage(
            &pool,
            "row-other-space",
            "space-2",
            "user-1",
            "anthropic",
            "claude",
            day_at(0, 23),
            full(9, 9, 18, 9.0),
        )
        .await;
        seed_usage(
            &pool,
            "row-operator",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(0, 23),
            UsageSeed {
                funding: Some("operator".to_owned()),
                ..full(9, 9, 18, 9.0)
            },
        )
        .await;

        let app = app_for(&pool, "user-1", "space-1");
        let (status, body) = post(&app, "/rpc/usage/list", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body["json"].as_array().expect("rows array");
        assert_eq!(rows.len(), 100);
        assert_eq!(rows[0]["id"], json!("row-104"));
        assert_eq!(rows[99]["id"], json!("row-005"));
        assert_eq!(rows[0]["inputTokens"], json!(1));
        assert_eq!(rows[0]["totalTokens"], json!(2));
        assert_eq!(rows[0]["costUsd"], json!(0.5));
        assert!(rows[0]["createdAt"].as_str().unwrap().ends_with('Z'));
        // Every contract field present; unknowns null.
        for key in ["cacheReadTokens", "reasoningTokens", "callId", "agentId"] {
            assert!(
                rows[0].get(key).is_some_and(|v| v.is_null()),
                "{key} must be present null"
            );
        }
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn summary_null_rules_and_run_dedupe() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        seed_member(&pool, "space-1", "user-1").await;
        let app = app_for(&pool, "user-1", "space-1");

        // No rows: exact zeros.
        let (status, body) = post(&app, "/rpc/usage/summary", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["inputTokens"], json!(0));
        assert_eq!(body["json"]["totalTokens"], json!(0));
        assert_eq!(body["json"]["costUsd"], json!(0));
        assert_eq!(body["json"]["runs"], json!(0));
        assert_eq!(body["json"]["models"], json!([]));

        // One row missing its total, one image without cost,
        // plus dedupe: two children of one parent + one solo.
        seed_usage(
            &pool,
            "s-1",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(0, 1),
            UsageSeed {
                run_id: Some("run-a".to_owned()),
                parent_run_id: Some("run-parent".to_owned()),
                input: Some(10),
                output: Some(5),
                total: None,
                cost: Some(1.5),
                ..Default::default()
            },
        )
        .await;
        seed_usage(
            &pool,
            "s-2",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(0, 2),
            UsageSeed {
                run_id: Some("run-b".to_owned()),
                parent_run_id: Some("run-parent".to_owned()),
                ..full(20, 5, 25, 2.5)
            },
        )
        .await;
        seed_usage(
            &pool,
            "s-3",
            "space-1",
            "user-1",
            "openai",
            "gpt-image",
            day_at(0, 3),
            UsageSeed {
                run_id: Some("run-c".to_owned()),
                operation_kind: Some("image".to_owned()),
                ..Default::default()
            },
        )
        .await;

        let (status, body) = post(&app, "/rpc/usage/summary", json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let summary = &body["json"];
        // Total unknown because s-1 lacks it; cost known
        // because the image's missing cost is excused.
        assert_eq!(summary["totalTokens"], Value::Null);
        assert_eq!(summary["costUsd"].as_f64(), Some(4.0));
        assert_eq!(summary["inputTokens"], json!(30));
        assert_eq!(summary["modelCalls"], json!(3));
        assert_eq!(summary["runs"], json!(2));
        let models = summary["models"].as_array().expect("models");
        assert_eq!(models.len(), 2);
        let claude = models
            .iter()
            .find(|m| m["provider"] == "anthropic")
            .expect("claude model");
        assert!(
            claude["totalTokens"].is_null(),
            "models carry the null key: {claude}"
        );
        assert_eq!(claude["costUsd"].as_f64(), Some(4.0));
        let image = models
            .iter()
            .find(|m| m["provider"] == "openai")
            .expect("image model");
        assert!(image["totalTokens"].is_null());
        assert!(image["costUsd"].is_null());
        assert_eq!(image["modelCalls"], json!(1));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn breakdown_windows_filters_and_former_member_space() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        seed_member(&pool, "space-1", "user-1").await;
        seed_member(&pool, "space-2", "user-1").await;
        seed_usage(
            &pool,
            "b-1",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(2, 10),
            UsageSeed {
                bot_id: Some("bot-1".to_owned()),
                ..full(10, 10, 20, 1.0)
            },
        )
        .await;
        seed_usage(
            &pool,
            "b-2",
            "space-2",
            "user-1",
            "openai",
            "gpt",
            day_at(1, 10),
            UsageSeed {
                bot_id: Some("bot-2".to_owned()),
                ..full(30, 10, 40, 2.0)
            },
        )
        .await;
        seed_usage(
            &pool,
            "b-old",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(40, 10),
            full(99, 99, 198, 9.0),
        )
        .await;

        let app = app_for(&pool, "user-1", "space-1");
        let (status, body) = post(&app, "/rpc/usage/breakdown", json!({ "range": "7d" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer = &body["json"];
        assert_eq!(answer["range"], json!("7d"));
        assert_eq!(answer["totals"]["modelCalls"], json!(2));
        assert_eq!(answer["totals"]["totalTokens"], json!(60));
        assert_eq!(answer["totals"]["costUsd"].as_f64(), Some(3.0));
        assert_eq!(answer["totals"]["tokensPartial"], json!(false));
        assert_eq!(answer["totals"]["unpricedCalls"], json!(0));
        assert_eq!(answer["overTime"].as_array().unwrap().len(), 7);
        // Model options ignore filters but obey the window.
        assert_eq!(answer["modelOptions"].as_array().unwrap().len(), 2);

        // One space only.
        let (status, body) = post(
            &app,
            "/rpc/usage/breakdown",
            json!({ "range": "7d", "spaceId": "space-2" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["totals"]["modelCalls"], json!(1));
        assert_eq!(body["json"]["totals"]["totalTokens"], json!(40));

        // A space the caller is not a member of: the empty
        // answer, not an error.
        seed_usage(
            &pool,
            "b-3",
            "space-3",
            "user-1",
            "anthropic",
            "claude",
            day_at(0, 9),
            full(5, 5, 10, 1.0),
        )
        .await;
        let (status, body) = post(
            &app,
            "/rpc/usage/breakdown",
            json!({ "range": "7d", "spaceId": "space-3" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["json"]["totals"],
            json!({
                "runs": 0, "modelCalls": 0, "inputTokens": 0, "outputTokens": 0,
                "totalTokens": 0, "costUsd": 0
            })
        );
        assert_eq!(body["json"]["overTime"], json!([]));

        // Deterministic on repeat (acceptance 11).
        let (status2, body2) = post(&app, "/rpc/usage/breakdown", json!({ "range": "7d" })).await;
        assert_eq!(status2, StatusCode::OK);
        let (status3, body3) = post(&app, "/rpc/usage/breakdown", json!({ "range": "7d" })).await;
        assert_eq!(status3, StatusCode::OK);
        assert_eq!(body2, body3);
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn breakdown_timezone_and_month_switch() {
    with_database(|pool| async move {
        // Auckland: an 11:30 UTC row in November is already
        // the next local day (NZDT, UTC+13).
        seed_user(&pool, "user-1", "Pacific/Auckland").await;
        seed_member(&pool, "space-1", "user-1").await;
        let fixed = |text: &str| -> NaiveDateTime {
            DateTime::parse_from_rfc3339(text).unwrap().naive_utc()
        };
        seed_usage(
            &pool,
            "tz-1",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            fixed("2026-09-26T11:30:00Z"),
            full(1, 1, 2, 0.1),
        )
        .await;
        seed_usage(
            &pool,
            "tz-2",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            fixed("2026-09-27T11:30:00Z"),
            full(1, 1, 2, 0.1),
        )
        .await;

        let app = app_for(&pool, "user-1", "space-1");
        let (status, body) = post(&app, "/rpc/usage/breakdown", json!({ "range": "all" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer = &body["json"];
        // The window spans past 60 days: monthly points, and
        // both September rows (either side of the DST change)
        // land in the September point.
        assert_eq!(answer["overTimeUnit"], json!("month"), "{answer}");
        let september = answer["overTime"]
            .as_array()
            .unwrap()
            .iter()
            .find(|point| point["date"] == "2026-09-01")
            .expect("september point");
        assert_eq!(september["modelCalls"], json!(2));

        // 61 days back switches to months; 60 stays days (UTC user).
        seed_user(&pool, "user-2", "UTC").await;
        seed_member(&pool, "space-1", "user-2").await;
        seed_usage(
            &pool,
            "m-1",
            "space-1",
            "user-2",
            "anthropic",
            "claude",
            day_at(61, 12),
            full(1, 1, 2, 0.1),
        )
        .await;
        seed_usage(
            &pool,
            "m-2",
            "space-1",
            "user-2",
            "anthropic",
            "claude",
            day_at(0, 0),
            full(1, 1, 2, 0.1),
        )
        .await;
        let app2 = app_for(&pool, "user-2", "space-1");
        let (status, body) = post(&app2, "/rpc/usage/breakdown", json!({ "range": "all" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["overTimeUnit"], json!("month"));
        let points = body["json"]["overTime"].as_array().unwrap();
        assert!(points.len() >= 2);
        assert_eq!(points[0]["modelCalls"], json!(1));
        assert_eq!(points[points.len() - 1]["modelCalls"], json!(1));
        assert!(points[1]["modelCalls"] == json!(0), "quiet months are zeros");

        seed_user(&pool, "user-3", "UTC").await;
        seed_member(&pool, "space-1", "user-3").await;
        seed_usage(
            &pool,
            "d-1",
            "space-1",
            "user-3",
            "anthropic",
            "claude",
            day_at(60, 12),
            full(1, 1, 2, 0.1),
        )
        .await;
        seed_usage(
            &pool,
            "d-2",
            "space-1",
            "user-3",
            "anthropic",
            "claude",
            day_at(0, 0),
            full(1, 1, 2, 0.1),
        )
        .await;
        let app3 = app_for(&pool, "user-3", "space-1");
        let (status, body) = post(&app3, "/rpc/usage/breakdown", json!({ "range": "all" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["json"]["overTimeUnit"], json!("day"));
        let points = body["json"]["overTime"].as_array().unwrap();
        assert_eq!(points.len(), 61);
        assert_eq!(points[0]["modelCalls"], json!(1));
        assert_eq!(points[1]["modelCalls"], json!(0));
        assert_eq!(points[60]["modelCalls"], json!(1));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn breakdown_filters_bots_and_routine_chain() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        seed_member(&pool, "space-1", "user-1").await;
        sqlx::query(
            r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "createdAt", "updatedAt")
               VALUES ('bot-1', 'space-1', 'user-1', 'Alpha', '#888888', now(), now())"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO bot_deletions (id, "spaceId", name, "deletedByUserId", "memoriesPreserved", "deletedAt")
               VALUES ('bot-gone', 'space-1', 'Ghost Bot', 'user-1', true, now())"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", name, "userId", "botId", prompt, crons, "createdAt", "updatedAt")
               VALUES ('routine-1', 'space-1', 'Morning', 'user-1', 'bot-1', 'do things', ARRAY['0 9 * * *'], now(), now())"#,
        ).execute(&pool).await.unwrap();
        // Chain: grandchild usage run delegates twice to the
        // routine run.
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
               VALUES ('thread-1', 'space-1', 'user-1', 'bot-1', now())"#,
        ).execute(&pool).await.unwrap();
        for (index, (id, routine, delegated)) in [
            ("run-root", Some("routine-1"), None),
            ("run-mid", None, Some("run-root")),
            ("run-leaf", None, Some("run-mid")),
        ].into_iter().enumerate() {
            sqlx::query(
                r#"INSERT INTO messages (id, "threadId", seq, role, "botId", blocks, "createdAt")
                   VALUES ($1, 'thread-1', $2, 'user', 'bot-1', '[]'::jsonb, now())"#,
            )
            .bind(format!("msg-{id}"))
            .bind(51 + index as i64)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ($1, 'space-1', 'bot-1', 'thread-1', 'user-1', 'work', 'running', now(), now())"#,
            )
            .bind(format!("task-{id}"))
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"INSERT INTO runs (id, "spaceId", "userId", "botId", "threadId", "taskId", trigger, "sourceMessageId", "leaseOwner", "leaseFence", "routineId", "delegatedFromRunId", status, "createdAt", "updatedAt")
                   VALUES ($1, 'space-1', 'user-1', 'bot-1', 'thread-1', $2, 'routine', $4, 'worker-test', 7, $3, $5, 'completed', now(), now())"#,
            )
            .bind(id)
            .bind(format!("task-{id}"))
            .bind(routine)
            .bind(format!("msg-{id}"))
            .bind(delegated)
            .execute(&pool)
            .await
            .unwrap();
        }
        seed_usage(&pool, "r-1", "space-1", "user-1", "anthropic", "claude", day_at(1, 10), UsageSeed { bot_id: Some("bot-1".to_owned()), run_id: Some("run-leaf".to_owned()), ..full(10, 5, 15, 1.0) }).await;
        seed_usage(&pool, "r-2", "space-1", "user-1", "openai", "gpt", day_at(1, 11), UsageSeed { bot_id: Some("bot-gone".to_owned()), run_id: Some("run-other".to_owned()), ..full(3, 3, 6, 4.0) }).await;
        seed_usage(&pool, "r-3", "space-1", "user-1", "anthropic", "claude", day_at(1, 12), UsageSeed { bot_id: Some("bot-1".to_owned()), run_id: Some("run-gone".to_owned()), ..full(1, 1, 2, 0.5) }).await;

        // run-gone has no runs row: it lands in the null entry.
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, "botId", blocks, "createdAt")
               VALUES ('msg-gone', 'thread-1', 59, 'user', 'bot-1', '[]'::jsonb, now())"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "createdAt", "isDefault") VALUES ('space-2', 'org-1', 'Space 2', now(), false) ON CONFLICT (id) DO NOTHING"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO routines (id, "spaceId", name, "userId", "botId", prompt, crons, "createdAt", "updatedAt")
               VALUES ('routine-deleted', 'space-2', 'Elsewhere', 'user-1', 'bot-1', 'x', ARRAY['0 9 * * *'], now(), now())"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "createdAt", "updatedAt") VALUES ('task-gone', 'space-1', 'bot-1', 'thread-1', 'user-1', 'work', 'running', now(), now())"#,
        ).execute(&pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO runs (id, "spaceId", "userId", "botId", "threadId", "taskId", trigger, "sourceMessageId", "leaseOwner", "leaseFence", "routineId", status, "createdAt", "updatedAt")
               VALUES ('run-gone', 'space-1', 'user-1', 'bot-1', 'thread-1', 'task-gone', 'routine', 'msg-gone', 'worker-test', 7, 'routine-deleted', 'completed', now(), now())"#,
        ).execute(&pool).await.unwrap();

        let app = app_for(&pool, "user-1", "space-1");
        // Provider filter must not shrink bots/modelOptions.
        let (status, body) = post(&app, "/rpc/usage/breakdown", json!({ "range": "7d", "provider": "anthropic" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let answer = &body["json"];
        assert_eq!(answer["totals"]["modelCalls"], json!(2));
        let options = answer["modelOptions"].as_array().unwrap();
        assert_eq!(options.len(), 2, "modelOptions ignore the provider filter: {answer}");
        let bots = answer["bots"].as_array().unwrap();
        assert_eq!(bots.len(), 2, "bots ignore the provider filter: {answer}");
        let ghost = bots.iter().find(|b| b["id"] == "bot-gone").expect("deleted bot listed");
        assert_eq!(ghost["name"], json!("Ghost Bot"));
        assert_eq!(ghost["deleted"], json!(true));
        let alpha = bots.iter().find(|b| b["id"] == "bot-1").expect("alpha listed");
        assert_eq!(alpha["deleted"], json!(false));

        let routines = answer["routines"].as_array().unwrap();
        assert_eq!(routines.len(), 2, "{routines:?}");
        assert_eq!(routines[0]["id"], json!("routine-1"));
        assert_eq!(routines[0]["name"], json!("Morning"));
        assert_eq!(routines[0]["botName"], json!("Alpha"));
        assert_eq!(routines[0]["runs"], json!(1));
        assert_eq!(routines[0]["totalTokens"], json!(15));
        assert!(routines[1]["id"].is_null(), "unknown routine is last: {routines:?}");
        assert!(routines[1]["name"].is_null());
    }).await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn breakdown_partial_total_sums_known_rows() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        seed_member(&pool, "space-1", "user-1").await;
        seed_usage(
            &pool,
            "p-1",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(1, 10),
            full(10, 10, 20, 1.0),
        )
        .await;
        seed_usage(
            &pool,
            "p-2",
            "space-1",
            "user-1",
            "anthropic",
            "claude",
            day_at(1, 11),
            UsageSeed {
                input: Some(5),
                output: Some(5),
                total: None,
                cost: Some(2.0),
                ..Default::default()
            },
        )
        .await;

        let app = app_for(&pool, "user-1", "space-1");
        let (status, body) = post(&app, "/rpc/usage/breakdown", json!({ "range": "7d" })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let totals = &body["json"]["totals"];
        assert_eq!(totals["tokensPartial"], json!(true));
        assert_eq!(totals["totalTokens"], json!(20));
        assert_eq!(totals["inputTokens"], json!(15));
        assert_eq!(totals["costUsd"].as_f64(), Some(3.0));
        assert_eq!(totals["unpricedCalls"], json!(0));
    })
    .await;
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn signed_out_is_refused() {
    with_database(|pool| async move {
        seed_user(&pool, "user-1", "UTC").await;
        let app = router_pg(pool.clone());
        for path in [
            "/rpc/usage/list",
            "/rpc/usage/summary",
            "/rpc/usage/breakdown",
        ] {
            let (status, _) = post(&app, path, json!({})).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
    })
    .await;
}
