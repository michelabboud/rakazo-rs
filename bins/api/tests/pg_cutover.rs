//! Postgres cutover proof (gated): boots the served `live_router`
//! with `RAKAZO_STORE=postgres` over a real pool and drives the hot
//! flow over HTTP — sign-up -> session -> bots.create/list ->
//! threads.send -> threads.subscribe first frame — then asserts the
//! rows landed in Postgres tables, so a silent in-memory fallback
//! cannot pass.
//!
//! Gated on `TEST_DATABASE_URL` and ignored in the offline suite.
//! The exported base schema is applied through the project's own
//! migrate path (`rakazo_db::migrate::migrate_all`, the
//! `crates/db/migrations/0001_base.sql` runner), never hand-rolled DDL.

use futures_util::StreamExt;
use rakazo_api::app::{AppState, live_router, selected_pg_stores};
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

/// Serializes the tests in this binary: they share the process-wide
/// `RAKAZO_STORE` env selection, so they must not run concurrently.
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn nonce() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}", std::process::id())
}

async fn registered_home(pool: &PgPool, user_id: &str) -> String {
    let space_id: String = sqlx::query_scalar(r#"SELECT s."id" FROM "spaces" s
        JOIN "organization" o ON o."id" = s."organizationId"
        JOIN "member" m ON m."organizationId" = o."id" AND m."userId" = $1
        JOIN "space_members" sm ON sm."spaceId" = s."id" AND sm."userId" = m."userId"
        WHERE s."createdByUserId" = $1 AND s."isDefault" AND m."role" = 'owner'
            AND sm."role" = 'owner' AND s."name" = 'Personal' AND o."name" = 'Personal'"#)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("HTTP sign-up persists the home and both memberships");
    assert_eq!(space_id, format!("space_{user_id}"));
    space_id
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_cutover_http_flow_over_postgres() {
    let _guard = SERIAL.lock().await;
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // This integration-test binary is its own process with this one
    // test, so the env selection cannot leak into sibling binaries
    // (and no other thread here reads the variable concurrently).
    // SAFETY: single-threaded access within this test binary.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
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
    let email = format!("pgcutover-{run}@example.com");

    // Unauthenticated guarded procedure stays a typed 401.
    let denied = client
        .post(format!("{base}/rpc/bots/create"))
        .json(&serde_json::json!({"json": {"name": "Nope"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);

    // Sign-up over HTTP (PG-backed AuthStore), then get-session
    // resolves the issued session token.
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Cutover"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = registered_home(&pool, &user_id).await;

    let session = client
        .get(format!("{base}/api/auth/get-session"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(session.status(), 200);
    let session_body = session.json::<serde_json::Value>().await.unwrap();
    assert_eq!(session_body["user"]["email"], email, "get-session resolves the PG-issued session");

    // bots.create + list under the session cookie (PG-backed store).
    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"name": "PgCutoverBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create must accept the session");
    let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
    assert_eq!(bot["name"], "PgCutoverBot");
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    assert_eq!(bot["spaceId"], space_id);

    let listed = client
        .post(format!("{base}/rpc/bots/list"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {}}))
        .send()
        .await
        .unwrap();
    let listed_body = listed.json::<serde_json::Value>().await.unwrap();
    let names: Vec<String> = listed_body["json"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        names.contains(&"PgCutoverBot".to_owned()),
        "bots.list must contain the PG-created bot: {names:?}"
    );

    // threads.send under the same session, then subscribe replays it.
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "text": "hello pg cutover"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "threads.send must accept the session");
    let sent_body = sent.json::<serde_json::Value>().await.unwrap();
    assert_eq!(
        sent_body["json"]["seq"].as_i64(),
        Some(0),
        "first message in a fresh thread carries TS zero-based seq 0: {sent_body}"
    );

    let mut stream = client
        .post(format!("{base}/rpc/threads/subscribe"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "cursor": -1}}))
        .send()
        .await
        .unwrap()
        .bytes_stream();
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
        .await
        .expect("first subscribe frame arrives")
        .expect("stream item")
        .expect("first subscribe frame bytes");
    let text = String::from_utf8_lossy(&first);
    assert!(
        text.contains("thread.message.created") && text.contains("hello pg cutover"),
        "first frame replays the send event"
    );
    drop(stream);

    // Postgres persistence: the HTTP flow above must have written the
    // real tables (a memory fallback would leave these empty).
    let user_row = sqlx::query(r#"SELECT "id" FROM "user" WHERE "email" = $1"#)
        .bind(&email)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .expect("user row in PG");
    assert_eq!(user_row.try_get::<String, _>("id").unwrap(), user_id);

    let session_count: i64 =
        sqlx::query(r#"SELECT COUNT(*) AS c FROM "session" WHERE "userId" = $1"#)
            .bind(&user_id)
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get("c")
            .unwrap();
    assert!(session_count >= 1, "session row in PG: {session_count}");

    let bot_row = sqlx::query(r#"SELECT "name" AS name FROM "bots" WHERE "id" = $1"#)
        .bind(&bot_id)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .expect("bot row in PG");
    assert_eq!(
        bot_row.try_get::<String, _>("name").unwrap(),
        "PgCutoverBot"
    );

    let message_count: i64 = sqlx::query(
        r#"SELECT COUNT(*) AS c FROM "messages" m
           JOIN "threads" t ON t."id" = m."threadId"
           WHERE t."botId" = $1 AND m."blocks"::text LIKE $2"#,
    )
    .bind(&bot_id)
    .bind("%hello pg cutover%")
    .fetch_one(&pool)
    .await
    .unwrap()
    .try_get("c")
    .unwrap();
    assert_eq!(message_count, 1, "message row in PG: {message_count}");

    // Cleanup this run's rows (shared QA database stays reusable).
    cleanup(&pool, &space_id, &user_id).await;
    // SAFETY: same single-test-binary access as the set above.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
    }
    pool.close().await;
}

/// Review C2 regression (gated): a bot-targeted `threads.send` over
/// Postgres must create the durable run row AND enqueue the
/// `run.continue` wakeup in the send transaction, and a second send
/// must cancel the superseded queued run. Before the fix the receipt
/// carried a minted run id with no row and no job behind it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_threads_send_creates_durable_run_and_job() {
    let _guard = SERIAL.lock().await;
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: single-threaded access within this test binary.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgsendrun-{run}@example.com");

    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Send Run"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = registered_home(&pool, &user_id).await;

    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"name": "PgSendRunBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create must accept the session");
    let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    assert_eq!(bot["spaceId"], space_id);

    let sent1 = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "text": "durable run one", "clientNonce": format!("c2-{run}-1")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent1.status(), 200, "first send");
    let sent1_body = sent1.json::<serde_json::Value>().await.unwrap();
    let run1 = sent1_body["json"]["runId"]
        .as_str()
        .expect("run id")
        .to_owned();

    // Durable run row + queued wakeup exist for the receipt id.
    let row1 =
        sqlx::query("SELECT bot_id, prompt, status FROM public.rakazo_runs WHERE run_id = $1")
            .bind(&run1)
            .fetch_optional(&pool)
            .await
            .unwrap()
            .expect("rakazo_runs row for send receipt");
    assert_eq!(row1.try_get::<String, _>("bot_id").unwrap(), bot_id);
    assert_eq!(
        row1.try_get::<String, _>("prompt").unwrap(),
        "durable run one"
    );
    assert_eq!(row1.try_get::<String, _>("status").unwrap(), "queued");

    let job1 =
        sqlx::query("SELECT task, payload::text AS payload FROM public.rakazo_jobs WHERE key = $1")
            .bind(format!("run:{run1}"))
            .fetch_optional(&pool)
            .await
            .unwrap()
            .expect("run.continue job row");
    assert_eq!(job1.try_get::<String, _>("task").unwrap(), "run.continue");
    assert!(
        job1.try_get::<String, _>("payload")
            .unwrap()
            .contains(&run1)
    );

    // Second send: supersedes the first queued run.
    let sent2 = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id, "text": "durable run two", "clientNonce": format!("c2-{run}-2")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent2.status(), 200, "second send");
    let sent2_body = sent2.json::<serde_json::Value>().await.unwrap();
    let run2 = sent2_body["json"]["runId"]
        .as_str()
        .expect("run id")
        .to_owned();
    assert_ne!(run1, run2);

    let status_of = |run_id: String| {
        let pool = pool.clone();
        async move {
            sqlx::query("SELECT status FROM public.rakazo_runs WHERE run_id = $1")
                .bind(run_id)
                .fetch_one(&pool)
                .await
                .unwrap()
                .try_get::<String, _>("status")
                .unwrap()
        }
    };
    assert_eq!(status_of(run1.clone()).await, "cancelled");
    assert_eq!(status_of(run2.clone()).await, "queued");

    cleanup(&pool, &space_id, &user_id).await;
    // SAFETY: same single-test-binary access as the set above.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
    }
    pool.close().await;
}

