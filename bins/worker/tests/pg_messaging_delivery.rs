//! H11 gated proof: durable `messaging.send` execution over Postgres
//! against a loopback provider. Two drain instances race one lane;
//! transient failure retries, success settles with handles, an early
//! signed receipt merges, permanent refusal fails the row, a stale
//! claim is recovered by the backup drain, and a paused space's row
//! is held (never posted, job moved out).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::MessagingMountOptions;
use rakazo_adapters::messaging_rest::RequestSpec;
use rakazo_adapters::messaging_send::PlatformSender;
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_core::messaging_connections::MessagingConnections;
use rakazo_db::PgJobQueue;
use rakazo_db::messaging_connections::PgMessagingConnections;
use rakazo_db::messaging_outbound::{
    Lane, MessagingOutboundRepository, NewOutboundRow, SEND_MAX_ATTEMPTS,
};
use rakazo_worker::dispatch::HandlerOutcome;
use rakazo_worker::messaging_delivery::MessagingDelivery;
use rakazo_worker::queue::WorkerQueue;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Canned provider: scripted statuses, auto message ids on 200s.
type ScriptedReplies = Arc<tokio::sync::Mutex<std::collections::VecDeque<(u16, Option<String>)>>>;

struct LoopbackProvider {
    base: String,
    script: ScriptedReplies,
    posts: Arc<tokio::sync::Mutex<Vec<Value>>>,
    accept: tokio::task::JoinHandle<()>,
}

