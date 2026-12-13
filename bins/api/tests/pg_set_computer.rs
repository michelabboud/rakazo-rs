//! Postgres `bots.setComputer` switch proof (gated): boots the
//! served `live_router` with `RAKAZO_STORE=postgres` over a real pool
//! and drives `bots.create` + `bots.setComputer` over HTTP both ways
//! (team -> dedicated -> team, with computer-row reuse like the TS
//! journey), then asserts the `bots`/`computers` rows in PG and the
//! TS guard refusals (busy claim, active run, live user control).
//!
//! Gated like `pg_bots2_auth.rs`: skips cleanly (pass) when
//! `TEST_DATABASE_URL` is unset/empty. Run with e.g.
//! `TEST_DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55442/rakazo_qa`.
//! Schema comes from the project's own migrate path
//! (`rakazo_db::migrate::migrate_all`), never hand-rolled DDL.
//! This binary holds exactly one test so the process-global
//! `RAKAZO_STORE` selection cannot race a sibling test.

use chrono::{DateTime, Utc};
use rakazo_api::app::{AppState, live_router, selected_pg_stores};
use sha2::Digest;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    path: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let resp = client
        .post(format!("{base}{path}"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let value = resp
        .json::<serde_json::Value>()
        .await
        .unwrap_or(serde_json::Value::Null);
    (status, value)
}

/// Error fields may sit at the top level or under `json` depending on
/// the mount; read either (the `pg_bots2_auth` convention).
fn err_field<'a>(body: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    body[key].as_str().or_else(|| body["json"][key].as_str())
}