/// Review H6 regression (gated): a task created in one API process
/// must resolve from a fresh PublicApiState (empty in-memory task map)
/// backed by the same Postgres pool — the durable `rakazo_runs` row
/// is the source of truth, ownership via space membership.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_task_lookup_from_fresh_state() {
    let _guard = SERIAL.lock().await;
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: single-threaded access within this test binary.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgh6-{run}@example.com");

    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg H6"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = registered_home(&pool, &user_id).await;

    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"name": "PgH6Bot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create must accept the session");
    let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    assert_eq!(bot["spaceId"], space_id);

    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id.clone(), "text": "lookup me across processes", "clientNonce": format!("h6-{run}")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "threads.send");
    let sent_body = sent.json::<serde_json::Value>().await.unwrap();
    let run_id = sent_body["json"]["runId"]
        .as_str()
        .expect("run id")
        .to_owned();

    // Fresh public API state: empty task map, same pool + live stores.
    let fresh = rakazo_api::public_api::PublicApiState::live(
        std::sync::Arc::new(rakazo_api::store::InMemoryStore::new()),
        rakazo_api::auth_routes::AuthStore::new_in_memory().with_pg_backend(std::sync::Arc::new(
            rakazo_api::auth_store_pg::PgAuthStore::new(pool.clone()),
        )),
        Some(std::sync::Arc::new(rakazo_api::store_pg::PgStore::new(
            pool.clone(),
        ))),
        Some(pool.clone()),
    );
    let mut key_entropy = [0u8; rakazo_auth::API_KEY_ENTROPY_BYTES];
    getrandom::fill(&mut key_entropy).expect("generate fixture key entropy");
    let created_key = rakazo_auth::create_api_key(
        &format!("key_h6_{run}"),
        &user_id,
        "h6 proof",
        &key_entropy,
        1_700_000_000_000,
        None,
    )
    .expect("create api key");
    rakazo_db::ApiKeyRepository::new(pool.clone())
        .create(&created_key.record)
        .await
        .expect("persist the account key");
    let router = rakazo_api::public_api::public_api_router(fresh);

    use tower::ServiceExt;
    let get_task = || {
        router.clone().oneshot(
            axum::http::Request::builder()
                .method("GET")
                .uri(format!("/api/v1/tasks/{run_id}"))
                .header("authorization", format!("Bearer {}", created_key.plaintext))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
    };
    let response = get_task().await.unwrap();
    assert_eq!(response.status(), 200, "fresh-state task lookup resolves from PG row");
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["id"], run_id);
    assert_eq!(body["bot_id"], bot_id);
    assert_eq!(body["status"], "working");

    sqlx::query(r#"UPDATE "spaces" SET "pausedAt" = now() WHERE "id" = $1"#)
        .bind(&space_id)
        .execute(&pool)
        .await
        .unwrap();
    let paused_task = get_task().await.unwrap();
    assert_eq!(paused_task.status(), 403, "a cached task honors the current pause");
    let paused_create = router.clone().oneshot(
        axum::http::Request::builder()
            .method("POST")
            .uri("/api/v1/tasks")
            .header("authorization", format!("Bearer {}", created_key.plaintext))
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::json!({ "bot": bot_id, "input": "fixture request" }).to_string()))
            .unwrap(),
    ).await.unwrap();
    assert_eq!(paused_create.status(), 403, "a paused bot refuses new tasks");

    sqlx::query(r#"DELETE FROM "space_members" WHERE "spaceId" = $1 AND "userId" = $2"#)
        .bind(&space_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("remove the task caller's space membership");
    let response = get_task().await.unwrap();
    assert_eq!(response.status(), 404, "a cached task requires current space membership");

    cleanup(&pool, &space_id, &user_id).await;
    // SAFETY: same single-test-binary access as the set above.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
    }
    pool.close().await;
}