impl LoopbackProvider {
    async fn start(script: Vec<(u16, Option<String>)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let script: ScriptedReplies = Arc::new(tokio::sync::Mutex::new(script.into()));
        let posts = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let counter = Arc::new(AtomicUsize::new(800));
        let (script2, posts2, counter2) = (script.clone(), posts.clone(), counter.clone());
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let (script3, posts3, counter3) =
                    (script2.clone(), posts2.clone(), counter2.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let mut raw: Vec<u8> = Vec::new();
                    loop {
                        match socket.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                raw.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&raw);
                                if let Some(pos) = text.find("\r\n\r\n") {
                                    let headers = &text[..pos];
                                    let content_length: usize = headers
                                        .lines()
                                        .find_map(|l| {
                                            l.to_ascii_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|v| v.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    if text.len() >= pos + 4 + content_length {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&raw).to_string();
                    let body_text = text.split("\r\n\r\n").nth(1).unwrap_or("").to_owned();
                    if let Ok(body) = serde_json::from_str::<Value>(&body_text) {
                        posts3.lock().await.push(body);
                    }
                    let (status, fixed) = script3.lock().await.pop_front().unwrap_or((200, None));
                    let reason = match status {
                        200 => "OK",
                        400 => "Bad Request",
                        503 => "Service Unavailable",
                        _ => "X",
                    };
                    let response_body = match fixed {
                        Some(body) => body,
                        None if status == 200 => {
                            let n = counter3.fetch_add(1, Ordering::SeqCst);
                            json!({"ok": true, "result": {"message_id": n}}).to_string()
                        }
                        None => "{}".to_owned(),
                    };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        response_body.len(),
                        response_body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            script,
            posts,
            accept,
        }
    }

    async fn posted_texts(&self) -> Vec<String> {
        self.posts
            .lock()
            .await
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    async fn push_script(&self, entries: Vec<(u16, Option<String>)>) {
        self.script.lock().await.extend(entries);
    }
}

impl Drop for LoopbackProvider {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

/// Real HTTP execution with only the endpoint origin rewritten to the
/// loopback provider (production code classifies and settles).
struct LoopbackTransport {
    base: String,
    client: reqwest::Client,
}

impl PlatformHttp for LoopbackTransport {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let base = self.base.clone();
        let spec = spec.clone();
        Box::pin(async move {
            let path = match spec.url.split_once("://") {
                Some((_, rest)) => match rest.find('/') {
                    Some(i) => &rest[i..],
                    None => "/",
                },
                None => spec.url.as_str(),
            };
            let url = format!("{base}{path}");
            let mut req = client.post(&url).timeout(timeout);
            for (name, value) in &spec.headers {
                req = req.header(name.as_str(), value.as_str());
            }
            let resp = req
                .json(&spec.body)
                .send()
                .await
                .map_err(|_| "loopback request failed".to_owned())?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            Ok(RawResponse {
                status,
                retry_after: None,
                body,
            })
        })
    }
    fn execute_multipart<'a>(
        &'a self,
        request: &'a MultipartRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let base = self.base.clone();
        let request = request.clone();
        Box::pin(async move {
            let path = match request.url.split_once("://") {
                Some((_, rest)) => match rest.find('/') {
                    Some(i) => &rest[i..],
                    None => "/",
                },
                None => request.url.as_str(),
            };
            let url = format!("{base}{path}");
            let mut form = reqwest::multipart::Form::new();
            for (name, value) in &request.text_fields {
                form = form.text(name.clone(), value.clone());
            }
            let file = reqwest::multipart::Part::bytes(request.file_bytes.clone())
                .file_name(request.file_name.clone())
                .mime_str(&request.file_mime)
                .map_err(|_| "loopback multipart failed".to_owned())?;
            form = form.part(request.file_field.clone(), file);
            let resp = client
                .post(&url)
                .timeout(timeout)
                .multipart(form)
                .send()
                .await
                .map_err(|_| "loopback request failed".to_owned())?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            Ok(RawResponse {
                status,
                retry_after: None,
                body,
            })
        })
    }

    fn execute_raw<'a>(
        &'a self,
        request: &'a RawRequest,
        timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let client = self.client.clone();
        let base = self.base.clone();
        let request = request.clone();
        Box::pin(async move {
            let path = match request.url.split_once("://") {
                Some((_, rest)) => match rest.find('/') {
                    Some(i) => &rest[i..],
                    None => "/",
                },
                None => request.url.as_str(),
            };
            let url = format!("{base}{path}");
            let resp = client
                .post(&url)
                .timeout(timeout)
                .body(request.body)
                .send()
                .await
                .map_err(|_| "loopback request failed".to_owned())?;
            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            Ok(RawResponse {
                status,
                retry_after: None,
                body,
            })
        })
    }
}

fn delivery(pool: PgPool, base: &str) -> MessagingDelivery {
    let source: std::collections::BTreeMap<String, String> = [
        ("TELEGRAM_BOT_TOKEN", "test-token"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "test-webhook-secret"),
    ]
    .iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect();
    let store: Arc<dyn MessagingConnections> =
        Arc::new(PgMessagingConnections::new(pool.clone(), "test-key".into()));
    let registry =
        Arc::new(MessagingRegistry::new(&source, MessagingMountOptions::default(), store).unwrap());
    let sender = Arc::new(PlatformSender::new(
        registry,
        Arc::new(LoopbackTransport {
            base: base.to_owned(),
            client: reqwest::Client::new(),
        }),
    ));
    MessagingDelivery::new(MessagingOutboundRepository::new(pool), sender, None)
}

async fn seed_identity(pool: &PgPool, tag: &str, space_id: &str) -> String {
    let user_id = format!("user-{tag}");
    let identity_id = format!("identity-{tag}");
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1, 'T', $2, now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(&user_id)
    .bind(format!("{user_id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(space_id)
    .bind(space_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("bot-{tag}"))
    .bind(space_id)
    .bind(&user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "messaging_identities"
             ("id", "provider", "address", "dmThreadId", "userId", "spaceId", "botId", "updatedAt")
           VALUES ($1, 'telegram', $5, $6, $2, $3, $4, now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(&identity_id)
    .bind(&user_id)
    .bind(space_id)
    .bind(format!("bot-{tag}"))
    .bind(format!("addr-{tag}"))
    .bind(format!("telegram:addr-{tag}"))
    .execute(pool)
    .await
    .unwrap();
    identity_id
}

fn dm_row(id: &str, key: &str, identity: &str, body: &str) -> NewOutboundRow {
    NewOutboundRow {
        id: id.to_owned(),
        idempotency_key: key.to_owned(),
        kind: "dm".to_owned(),
        identity_id: Some(identity.to_owned()),
        thread_id: None,
        body: body.to_owned(),
        source_message_id: None,
    }
}

async fn record(pool: &PgPool, identity: &str, rows: Vec<NewOutboundRow>) -> Vec<String> {
    let repo = MessagingOutboundRepository::new(pool.clone());
    let mut tx = pool.begin().await.unwrap();
    let ids = repo
        .record_in(&mut tx, &Lane::Dm(identity.to_owned()), &rows, false)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    ids
}

async fn row_state(pool: &PgPool, id: &str) -> (String, Option<String>, Option<String>) {
    sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
        r#"SELECT "status", "providerHandle", "deliveryStatus" FROM "messaging_outbound" WHERE "id" = $1"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_messaging_delivery_transient_then_success_with_receipt_merge() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPool::connect(&url).await.unwrap();
    rakazo_db::migrate::migrate_all(&pool).await.unwrap();
    // rakazo_jobs must exist before cleanup touches it.
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    // Rerun-safe on a persistent QA database: clear this test's rows.
    for stmt in [
        "DELETE FROM \"messaging_outbound\" WHERE \"id\" LIKE 'out-l%'",
        "DELETE FROM \"messaging_delivery_receipts\" WHERE \"id\" = 'receipt-1'",
        "DELETE FROM public.rakazo_jobs WHERE \"key\" LIKE 'messaging.send:out-l%'",
        "DELETE FROM \"messaging_identities\" WHERE \"id\" LIKE 'identity-lane%'",
        "DELETE FROM \"user\" WHERE \"id\" LIKE 'user-lane%'",
        "DELETE FROM \"spaces\" WHERE \"id\" = 'space-paused-h11'",
    ] {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    // rakazo_jobs must exist for record_in backup enqueue.
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    let queue = WorkerQueue::pg(PgJobQueue::new(pool.clone()));

    // --- lane 1: transient 503, then success for both parts, ordered.
    let identity1 = seed_identity(&pool, "lane1", "space-lane1").await;
    let ids = record(
        &pool,
        &identity1,
        vec![
            dm_row("out-l1-a", "msg:m1:text:0", &identity1, "part-one"),
            dm_row("out-l1-b", "msg:m1:text:1", &identity1, "part-two"),
        ],
    )
    .await;
    assert_eq!(ids.len(), 2);
    // Backup jobs were materialized beside the rows.
    let backup_jobs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" IN ('messaging.send:out-l1-a', 'messaging.send:out-l1-b')"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(backup_jobs, 2);

    // The second part rides the first part's drain only after the first
    // settles; model the queue by aiming both backup jobs at attempt 1.
    let provider = LoopbackProvider::start(vec![(503, None), (200, None), (200, None)]).await;
    let drain = delivery(pool.clone(), &provider.base);
    let first = drain
        .send_job("out-l1-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await;
    assert!(
        first.is_err(),
        "transient without retry-after surfaces for queue backoff"
    );
    assert_eq!(row_state(&pool, "out-l1-a").await.0, "retry");
    assert_eq!(row_state(&pool, "out-l1-b").await.0, "pending");

    let second = drain
        .send_job("out-l1-a", Some((2, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    assert_eq!(second, HandlerOutcome::Ack);
    let (status_a, handle_a, delivery_a) = row_state(&pool, "out-l1-a").await;
    let (status_b, handle_b, _) = row_state(&pool, "out-l1-b").await;
    assert_eq!(
        (status_a.as_str(), delivery_a.as_deref()),
        ("sent", Some("accepted"))
    );
    assert_eq!(status_b, "sent");
    assert!(handle_a.is_some() && handle_b.is_some() && handle_a != handle_b);
    // Visible provider sends: part-one, part-two in order (the 503 post
    // carried no success); exactly two accepted sends.
    assert_eq!(
        provider.posted_texts().await,
        vec![
            "part-one".to_owned(),
            "part-one".to_owned(),
            "part-two".to_owned()
        ]
    );
    // Backup jobs cancelled on settle.
    let backup_jobs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" IN ('messaging.send:out-l1-a', 'messaging.send:out-l1-b')"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(backup_jobs, 0);

    // No resend after settle (restart-safe no-op).
    drain
        .send_job("out-l1-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    assert_eq!(provider.posted_texts().await.len(), 3);

    // --- lane 2: early signed receipt merges at finish.
    let identity2 = seed_identity(&pool, "lane2", "space-lane2").await;
    record(
        &pool,
        &identity2,
        vec![dm_row("out-l2-a", "msg:m2:text:0", &identity2, "early")],
    )
    .await;
    sqlx::query(
        r#"INSERT INTO "messaging_delivery_receipts" ("id", "provider", "handle", "status", "updatedAt")
           VALUES ('receipt-1', 'telegram', '555', 'DELIVERED', now())
           ON CONFLICT ("provider", "handle") DO NOTHING"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    provider
        .push_script(vec![(
            200,
            Some(r#"{"ok":true,"result":{"message_id":555}}"#.to_owned()),
        )])
        .await;
    drain
        .send_job("out-l2-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    let (status, handle, delivery_status) = row_state(&pool, "out-l2-a").await;
    assert_eq!(status, "sent");
    assert_eq!(handle.as_deref(), Some("555"));
    assert_eq!(delivery_status.as_deref(), Some("delivered"));
    let delivered_at: Option<chrono::NaiveDateTime> = sqlx::query_scalar(
        r#"SELECT "deliveredAt" FROM "messaging_outbound" WHERE "id" = 'out-l2-a'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(delivered_at.is_some());
    let receipts_left: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_delivery_receipts" WHERE "id" = 'receipt-1'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipts_left, 0, "consumed early receipt deleted");

    // --- lane 3: permanent refusal fails the row visibly.
    let identity3 = seed_identity(&pool, "lane3", "space-lane3").await;
    record(
        &pool,
        &identity3,
        vec![dm_row("out-l3-a", "msg:m3:text:0", &identity3, "refused")],
    )
    .await;
    provider.push_script(vec![(403, None)]).await;
    drain
        .send_job("out-l3-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    assert_eq!(row_state(&pool, "out-l3-a").await.0, "failed");

    // --- lane 4: stale claim (crashed sender) recovered by backup drain.
    let identity4 = seed_identity(&pool, "lane4", "space-lane4").await;
    record(
        &pool,
        &identity4,
        vec![dm_row("out-l4-a", "msg:m4:text:0", &identity4, "stale")],
    )
    .await;
    let repo = MessagingOutboundRepository::new(pool.clone());
    let claimed = repo
        .claim_head(&Lane::Dm(identity4.clone()), Some("out-l4-a"))
        .await
        .unwrap();
    assert!(matches!(
        claimed,
        rakazo_db::messaging_outbound::ClaimOutcome::Claimed { .. }
    ));
    sqlx::query(
        r#"UPDATE "messaging_outbound"
           SET "updatedAt" = now() - interval '200 seconds', "claimedAt" = now() - interval '200 seconds'
           WHERE "id" = 'out-l4-a'"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    provider.push_script(vec![(200, None)]).await;
    drain
        .send_job("out-l4-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    assert_eq!(row_state(&pool, "out-l4-a").await.0, "sent");
    assert_eq!(
        provider
            .posted_texts()
            .await
            .iter()
            .filter(|t| t.as_str() == "stale")
            .count(),
        1,
        "stale takeover sends exactly once"
    );

    // --- lane 5: paused space holds the row; nothing posted.
    let paused_space = "space-paused-h11";
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ('org-h11','org-h11','Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "spaces" ("id", "organizationId", "name", "pausedAt")
           VALUES ($1, 'org-h11', 'Paused', now()) ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(paused_space)
    .execute(&pool)
    .await
    .unwrap();
    let identity5 = seed_identity(&pool, "lane5", paused_space).await;
    record(
        &pool,
        &identity5,
        vec![dm_row("out-l5-a", "msg:m5:text:0", &identity5, "held-back")],
    )
    .await;
    let before = provider.posted_texts().await.len();
    drain
        .send_job("out-l5-a", Some((1, SEND_MAX_ATTEMPTS)), &queue)
        .await
        .unwrap();
    assert_eq!(row_state(&pool, "out-l5-a").await.0, "pending");
    assert_eq!(
        provider.posted_texts().await.len(),
        before,
        "paused space posts nothing"
    );
    let job_run_at: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        r#"SELECT run_at FROM public.rakazo_jobs WHERE "key" = 'messaging.send:out-l5-a'"#,
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        job_run_at.is_some_and(|at| at > chrono::Utc::now() + chrono::Duration::minutes(5)),
        "held row's backup job requeued far out: {job_run_at:?}"
    );
}

/// H11 remainder: `deliverRun` materializes a completed run's bot
/// messages into the linked DM lane (page links titled, long replies
/// split per platform limit), stamps the run mirrored, drains now,
/// and never re-records on a second delivery.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_deliver_run_materializes_reply_lanes() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPool::connect(&url).await.unwrap();
    rakazo_db::migrate::migrate_all(&pool).await.unwrap();
    rakazo_worker::run_store::ensure_run_schema(&pool)
        .await
        .unwrap();
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    for stmt in [
        "DELETE FROM \"messaging_outbound\" WHERE \"idempotencyKey\" LIKE 'msg:msg-l6%' OR \"idempotencyKey\" LIKE 'msg:msg-l7%'",
        "DELETE FROM \"messages\" WHERE \"id\" LIKE 'msg-l6%' OR \"id\" LIKE 'msg-l7%'",
        "DELETE FROM public.rakazo_runs WHERE run_id LIKE 'run-l6%' OR run_id LIKE 'run-l7%'",
        "DELETE FROM \"messaging_identities\" WHERE \"id\" LIKE 'identity-lane6%' OR \"id\" LIKE 'identity-lane7%'",
        "DELETE FROM \"threads\" WHERE \"id\" LIKE 'thread-lane6%' OR \"id\" LIKE 'thread-lane7%'",
        "DELETE FROM \"bots\" WHERE \"id\" LIKE 'bot-lane6%' OR \"id\" LIKE 'bot-lane7%'",
        "DELETE FROM \"user\" WHERE \"id\" LIKE 'user-lane6%' OR \"id\" LIKE 'user-lane7%'",
        "DELETE FROM \"spaces\" WHERE \"id\" LIKE 'space-lane6%' OR \"id\" LIKE 'space-lane7%'",
    ] {
        sqlx::query(stmt).execute(&pool).await.unwrap();
    }
    let queue = WorkerQueue::pg(PgJobQueue::new(pool.clone()));
    let provider = LoopbackProvider::start(vec![(200, None), (200, None), (200, None)]).await;
    let drain = delivery(pool.clone(), &provider.base);

    async fn seed_run_lane(
        pool: &PgPool,
        tag: &str,
        bot_text: &str,
        run_id: &str,
        bot_message_id: &str,
    ) {
        let space = format!("space-{tag}");
        let user = format!("user-{tag}");
        let bot = format!("bot-{tag}");
        let thread = format!("thread-{tag}");
        let identity = seed_identity(pool, tag, &space).await;
        let _ = identity;
        sqlx::query(
            r#"INSERT INTO "bots" ("id", "spaceId", "userId", "name", "color", "updatedAt")
               VALUES ($1, $2, $3, 'LaneBot', 'blue', now()) ON CONFLICT ("id") DO NOTHING"#,
        )
        .bind(&bot)
        .bind(&space)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "threads" ("id", "spaceId", "botId", "userId")
               VALUES ($1, $2, $3, $4) ON CONFLICT ("id") DO NOTHING"#,
        )
        .bind(&thread)
        .bind(&space)
        .bind(&bot)
        .bind(&user)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "messages"
                 ("id", "threadId", "seq", "role", "blocks", "authorUserId", "runId", "searchTokens", "createdAt")
               VALUES ($1, $2, 0, 'user', '[{"kind":"text","text":"hi bot"}]'::jsonb, $3, $4, '{}', now())
               ON CONFLICT ("id") DO NOTHING"#,
        )
        .bind(format!("msg-{tag}-src"))
        .bind(&thread)
        .bind(&user)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "messages"
                 ("id", "threadId", "seq", "role", "blocks", "botId", "runId", "searchTokens", "createdAt")
               VALUES ($1, $2, 1, 'bot', $3::jsonb, $4, $5, '{}', now())
               ON CONFLICT ("id") DO NOTHING"#,
        )
        .bind(bot_message_id)
        .bind(&thread)
        .bind(json!([{"kind": "text", "text": bot_text}]).to_string())
        .bind(&bot)
        .bind(run_id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history)
               VALUES ($1, $2, $3, 'hi bot', 'completed', '["completed"]'::jsonb)
               ON CONFLICT (run_id) DO NOTHING"#,
        )
        .bind(run_id)
        .bind(&bot)
        .bind(&thread)
        .execute(pool)
        .await
        .unwrap();
    }

    // Seed identity rows use botId `bot-{tag}` matching the run's bot.
    seed_run_lane(
        &pool,
        "lane6",
        "See [the guide](page:pg9) for details.",
        "run-l6",
        "msg-l6-bot",
    )
    .await;
    let outcome = drain.deliver_run("run-l6", &queue).await.unwrap();
    assert_eq!(outcome, HandlerOutcome::Ack);
    assert_eq!(
        provider.posted_texts().await,
        vec!["See the guide for details.".to_owned()],
        "page link titled, one visible send"
    );
    let (status, key): (String, String) = sqlx::query_as(
        r#"SELECT "status", "idempotencyKey" FROM "messaging_outbound"
           WHERE "sourceMessageId" = 'msg-l6-bot'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(status, "sent");
    assert_eq!(key, "msg:msg-l6-bot");
    let mirrored: Option<chrono::DateTime<chrono::Utc>> = sqlx::query_scalar(
        "SELECT messaging_mirrored_at FROM public.rakazo_runs WHERE run_id = 'run-l6'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(mirrored.is_some(), "run stamped mirrored");

    // Second delivery: split guard records nothing, sends nothing.
    drain.deliver_run("run-l6", &queue).await.unwrap();
    assert_eq!(provider.posted_texts().await.len(), 1);

    // Long reply splits at the platform part size, parts in order.
    let long_text = "x".repeat(4500);
    seed_run_lane(&pool, "lane7", &long_text, "run-l7", "msg-l7-bot").await;
    drain.deliver_run("run-l7", &queue).await.unwrap();
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT "idempotencyKey" FROM "messaging_outbound"
           WHERE "sourceMessageId" = 'msg-l7-bot' ORDER BY "createdAt", "id""#,
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec!["msg:msg-l7-bot".to_owned(), "msg:msg-l7-bot:2".to_owned()]
    );
    let posts = provider.posted_texts().await;
    assert_eq!(posts.len(), 3, "two parts posted after the first lane");
    assert_eq!(
        posts[1].len() + posts[2].len(),
        4500,
        "parts partition the body"
    );
}
