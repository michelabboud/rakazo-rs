//! M1 gated PG proof: concurrent `threads.send` retries carrying the
//! same `clientNonce` return the winner's receipt — identical JSON,
//! one message, one creation event, one run, one wake — sequentially
//! and after the wake was lost (repair re-enqueues it). A winner
//! written by an unlocked TS-format writer is recovered too.

use serde_json::{json, Value};
use sqlx::postgres::PgPoolOptions;

async fn serve(url: &str) -> String {
    let state = rakazo_api::app::AppState::new(Some(url.to_owned()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

async fn send(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    bot_id: &str,
    text: &str,
    nonce: &str,
) -> (u16, Value) {
    let resp = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", cookie)
        .json(&json!({"json": {"botId": bot_id, "text": text, "clientNonce": nonce}}))
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let body = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_send_nonce_replay_returns_winner_receipt() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32));
    }
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    // rakazo_runs / rakazo_jobs are ensured lazily by the send tx.
    let base = serve(&url).await;
    let client = reqwest::Client::new();
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let email = format!("pgnonce-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Nonce"}))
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
        .json(&json!({"json": {"name": "PgNonceBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create over PG");
    let bot_id = created.json::<Value>().await.unwrap()["json"]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let thread_id: String = sqlx::query_scalar(
        r#"SELECT "id" FROM "threads" WHERE "botId" = $1 ORDER BY "createdAt" DESC LIMIT 1"#,
    )
    .bind(&bot_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let space_id: String =
        sqlx::query_scalar(r#"SELECT "spaceId" FROM "threads" WHERE "id" = $1"#)
            .bind(&thread_id)
            .fetch_one(&pool)
            .await
            .unwrap();

    // --- concurrent duplicates: both calls return the winner receipt.
    let nonce = format!("race-{run}");
    let (first, second) = tokio::join!(
        send(&client, &base, &cookie, &bot_id, "hello nonce", &nonce),
        send(&client, &base, &cookie, &bot_id, "hello nonce", &nonce),
    );
    assert_eq!(first.0, 200, "{first:?}");
    assert_eq!(second.0, 200, "{second:?}");
    assert_eq!(first.1, second.1, "both racers see the identical winner receipt");
    let receipt = first.1["json"].clone();
    let winner_run = receipt["runId"].as_str().unwrap().to_owned();
    assert_eq!(receipt["taskId"].as_str(), Some(winner_run.as_str()));
    assert_eq!(receipt["seq"], 0, "first message is zero-based seq 0");

    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        r#"SELECT
             (SELECT COUNT(*) FROM "messages" WHERE "threadId" = $1 AND "clientNonce" = $2),
             (SELECT COUNT(*) FROM "events"
                WHERE "threadId" = $1 AND "type" = 'thread.message.created' AND "runId" = $4),
             (SELECT COUNT(*) FROM public.rakazo_runs WHERE thread_id = $1),
             (SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" = $3)"#,
    )
    .bind(&thread_id)
    .bind(&nonce)
    .bind(format!("run:{winner_run}"))
    .bind(&winner_run)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counts, (1, 1, 1, 1), "one message, event, run, wake");

    // --- sequential replay: identical receipt, still one of everything.
    let (status, replay) = send(&client, &base, &cookie, &bot_id, "hello nonce", &nonce).await;
    assert_eq!(status, 200, "{replay:?}");
    assert_eq!(replay["json"], receipt);
    let messages: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messages" WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&thread_id)
    .bind(&nonce)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(messages, 1);

    // --- wake repair: lose the job, replay re-enqueues it.
    sqlx::query("DELETE FROM public.rakazo_jobs WHERE \"key\" = $1")
        .bind(format!("run:{winner_run}"))
        .execute(&pool)
        .await
        .unwrap();
    let (status, _) = send(&client, &base, &cookie, &bot_id, "hello nonce", &nonce).await;
    assert_eq!(status, 200);
    let jobs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" = $1 AND task = 'run.continue'"#,
    )
    .bind(format!("run:{winner_run}"))
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(jobs, 1, "replay repairs a genuinely missing wake");

    // --- different nonce: a new message/turn at seq 1.
    let (status, second_send) = send(
        &client,
        &base,
        &cookie,
        &bot_id,
        "another turn",
        &format!("race2-{run}"),
    )
    .await;
    assert_eq!(status, 200, "{second_send:?}");
    assert_eq!(second_send["json"]["seq"], 1);
    assert_ne!(second_send["json"]["runId"], receipt["runId"]);

    // --- unlocked TS-format winner: inserted without the thread
    // lock (plain SQL, the way an older/other release writes).
    let ts_nonce = format!("tswin-{run}");
    let ts_message = format!("msg-tswin-{run}");
    let ts_run = format!("run-tswin-{run}");
    sqlx::query(
        r#"INSERT INTO "messages"
             ("id", "threadId", "seq", "role", "blocks", "botId", "authorUserId",
              "runId", "clientNonce", "searchTokens", "createdAt")
           VALUES ($1, $2, 2, 'user', '[{"type":"text","text":"ts winner"}]'::jsonb,
                   $3, $4, $5, $6, '{}', now())"#,
    )
    .bind(&ts_message)
    .bind(&thread_id)
    .bind(&bot_id)
    .bind(&user_id)
    .bind(&ts_run)
    .bind(&ts_nonce)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, prompt, status)
           VALUES ($1, $2, $3, 'ts winner', 'queued')"#,
    )
    .bind(&ts_run)
    .bind(&bot_id)
    .bind(&thread_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "events" ("id", "spaceId", "threadId", "botId", "seq", "type", "payload", "runId", "createdAt")
           VALUES ($1, $2, $3, $4, 42, 'thread.message.created', $5, $6, now())"#,
    )
    .bind(format!("evt-tswin-{run}"))
    .bind(&space_id)
    .bind(&thread_id)
    .bind(&bot_id)
    .bind(json!({"messageId": ts_message, "runIds": [ts_run]}))
    .bind(&ts_run)
    .execute(&pool)
    .await
    .unwrap();
    let (status, recovered) = send(
        &client,
        &base,
        &cookie,
        &bot_id,
        "ts winner",
        &ts_nonce,
    )
    .await;
    assert_eq!(status, 200, "{recovered:?}");
    assert_eq!(recovered["json"]["runId"].as_str(), Some(ts_run.as_str()));
    assert_eq!(recovered["json"]["seq"], 2);
    let messages: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messages" WHERE "threadId" = $1 AND "clientNonce" = $2"#,
    )
    .bind(&thread_id)
    .bind(&ts_nonce)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(messages, 1, "no second turn for the recovered nonce");

}
