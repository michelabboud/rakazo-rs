//! MSG-7 acceptance: `deliverRun` dispatch over Postgres
//! (R1-R20). Each test seeds canonical `runs` rows the way
//! MSG-10 writes them and drives the real delivery.

// The loopback provider below is a trimmed copy of the one
// in pg_messaging_delivery.rs (tests cannot share code).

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
use rakazo_db::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::messaging_delivery::{
    MessagingDelivery, messaging_deliver_handler, messaging_progress_handler,
};
use rakazo_worker::queue::WorkerQueue;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct LoopbackProvider {
    base: String,
    accept: tokio::task::JoinHandle<()>,
}

impl LoopbackProvider {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let counter = Arc::new(AtomicUsize::new(900));
        let counter2 = counter.clone();
        let accept = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let counter3 = counter2.clone();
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
                    let n = counter3.fetch_add(1, Ordering::SeqCst);
                    let response_body =
                        json!({"ok": true, "result": {"message_id": n}}).to_string();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        response_body.len(),
                        response_body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            accept,
        }
    }
}

impl Drop for LoopbackProvider {
    fn drop(&mut self) {
        self.accept.abort();
    }
}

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
                .map_err(|_| "loopback failed".to_owned())?;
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
        _request: &'a MultipartRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: json!({}),
            })
        })
    }
    fn execute_raw<'a>(
        &'a self,
        _request: &'a RawRequest,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                retry_after: None,
                body: json!({}),
            })
        })
    }
}

