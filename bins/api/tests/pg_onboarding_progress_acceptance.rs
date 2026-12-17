//! ACC-9 gated PG acceptance over HTTP: the checklist matrix and
//! grants, the survey row, timing, me fields, screen validation.
//! (Collector-fed paths live in the lib tests.)

use serde_json::{Value, json};
use sqlx::PgPool;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-onboarding-progress-secret!!";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", "test-encryption-key-for-progress-tests"),
];

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

/// SAFETY: gated tests own the process env.
unsafe fn set_billing(on: bool) {
    if on {
        unsafe {
            std::env::set_var("STRIPE_SECRET_KEY", "sk_test_dummy");
            std::env::set_var("STRIPE_WEBHOOK_SECRET", "whsec_dummy");
        }
    } else {
        unsafe {
            std::env::remove_var("STRIPE_SECRET_KEY");
            std::env::remove_var("STRIPE_WEBHOOK_SECRET");
            std::env::remove_var("BILLING_EMULATOR");
        }
    }
}

async fn serve(url: &str, pool: &PgPool) -> String {
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: None,
        paired_computers: None,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> (String, String) {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({ "email": email, "password": "correct horse battery", "name": "Progress User" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    (
        body["user"]["id"].as_str().unwrap().to_owned(),
        format!(
            "better-auth.session_token={}",
            body["token"].as_str().unwrap()
        ),
    )
}

async fn space_of(pool: &PgPool, user_id: &str) -> String {
    sqlx::query_scalar(
        r#"SELECT "spaceId" FROM space_members WHERE "userId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(user_id)
    .fetch_one(pool)
    .await
    .expect("sign-up space")
}

async fn org_of(pool: &PgPool, space_id: &str) -> String {
    sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(space_id)
        .fetch_one(pool)
        .await
        .expect("space org")
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> reqwest::Response {
    client
        .post(format!("{base}/rpc/{procedure}"))
        .header("cookie", cookie)
        .header("x-rakazo-space-id", space)
        .json(&json!({ "json": input }))
        .send()
        .await
        .unwrap()
}

async fn rpc_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> Value {
    let res = rpc(client, base, cookie, space, procedure, input).await;
    let status = res.status();
    let text = res.text().await.unwrap();
    assert_eq!(status, 200, "{procedure} over PG: {text}");
    serde_json::from_str::<Value>(&text).unwrap()["json"].clone()
}

async fn rpc_status(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: &str,
    procedure: &str,
    input: Value,
) -> u16 {
    rpc(client, base, cookie, space, procedure, input)
        .await
        .status()
        .as_u16()
}

/// The signup space as the checklist's eligible default, deterministically.
async fn make_default(pool: &PgPool, space: &str, user: &str) {
    sqlx::query(r#"UPDATE spaces SET "isDefault" = true, "createdByUserId" = $2 WHERE id = $1"#)
        .bind(space)
        .bind(user)
        .execute(pool)
        .await
        .unwrap();
}

async fn seed_billing_row(pool: &PgPool, org: &str, status: &str, cancel: bool) {
    sqlx::query(
        r#"INSERT INTO billing_accounts ("organizationId", "customerId", status, "cancelAtPeriodEnd", "createdAt", "updatedAt")
           VALUES ($1, $4, $2, $3, now(), now())"#,
    )
    .bind(org)
    .bind(status)
    .bind(cancel)
    .bind(format!("cus_{org}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_bot(pool: &PgPool, space: &str, user: &str, id: &str) {
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1, $2, $3, $1, 'blue', now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "createdAt")
           VALUES ($4, $2, $1, $3, now())"#,
    )
    .bind(id)
    .bind(space)
    .bind(user)
    .bind(format!("thread-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_all_acts(pool: &PgPool, space: &str, user: &str, tag: &str) {
    let bot = format!("bot-{tag}");
    seed_bot(pool, space, user, &bot).await;
    seed_bot(pool, space, user, &format!("bot2-{tag}")).await;
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
           VALUES ($1, $2, 0, 'user', '[{"kind":"text","text":"hi"}]'::jsonb, $3, now())"#,
    )
    .bind(format!("msg-{tag}"))
    .bind(format!("thread-{bot}"))
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO connections (id, "spaceId", "userId", provider, "displayName", status, "connectorId", "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'slack', 'Slack', 'connected', 'managed-x', now(), now())"#,
    )
    .bind(format!("conn-{tag}"))
    .bind(space)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, "updatedAt", crons)
           VALUES ($1, $2, $3, $4, 'R', 'p', now(), '{}')"#,
    )
    .bind(format!("routine-{tag}"))
    .bind(space)
    .bind(&bot)
    .bind(user)
    .execute(pool)
    .await
    .unwrap();
}

/// Test 1 (L1-L3): the eligibility and billing matrix.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_checklist_matrix() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(true);
        std::env::remove_var("ANALYTICS_PROVIDER");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();

        // (a) No billing row: acts complete, credits stay off.
        let (a, cookie_a) = signup(&client, &base, &format!("onb-mx-a-{run}@example.com")).await;
        let space_a = space_of(&pool, &a).await;
        make_default(&pool, &space_a, &a).await;
        seed_all_acts(&pool, &space_a, &a, "a").await;
        let out = rpc_ok(&client, &base, &cookie_a, &space_a, "onboarding/checklist", json!({})).await;
        assert_eq!(out["eligible"], true);
        assert_eq!(out["creditsEnabled"], false, "no billing row");
        assert_eq!(out["totalRewardCents"], 0);
        assert_eq!(out["earnedRewardCents"], 0);
        assert_eq!(out["steps"][0]["completed"], true, "first_message done");
        assert_eq!(out["steps"][0]["rewardCents"], 0);

        // (b) Past due: credits off.
        let (b, cookie_b) = signup(&client, &base, &format!("onb-mx-b-{run}@example.com")).await;
        let space_b = space_of(&pool, &b).await;
        let org_b = org_of(&pool, &space_b).await;
        make_default(&pool, &space_b, &b).await;
        seed_billing_row(&pool, &org_b, "past_due", false).await;
        let out = rpc_ok(&client, &base, &cookie_b, &space_b, "onboarding/checklist", json!({})).await;
        assert_eq!(out["eligible"], true);
        assert_eq!(out["creditsEnabled"], false, "past due");

        // (c) Active but cancelling: credits off.
        let (c, cookie_c) = signup(&client, &base, &format!("onb-mx-c-{run}@example.com")).await;
        let space_c = space_of(&pool, &c).await;
        let org_c = org_of(&pool, &space_c).await;
        make_default(&pool, &space_c, &c).await;
        seed_billing_row(&pool, &org_c, "active", true).await;
        let out = rpc_ok(&client, &base, &cookie_c, &space_c, "onboarding/checklist", json!({})).await;
        assert_eq!(out["creditsEnabled"], false, "cancelling");

        // (d) Trialing: credits on, all acts earned.
        let (d, cookie_d) = signup(&client, &base, &format!("onb-mx-d-{run}@example.com")).await;
        let space_d = space_of(&pool, &d).await;
        let org_d = org_of(&pool, &space_d).await;
        make_default(&pool, &space_d, &d).await;
        seed_billing_row(&pool, &org_d, "trialing", false).await;
        seed_all_acts(&pool, &space_d, &d, "d").await;
        let out = rpc_ok(&client, &base, &cookie_d, &space_d, "onboarding/checklist", json!({})).await;
        assert_eq!(out["creditsEnabled"], true, "trialing");
        assert_eq!(out["totalRewardCents"], 800);
        assert_eq!(out["earnedRewardCents"], 800);
        assert_eq!(out["steps"].as_array().unwrap().len(), 4);
        assert!(out["steps"].as_array().unwrap().iter().all(|s| s["completed"] == true));

        // (e) Old account: ineligible, no steps.
        let (e, cookie_e) = signup(&client, &base, &format!("onb-mx-e-{run}@example.com")).await;
        let space_e = space_of(&pool, &e).await;
        make_default(&pool, &space_e, &e).await;
        sqlx::query(r#"UPDATE "user" SET "createdAt" = now() - interval '31 days' WHERE id = $1"#)
            .bind(&e)
            .execute(&pool)
            .await
            .unwrap();
        seed_all_acts(&pool, &space_e, &e, "e").await;
        let out = rpc_ok(&client, &base, &cookie_e, &space_e, "onboarding/checklist", json!({})).await;
        assert_eq!(out["eligible"], false);
        assert_eq!(out["steps"], json!([]));

        // (f) Non-default space: ineligible.
        let (f, cookie_f) = signup(&client, &base, &format!("onb-mx-f-{run}@example.com")).await;
        let space_f = space_of(&pool, &f).await;
        let org_f = org_of(&pool, &space_f).await;
        let team = format!("space-team-{run}");
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "isDefault", "createdByUserId", "createdAt")
               VALUES ($1, $2, 'Team', false, $3, now())"#,
        )
        .bind(&team)
        .bind(&org_f)
        .bind(&f)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
               VALUES ($1, $2, $3, $4, 'owner', now()) ON CONFLICT DO NOTHING"#,
        )
        .bind(format!("sm-{run}"))
        .bind(&team)
        .bind(&org_f)
        .bind(&f)
        .execute(&pool)
        .await
        .unwrap();
        let out = rpc_ok(&client, &base, &cookie_f, &team, "onboarding/checklist", json!({})).await;
        assert_eq!(out["eligible"], false, "team space");
        assert_eq!(out["steps"], json!([]));

        // (g) Not the space's creator: ineligible.
        let (g, cookie_g) = signup(&client, &base, &format!("onb-mx-g-{run}@example.com")).await;
        let space_g = space_of(&pool, &g).await;
        sqlx::query(r#"UPDATE spaces SET "isDefault" = true, "createdByUserId" = $2 WHERE id = $1"#)
            .bind(&space_g)
            .bind(&a)
            .execute(&pool)
            .await
            .unwrap();
        let out = rpc_ok(&client, &base, &cookie_g, &space_g, "onboarding/checklist", json!({})).await;
        assert_eq!(out["eligible"], false, "not the creator");
    })
    .await;
}

/// Test 2 (L4-L6): grants land once — repeat and concurrent reads
/// keep one entry per step and one balance growth.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_checklist_grants_once() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(true);
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) = signup(&client, &base, &format!("onb-grant-{run}@example.com")).await;
        let space = space_of(&pool, &u).await;
        let org = org_of(&pool, &space).await;
        make_default(&pool, &space, &u).await;
        seed_billing_row(&pool, &org, "active", false).await;
        seed_all_acts(&pool, &space, &u, "g").await;

        let out = rpc_ok(&client, &base, &cookie, &space, "onboarding/checklist", json!({})).await;
        assert_eq!(out["earnedRewardCents"], 800);
        let entries: Vec<(String, i64)> = sqlx::query_as(
            r#"SELECT source, "amountMicros" FROM model_credit_entries WHERE "userId" = $1 ORDER BY source"#,
        )
        .bind(&u)
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(entries.len(), 4);
        assert!(entries.iter().all(|(_, micros)| *micros == 2_000_000), "{entries:?}");
        let balance: i64 = sqlx::query_scalar(
            r#"SELECT "balanceMicros" FROM model_credit_accounts WHERE "organizationId" = $1"#,
        )
        .bind(&org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(balance, 8_000_000);
        let lots: i64 = sqlx::query_scalar(
            r#"SELECT COALESCE(SUM("availableMicros"), 0)::bigint FROM model_credit_lots WHERE "organizationId" = $1"#,
        )
        .bind(&org)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(lots, 8_000_000);

        // Repeat read: carried over, nothing new.
        let out = rpc_ok(&client, &base, &cookie, &space, "onboarding/checklist", json!({})).await;
        assert_eq!(out["earnedRewardCents"], 800);
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM model_credit_entries WHERE "userId" = $1"#,
        )
        .bind(&u)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 4);

        // Concurrent reads for a second member: still one grant each.
        let (u2, cookie2) = signup(&client, &base, &format!("onb-grant2-{run}@example.com")).await;
        let space2 = space_of(&pool, &u2).await;
        let org2 = org_of(&pool, &space2).await;
        make_default(&pool, &space2, &u2).await;
        seed_billing_row(&pool, &org2, "active", false).await;
        seed_all_acts(&pool, &space2, &u2, "h").await;
        let (one, two) = tokio::join!(
            rpc(&client, &base, &cookie2, &space2, "onboarding/checklist", json!({})),
            rpc(&client, &base, &cookie2, &space2, "onboarding/checklist", json!({})),
        );
        assert_eq!(one.status(), 200);
        assert_eq!(two.status(), 200);
        let count2: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM model_credit_entries WHERE "userId" = $1"#,
        )
        .bind(&u2)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count2, 4, "concurrent reads grant once each");
    })
    .await;
}