async fn cleanup(pool: &PgPool, space_id: &str, user_id: &str) {
    let mut tx = pool.begin().await.expect("start cutover fixture cleanup");
    for sql in [
        r#"DELETE FROM public.rakazo_jobs WHERE key IN
            (SELECT 'run:' || r.run_id FROM public.rakazo_runs r
             JOIN "bots" b ON b."id" = r.bot_id WHERE b."spaceId" = $1)"#,
        r#"DELETE FROM public.rakazo_runs WHERE bot_id IN
            (SELECT "id" FROM "bots" WHERE "spaceId" = $1)"#,
        r#"DELETE FROM "events" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "messages" WHERE "threadId" IN
            (SELECT "id" FROM "threads" WHERE "spaceId" = $1)"#,
        r#"DELETE FROM "thread_reads" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "runs" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "tasks" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "threads" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "bots" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "memory_documents" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "notification_preferences" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "space_keys" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "space_members" WHERE "spaceId" = $1"#,
        r#"DELETE FROM "spaces" WHERE "id" = $1"#,
        r#"DELETE FROM "member" WHERE "organizationId" = $1"#,
        r#"DELETE FROM "organization" WHERE "id" = $1"#,
    ] {
        sqlx::query(sql).bind(space_id).execute(&mut *tx).await.expect("remove cutover space fixture row");
    }
    for sql in [
        r#"DELETE FROM "api_keys" WHERE "referenceId" = $1"#,
        r#"DELETE FROM "session" WHERE "userId" = $1"#,
        r#"DELETE FROM "account" WHERE "userId" = $1"#,
        r#"DELETE FROM "user" WHERE "id" = $1"#,
    ] {
        sqlx::query(sql).bind(user_id).execute(&mut *tx).await.expect("remove cutover identity fixture row");
    }
    tx.commit().await.expect("commit cutover fixture cleanup");
}

