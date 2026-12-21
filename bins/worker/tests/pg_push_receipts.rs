//! MSG-22 acceptance: Expo push receipt checks (the worker
//! `push.receipt` job) over a local fake Expo server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rakazo_adapters::AbortSignal;
use rakazo_adapters::expo_push::ExpoClient;
use rakazo_db::PgJobQueue;
use rakazo_db::push_registrations::{list, register, token_digest};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::push_delivery::{RECEIPT_TASK, receipt_handler};
use rakazo_worker::queue::WorkerQueue;
use serde_json::{Value, json};
use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "test-encryption-key-for-push-0123456789";

async fn connect() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");
    PgJobQueue::new(pool.clone())
        .migrate()
        .await
        .expect("jobs schema");
    pool
}

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|value| value.as_nanos())
            .unwrap_or(0)
    )
}

/// A one-shot-per-connection fake Expo: every request gets the
/// scripted reply; requests are recorded for assertions.
struct FakeExpo {
    requests: Arc<Mutex<Vec<(String, String)>>>,
    reply: Arc<Mutex<(u16, String)>>,
    addr: String,
}

impl FakeExpo {
    async fn start(status: u16, body: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr").to_string();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reply = Arc::new(Mutex::new((status, body.to_owned())));
        let seen = Arc::clone(&requests);
        let scripted = Arc::clone(&reply);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let seen = Arc::clone(&seen);
                let scripted = Arc::clone(&scripted);
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let header_end = loop {
                        if let Some(pos) = find_header_end(&buf) {
                            break pos;
                        }
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    };
                    let headers = String::from_utf8_lossy(&buf[..header_end]).to_lowercase();
                    let content_length: usize = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse().ok())
                        .unwrap_or(0);
                    while buf.len() < header_end + 4 + content_length {
                        match socket.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => buf.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let path = text
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or_default()
                        .to_owned();
                    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
                    seen.lock().expect("lock").push((path, body));
                    let (status, reply_body) = scripted.lock().expect("lock").clone();
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply_body}",
                        reply_body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            requests,
            reply,
            addr,
        }
    }

    fn client(&self) -> ExpoClient {
        ExpoClient::with_parts(
            None,
            vec![Duration::ZERO, Duration::ZERO],
            &format!("http://{}/send", self.addr),
            &format!("http://{}/getReceipts", self.addr),
        )
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().expect("lock").clone()
    }

    fn set_reply(&self, status: u16, body: &str) {
        *self.reply.lock().expect("lock") = (status, body.to_owned());
    }
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

fn ctx() -> JobContext {
    JobContext {
        worker_id: "test-worker".to_owned(),
        stopping: AbortSignal::new(),
        drain: AbortSignal::new(),
        queue: Arc::new(WorkerQueue::memory()),
    }
}

async fn seed_device(pool: &PgPool, tag: &str) -> (String, String, String) {
    let run = uniq(tag);
    let user = format!("user_{run}");
    let session = format!("sess_{run}");
    let token = format!("ExponentPushToken[{run}]");
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt")
           VALUES ($1,'User',$2,'UTC',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&session)
    .bind(&user)
    .bind(format!("tok-{session}"))
    .execute(pool)
    .await
    .expect("session");
    register(pool, KEY, &user, &session, &token, false)
        .await
        .expect("register");
    (user, token, session)
}