fn delivery(pool: PgPool, base: &str) -> MessagingDelivery {
    let source: std::collections::BTreeMap<String, String> = [
        ("TELEGRAM_BOT_TOKEN", "test-token"),
        ("TELEGRAM_WEBHOOK_SECRET_TOKEN", "test-webhook-secret"),
        ("SENDBLUE_API_KEY_ID", "kid"),
        ("SENDBLUE_API_SECRET", "secret"),
        ("SENDBLUE_SIGNING_SECRET", "signing"),
        ("SENDBLUE_PHONE_NUMBER", "+10000000000"),
        ("LINQ_API_KEY", "linq-key"),
        ("LINQ_SIGNING_SECRET", "linq-signing"),
        ("LINQ_PHONE_NUMBER", "+10000000001"),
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

async fn connect() -> PgPool {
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
    pool
}

fn queue(pool: &PgPool) -> WorkerQueue {
    WorkerQueue::pg(PgJobQueue::new(pool.clone()))
}

async fn cleanup(pool: &PgPool, prefix: &str) {
    // Order matters: children before parents. Fixture ids
    // carry the tag mid-string (bot-m7j-, thread-m7j-, ...),
    // so match by contains; run/peer rows by their run ids.
    let like = format!("%{prefix}%");
    let run_like = format!("run-{prefix}%");
    let task_like = format!("task-run-{prefix}%");
    for stmt in [
        r#"DELETE FROM "messaging_outbound" WHERE id LIKE $1"#,
        r#"DELETE FROM "external_messages" WHERE "runId" LIKE $2"#,
        r#"DELETE FROM "events" WHERE "runId" LIKE $2"#,
        r#"DELETE FROM "messages" WHERE id LIKE $1 OR "runId" LIKE $2"#,
        r#"DELETE FROM "runs" WHERE id LIKE $2"#,
        r#"DELETE FROM public.rakazo_runs WHERE run_id LIKE $2"#,
        r#"DELETE FROM "tasks" WHERE id LIKE $3"#,
        r#"DELETE FROM "messaging_channel_members" WHERE "channelId" LIKE $1"#,
        r#"DELETE FROM "messaging_channels" WHERE id LIKE $1"#,
        r#"DELETE FROM "messaging_identities" WHERE id LIKE $1 OR "botId" LIKE $1"#,
        r#"DELETE FROM "threads" WHERE id LIKE $1"#,
        r#"DELETE FROM "chat_groups" WHERE id LIKE $1"#,
        r#"DELETE FROM "bots" WHERE id LIKE $1"#,
        r#"DELETE FROM "spaces" WHERE id LIKE $1"#,
        r#"DELETE FROM "user" WHERE id LIKE $1"#,
    ] {
        sqlx::query(stmt)
            .bind(&like)
            .bind(&run_like)
            .bind(&task_like)
            .execute(pool)
            .await
            .unwrap();
    }
    sqlx::query(r#"DELETE FROM public.rakazo_jobs WHERE key LIKE $1"#)
        .bind(&like)
        .execute(pool)
        .await
        .unwrap();
}

struct Fx {
    space: String,
    user: String,
    bot: String,
    thread: String,
}

async fn seed_bot(pool: &PgPool, tag: &str, mode: &str, bot_name: &str, deactivated: bool) -> Fx {
    let space = format!("space-{tag}");
    let user = format!("user-{tag}");
    let bot = format!("bot-{tag}");
    let thread = format!("thread-{tag}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&space)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt", "deactivatedAt")
           VALUES ($1,$2,$3,now(), CASE WHEN $4 THEN now() END)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(bot_name)
    .bind(format!("{user}@example.test"))
    .bind(deactivated)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt", "conversationMode")
           VALUES ($1,$2,$3,$4,'blue',now(),$5) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(bot_name)
    .bind(mode)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "threads" (id, "spaceId", "botId", "userId")
           VALUES ($1,$2,$3,$4) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    Fx {
        space,
        user,
        bot,
        thread,
    }
}

async fn seed_identity(pool: &PgPool, id: &str, provider: &str, fx: &Fx) -> String {
    sqlx::query(
        r#"INSERT INTO "messaging_identities"
             (id, provider, address, "dmThreadId", "userId", "spaceId", "botId", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(id)
    .bind(provider)
    .bind(format!("addr-{id}"))
    .bind(format!("{provider}:addr-{id}"))
    .bind(&fx.user)
    .bind(&fx.space)
    .bind(&fx.bot)
    .execute(pool)
    .await
    .unwrap();
    id.to_owned()
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    pool: &PgPool,
    run_id: &str,
    fx: &Fx,
    status: &str,
    trigger: &str,
    source: Option<&str>,
    delegated_from: Option<&str>,
) {
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    if let Some(source_id) = source {
        // The runs FK needs the source row first; the real
        // seed overwrites this placeholder (upsert below).
        sqlx::query(
            r#"INSERT INTO "messages"
                 (id, "threadId", seq, role, blocks, "botId", "runId", "authorUserId", "searchTokens", "createdAt")
               VALUES ($1,$2,$6,'user','[{"kind":"text","text":"pending"}]'::jsonb,$3,$4,$5,'{}',now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(source_id)
        .bind(&fx.thread)
        .bind(&fx.bot)
        .bind(run_id)
        .bind(&fx.user)
        .bind(next_seq())
        .execute(pool)
        .await
        .unwrap();
    }
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "sourceMessageId", "delegatedFromRunId", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .bind(source)
    .bind(delegated_from)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO public.rakazo_runs (run_id, bot_id, thread_id, prompt, status, status_history, trigger, space_id, user_id)
           VALUES ($1,$2,$3,'p',$4,'[]'::jsonb,$5,$6,$7) ON CONFLICT (run_id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.bot)
    .bind(&fx.thread)
    .bind(status)
    .bind(trigger)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
}

struct Msg {
    id: String,
    seq: i32,
    role: &'static str,
    blocks: Value,
    nonce: Option<String>,
    reply_to: Option<String>,
}

fn msg(id: &str, seq: i32, role: &'static str, blocks: Value) -> Msg {
    Msg {
        id: id.to_owned(),
        seq,
        role,
        blocks,
        nonce: None,
        reply_to: None,
    }
}

static SEQ_COUNTER: AtomicUsize = AtomicUsize::new(1000);

fn next_seq() -> i32 {
    SEQ_COUNTER.fetch_add(1, Ordering::SeqCst) as i32
}

async fn seed_message(pool: &PgPool, fx: &Fx, run_id: &str, msg: &Msg) {
    let seq = next_seq();
    let _ = msg.seq;
    sqlx::query(
        r#"INSERT INTO "messages"
             (id, "threadId", seq, role, blocks, "botId", "runId", "authorUserId",
              "clientNonce", "replyToMessageId", "searchTokens", "createdAt")
           VALUES ($1,$2,$3,$4,$5::jsonb,$6,$7,$8,$9,$10,'{}',now())
           ON CONFLICT (id) DO UPDATE SET blocks = EXCLUDED.blocks, seq = EXCLUDED.seq,
               role = EXCLUDED.role, "clientNonce" = EXCLUDED."clientNonce",
               "replyToMessageId" = EXCLUDED."replyToMessageId""#,
    )
    .bind(&msg.id)
    .bind(&fx.thread)
    .bind(seq)
    .bind(msg.role)
    .bind(serde_json::to_string(&msg.blocks).unwrap())
    .bind(&fx.bot)
    .bind(run_id)
    .bind(if msg.role == "user" {
        Some(fx.user.as_str())
    } else {
        None
    })
    .bind(msg.nonce.as_deref())
    .bind(msg.reply_to.as_deref())
    .execute(pool)
    .await
    .unwrap();
}

async fn outbound_bodies(pool: &PgPool, source_message_id: &str) -> Vec<(String, String, String)> {
    sqlx::query_as::<_, (String, String, String)>(
        r#"SELECT "idempotencyKey", kind, body FROM "messaging_outbound"
           WHERE "sourceMessageId" = $1 ORDER BY "createdAt", "idempotencyKey""#,
    )
    .bind(source_message_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn outbound_count(pool: &PgPool, like: &str) -> i64 {
    sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_outbound" WHERE "idempotencyKey" LIKE $1"#,
    )
    .bind(like)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Case 1 (R1): a web-app run records nothing. Case 2 (R6/R7):
/// direct parts and files on Telegram (files) and Sendblue
/// (no files). Case 4 (R12): a second delivery and a
/// pre-recorded first part add no parts but keep files.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_web_run_and_direct_parts_and_files() {
    let pool = connect().await;
    cleanup(&pool, "m7a-").await;
    let fx = seed_bot(&pool, "m7a-", "shared", "Owner Seven", false).await;
    let telegram = seed_identity(&pool, "identity-m7a-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    // Case 1: trigger user -> nothing.
    seed_run(
        &pool,
        "run-m7a-web",
        &fx,
        "completed",
        "user",
        Some("msg-m7a-web-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-web",
        &msg(
            "msg-m7a-web-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-web",
        &msg(
            "msg-m7a-web-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"hello"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7a-web", &q).await.unwrap();
    assert_eq!(
        outbound_count(&pool, "msg:msg-m7a-web%").await,
        0,
        "web run records nothing"
    );

    // Case 2: telegram run with a long message and two files.
    seed_run(
        &pool,
        "run-m7a-tg",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7a-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-tg",
        &msg(
            "msg-m7a-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    let long = "x".repeat(4500);
    seed_message(
        &pool,
        &fx,
        "run-m7a-tg",
        &msg(
            "msg-m7a-long",
            1,
            "bot",
            json!([{"kind":"text","text":long}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-tg",
        &msg(
            "msg-m7a-files",
            2,
            "bot",
            json!([
                {"kind":"text","text":"see attached"},
                {"kind":"image","artifactId":"art-1"},
                {"kind":"file","artifactId":"art-2"}
            ]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7a-tg", &q).await.unwrap();
    let long_rows = outbound_bodies(&pool, "msg-m7a-long").await;
    assert_eq!(long_rows.len(), 2, "long body splits: {long_rows:?}");
    assert_eq!(long_rows[0].0, "msg:msg-m7a-long");
    assert_eq!(long_rows[1].0, "msg:msg-m7a-long:2");
    let file_rows = outbound_bodies(&pool, "msg-m7a-files").await;
    let keys: Vec<&str> = file_rows.iter().map(|(k, _, _)| k.as_str()).collect();
    assert!(
        keys.contains(&"msg:msg-m7a-files:file:art-1")
            && keys.contains(&"msg:msg-m7a-files:file:art-2"),
        "telegram file rows recorded: {keys:?}"
    );
    assert!(file_rows.iter().all(|(_, kind, _)| kind == "dm"));

    // Case 4: deliver again -> split guard, no new rows.
    delivery.deliver_run("run-m7a-tg", &q).await.unwrap();
    assert_eq!(outbound_bodies(&pool, "msg-m7a-long").await.len(), 2);
    assert_eq!(outbound_bodies(&pool, "msg-m7a-files").await.len(), 3);

    // Case 4b: pre-recorded first part suppresses later
    // parts but missing files are still recorded (R12).
    seed_run(
        &pool,
        "run-m7a-split",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7a-s2-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-split",
        &msg(
            "msg-m7a-s2-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7a-split",
        &msg(
            "msg-m7a-s2-bot",
            1,
            "bot",
            json!([
                {"kind":"text","text":"hello again"},
                {"kind":"file","artifactId":"art-9"}
            ]),
        ),
    )
    .await;
    {
        let repo = MessagingOutboundRepository::new(pool.clone());
        let mut tx = pool.begin().await.unwrap();
        repo.record_in(
            &mut tx,
            &Lane::Dm(telegram.clone()),
            &[NewOutboundRow {
                id: "out-m7a-pre".to_owned(),
                idempotency_key: "msg:msg-m7a-s2-bot".to_owned(),
                kind: "dm".to_owned(),
                identity_id: Some(telegram.clone()),
                thread_id: None,
                body: "hello again".to_owned(),
                source_message_id: Some("msg-m7a-s2-bot".to_owned()),
            }],
            false,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    delivery.deliver_run("run-m7a-split", &q).await.unwrap();
    let split_rows = outbound_bodies(&pool, "msg-m7a-s2-bot").await;
    let mut keys: Vec<&str> = split_rows.iter().map(|(k, _, _)| k.as_str()).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        vec!["msg:msg-m7a-s2-bot", "msg:msg-m7a-s2-bot:file:art-9"],
        "R12: {keys:?}"
    );

    // Case 2b: sendblue identity gets text but no file rows.
    let fx2 = seed_bot(&pool, "m7b-", "shared", "Owner Bee", false).await;
    let _sendblue = seed_identity(&pool, "identity-m7b-sb", "sendblue", &fx2).await;
    seed_run(
        &pool,
        "run-m7b-sb",
        &fx2,
        "completed",
        "messaging",
        Some("msg-m7b-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx2,
        "run-m7b-sb",
        &msg(
            "msg-m7b-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx2,
        "run-m7b-sb",
        &msg(
            "msg-m7b-bot",
            1,
            "bot",
            json!([
                {"kind":"text","text":"with file"},
                {"kind":"file","artifactId":"art-3"}
            ]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7b-sb", &q).await.unwrap();
    let sb_rows = outbound_bodies(&pool, "msg-m7b-bot").await;
    assert_eq!(sb_rows.len(), 1, "sendblue records text only: {sb_rows:?}");
    assert_eq!(sb_rows[0].1, "dm");
}

/// Case 3 (R8): a waiting run's question goes out as text;
/// an approval shows only its title; after answering and
/// finishing, the question is left out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_waiting_asks() {
    unsafe { std::env::set_var("WEB_ORIGIN", "https://app.example.test") };
    let pool = connect().await;
    cleanup(&pool, "m7c-").await;
    let fx = seed_bot(&pool, "m7c-", "shared", "Owner Cee", false).await;
    seed_identity(&pool, "identity-m7c-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    seed_run(
        &pool,
        "run-m7c-wait",
        &fx,
        "running",
        "messaging",
        Some("msg-m7c-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7c-wait",
        &msg(
            "msg-m7c-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7c-wait",
        &msg(
            "msg-m7c-ask",
            1,
            "bot",
            json!([
                {"kind":"text","text":"Working on it"},
                {"kind":"ask","status":"pending","text":"Which color?","detail":"Pick one carefully","actions":[{"label":"Red"},{"label":"Blue"}]},
                {"kind":"ask","status":"pending","text":"Approve deploy?","detail":"SECRET DETAIL","approvalEffectId":"eff-1"}
            ]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7c-wait", &q).await.unwrap();
    let rows = outbound_bodies(&pool, "msg-m7c-ask").await;
    assert!(!rows.is_empty(), "waiting ask recorded");
    let body = rows
        .iter()
        .map(|(_, _, b)| b.clone())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(body.contains("Which color?"), "question text: {body}");
    assert!(body.contains("Pick one carefully"), "detail: {body}");
    assert!(
        body.contains("1. Red") && body.contains("2. Blue"),
        "choices: {body}"
    );
    assert!(
        body.contains("Answer in the app: https://app.example.test/app/bot-m7c-"),
        "app link: {body}"
    );
    assert!(body.contains("Approve deploy?"), "approval title: {body}");
    assert!(
        !body.contains("SECRET DETAIL"),
        "approval detail hidden: {body}"
    );

    // Finished run whose ask is answered: question left out.
    seed_run(
        &pool,
        "run-m7c-done",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7c-d2-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7c-done",
        &msg(
            "msg-m7c-d2-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7c-done",
        &msg(
            "msg-m7c-d2-bot",
            1,
            "bot",
            json!([
                {"kind":"text","text":"All done"},
                {"kind":"ask","status":"answered","text":"Which color?","answer":"Red"}
            ]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7c-done", &q).await.unwrap();
    let done_rows = outbound_bodies(&pool, "msg-m7c-d2-bot").await;
    assert_eq!(done_rows.len(), 1);
    assert_eq!(done_rows[0].2, "All done");
    unsafe { std::env::remove_var("WEB_ORIGIN") };
}

/// Case 5 (R9): progress sends only the interim messages
/// before the first sending non-progress message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_progress_cutoff() {
    let pool = connect().await;
    cleanup(&pool, "m7d-").await;
    let fx = seed_bot(&pool, "m7d-", "shared", "Owner Dee", false).await;
    seed_identity(&pool, "identity-m7d-tg", "telegram", &fx).await;
    let provider = LoopbackProvider::start().await;

    seed_run(
        &pool,
        "run-m7d",
        &fx,
        "running",
        "messaging",
        Some("msg-m7d-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7d",
        &msg(
            "msg-m7d-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    let mut progress = msg(
        "msg-m7d-p1",
        1,
        "bot",
        json!([{"kind":"text","text":"still working"}]),
    );
    progress.nonce = Some("user-progress:run-m7d:0:abc".to_owned());
    seed_message(&pool, &fx, "run-m7d", &progress).await;
    seed_message(
        &pool,
        &fx,
        "run-m7d",
        &msg("msg-m7d-card", 2, "bot", json!([{"kind":"app"}])),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7d",
        &msg(
            "msg-m7d-final",
            3,
            "bot",
            json!([{"kind":"text","text":"final text"}]),
        ),
    )
    .await;

    let ctx = JobContext {
        worker_id: "test".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(queue(&pool)),
    };
    let _ = &ctx;
    let job = rakazo_db::ClaimedJob {
        id: 1,
        name: "messaging.progress".to_owned(),
        payload: json!({"runId": "run-m7d"}),
        queue_name: None,
        attempts: 1,
        max_attempts: 5,
        replace_key: None,
        locked_by: "test".to_owned(),
    };
    let handler = messaging_progress_handler(Arc::new(delivery_for_reuse(&pool, &provider.base)));
    let outcome = handler(ctx, job).await.unwrap();
    assert_eq!(outcome, HandlerOutcome::Ack);
    assert_eq!(
        outbound_bodies(&pool, "msg-m7d-p1").await.len(),
        1,
        "progress beat recorded"
    );
    assert_eq!(
        outbound_bodies(&pool, "msg-m7d-card").await.len(),
        0,
        "held at the card"
    );
    assert_eq!(
        outbound_bodies(&pool, "msg-m7d-final").await.len(),
        0,
        "held after the card"
    );
}

/// delivery() consumes the pool by value; this helper is
/// only for the progress handler test above.
fn delivery_for_reuse(pool: &PgPool, base: &str) -> MessagingDelivery {
    delivery(pool.clone(), base)
}

/// Case 6 (R5): a member's private-bot run goes to the
/// member's identity, never the owner's.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_private_member_routing() {
    let pool = connect().await;
    cleanup(&pool, "m7e-").await;
    let fx = seed_bot(&pool, "m7e-", "private", "Owner Ee", false).await;
    let member = "user-m7e-member".to_owned();
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,'Member','m7e-member@example.test',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&member)
    .execute(&pool)
    .await
    .unwrap();
    // Member thread: memberBotId set, memberUserId = member.
    let member_thread = "thread-m7e-member";
    sqlx::query(
        r#"INSERT INTO "threads" (id, "spaceId", "memberBotId", "memberUserId", "userId")
           VALUES ($1,$2,$3,$4,$5) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(member_thread)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&member)
    .bind(&member)
    .execute(&pool)
    .await
    .unwrap();
    // Owner identity exists; member identity exists too.
    seed_identity(&pool, "identity-m7e-owner", "telegram", &fx).await;
    sqlx::query(
        r#"INSERT INTO "messaging_identities"
             (id, provider, address, "dmThreadId", "userId", "spaceId", "botId", "updatedAt")
           VALUES ('identity-m7e-member','telegram','addr-member','telegram:addr-member',$1,$2,$3,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&member)
    .bind(&fx.space)
    .bind(&fx.bot)
    .execute(&pool)
    .await
    .unwrap();

    // A run in the member thread uses a context on the
    // member thread.
    let mfx = Fx {
        space: fx.space.clone(),
        user: member.clone(),
        bot: fx.bot.clone(),
        thread: member_thread.to_owned(),
    };
    seed_run(
        &pool,
        "run-m7e-member",
        &mfx,
        "completed",
        "messaging",
        Some("msg-m7e-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &mfx,
        "run-m7e-member",
        &msg(
            "msg-m7e-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &mfx,
        "run-m7e-member",
        &msg(
            "msg-m7e-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"for the member"}]),
        ),
    )
    .await;

    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);
    delivery.deliver_run("run-m7e-member", &q).await.unwrap();
    let identity_id: Option<String> = sqlx::query_scalar(
        r#"SELECT "identityId" FROM "messaging_outbound" WHERE "sourceMessageId" = 'msg-m7e-bot'"#,
    )
    .fetch_optional(&pool)
    .await
    .unwrap()
    .flatten();
    assert_eq!(
        identity_id.as_deref(),
        Some("identity-m7e-member"),
        "member identity only"
    );
}

/// Case 7 (R4): bot_message runs — quiet talk stays, a
/// failure goes, an answer to this bot's own request goes,
/// and a reply-only platform (linq) gets nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_bot_message_rules() {
    let pool = connect().await;
    cleanup(&pool, "m7f-").await;
    let fx = seed_bot(&pool, "m7f-", "shared", "Owner Eff", false).await;
    seed_identity(&pool, "identity-m7f-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);
    let peer_bot = "bot-m7f-peer";

    // Quiet: result intent that answers no request of ours.
    seed_run(
        &pool,
        "run-m7f-quiet",
        &fx,
        "completed",
        "bot_message",
        Some("msg-m7f-q-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7f-quiet", &msg("msg-m7f-q-src", 0, "user", json!([{"kind":"bot_message_received","fromBotId":peer_bot,"intent":"fyi","text":"heads up"}]))).await;
    seed_message(
        &pool,
        &fx,
        "run-m7f-quiet",
        &msg(
            "msg-m7f-q-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"quiet reply"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7f-quiet", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7f-q-bot").await.len(),
        0,
        "quiet talk stays"
    );

    // Failed: goes out in full.
    seed_run(
        &pool,
        "run-m7f-fail",
        &fx,
        "failed",
        "bot_message",
        Some("msg-m7f-f-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7f-fail", &msg("msg-m7f-f-src", 0, "user", json!([{"kind":"bot_message_received","fromBotId":peer_bot,"intent":"fyi","text":"do it"}]))).await;
    seed_message(
        &pool,
        &fx,
        "run-m7f-fail",
        &msg(
            "msg-m7f-f-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"it failed"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7f-fail", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7f-f-bot").await.len(),
        1,
        "failure goes"
    );

    // Answer to our own request: result intent replying to
    // our bot_message_sent request -> goes.
    seed_run(
        &pool,
        "run-m7f-ans",
        &fx,
        "completed",
        "bot_message",
        Some("msg-m7f-a-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7f-ans", &msg("msg-m7f-a-req", 0, "bot", json!([{"kind":"bot_message_sent","toBotId":peer_bot,"intent":"request","text":"what is the status?"}]))).await;
    let mut src = msg(
        "msg-m7f-a-src",
        1,
        "user",
        json!([{"kind":"bot_message_received","fromBotId":peer_bot,"intent":"result","text":"all good"}]),
    );
    src.reply_to = Some("msg-m7f-a-req".to_owned());
    seed_message(&pool, &fx, "run-m7f-ans", &src).await;
    seed_message(
        &pool,
        &fx,
        "run-m7f-ans",
        &msg(
            "msg-m7f-a-bot",
            2,
            "bot",
            json!([{"kind":"text","text":"the answer"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7f-ans", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7f-a-bot").await.len(),
        1,
        "answer to own request goes"
    );

    // Reply-only platform: linq identity gets nothing,
    // even for a failure.
    let fx2 = seed_bot(&pool, "m7g-", "shared", "Owner Gee", false).await;
    seed_identity(&pool, "identity-m7g-linq", "linq", &fx2).await;
    seed_run(
        &pool,
        "run-m7g-fail",
        &fx2,
        "failed",
        "bot_message",
        Some("msg-m7g-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx2, "run-m7g-fail", &msg("msg-m7g-src", 0, "user", json!([{"kind":"bot_message_received","fromBotId":peer_bot,"intent":"fyi","text":"do it"}]))).await;
    seed_message(
        &pool,
        &fx2,
        "run-m7g-fail",
        &msg(
            "msg-m7g-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"failed quietly"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7g-fail", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7g-bot").await.len(),
        0,
        "reply-only platform gets nothing"
    );
}

/// Case 8 (R3): helper_result — plain goes, an unmarked
/// steering event holds it, a group result after a private
/// answer stays.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_helper_result_rules() {
    let pool = connect().await;
    cleanup(&pool, "m7h-").await;
    let fx = seed_bot(&pool, "m7h-", "shared", "Owner Aitch", false).await;
    seed_identity(&pool, "identity-m7h-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    // Plain: messaging origin, no steering events.
    seed_run(
        &pool,
        "run-m7h-origin",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7h-o-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-origin",
        &msg(
            "msg-m7h-o-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_run(
        &pool,
        "run-m7h-helper",
        &fx,
        "completed",
        "helper_result",
        Some("msg-m7h-h-src"),
        Some("run-m7h-origin"),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-helper",
        &msg(
            "msg-m7h-h-src",
            1,
            "user",
            json!([{"kind":"text","text":"result in"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-helper",
        &msg(
            "msg-m7h-h-bot",
            2,
            "bot",
            json!([{"kind":"text","text":"helper says"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7h-helper", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7h-h-bot").await.len(),
        1,
        "plain helper result goes"
    );

    // Unmarked steering claim: stays.
    seed_run(
        &pool,
        "run-m7h-o2",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7h-o2-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-o2",
        &msg(
            "msg-m7h-o2-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_run(
        &pool,
        "run-m7h-h2",
        &fx,
        "completed",
        "helper_result",
        Some("msg-m7h-h2-src"),
        Some("run-m7h-o2"),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-h2",
        &msg(
            "msg-m7h-h2-src",
            1,
            "user",
            json!([{"kind":"text","text":"in"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-h2",
        &msg(
            "msg-m7h-h2-bot",
            2,
            "bot",
            json!([{"kind":"text","text":"steered says"}]),
        ),
    )
    .await;
    sqlx::query(
        r#"INSERT INTO "events" (id, "spaceId", "threadId", "botId", "runId", seq, type, payload)
           VALUES ('event-m7h-1',$1,$2,$3,'run-m7h-h2',900,'run.steering.claimed','{}'::jsonb)"#,
    )
    .bind(&fx.space)
    .bind(&fx.thread)
    .bind(&fx.bot)
    .execute(&pool)
    .await
    .unwrap();
    delivery.deliver_run("run-m7h-h2", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7h-h2-bot").await.len(),
        0,
        "unmarked steering stays"
    );

    // Group origin with a private answered ask: stays.
    seed_group_channel(&pool, "m7h-", &fx).await;
    seed_run(
        &pool,
        "run-m7h-o3",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7h-o3-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7h-o3", &msg("msg-m7h-o3-src", 0, "user", json!([{"kind":"channel_message","channelId":"channel-m7h-","text":"group hi","hop":0}]))).await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-o3",
        &msg(
            "msg-m7h-o3-bot",
            1,
            "bot",
            json!([{"kind":"ask","status":"answered","text":"q?","answer":"yes"}]),
        ),
    )
    .await;
    seed_run(
        &pool,
        "run-m7h-h3",
        &fx,
        "completed",
        "helper_result",
        Some("msg-m7h-h3-src"),
        Some("run-m7h-o3"),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-h3",
        &msg(
            "msg-m7h-h3-src",
            2,
            "user",
            json!([{"kind":"text","text":"in"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7h-h3",
        &msg(
            "msg-m7h-h3-bot",
            3,
            "bot",
            json!([{"kind":"text","text":"group result"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7h-h3", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7h-h3-bot").await.len(),
        0,
        "private answer keeps result out"
    );
}

async fn seed_group_channel(pool: &PgPool, tag: &str, fx: &Fx) {
    let channel_thread = format!("thread-{tag}chan");
    let group_id = format!("group-{tag}chan");
    sqlx::query(
        r#"INSERT INTO "chat_groups" (id, "spaceId", "userId", name, "updatedAt")
           VALUES ($1,$2,$3,'Channel Group',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&group_id)
    .bind(&fx.space)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "threads" (id, "spaceId", "groupId", "userId") VALUES ($1,$2,$3,$4)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&channel_thread)
    .bind(&fx.space)
    .bind(&group_id)
    .bind(&fx.user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "messaging_channels" (id, provider, "threadId", name, "updatedAt")
           VALUES ($1,'telegram',$2,'Test Group',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("channel-{tag}"))
    .bind(&channel_thread)
    .execute(pool)
    .await
    .unwrap();
}

/// Case 9 (R10/R11): a group post carries the sender label,
/// a code-first text starts below it, splits into parts;
/// an answered question keeps it in the app.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_group_post() {
    let pool = connect().await;
    cleanup(&pool, "m7i-").await;
    let fx = seed_bot(&pool, "m7i-", "shared", "Alice Owner", false).await;
    seed_identity(&pool, "identity-m7i-tg", "telegram", &fx).await;
    seed_group_channel(&pool, "m7i-", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    seed_run(
        &pool,
        "run-m7i",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7i-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7i", &msg("msg-m7i-src", 0, "user", json!([{"kind":"channel_message","channelId":"channel-m7i-","text":"group hi","hop":0}]))).await;
    let long_code = format!("```\n{}\n```", "y".repeat(4500));
    seed_message(
        &pool,
        &fx,
        "run-m7i",
        &msg(
            "msg-m7i-bot",
            1,
            "bot",
            json!([{"kind":"text","text":long_code}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7i", &q).await.unwrap();
    let rows = outbound_bodies(&pool, "msg-m7i-bot").await;
    assert_eq!(rows.len(), 2, "group post splits: {rows:?}");
    assert!(
        rows.iter().all(|(_, kind, _)| kind == "group"),
        "kind group"
    );
    assert!(
        rows[0].2.starts_with("Alice's agent:\n\n```"),
        "label then blank line before the fence: {:.40}",
        rows[0].2
    );

    // Answered ask in the run: nothing posts.
    seed_run(
        &pool,
        "run-m7i-2",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7i-2-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7i-2", &msg("msg-m7i-2-src", 0, "user", json!([{"kind":"channel_message","channelId":"channel-m7i-","text":"group hi","hop":0}]))).await;
    seed_message(
        &pool,
        &fx,
        "run-m7i-2",
        &msg(
            "msg-m7i-2-bot",
            1,
            "bot",
            json!([
                {"kind":"text","text":"would post"},
                {"kind":"ask","status":"answered","text":"q?","answer":"yes"}
            ]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7i-2", &q).await.unwrap();
    assert_eq!(
        outbound_bodies(&pool, "msg-m7i-2-bot").await.len(),
        0,
        "answered ask blocks the post"
    );
}

async fn seed_peer(
    pool: &PgPool,
    tag: &str,
    bot_name: &str,
    mode: &str,
    deactivated: bool,
    member_status: &str,
) -> Fx {
    let fx = seed_bot(pool, tag, mode, bot_name, deactivated).await;
    let identity_id = seed_identity(pool, &format!("identity-{tag}tg"), "telegram", &fx).await;
    sqlx::query(
        r#"INSERT INTO "messaging_channel_members" (id, "channelId", address, "identityId", status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{tag}"))
    .bind("channel-m7j-".to_owned())
    .bind(format!("addr-{tag}"))
    .bind(&identity_id)
    .bind(member_status)
    .execute(pool)
    .await
    .unwrap();
    fx
}

/// Case 10/11 (R13-R16): peers — named wakes, unnamed is
/// context, deactivated and invited peers are skipped, hop
/// 100 wakes and 101 does not. Case 11's move is modeled by
/// delivering twice: the nonce keeps the copy at one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_peer_fanout() {
    let pool = connect().await;
    cleanup(&pool, "m7j-").await;
    let fx = seed_bot(&pool, "m7j-", "shared", "Alice Owner", false).await;
    seed_identity(&pool, "identity-m7j-tg", "telegram", &fx).await;
    seed_group_channel(&pool, "m7j-", &fx).await;
    let named = seed_peer(&pool, "m7j-named-", "NamedBot", "shared", false, "approved").await;
    let quiet = seed_peer(&pool, "m7j-quiet-", "QuietBot", "shared", false, "approved").await;
    seed_peer(&pool, "m7j-deact-", "GoneBot", "shared", true, "approved").await;
    seed_peer(&pool, "m7j-invite-", "MaybeBot", "shared", false, "invited").await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    seed_run(
        &pool,
        "run-m7j",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7j-src"),
        None,
    )
    .await;
    seed_message(&pool, &fx, "run-m7j", &msg("msg-m7j-src", 0, "user", json!([{"kind":"channel_message","channelId":"channel-m7j-","text":"group hi","hop":0}]))).await;
    seed_message(
        &pool,
        &fx,
        "run-m7j",
        &msg(
            "msg-m7j-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"hello @NamedBot, please look"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7j", &q).await.unwrap();

    // Named peer: a waking messaging run in its thread.
    let named_runs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM runs WHERE "botId" = $1 AND trigger = 'messaging'"#,
    )
    .bind(&named.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(named_runs, 1, "named peer wakes");
    let named_msgs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging-peer:msg-m7j-bot:' || $2"#,
    )
    .bind(&named.thread)
    .bind(&named.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(named_msgs, 1, "named peer copy once");

    // Unnamed peer: context message, no run.
    let quiet_msgs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" = 'messaging-peer:msg-m7j-bot:' || $2"#,
    )
    .bind(&quiet.thread)
    .bind(&quiet.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(quiet_msgs, 1, "quiet peer gets context copy");
    let quiet_runs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM runs WHERE "botId" = $1 AND trigger = 'messaging'"#,
    )
    .bind(&quiet.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(quiet_runs, 0, "quiet peer does not wake");

    // Deactivated and invited peers got nothing: their
    // threads hold no peer copy for this message.
    for (tag, thread_name) in [
        ("m7j-deact-", "thread-m7j-deact-"),
        ("m7j-invite-", "thread-m7j-invite-"),
    ] {
        let count: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM messages
               WHERE "threadId" = $1 AND "clientNonce" LIKE 'messaging-peer:msg-m7j-bot:%'"#,
        )
        .bind(thread_name)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(count, 0, "{tag} peer skipped");
    }

    // Second delivery: nonces keep every copy at one (R16).
    delivery.deliver_run("run-m7j", &q).await.unwrap();
    let named_msgs2: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages WHERE "threadId" = $1 AND "clientNonce" LIKE 'messaging-peer:%'"#,
    )
    .bind(&named.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(named_msgs2, 1);

    // Hop budget: source hop 99 -> hop 100 wakes; source
    // hop 100 -> hop 101 is context only.
    seed_run(
        &pool,
        "run-m7j-h100",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7j-h100-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7j-h100",
        &msg(
            "msg-m7j-h100-src",
            0,
            "user",
            json!([{"kind":"channel_message","channelId":"channel-m7j-","text":"deep","hop":99}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7j-h100",
        &msg(
            "msg-m7j-h100-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"hey @NamedBot again"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7j-h100", &q).await.unwrap();
    // Hop 100 wakes: a messaging run is sourced at the copy
    // (created there, or the copy steered into a busy run).
    let h100_wakes: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages m
           WHERE m."threadId" = $1 AND m."clientNonce" = 'messaging-peer:msg-m7j-h100-bot:' || $2
             AND (m."runId" IS NOT NULL
                  OR EXISTS (SELECT 1 FROM runs r WHERE r."sourceMessageId" = m.id))"#,
    )
    .bind(&named.thread)
    .bind(&named.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(h100_wakes, 1, "hop 100 still wakes");

    seed_run(
        &pool,
        "run-m7j-h101",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7j-h101-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7j-h101",
        &msg(
            "msg-m7j-h101-src",
            0,
            "user",
            json!([{"kind":"channel_message","channelId":"channel-m7j-","text":"deep","hop":100}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7j-h101",
        &msg(
            "msg-m7j-h101-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"hey @NamedBot once more"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7j-h101", &q).await.unwrap();
    // Hop 101 is context only: copy present, no run sourced
    // at it and none linked.
    let h101_copy: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages
           WHERE "threadId" = $1 AND "clientNonce" = 'messaging-peer:msg-m7j-h101-bot:' || $2"#,
    )
    .bind(&named.thread)
    .bind(&named.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(h101_copy, 1, "hop 101 copy is context");
    let h101_wakes: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messages m
           WHERE m."threadId" = $1 AND m."clientNonce" = 'messaging-peer:msg-m7j-h101-bot:' || $2
             AND (m."runId" IS NOT NULL
                  OR EXISTS (SELECT 1 FROM runs r WHERE r."sourceMessageId" = m.id))"#,
    )
    .bind(&named.thread)
    .bind(&named.bot)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(h101_wakes, 0, "hop 101 does not wake");
}

/// Case 12 (R2/acceptance): bot blocks sealed with an
/// unavailable key make the job retry (Err, nothing sent);
/// a source that cannot be read keeps everything in the app.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_unreadable_blocks() {
    let pool = connect().await;
    cleanup(&pool, "m7k-").await;
    let fx = seed_bot(&pool, "m7k-", "shared", "Owner Kay", false).await;
    seed_identity(&pool, "identity-m7k-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);
    let garbage = json!({"sealed": "not-a-real-ciphertext"});

    // Bot message unreadable -> retry, nothing recorded.
    seed_run(
        &pool,
        "run-m7k-bot",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7k-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7k-bot",
        &msg(
            "msg-m7k-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7k-bot",
        &msg("msg-m7k-bot", 1, "bot", garbage.clone()),
    )
    .await;
    let outcome = delivery.deliver_run("run-m7k-bot", &q).await;
    assert!(outcome.is_err(), "unreadable bot blocks retry the job");
    assert_eq!(outbound_bodies(&pool, "msg-m7k-bot").await.len(), 0);

    // Source unreadable -> Ack, nothing recorded.
    seed_run(
        &pool,
        "run-m7k-src",
        &fx,
        "completed",
        "messaging",
        Some("msg-m7k-bad-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7k-src",
        &msg("msg-m7k-bad-src", 0, "user", garbage),
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7k-src",
        &msg(
            "msg-m7k-ok-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"reply"}]),
        ),
    )
    .await;
    let outcome = delivery.deliver_run("run-m7k-src", &q).await.unwrap();
    assert_eq!(outcome, HandlerOutcome::Ack);
    assert_eq!(
        outbound_bodies(&pool, "msg-m7k-ok-bot").await.len(),
        0,
        "unreadable source stays in app"
    );
}

/// Case 13 (R18): `messaging.deliver` without a run id
/// drains every waiting lane.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_deliver_drains_all() {
    let pool = connect().await;
    cleanup(&pool, "m7l-").await;
    let fx = seed_bot(&pool, "m7l-", "shared", "Owner Ell", false).await;
    let identity = seed_identity(&pool, "identity-m7l-tg", "telegram", &fx).await;
    let fx2 = seed_bot(&pool, "m7l2-", "shared", "Owner Two", false).await;
    let identity2 = seed_identity(&pool, "identity-m7l2-tg", "telegram", &fx2).await;
    seed_group_channel(&pool, "m7l-", &fx).await;
    let repo = MessagingOutboundRepository::new(pool.clone());
    for (id, key, lane, body) in [
        (
            "out-m7l-1",
            "msg:seed-1",
            Lane::Dm(identity.clone()),
            "lane one",
        ),
        (
            "out-m7l-2",
            "msg:seed-2",
            Lane::Dm(identity2.clone()),
            "lane two",
        ),
    ] {
        let mut tx = pool.begin().await.unwrap();
        let (identity_id, thread_id) = match &lane {
            Lane::Dm(i) => (Some(i.clone()), None),
            Lane::Thread(t) => (None, Some(t.clone())),
        };
        repo.record_in(
            &mut tx,
            &lane,
            &[NewOutboundRow {
                id: id.to_owned(),
                idempotency_key: key.to_owned(),
                kind: "dm".to_owned(),
                identity_id,
                thread_id,
                body: body.to_owned(),
                source_message_id: None,
            }],
            false,
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
    }
    let provider = LoopbackProvider::start().await;
    let delivery = Arc::new(delivery(pool.clone(), &provider.base));
    let handler = messaging_deliver_handler(delivery);
    let ctx = JobContext {
        worker_id: "test".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(queue(&pool)),
    };
    let job = rakazo_db::ClaimedJob {
        id: 2,
        name: "messaging.deliver".to_owned(),
        payload: json!({}),
        queue_name: None,
        attempts: 1,
        max_attempts: 5,
        replace_key: None,
        locked_by: "test".to_owned(),
    };
    let outcome = handler(ctx, job).await.unwrap();
    assert_eq!(outcome, HandlerOutcome::Ack);
    let sent: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_outbound" WHERE id IN ('out-m7l-1','out-m7l-2') AND status = 'sent'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(sent, 2, "both waiting lanes drained");
}

/// Case 14 (R20): settling a chat run schedules exactly
/// one reply job in the same transaction (90 s out, or due
/// now when cancelled); a web run schedules none; the
/// delivery itself cancels the job and delivers once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_reply_r20_scheduling() {
    let pool = connect().await;
    cleanup(&pool, "m7m-").await;
    let fx = seed_bot(&pool, "m7m-", "shared", "Owner Em", false).await;
    seed_identity(&pool, "identity-m7m-tg", "telegram", &fx).await;
    let q = queue(&pool);
    let provider = LoopbackProvider::start().await;
    let delivery = delivery(pool.clone(), &provider.base);

    async fn settle(pool: &PgPool, run_id: &str, outcome: &str) -> bool {
        let mut conn = pool.acquire().await.unwrap();
        rakazo_db::run_cancellation::settle_canonical_run(&mut conn, run_id, outcome, None)
            .await
            .unwrap()
    }
    async fn reply_job(pool: &PgPool, run_id: &str) -> Option<chrono::DateTime<chrono::Utc>> {
        sqlx::query_scalar(r#"SELECT run_at FROM public.rakazo_jobs WHERE key = $1"#)
            .bind(format!("messaging.reply:{run_id}"))
            .fetch_optional(pool)
            .await
            .unwrap()
            .flatten()
    }

    // Completed messaging run: job due in ~90 s.
    seed_run(
        &pool,
        "run-m7m-done",
        &fx,
        "running",
        "messaging",
        Some("msg-m7m-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7m-done",
        &msg(
            "msg-m7m-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    let before = chrono::Utc::now();
    assert!(settle(&pool, "run-m7m-done", "completed").await);
    let due = reply_job(&pool, "run-m7m-done")
        .await
        .expect("reply job scheduled");
    assert!(
        due >= before + chrono::Duration::seconds(80)
            && due <= before + chrono::Duration::seconds(100),
        "90s out: {due}"
    );

    // Delivery cancels the scheduled job (R17) and the
    // already-written reply goes out once.
    seed_message(
        &pool,
        &fx,
        "run-m7m-done",
        &msg(
            "msg-m7m-bot",
            1,
            "bot",
            json!([{"kind":"text","text":"done reply"}]),
        ),
    )
    .await;
    delivery.deliver_run("run-m7m-done", &q).await.unwrap();
    assert!(
        reply_job(&pool, "run-m7m-done").await.is_none(),
        "job cancelled by delivery"
    );
    assert_eq!(outbound_bodies(&pool, "msg-m7m-bot").await.len(), 1);

    // Cancelled: due now.
    seed_run(
        &pool,
        "run-m7m-cancel",
        &fx,
        "running",
        "messaging",
        Some("msg-m7m-c-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7m-cancel",
        &msg(
            "msg-m7m-c-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    let before = chrono::Utc::now();
    assert!(settle(&pool, "run-m7m-cancel", "cancelled").await);
    let due = reply_job(&pool, "run-m7m-cancel")
        .await
        .expect("cancel job scheduled");
    assert!(
        due <= before + chrono::Duration::seconds(10),
        "cancel due now: {due}"
    );

    // Failed bot_message run also schedules.
    seed_run(
        &pool,
        "run-m7m-fail",
        &fx,
        "running",
        "bot_message",
        Some("msg-m7m-f-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7m-fail",
        &msg(
            "msg-m7m-f-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    assert!(settle(&pool, "run-m7m-fail", "failed").await);
    assert!(
        reply_job(&pool, "run-m7m-fail").await.is_some(),
        "failed schedules"
    );

    // Web run: none.
    seed_run(
        &pool,
        "run-m7m-web",
        &fx,
        "running",
        "user",
        Some("msg-m7m-w-src"),
        None,
    )
    .await;
    seed_message(
        &pool,
        &fx,
        "run-m7m-web",
        &msg(
            "msg-m7m-w-src",
            0,
            "user",
            json!([{"kind":"text","text":"hi"}]),
        ),
    )
    .await;
    assert!(settle(&pool, "run-m7m-web", "completed").await);
    assert!(
        reply_job(&pool, "run-m7m-web").await.is_none(),
        "web run schedules none"
    );
}