/// H1 gated proof: with `ENCRYPTION_KEY` set, sends seal `messages.blocks`
/// at rest (`rkz1:` + `$sealed`), write search tokens, mint a `space_keys`
/// row, and reads open back to plaintext.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_content_codec_seals_blocks_and_tokens() {
    let _guard = SERIAL.lock().await;
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: SERIAL-guarded; this binary's tests share process env.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var(
            "ENCRYPTION_KEY",
            "ab".repeat(32),
        );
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, live_router(state)).await.unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = nonce();
    let email = format!("pgcodec-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&serde_json::json!({
            "email": email, "password": "correct horse battery", "name": "Pg Codec"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up must succeed over PG");
    let signup_body = signup.json::<serde_json::Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let space_id = registered_home(&pool, &user_id).await;

    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"name": "PgCodecBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create must accept the session");
    let bot = created.json::<serde_json::Value>().await.unwrap()["json"].clone();
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    assert_eq!(bot["spaceId"], space_id);

    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id.clone(), "text": "hello sealed world", "clientNonce": format!("codec-{run}")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "threads.send must accept the session");

    // At rest: sealed blocks + tokens + a minted space key.
    let row = sqlx::query(
        r#"SELECT m."blocks"::text AS blocks, m."searchTokens" AS tokens
           FROM "messages" m JOIN "threads" t ON t."id" = m."threadId"
           WHERE t."spaceId" = $1 ORDER BY m."seq" DESC LIMIT 1"#,
    )
    .bind(&space_id)
    .fetch_one(&pool)
    .await
    .expect("latest message row");
    let blocks: String = row.get("blocks");
    assert!(blocks.contains("$sealed"), "blocks sealed at rest");
    assert!(blocks.contains("rkz1:"), "rkz1 ciphertext present");
    assert!(!blocks.contains("hello sealed world"), "no plaintext at rest");
    let tokens: Vec<i32> = row.get("tokens");
    assert!(!tokens.is_empty(), "search tokens written");
    let keys: i64 = sqlx::query("SELECT COUNT(*) AS n FROM \"space_keys\" WHERE \"spaceId\" = $1")
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .expect("space keys count")
        .get("n");
    assert!(keys >= 1, "space key minted and persisted");

    // Reads open back to plaintext.
    let read = client
        .post(format!("{base}/rpc/threads/messages"))
        .header("cookie", &cookie)
        .json(&serde_json::json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200, "threads.messages must accept the session");
    let read_body = read.json::<serde_json::Value>().await.unwrap();
    assert!(
        serde_json::to_string(&read_body)
            .unwrap()
            .contains("hello sealed world"),
        "sealed blocks open on read"
    );

    cleanup(&pool, &space_id, &user_id).await;
    // SAFETY: same SERIAL-guarded env access as above.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
        std::env::remove_var("ENCRYPTION_KEY");
    }
    pool.close().await;
}