/// Tests 3+4 (V1/V2): gating, replacement, and the length limits.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_survey_storage_and_limits() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(true);
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) = signup(&client, &base, &format!("onb-survey-{run}@example.com")).await;
        let space = space_of(&pool, &u).await;

        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "reason": "  hi  ", "use": "personal", "teamSize": "2-10", "source": " ads " }),
        )
        .await;
        let row: (Option<String>, Option<String>, Option<String>, Option<String>, chrono::NaiveDateTime) =
            sqlx::query_as(
                r#"SELECT reason, "use", "teamSize", source, "createdAt" FROM signup_surveys WHERE "userId" = $1"#,
            )
            .bind(&u)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row.0.as_deref(), Some("hi"));
        assert_eq!(row.1.as_deref(), Some("personal"));
        assert_eq!(row.2, None, "team size only for work answers");
        assert_eq!(row.3.as_deref(), Some("ads"));
        let created = row.4;

        // A second save replaces all four, keeps createdAt.
        rpc_ok(&client, &base, &cookie, &space, "onboarding/signupSurvey", json!({ "use": "work" })).await;
        let row: (Option<String>, Option<String>, Option<String>, Option<String>, chrono::NaiveDateTime) =
            sqlx::query_as(
                r#"SELECT reason, "use", "teamSize", source, "createdAt" FROM signup_surveys WHERE "userId" = $1"#,
            )
            .bind(&u)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(row, (None, Some("work".to_owned()), None, None, created));

        rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "use": "both", "teamSize": "11-50" }),
        )
        .await;
        let team: Option<String> =
            sqlx::query_scalar(r#"SELECT "teamSize" FROM signup_surveys WHERE "userId" = $1"#)
                .bind(&u)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(team.as_deref(), Some("11-50"));

        // Limits (V1): over-long texts are refused.
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "reason": "a".repeat(2001) }),
        )
        .await;
        assert_eq!(status, 400, "reason over 2000");
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "reason": "a".repeat(2000) }),
        )
        .await;
        assert_eq!(status, 200, "reason at 2000");
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "source": "s".repeat(501) }),
        )
        .await;
        assert_eq!(status, 400, "source over 500");
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "onboarding/signupSurvey",
            json!({ "use": "school" }),
        )
        .await;
        assert_eq!(status, 400, "unknown use");

        // Without billing the row still saves (V3 gates only events).
        // SAFETY: gated test owns the process env.
        unsafe { set_billing(false) };
        rpc_ok(&client, &base, &cookie, &space, "onboarding/signupSurvey", json!({ "reason": "offline" })).await;
        let reason: Option<String> =
            sqlx::query_scalar(r#"SELECT reason FROM signup_surveys WHERE "userId" = $1"#)
                .bind(&u)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(reason.as_deref(), Some("offline"));
        // SAFETY: restore billing for later tests in this process.
        unsafe { set_billing(true) };
    })
    .await;
}