async fn run_receipt(
    pool: &PgPool,
    expo: &FakeExpo,
    user: &str,
    token: &str,
) -> Result<HandlerOutcome, String> {
    let handler = receipt_handler(pool.clone(), expo.client());
    let job = rakazo_db::ClaimedJob {
        id: 1,
        name: RECEIPT_TASK.to_owned(),
        payload: json!({
            "userId": user,
            "ticketId": "ticket-1",
            "tokenDigest": token_digest(token),
        }),
        queue_name: None,
        attempts: 1,
        max_attempts: 8,
        replace_key: None,
        locked_by: "test-worker".to_owned(),
    };
    let future = handler(ctx(), job);
    future.await
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn device_not_registered_receipt_drops_the_token() {
    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "dnr").await;
    let expo = FakeExpo::start(
        200,
        r#"{"data":{"ticket-1":{"status":"error","message":"gone","details":{"error":"DeviceNotRegistered"}}}}"#,
    )
    .await;
    let outcome = run_receipt(&pool, &expo, &user, &token)
        .await
        .expect("handler");
    assert!(matches!(outcome, HandlerOutcome::Ack));
    let devices = list(&pool, KEY, &user).await.expect("list");
    assert!(devices.is_empty(), "gone device token dropped: {devices:?}");
    let requests = expo.requests();
    assert_eq!(requests.len(), 1);
    assert!(
        requests[0].0.contains("getReceipts"),
        "path: {}",
        requests[0].0
    );
    let body: Value = serde_json::from_str(&requests[0].1).expect("request json");
    assert_eq!(body.get("ids"), Some(&json!(["ticket-1"])));
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_ok_and_expected_receipts_keep_the_token() {
    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "keep").await;
    let expo = FakeExpo::start(200, r#"{"data":{}}"#).await;
    for body in [
        r#"{"data":{}}"#,
        r#"{"data":{"ticket-1":{"status":"ok"}}}"#,
        r#"{"data":{"ticket-1":{"status":"error","details":{"error":"ProviderError"}}}}"#,
        r#"{"data":{"ticket-1":{"status":"error","details":{"error":"MessageRateExceeded"}}}}"#,
    ] {
        expo.set_reply(200, body);
        let outcome = run_receipt(&pool, &expo, &user, &token)
            .await
            .expect("handler");
        assert!(matches!(outcome, HandlerOutcome::Ack), "acked for {body}");
        assert_eq!(
            list(&pool, KEY, &user).await.expect("list").len(),
            1,
            "token kept for {body}"
        );
    }
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn backed_off_receipt_acks_after_retries_and_keeps_the_token() {
    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "backoff").await;
    let expo = FakeExpo::start(500, r#"{"errors":[{"message":"down"}]}"#).await;
    let outcome = run_receipt(&pool, &expo, &user, &token)
        .await
        .expect("handler");
    assert!(matches!(outcome, HandlerOutcome::Ack));
    assert_eq!(
        expo.requests().len(),
        3,
        "initial try plus two back-off retries"
    );
    assert_eq!(list(&pool, KEY, &user).await.expect("list").len(), 1);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn request_failure_retries_the_job() {
    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "reqfail").await;
    let expo = FakeExpo::start(400, r#"{"errors":[{"message":"boom"}]}"#).await;
    let error = run_receipt(&pool, &expo, &user, &token)
        .await
        .expect_err("handler fails");
    assert_eq!(error, "boom");
    assert_eq!(list(&pool, KEY, &user).await.expect("list").len(), 1);
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn wrapped_payload_still_resolves() {
    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "wrapped").await;
    let expo = FakeExpo::start(
        200,
        r#"{"data":{"ticket-1":{"status":"error","details":{"error":"DeviceNotRegistered"}}}}"#,
    )
    .await;
    let handler = receipt_handler(pool.clone(), expo.client());
    let job = rakazo_db::ClaimedJob {
        id: 2,
        name: RECEIPT_TASK.to_owned(),
        payload: json!({
            "payload": {
                "userId": user,
                "ticketId": "ticket-1",
                "tokenDigest": token_digest(&token),
            },
            "__rakazoLog": {},
        }),
        queue_name: None,
        attempts: 1,
        max_attempts: 8,
        replace_key: None,
        locked_by: "test-worker".to_owned(),
    };
    let outcome = handler(ctx(), job).await.expect("handler");
    assert!(matches!(outcome, HandlerOutcome::Ack));
    assert!(list(&pool, KEY, &user).await.expect("list").is_empty());
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn expo_sender_schedules_receipt_and_shapes_android_payload() {
    use rakazo_contracts::threads::ChatAlertKind;
    use rakazo_db::chat_notices::{
        ChatNotice, DeliverNoticeInput, ExpoPushSender, deliver_chat_notice,
    };

    let pool = connect().await;
    let (user, token, _) = seed_device(&pool, "sender").await;
    // Re-register as an android-sender device.
    let session = format!("sess_and_{user}");
    sqlx::query(
        r#"INSERT INTO "session" (id, "userId", token, "expiresAt", "updatedAt")
           VALUES ($1,$2,$3, now() + interval '24 hours', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&session)
    .bind(&user)
    .bind(format!("tok-{session}"))
    .execute(&pool)
    .await
    .expect("session");
    register(&pool, KEY, &user, &session, &token, true)
        .await
        .expect("register android");

    let expo = FakeExpo::start(200, r#"{"data":[{"status":"ok","id":"ticket-9"}]}"#).await;
    let sender = ExpoPushSender::new(expo.client(), Arc::new(PgJobQueue::new(pool.clone())));
    deliver_chat_notice(
        &pool,
        KEY,
        Some(&sender),
        DeliverNoticeInput {
            space_id: "space_sender".to_owned(),
            recipients: vec![user.clone()],
            notice: ChatNotice {
                kind: ChatAlertKind::Failure,
                title: "Helper".to_owned(),
                body: "it broke".to_owned(),
                bot_id: "bot_sender".to_owned(),
                thread_id: "thread_sender".to_owned(),
                message_id: None,
                run_id: None,
            },
            group_id: None,
            external_conversation_id: None,
            bot: None,
            retry_on_failure: false,
        },
    )
    .await
    .expect("deliver");

    let requests = expo.requests();
    assert_eq!(requests.len(), 1, "one device POST");
    let payload: Value = serde_json::from_str(&requests[0].1).expect("payload json");
    assert_eq!(
        payload.get("to").and_then(Value::as_str),
        Some(token.as_str())
    );
    assert_eq!(
        payload.get("priority").and_then(Value::as_str),
        Some("high"),
        "failure is urgent"
    );
    assert!(
        payload.get("tag").is_none(),
        "android-sender payloads carry no tag"
    );
    let data = payload.get("data").expect("data");
    assert_eq!(
        data.get("notificationTitle").and_then(Value::as_str),
        Some("Helper")
    );
    assert_eq!(data.get("kind").and_then(Value::as_str), Some("failure"));

    let job: Option<(Value,)> = sqlx::query_as(
        "SELECT payload FROM rakazo_jobs WHERE task = 'push.receipt' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&pool)
    .await
    .expect("job query");
    let (payload,) = job.expect("receipt job enqueued");
    assert_eq!(
        payload.get("userId").and_then(Value::as_str),
        Some(user.as_str())
    );
    assert_eq!(
        payload.get("ticketId").and_then(Value::as_str),
        Some("ticket-9")
    );
    assert_eq!(
        payload.get("tokenDigest").and_then(Value::as_str),
        Some(token_digest(&token).as_str())
    );
    let run_at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
        "SELECT run_at FROM rakazo_jobs WHERE task = 'push.receipt' ORDER BY id DESC LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .expect("run_at");
    let due_in = run_at - chrono::Utc::now();
    assert!(
        due_in.num_minutes() >= 14,
        "receipt check waits about fifteen minutes, was {due_in:?}"
    );
}