async fn bot_row(pool: &PgPool, bot_id: &str) -> (Option<String>, DateTime<Utc>, bool) {
    let row = sqlx::query(
        r#"SELECT "computerId" AS cid, "updatedAt" AS u, "computerSwitching" AS sw
           FROM "bots" WHERE "id" = $1"#,
    )
    .bind(bot_id)
    .fetch_one(pool)
    .await
    .unwrap();
    (
        row.try_get("cid").unwrap(),
        row.try_get("u").unwrap(),
        row.try_get("sw").unwrap(),
    )
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_set_computer_switch_both_ways_over_postgres() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // Single test in this binary: the env selection cannot leak into
    // sibling test binaries (separate processes).
    // SAFETY: single-threaded access within this test binary.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("SANDBOX_PROVIDER", "docker");
    }

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema via rakazo-db migrate path");

    let state = AppState::new(Some(url.clone()));
    assert!(
        selected_pg_stores(&state).is_some(),
        "RAKAZO_STORE=postgres + pool must resolve the PG store twins"
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgsetcomputer-{run}@example.com");

    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Switch"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = format!("space_{user_id}");
    let org_id = format!("org-pgsetcomputer-{run}");

    // Seed the bootstrap rows sign-up does not create (organization,
    // default space, owner memberships) — the rows auth bootstrap /
    // org seed owns in production. The owner space-member row is
    // what `teamComputerUserId` resolves for the team computer.
    sqlx::query(
        r#"INSERT INTO "organization" ("id", "name", "slug", "createdAt")
           VALUES ($1, 'Pg Switch Org', $2, now())"#,
    )
    .bind(&org_id)
    .bind(format!("pgsetcomputer-{run}"))
    .execute(&pool)
    .await
    .expect("seed organization");
    sqlx::query(
        r#"INSERT INTO "spaces"
           ("id", "organizationId", "name", "isDefault", "createdByUserId", "createdAt")
           VALUES ($1, $2, 'Home', TRUE, $3, now())"#,
    )
    .bind(&space_id)
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed default space");
    sqlx::query(
        r#"INSERT INTO "member" ("id", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, 'owner', now())"#,
    )
    .bind(format!("member-sc-{run}"))
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed organization member");
    sqlx::query(
        r#"INSERT INTO "space_members"
           ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', now())"#,
    )
    .bind(format!("space-member-sc-{run}"))
    .bind(&space_id)
    .bind(&org_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("seed space member");

    // Create a bot over `bots.create` (PG): no computer linked yet.
    let (status, created) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/create",
        serde_json::json!({"json": {"name": "Mover", "instructions": "do things"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.create: {created}");
    let bot_id = created["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(created["json"]["computerMode"], "team", "{created}");
    let (computer_id, updated0, switching0) = bot_row(&pool, &bot_id).await;
    assert_eq!(computer_id, None, "PG-created bot starts unlinked");
    assert!(!switching0);
    let thread_id: String = sqlx::query(r#"SELECT "id" AS t FROM "threads" WHERE "botId" = $1"#)
        .bind(&bot_id)
        .fetch_one(&pool)
        .await
        .unwrap()
        .try_get("t")
        .unwrap();

    let switch = |mode: &'static str| {
        let client = client.clone();
        let base = base.clone();
        let cookie = cookie.clone();
        let bot_id = bot_id.clone();
        async move {
            rpc(
                &client,
                &base,
                &cookie,
                "/rpc/bots/setComputer",
                serde_json::json!({"json": {"botId": bot_id, "mode": mode}}),
            )
            .await
        }
    };

    // Same-mode switch is a no-op success: no computer row, no touch.
    let (status, body) = switch("team").await;
    assert_eq!(status, 200, "same-mode team: {body}");
    assert_eq!(body["json"]["computerMode"], "team", "{body}");
    let (computer_id, updated1, _) = bot_row(&pool, &bot_id).await;
    assert_eq!(computer_id, None, "same-mode switch links nothing");
    assert_eq!(updated1, updated0, "same-mode switch does not touch");
    let computers: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "computers" WHERE "spaceId" = $1"#)
            .bind(&space_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert_eq!(computers, 0, "same-mode switch creates no computer");

    // Missing bot answers typed 404.
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/setComputer",
        serde_json::json!({"json": {"botId": "bot_missing", "mode": "dedicated"}}),
    )
    .await;
    assert_eq!(status, 404, "missing bot: {body}");

    // team -> dedicated: provision + link this bot's own computer.
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 200, "switch to dedicated: {body}");
    assert_eq!(body["json"]["id"], bot_id, "{body}");
    assert_eq!(body["json"]["name"], "Mover", "{body}");
    assert_eq!(body["json"]["computerMode"], "dedicated", "{body}");
    let (dedicated_id, updated2, switching2) = bot_row(&pool, &bot_id).await;
    let dedicated_id = dedicated_id.expect("dedicated computer linked in PG");
    assert!(updated2 > updated0, "switch touches updatedAt");
    assert!(!switching2, "claim cleared after switch");
    let prow = sqlx::query(
        r#"SELECT "spaceId" AS sp, "userId" AS us, "scope" AS sc, "scopeKey" AS sk,
           "homeKey" AS hk, "kind" AS kd, "state" AS st FROM "computers" WHERE "id" = $1"#,
    )
    .bind(&dedicated_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(prow.try_get::<String, _>("sp").unwrap(), space_id);
    assert_eq!(prow.try_get::<String, _>("us").unwrap(), user_id);
    assert_eq!(prow.try_get::<String, _>("sc").unwrap(), "dedicated");
    assert_eq!(
        prow.try_get::<String, _>("sk").unwrap(),
        format!("bot:{bot_id}")
    );
    assert_eq!(prow.try_get::<String, _>("hk").unwrap(), bot_id);
    assert_eq!(prow.try_get::<String, _>("kd").unwrap(), "docker");
    assert_eq!(prow.try_get::<String, _>("st").unwrap(), "stopped");

    // dedicated -> team: link the Space owner's shared computer.
    let (status, body) = switch("team").await;
    assert_eq!(status, 200, "switch to team: {body}");
    assert_eq!(body["json"]["computerMode"], "team", "{body}");
    let (team_id, _, _) = bot_row(&pool, &bot_id).await;
    let team_id = team_id.expect("team computer linked in PG");
    assert_ne!(
        team_id, dedicated_id,
        "team computer differs from dedicated"
    );
    let expected_home = {
        let digest = sha2::Sha256::digest(format!("{space_id}:{user_id}").as_bytes());
        let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
        format!("team-{hex}")
    };
    let trow = sqlx::query(
        r#"SELECT "userId" AS us, "scope" AS sc, "scopeKey" AS sk, "homeKey" AS hk,
           "kind" AS kd FROM "computers" WHERE "id" = $1"#,
    )
    .bind(&team_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(trow.try_get::<String, _>("us").unwrap(), user_id);
    assert_eq!(trow.try_get::<String, _>("sc").unwrap(), "team");
    assert_eq!(
        trow.try_get::<String, _>("sk").unwrap(),
        format!("team:{space_id}:{user_id}")
    );
    assert_eq!(trow.try_get::<String, _>("hk").unwrap(), expected_home);
    assert_eq!(trow.try_get::<String, _>("kd").unwrap(), "docker");

    // Both ways again: existing rows are reused, not reprovisioned.
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 200, "back to dedicated: {body}");
    assert_eq!(
        bot_row(&pool, &bot_id).await.0.as_deref(),
        Some(dedicated_id.as_str()),
        "dedicated row reused"
    );
    let (status, body) = switch("team").await;
    assert_eq!(status, 200, "back to team: {body}");
    assert_eq!(
        bot_row(&pool, &bot_id).await.0.as_deref(),
        Some(team_id.as_str()),
        "team row reused"
    );

    // Busy claim: a computer in maintenance refuses the switch (409)
    // and leaves the link untouched.
    sqlx::query(r#"UPDATE "computers" SET "maintenanceId" = 'maint-1' WHERE "id" = $1"#)
        .bind(&team_id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 409, "maintenance busy: {body}");
    assert_eq!(err_field(&body, "code"), Some("CONFLICT"), "{body}");
    assert!(
        err_field(&body, "message")
            .unwrap_or_default()
            .contains("computer is busy"),
        "{body}"
    );
    assert_eq!(
        bot_row(&pool, &bot_id).await.0.as_deref(),
        Some(team_id.as_str()),
        "refused switch leaves the link"
    );
    assert!(!bot_row(&pool, &bot_id).await.2, "claim rolled back");
    sqlx::query(r#"UPDATE "computers" SET "maintenanceId" = NULL WHERE "id" = $1"#)
        .bind(&team_id)
        .execute(&pool)
        .await
        .unwrap();

    // Busy claim: an in-flight switch flag refuses the same way.
    sqlx::query(r#"UPDATE "bots" SET "computerSwitching" = TRUE WHERE "id" = $1"#)
        .bind(&bot_id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 409, "switching busy: {body}");
    sqlx::query(r#"UPDATE "bots" SET "computerSwitching" = FALSE WHERE "id" = $1"#)
        .bind(&bot_id)
        .execute(&pool)
        .await
        .unwrap();

    // Active computer-using run refuses with TS's BAD_REQUEST wording.
    let run_id = format!("run-sc-{run}-active");
    sqlx::query(
        r#"INSERT INTO "runs"
           ("id", "spaceId", "botId", "threadId", "taskId", "userId",
            "status", "trigger", "updatedAt")
           VALUES ($1, $2, $3, $4, 'task-sc', $5, 'running', 'messaging', now())"#,
    )
    .bind(&run_id)
    .bind(&space_id)
    .bind(&bot_id)
    .bind(&thread_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 400, "active run refused: {body}");
    assert_eq!(err_field(&body, "code"), Some("BAD_REQUEST"), "{body}");
    assert_eq!(
        err_field(&body, "message"),
        Some("Stop the bot first"),
        "{body}"
    );
    assert_eq!(
        bot_row(&pool, &bot_id).await.0.as_deref(),
        Some(team_id.as_str()),
        "run refusal leaves the link"
    );

    // A helper run with an expired computer lease does not block.
    sqlx::query(r#"DELETE FROM "runs" WHERE "id" = $1"#)
        .bind(&run_id)
        .execute(&pool)
        .await
        .unwrap();
    let helper_id = format!("run-sc-{run}-helper");
    sqlx::query(
        r#"INSERT INTO "runs"
           ("id", "spaceId", "botId", "threadId", "taskId", "userId",
            "status", "trigger", "computerUseStartedAt", "leaseExpiresAt",
            "updatedAt")
           VALUES ($1, $2, $3, $4, 'task-sc', $5, 'running', 'helper',
            now() - interval '5 minutes', now() - interval '1 minute', now())"#,
    )
    .bind(&helper_id)
    .bind(&space_id)
    .bind(&bot_id)
    .bind(&thread_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 200, "expired helper lease does not block: {body}");
    sqlx::query(r#"DELETE FROM "runs" WHERE "id" = $1"#)
        .bind(&helper_id)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = switch("team").await;
    assert_eq!(status, 200, "back to team after helper: {body}");

    // Live user control held by this bot refuses the switch.
    sqlx::query(
        r#"UPDATE "computers" SET "controlHolder" = 'user',
             "controlLeaseId" = 'lease-sc-1',
             "controlLeaseExpiresAt" = now() + interval '5 minutes',
             "controlBotId" = $2
           WHERE "id" = $1"#,
    )
    .bind(&team_id)
    .bind(&bot_id)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 400, "live control refused: {body}");
    assert_eq!(err_field(&body, "code"), Some("BAD_REQUEST"), "{body}");
    assert_eq!(
        err_field(&body, "message"),
        Some("Release the computer first"),
        "{body}"
    );
    sqlx::query(
        r#"UPDATE "computers" SET "controlHolder" = 'none',
             "controlLeaseId" = NULL, "controlLeaseExpiresAt" = NULL,
             "controlBotId" = NULL
           WHERE "id" = $1"#,
    )
    .bind(&team_id)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 200, "released control switches: {body}");
    let (status, body) = switch("team").await;
    assert_eq!(status, 200, "final team switch: {body}");

    // Exactly the two ensured computer rows exist for the space.
    let computers: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "computers" WHERE "spaceId" = $1"#)
            .bind(&space_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert_eq!(computers, 2, "team + dedicated rows only");

    // Archived bots refuse the switch with typed 404.
    let (status, body) = rpc(
        &client,
        &base,
        &cookie,
        "/rpc/bots/archive",
        serde_json::json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, 200, "archive: {body}");
    let (status, body) = switch("dedicated").await;
    assert_eq!(status, 404, "archived switch refused: {body}");
}