/// Test 5 (L1): the 30-day window, both sides.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_checklist_timing() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(false);
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        for (label, age_sql, eligible) in [
            (
                "young",
                r#"UPDATE "user" SET "createdAt" = clock_timestamp() - interval '29 days' WHERE id = $1"#,
                true,
            ),
            (
                "old",
                r#"UPDATE "user" SET "createdAt" = clock_timestamp() - interval '31 days' WHERE id = $1"#,
                false,
            ),
        ] {
            let (u, cookie) = signup(
                &client,
                &base,
                &format!("onb-time-{label}-{run}@example.com"),
            )
            .await;
            let space = space_of(&pool, &u).await;
            make_default(&pool, &space, &u).await;
            sqlx::query(age_sql).bind(&u).execute(&pool).await.unwrap();
            let out = rpc_ok(
                &client,
                &base,
                &cookie,
                &space,
                "onboarding/checklist",
                json!({}),
            )
            .await;
            assert_eq!(out["eligible"], eligible, "{label}");
            if eligible {
                assert_eq!(out["steps"].as_array().unwrap().len(), 4);
            } else {
                assert_eq!(out["steps"], json!([]));
            }
        }
    })
    .await;
}

/// Test 7 (M9): the me fields track billing, the survey, the trial
/// stamp, the surface, and both experiment variants.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_me_experiment_fields() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(true);
        std::env::set_var("EXPERIMENTS", "signup-survey-order,onboarding-walkthrough");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (u, cookie) = signup(&client, &base, &format!("onb-me-{run}@example.com")).await;
        let space = space_of(&pool, &u).await;
        sqlx::query(r#"UPDATE "user" SET "signupSurface" = 'web' WHERE id = $1"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        let experiments = rakazo_adapters::experiments::Experiments::from_running_keys(Some(
            "signup-survey-order,onboarding-walkthrough",
        ));
        let survey_first = experiments.variant("signup-survey-order", &u) == "survey-first";
        let walkthrough = experiments.variant("onboarding-walkthrough", &u) == "walkthrough";
        let me = rpc_ok(&client, &base, &cookie, &space, "me", json!({})).await;
        assert_eq!(me["billingEnabled"], true);
        assert_eq!(me["needsSignupSurvey"], true);
        assert_eq!(
            me["signupSurveyBeforePayment"], survey_first,
            "variant {survey_first}"
        );
        assert_eq!(me["onboardingWalkthrough"], walkthrough);

        // Trial stamp spent: no before-payment nudge.
        sqlx::query(r#"UPDATE "user" SET "billingTrialUsedAt" = now() WHERE id = $1"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        let me = rpc_ok(&client, &base, &cookie, &space, "me", json!({})).await;
        assert_eq!(me["signupSurveyBeforePayment"], false);

        // Answered: no survey need.
        sqlx::query(r#"UPDATE "user" SET "billingTrialUsedAt" = NULL WHERE id = $1"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"INSERT INTO signup_surveys ("userId", reason) VALUES ($1, 'done')"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        let me = rpc_ok(&client, &base, &cookie, &space, "me", json!({})).await;
        assert_eq!(me["needsSignupSurvey"], false);
        assert_eq!(me["signupSurveyBeforePayment"], false);

        // Mobile surface: no before-payment nudge either.
        sqlx::query(r#"DELETE FROM signup_surveys WHERE "userId" = $1"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(r#"UPDATE "user" SET "signupSurface" = 'ios' WHERE id = $1"#)
            .bind(&u)
            .execute(&pool)
            .await
            .unwrap();
        let me = rpc_ok(&client, &base, &cookie, &space, "me", json!({})).await;
        assert_eq!(me["needsSignupSurvey"], true);
        assert_eq!(me["signupSurveyBeforePayment"], false);

        // Billing off: everything off.
        // SAFETY: gated test owns the process env.
        unsafe { set_billing(false) };
        let me = rpc_ok(&client, &base, &cookie, &space, "me", json!({})).await;
        assert_eq!(me["billingEnabled"], false);
        assert_eq!(me["needsSignupSurvey"], false);
        assert_eq!(me["signupSurveyBeforePayment"], false);
        assert_eq!(me["onboardingWalkthrough"], false);
        // SAFETY: restore env for later tests in this process.
        unsafe {
            set_billing(true);
            std::env::remove_var("EXPERIMENTS");
        }
    })
    .await;
}

/// Test 13 (W1): screen validation over HTTP.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_onboarding_screen_validation() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        set_env(BASE_ENV);
        set_billing(false);
        std::env::remove_var("ANALYTICS_PROVIDER");
    }
    pg_test_schema::with_schema(async |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let (_u, cookie) = signup(&client, &base, &format!("onb-screen-{run}@example.com")).await;
        let space = space_of(&pool, &_u).await;
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web", "extra": 1 }),
        )
        .await;
        assert_eq!(status, 400, "extra key refused");
        let status = rpc_status(
            &client,
            &base,
            &cookie,
            &space,
            "analytics/screen",
            json!({ "screen": "nowhere-land", "surface": "web" }),
        )
        .await;
        assert_eq!(status, 400, "unknown screen refused");
        let out = rpc_ok(
            &client,
            &base,
            &cookie,
            &space,
            "analytics/screen",
            json!({ "screen": "home", "surface": "web" }),
        )
        .await;
        assert_eq!(out, json!({ "ok": true }));
    })
    .await;
}
