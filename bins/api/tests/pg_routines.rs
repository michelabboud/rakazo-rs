//! H7 slice 1 gated PG proof: routines persist through the API under the
//! signed-in actor — create stamps `nextRunAt` from the cron schedule,
//! list/read survive a router restart on the same database, pause clears
//! the next fire, resume recomputes it, a manual test run commits task+run
//! under its nonce (retry returns the same run, one row), and an invalid
//! cron is rejected before any write.

use serde_json::{Value, json};
use sqlx::Row;

async fn serve(url: &str, pool: &sqlx::PgPool) -> String {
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

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routines_crud_next_run_and_test_run_nonce() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: this gated test owns the test binary process env; set before
    // the router builds its PG stores.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
    }
    pg_test_schema::with_schema(async move |pool| {
    let base = serve(&url, &pool).await;
    let client = reqwest::Client::new();
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let email = format!("pgroutines-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Routines"}))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up over PG");
    let signup_body = signup.json::<Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"name": "PgRoutineBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create over PG");
    let bot = created.json::<Value>().await.unwrap()["json"].clone();
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let space_id = bot["spaceId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("space_{user_id}"));

    // Invalid cron rejects before any write (TS strict validation).
    let bad = client
        .post(format!("{base}/rpc/routines/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "name": "Bad", "prompt": "x", "crons": ["not a cron"], "active": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 400, "invalid cron rejected");
    let bad_body = bad.json::<Value>().await.unwrap();
    let bad_message = bad_body["message"]
        .as_str()
        .or_else(|| bad_body["json"]["message"].as_str())
        .unwrap_or_default();
    assert!(bad_message.contains("valid cron"), "{bad_body}");

    // Active daily routine: nextRunAt computed from the schedule.
    let made = client
        .post(format!("{base}/rpc/routines/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "name": "Morning", "prompt": "Summarize", "crons": ["0 9 * * *"], "timezone": "America/New_York", "active": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), 200, "routines.create over PG");
    let routine = made.json::<Value>().await.unwrap()["json"].clone();
    let routine_id = routine["id"].as_str().unwrap().to_owned();
    assert!(
        routine["nextRunAt"].as_str().is_some_and(|v| !v.is_empty()),
        "nextRunAt stamped: {routine}"
    );
    let row = sqlx::query(
        r#"SELECT active, "nextRunAt" IS NOT NULL AS has_next FROM routines WHERE id = $1"#,
    )
    .bind(&routine_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(row.get::<bool, _>("active"), "routine active at rest");
    assert!(row.get::<bool, _>("has_next"), "nextRunAt persisted");

    // List reads it back.
    let listed = client
        .post(format!("{base}/rpc/routines/list"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(listed.status(), 200, "routines.list");
    let list_body = listed.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        list_body
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == routine_id),
        "routine listed: {list_body}"
    );

    // Manual test run: nonce retry returns the same run; one runs row.
    let nonce = format!("nonce-{run}");
    let first = client
        .post(format!("{base}/rpc/routines/testRun"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"routineId": routine_id, "clientNonce": nonce}}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200, "routines.testRun");
    let first_body = first.json::<Value>().await.unwrap()["json"].clone();
    let run_id = first_body["runId"].as_str().unwrap().to_owned();
    let retry = client
        .post(format!("{base}/rpc/routines/testRun"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"routineId": routine_id, "clientNonce": nonce}}))
        .send()
        .await
        .unwrap();
    assert_eq!(retry.status(), 200, "routines.testRun retry");
    let retry_body = retry.json::<Value>().await.unwrap()["json"].clone();
    assert_eq!(retry_body["runId"], run_id, "nonce retry returns same run");

    let nonce_key = format!("routine-run:{user_id}:{nonce}");
    let run_rows = sqlx::query(
        r#"SELECT count(*)::int AS n FROM runs WHERE "spaceId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&space_id)
    .bind(&nonce_key)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        run_rows.get::<i32, _>("n"),
        1,
        "exactly one run under the nonce"
    );
    let job_rows = sqlx::query(r#"SELECT count(*)::int AS n FROM rakazo_jobs WHERE key = $1"#)
        .bind(format!("run:{run_id}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        job_rows.get::<i32, _>("n"),
        1,
        "run.continue wakeup enqueued"
    );

    // History sees the test run.
    let history = client
        .post(format!("{base}/rpc/routines/history"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"routineId": routine_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(history.status(), 200, "routines.history");
    let history_body = history.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        history_body["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == run_id),
        "test run in history: {history_body}"
    );

    // Pause clears nextRunAt; resume recomputes it.
    let paused = client
        .post(format!("{base}/rpc/routines/pause"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"routineId": routine_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(paused.status(), 200, "routines.pause");
    let paused_body = paused.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        paused_body["nextRunAt"].is_null(),
        "pause clears: {paused_body}"
    );
    let resumed = client
        .post(format!("{base}/rpc/routines/resume"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"routineId": routine_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(resumed.status(), 200, "routines.resume");
    let resumed_body = resumed.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        resumed_body["nextRunAt"].as_str().is_some(),
        "resume recomputes: {resumed_body}"
    );

    // A fresh router on the same database still sees the routine.
    let base2 = serve(&url, &pool).await;
    let listed2 = client
        .post(format!("{base2}/rpc/routines/list"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(listed2.status(), 200, "routines.list after restart");
    let list2 = listed2.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        list2
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["id"] == routine_id),
        "routine survives restart: {list2}"
    );

    // Cleanup this test's space rows.
    for sql in [
        r#"DELETE FROM runs WHERE "spaceId" = $1"#,
        r#"DELETE FROM tasks WHERE "spaceId" = $1"#,
        r#"DELETE FROM routines WHERE "spaceId" = $1"#,
        r#"DELETE FROM rakazo_jobs WHERE key LIKE $2"#,
        r#"DELETE FROM messages WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
        r#"DELETE FROM threads WHERE "spaceId" = $1"#,
    ] {
        let query = if sql.contains("$2") {
            sqlx::query(sql)
                .bind(&space_id)
                .bind(format!("run:{run_id}"))
        } else {
            sqlx::query(sql).bind(&space_id)
        };
        let _ = query.execute(&pool).await;
    }
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
    }
    pool.close().await;
    }).await;
}

/// MEM-26 V1: saving a files watch whose path leaves the bot's
/// folder on its team computer is refused as BAD_REQUEST with
/// the check-time text; a path inside the folder saves.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_routines_files_watch_path_outside_team_folder_refused_at_save() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
    }
    pg_test_schema::with_schema(async move |pool| {
        let base = serve(&url, &pool).await;
        let client = reqwest::Client::new();
        let run = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let email = format!("pgwatchv1-{run}@example.com");
        let signup = client
            .post(format!("{base}/api/auth/sign-up/email"))
            .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Watch V1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(signup.status(), 200, "sign-up over PG");
        let token = signup.json::<Value>().await.unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned();
        let cookie = format!("better-auth.session_token={token}");
        let created = client
            .post(format!("{base}/rpc/bots/create"))
            .header("cookie", &cookie)
            .json(&json!({"json": {"name": "PgWatchV1Bot"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200, "bots.create over PG");
        let bot = created.json::<Value>().await.unwrap()["json"].clone();
        let bot_id = bot["id"].as_str().unwrap().to_owned();
        let space_id = bot["spaceId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("space_{bot_id}"));
        // Give the bot a team computer, as production provisioning would.
        let computer_id = format!("computer_v1_{run}");
        sqlx::query(
            r#"INSERT INTO computers (id,"spaceId","userId",kind,scope,"scopeKey","homeKey","providerRef",state,"updatedAt")
               VALUES ($1,$2,$3,'docker','team',$4,$5,$6,'stopped',now())"#,
        )
        .bind(&computer_id)
        .bind(&space_id)
        .bind(bot["userId"].as_str().unwrap_or(""))
        .bind(format!("bot:{bot_id}"))
        .bind(format!("home_{computer_id}"))
        .bind(format!("ref-{computer_id}"))
        .execute(&pool)
        .await
        .unwrap_or_else(|e| panic!("seed team computer: {e}"));
        sqlx::query(r#"UPDATE bots SET "computerId" = $1 WHERE id = $2"#)
            .bind(&computer_id)
            .bind(&bot_id)
            .execute(&pool)
            .await
            .unwrap();

        let escaping = client
            .post(format!("{base}/rpc/routines/create"))
            .header("cookie", &cookie)
            .json(&json!({"json": {"botId": bot_id, "name": "Escape", "prompt": "x", "active": true,
                "watch": {"kind": "files", "paths": ["../other"], "everyMinutes": 15}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(escaping.status(), 400, "path outside the folder refused at save");
        let escaping_body = escaping.json::<Value>().await.unwrap();
        let message = escaping_body["message"]
            .as_str()
            .or_else(|| escaping_body["json"]["message"].as_str())
            .unwrap_or_default();
        assert!(
            message.contains("must stay inside the bot's folder"),
            "refusal text: {escaping_body}"
        );

        let inside = client
            .post(format!("{base}/rpc/routines/create"))
            .header("cookie", &cookie)
            .json(&json!({"json": {"botId": bot_id, "name": "Inside", "prompt": "x", "active": true,
                "watch": {"kind": "files", "paths": ["notes/today.md"], "everyMinutes": 15}}}))
            .send()
            .await
            .unwrap();
        assert_eq!(inside.status(), 200, "path inside the folder saves");

        let _ = sqlx::query(r#"DELETE FROM routines WHERE "spaceId" = $1"#)
            .bind(&space_id)
            .execute(&pool)
            .await;
        let _ = sqlx::query(r#"UPDATE bots SET "computerId" = NULL WHERE id = $1"#)
            .bind(&bot_id)
            .execute(&pool)
            .await;
        let _ = sqlx::query("DELETE FROM computers WHERE id = $1")
            .bind(&computer_id)
            .execute(&pool)
            .await;
        unsafe {
            std::env::remove_var("RAKAZO_STORE");
            std::env::remove_var("NODE_ENV");
        }
        pool.close().await;
    })
    .await;
}
