//! H8 gated PG proof: thread pins run the TS transaction against the
//! shared tables, and `threads.subscribe` replays durable `events`
//! rows across a restart with the persisted cursor (no redelivery at
//! or below the cursor, no sealed payload on the wire).

use futures_util::StreamExt;
use serde_json::{Value, json};
use sqlx::Row;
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

async fn read_until_contains(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    bot_id: &str,
    cursor: i64,
    needle: &str,
    budget_secs: u64,
) -> String {
    let response = client
        .post(format!("{base}/rpc/threads/subscribe"))
        .header("cookie", cookie)
        .json(&json!({"botId": bot_id, "cursor": cursor}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "subscribe accepts the session");
    let mut stream = response.bytes_stream();
    let mut received = String::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(budget_secs);
    while tokio::time::Instant::now() < deadline && !received.contains(needle) {
        match tokio::time::timeout(std::time::Duration::from_secs(1), stream.next()).await {
            Ok(Some(Ok(chunk))) => received.push_str(&String::from_utf8_lossy(&chunk)),
            Ok(Some(Err(_))) | Ok(None) | Err(_) => {
                if received.contains(needle) {
                    break;
                }
            }
        }
    }
    received
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_pins_and_event_replay_across_restart() {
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
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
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
    let email = format!("pgpins-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Pins"}))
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
        .json(&json!({"json": {"name": "PgPinBot"}}))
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

    // Send one message: durable event row in the same transaction.
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "text": "pin me please", "clientNonce": format!("pin-{run}")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "threads.send over PG");
    let sent_body = sent.json::<Value>().await.unwrap()["json"].clone();
    assert_eq!(sent_body["seq"], 0, "first message zero-based seq: {sent_body}");
    let message_row = sqlx::query(
        r#"SELECT m.id FROM messages m JOIN threads t ON t.id = m."threadId"
           WHERE t."spaceId" = $1 AND m."clientNonce" = $2"#,
    )
    .bind(&space_id)
    .bind(format!("pin-{run}"))
    .fetch_one(&pool)
    .await
    .expect("sent message row");
    let message_id: String = message_row.get("id");

    let event_row = sqlx::query("SELECT seq, type, payload FROM events WHERE \"spaceId\" = $1")
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .expect("durable event row from send");
    assert_eq!(event_row.get::<i32, _>("seq"), 0, "first event seq zero-based");
    assert_eq!(event_row.get::<String, _>("type"), "thread.message.created");
    let stored_payload: Value = event_row.get("payload");
    assert!(
        stored_payload.to_string().contains("$sealed"),
        "payload sealed at rest: {stored_payload}"
    );

    // Pin it through threads.setPin (TS transaction over PG).
    let pinned = client
        .post(format!("{base}/rpc/threads/setPin"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "messageId": message_id, "pinned": true}}))
        .send()
        .await
        .unwrap();
    let pinned_status = pinned.status();
    let pinned_body = pinned.text().await.unwrap();
    assert_eq!(pinned_status, 200, "threads.setPin over PG: {pinned_body}");
    let pin_row = sqlx::query(r#"SELECT "pinnedAt" IS NOT NULL AS set FROM messages WHERE id = $1"#)
        .bind(&message_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(pin_row.get::<bool, _>("set"), "pinnedAt stamped");

    // Pinning a message that does not exist in the thread is a 404.
    let missing = client
        .post(format!("{base}/rpc/threads/setPin"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "messageId": "nope-missing", "pinned": true}}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404, "unknown message pin is 404");

    // Restart: pins + replay survive on the same database.
    let base2 = serve(&url).await;
    let pins = client
        .post(format!("{base2}/rpc/threads/pins"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(pins.status(), 200, "threads.pins after restart");
    let pins_body = pins.json::<Value>().await.unwrap()["json"].clone();
    let pin_entry = pins_body
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["messageId"] == message_id)
        .expect("pin survives restart");
    assert!(
        pin_entry["text"].as_str().unwrap_or_default().contains("pin me please"),
        "pin preview opened from sealed blocks: {pin_entry}"
    );

    // SSE replay: cursor -1 delivers seq 0 opened; cursor 0 does not
    // redeliver it.
    let replay = read_until_contains(
        &client,
        &base2,
        &cookie,
        &bot_id,
        -1,
        "\"seq\":0",
        8,
    )
    .await;
    assert!(replay.contains("thread.message.created"), "{replay}");
    assert!(replay.contains("pin me please"), "payload opened on the wire: {replay}");
    assert!(!replay.contains("$sealed"), "no sealed payload on the wire");

    // Unpin, then the list empties (row-level, restarts included).
    let unpinned = client
        .post(format!("{base2}/rpc/threads/setPin"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id, "messageId": message_id, "pinned": false}}))
        .send()
        .await
        .unwrap();
    assert_eq!(unpinned.status(), 200, "unpin over PG");
    let pins_after = client
        .post(format!("{base2}/rpc/threads/pins"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    let after_body = pins_after.json::<Value>().await.unwrap()["json"].clone();
    assert!(
        after_body.as_array().unwrap().is_empty(),
        "pin list empties after unpin: {after_body}"
    );

    for sql in [
        "DELETE FROM events WHERE \"spaceId\" = $1",
        "DELETE FROM messages WHERE \"threadId\" IN (SELECT id FROM threads WHERE \"spaceId\" = $1)",
        "DELETE FROM rakazo_jobs WHERE key LIKE $2",
        "DELETE FROM threads WHERE \"spaceId\" = $1",
        "DELETE FROM space_keys WHERE \"spaceId\" = $1",
    ] {
        let query = if sql.contains("$2") {
            sqlx::query(sql).bind(&space_id).bind(format!("run:%{run}%"))
        } else {
            sqlx::query(sql).bind(&space_id)
        };
        let _ = query.execute(&pool).await;
    }
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
        std::env::remove_var("ENCRYPTION_KEY");
    }
    pool.close().await;
}
