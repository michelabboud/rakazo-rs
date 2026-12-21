//! MSG-16 acceptance: a team-chat run's answer is
//! recorded once, in the right thread, with the right
//! text kinds; asks and delegated answers follow.

use std::sync::Arc;
use std::time::Duration;

use rakazo_adapters::messaging_registry::MessagingRegistry;
use rakazo_adapters::messaging_rest::{MessagingMountOptions, RequestSpec};
use rakazo_adapters::messaging_send::PlatformSender;
use rakazo_adapters::messaging_send::http::{
    HttpFuture, MultipartRequest, PlatformHttp, RawRequest, RawResponse,
};
use rakazo_core::messaging_connections::MessagingConnections;
use rakazo_db::PgJobQueue;
use rakazo_db::messaging_connections::PgMessagingConnections;
use rakazo_db::messaging_outbound::MessagingOutboundRepository;
use rakazo_db::team_chat::{NewTeamMessage, TeamChatRepository};
use rakazo_worker::messaging_delivery::MessagingDelivery;
use rakazo_worker::queue::WorkerQueue;
use serde_json::{Value, json};
use sqlx::{PgPool, Row as _, postgres::PgPoolOptions};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct LoopbackTransport {
    base: String,
    client: reqwest::Client,
}

static TRANSPORT_OK: &str = r#"{"ok":true,"ts":"1700.9","channel":"C1"}"#;

impl PlatformHttp for LoopbackTransport {
    fn execute_spec<'a>(
        &'a self,
        spec: &'a RequestSpec,
        _timeout: Duration,
    ) -> HttpFuture<'a, Result<RawResponse, String>> {
        let base = self.base.clone();
        let client = self.client.clone();
        Box::pin(async move {
            let path = match &spec.body {
                Value::Object(map) => map
                    .get("url")
                    .and_then(Value::as_str)
                    .map(|url| {
                        let url = url.trim_start_matches("https://slack.com");
                        url.to_owned()
                    })
                    .unwrap_or_else(|| spec.url.as_str().to_owned()),
                _ => spec.url.as_str().to_owned(),
            };
            let url = format!("{base}{path}");
            let mut req = client.post(&url).timeout(Duration::from_secs(5));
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
                body: json!({ "ok": true, "ts": "1700.9", "channel": "C1" }),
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
                body: json!({ "ok": true, "ts": "1700.9", "channel": "C1" }),
            })
        })
    }
}

async fn start_loopback() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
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
                                let length: usize = headers
                                    .lines()
                                    .find_map(|line| {
                                        line.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .and_then(|value| value.trim().parse().ok())
                                    })
                                    .unwrap_or(0);
                                if text.len() >= pos + 4 + length {
                                    break;
                                }
                            }
                        }
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{TRANSPORT_OK}",
                    TRANSPORT_OK.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn delivery(pool: PgPool, base: &str) -> MessagingDelivery {
    let source: std::collections::BTreeMap<String, String> = [
        ("SLACK_BOT_TOKEN", "xoxb-test"),
        ("SLACK_SIGNING_SECRET", "test-secret"),
        ("SLACK_CLIENT_ID", "cid"),
        ("SLACK_CLIENT_SECRET", "csecret"),
        ("API_URL", base),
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
    let pool = PgPoolOptions::new()
        .max_connections(6)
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
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

struct Fx {
    space: String,
    user: String,
    bot: String,
    bot_name: String,
    conv_db: String,
    thread: String,
    ext_id: String,
    run_id: String,
    #[allow(dead_code)]
    source_id: String,
}

async fn next_seq(pool: &PgPool, thread: &str) -> i64 {
    sqlx::query_scalar::<_, i32>(
        r#"UPDATE threads SET "nextMessageSeq" = "nextMessageSeq" + 1
           WHERE id = $1 RETURNING "nextMessageSeq" - 1"#,
    )
    .bind(thread)
    .fetch_one(pool)
    .await
    .expect("seq") as i64
}

async fn add_message(
    pool: &PgPool,
    fx: &Fx,
    run_id: &str,
    role: &str,
    blocks: Value,
    reply_to: Option<&str>,
) -> String {
    let id = format!("msg_{}", uniq("m"));
    let seq = next_seq(pool, &fx.thread).await;
    sqlx::query(
        r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "botId", "runId",
               "authorUserId", "replyToMessageId", "searchTokens", "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'{}',now())"#,
    )
    .bind(&id)
    .bind(&fx.thread)
    .bind(seq)
    .bind(role)
    .bind(blocks)
    .bind(&fx.bot)
    .bind(run_id)
    .bind(&fx.user)
    .bind(reply_to)
    .execute(pool)
    .await
    .expect("message");
    id
}

/// Seeds a person, conversation, external message and
/// run the way MSG-14's claim leaves them.
async fn setup(
    pool: &PgPool,
    tag: &str,
    conversation_id: &str,
    reply_thread: Option<&str>,
    kind: &str,
    run_status: &str,
    trigger: &str,
) -> Fx {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    let bot_name = "Bot".to_owned();
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .execute(pool)
    .await
    .expect("org");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space')
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&space)
    .execute(pool)
    .await
    .expect("space");
    sqlx::query(
        r#"INSERT INTO "user" (id, name, email, timezone, "updatedAt") VALUES ($1,'Ann',$2,'UTC',now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,$4,'blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(&bot_name)
    .execute(pool)
    .await
    .expect("bot");
    let member = uniq("mem");
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&member)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("member");
    sqlx::query(
        r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$2,$3,'member',now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(format!("sm_{member}"))
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("space member");
    let repo = TeamChatRepository::new(pool.clone());
    let workspace = format!("W-{run}");
    let conversation = repo
        .upsert_conversation(&rakazo_db::team_chat::UpsertConversation {
            provider: "slack",
            workspace_id: &workspace,
            conversation_key: "C1",
            conversation_id,
            display_name: Some("general"),
            participant_names: &[],
            space_id: space.clone(),
            user_id: user.clone(),
            bot_id: bot.clone(),
        })
        .await
        .expect("conversation");
    let thread = conversation.thread_id.clone().expect("thread");
    let event_id = format!(
        "1700.{}",
        uniq("ev")
            .chars()
            .filter(|c| c.is_ascii_digit())
            .take(4)
            .collect::<String>()
    );
    let external = repo
        .record(
            &conversation.id,
            &NewTeamMessage {
                event_id: &event_id,
                kind,
                sender_id: "U1",
                sender_name: "Ann",
                sender_is_bot: false,
                content: "@bot hello",
                reply_thread_id: reply_thread,
            },
            "received",
        )
        .await
        .expect("external");
    // Run + source message, then the claim (running + runId).
    let task_id = format!("task_{run}");
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&user)
    .execute(pool)
    .await
    .expect("task");
    let run_id = format!("run_{run}");
    let fx = Fx {
        space: space.clone(),
        user: user.clone(),
        bot: bot.clone(),
        bot_name,
        conv_db: conversation.id.clone(),
        thread: thread.clone(),
        ext_id: external.id.clone(),
        run_id: run_id.clone(),
        source_id: String::new(),
    };
    let source_id = add_message(
        pool,
        &fx,
        &run_id,
        "user",
        json!([{"kind": "text", "text": "@bot hello"}]),
        None,
    )
    .await;
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "sourceMessageId", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&run_id)
    .bind(&space)
    .bind(&bot)
    .bind(&thread)
    .bind(&task_id)
    .bind(&user)
    .bind(run_status)
    .bind(trigger)
    .bind(&source_id)
    .execute(pool)
    .await
    .expect("run");
    sqlx::query(r#"UPDATE external_messages SET status = 'running', "runId" = $2 WHERE id = $1"#)
        .bind(&external.id)
        .bind(&run_id)
        .execute(pool)
        .await
        .expect("claim");
    Fx { source_id, ..fx }
}

struct OutRow {
    key: String,
    body: String,
    thread_id: Option<String>,
    kind: String,
}

async fn out_rows(pool: &PgPool, fx: &Fx) -> Vec<OutRow> {
    use sqlx::Row as _;
    sqlx::query(
        r#"SELECT "idempotencyKey", body, "threadId", kind FROM messaging_outbound
           WHERE "threadId" IS NOT NULL
             AND "idempotencyKey" LIKE 'external-message:' || $1 || '%'
           ORDER BY "idempotencyKey""#,
    )
    .bind(&fx.ext_id)
    .fetch_all(pool)
    .await
    .expect("rows")
    .iter()
    .map(|row| OutRow {
        key: row.get("idempotencyKey"),
        body: row.get("body"),
        thread_id: row.get("threadId"),
        kind: row.get("kind"),
    })
    .collect()
}

async fn ext_status(pool: &PgPool, fx: &Fx) -> String {
    sqlx::query_scalar(r#"SELECT status FROM external_messages WHERE id = $1"#)
        .bind(&fx.ext_id)
        .fetch_one(pool)
        .await
        .expect("status")
}

async fn cleanup(pool: &PgPool, fx: &Fx) {
    let queries = [
        (
            r#"DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE "spaceId" = $1)"#,
            false,
        ),
        (
            r#"DELETE FROM public.rakazo_jobs WHERE key LIKE 'messaging.%'"#,
            false,
        ),
        (
            r#"DELETE FROM messaging_outbound WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
            false,
        ),
        (
            r#"DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE "spaceId" = $1)"#,
            false,
        ),
        (r#"DELETE FROM runs WHERE "spaceId" = $1"#, false),
        (r#"DELETE FROM tasks WHERE "spaceId" = $1"#, false),
        (
            r#"DELETE FROM messages WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
            false,
        ),
        (
            r#"DELETE FROM external_messages WHERE "externalConversationId" IN (SELECT id FROM external_conversations WHERE "spaceId" = $1)"#,
            false,
        ),
        (r#"DELETE FROM threads WHERE "spaceId" = $1"#, false),
        (
            r#"DELETE FROM external_conversations WHERE "spaceId" = $1"#,
            false,
        ),
        (r#"DELETE FROM bots WHERE "spaceId" = $1"#, false),
        (r#"DELETE FROM space_members WHERE "spaceId" = $1"#, false),
        (r#"DELETE FROM spaces WHERE id = $1"#, false),
        (r#"DELETE FROM "user" WHERE id = $1"#, true),
        (r#"DELETE FROM organization WHERE id = $1"#, false),
    ];
    for (query, is_user) in queries {
        let _ = if is_user {
            sqlx::query(query).bind(&fx.user).execute(pool).await
        } else {
            sqlx::query(query).bind(&fx.space).execute(pool).await
        };
    }
}

async fn deliver(pool: &PgPool, base: &str, run_id: &str) {
    let delivery = delivery(pool.clone(), base);
    let queue = Arc::new(WorkerQueue::pg(PgJobQueue::new(pool.clone())));
    delivery
        .deliver_run(run_id, queue.as_ref())
        .await
        .expect("deliver run");
}

/// Acceptance 1: the recorded thread recombines the
/// room and the reply thread.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn recorded_thread_recombines_room_and_reply() {
    let pool = connect().await;
    let base = start_loopback().await;
    for (conversation_id, reply, expected) in [
        ("slack:C1", Some("1700.1"), "slack:C1:1700.1"),
        ("slack:C1:1700.1", Some("1700.1"), "slack:C1:1700.1"),
        ("slack~inst9:C1", Some("1700.1"), "slack~inst9:C1:1700.1"),
        ("slack:C1", None, "slack:C1"),
    ] {
        let fx = setup(
            &pool,
            "tcr1",
            conversation_id,
            reply,
            "mention",
            "completed",
            "messaging",
        )
        .await;
        add_message(
            &pool,
            &fx,
            &fx.run_id,
            "bot",
            json!([{"kind": "text", "text": "answer"}]),
            None,
        )
        .await;
        deliver(&pool, &base, &fx.run_id).await;
        let rows = out_rows(&pool, &fx).await;
        assert_eq!(rows.len(), 1, "{conversation_id}: one row");
        assert_eq!(
            rows[0].thread_id.as_deref(),
            Some(expected),
            "{conversation_id}"
        );
        assert_eq!(rows[0].kind, "team");
        cleanup(&pool, &fx).await;
    }
}

/// Acceptance 2: the five text-only kinds.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn reply_text_kinds() {
    let pool = connect().await;
    let base = start_loopback().await;
    // Text only.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"Hello "},{"kind":"text","text":"world"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows[0].body, "Hello world");
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    cleanup(&pool, &fx).await;
    // Only a page: the card stands alone.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"page","pageId":"page1","title":"Doc"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].body.contains("Doc"), "card text: {}", rows[0].body);
    cleanup(&pool, &fx).await;
    // Only products.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"products","items":[{"title":"Widget","price":"$3"}]}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert!(
        rows[0].body.contains("Widget"),
        "products: {}",
        rows[0].body
    );
    cleanup(&pool, &fx).await;
    // Nothing: the completed-without-reply sentence.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].body,
        "Bot completed the request without a written reply."
    );
    cleanup(&pool, &fx).await;
    // Products lead, text follows.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"products","items":[{"title":"Widget","price":"$3"}]}]),
        None,
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"Here it is"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert!(
        rows[0].body.contains("Widget"),
        "products lead: {}",
        rows[0].body
    );
    assert!(rows[0].body.contains("Here it is"));
    assert!(rows[0].body.find("Widget").unwrap() < rows[0].body.find("Here").unwrap());
    cleanup(&pool, &fx).await;
    // A page linked in text is titled once, no duplicate card.
    let fx = setup(
        &pool,
        "tcr2",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([
            {"kind":"text","text":"See [Doc](page:page1)"},
            {"kind":"page","pageId":"page1","title":"Doc"}
        ]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(
        rows[0].body.matches("Doc").count(),
        1,
        "titled once: {}",
        rows[0].body
    );
    cleanup(&pool, &fx).await;
}

/// Acceptance 3/4: ambient silence and failure record
/// nothing; a mention failure records the failure row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ambient_silence_and_mention_failure() {
    let pool = connect().await;
    let base = start_loopback().await;
    let fx = setup(
        &pool,
        "tcr3",
        "slack:C1",
        None,
        "ambient",
        "completed",
        "messaging",
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    assert!(
        out_rows(&pool, &fx).await.is_empty(),
        "ambient silence posts nothing"
    );
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    cleanup(&pool, &fx).await;
    let fx = setup(
        &pool,
        "tcr3",
        "slack:C1",
        None,
        "ambient",
        "failed",
        "messaging",
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    assert!(
        out_rows(&pool, &fx).await.is_empty(),
        "ambient failure posts nothing"
    );
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    cleanup(&pool, &fx).await;
    let fx = setup(
        &pool,
        "tcr3",
        "slack:C1",
        None,
        "mention",
        "failed",
        "messaging",
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].key,
        format!("external-message:{}:failure", fx.ext_id)
    );
    assert!(rows[0].body.contains("could not complete"), "failure text");
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    cleanup(&pool, &fx).await;
}

/// Acceptance 5: repeated and concurrent delivery
/// records one answer.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn repeated_and_concurrent_delivery_records_once() {
    let pool = connect().await;
    let base = start_loopback().await;
    let fx = setup(
        &pool,
        "tcr5",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"answer"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    deliver(&pool, &base, &fx.run_id).await;
    assert_eq!(out_rows(&pool, &fx).await.len(), 1);
    cleanup(&pool, &fx).await;
    let fx = setup(
        &pool,
        "tcr5",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"answer"}]),
        None,
    )
    .await;
    let pool_a = pool.clone();
    let pool_b = pool.clone();
    let base_a = base.clone();
    let base_b = base.clone();
    let run_a = fx.run_id.clone();
    let run_b = fx.run_id.clone();
    let (first, second) = tokio::join!(
        deliver(&pool_a, &base_a, &run_a),
        deliver(&pool_b, &base_b, &run_b),
    );
    let _ = (first, second);
    assert_eq!(out_rows(&pool, &fx).await.len(), 1, "one recorded answer");
    cleanup(&pool, &fx).await;
}

/// Acceptance 6: a long answer splits into numbered
/// parts in order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn long_reply_splits_in_order() {
    let pool = connect().await;
    let base = start_loopback().await;
    let fx = setup(
        &pool,
        "tcr6",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    let long = "word ".repeat(6_000);
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":long}]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert!(rows.len() >= 3, "split into parts: {}", rows.len());
    assert_eq!(rows[0].key, format!("external-message:{}", fx.ext_id));
    assert_eq!(rows[1].key, format!("external-message:{}:2", fx.ext_id));
    assert_eq!(rows[2].key, format!("external-message:{}:3", fx.ext_id));
    assert!(rows[0].body.starts_with("word word"));
    cleanup(&pool, &fx).await;
}

const ASK_BLOCK: &str = r#"{"kind":"ask","askType":"question","detail":"Which option?","actions":[{"label":"Yes"},{"label":"No"}]}"#;

/// Acceptance 7: waiting asks post once with the ask
/// link; answered asks never repost.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn asks_post_once_and_never_after_answers() {
    let pool = connect().await;
    let base = start_loopback().await;
    unsafe { std::env::set_var("WEB_ORIGIN", "http://localhost:3000") };
    let fx = setup(
        &pool,
        "tcr7",
        "slack:C1",
        None,
        "mention",
        "running",
        "messaging",
    )
    .await;
    let ask_msg = add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([serde_json::from_str::<Value>(ASK_BLOCK).unwrap()]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    let ask_rows: Vec<_> = rows
        .iter()
        .filter(|row| row.key.contains(":ask:"))
        .collect();
    assert_eq!(
        ask_rows.len(),
        1,
        "one ask row: {:?}",
        rows.iter().map(|r| &r.key).collect::<Vec<_>>()
    );
    assert_eq!(
        ask_rows[0].key,
        format!("external-message:{}:ask:{ask_msg}", fx.ext_id)
    );
    assert!(
        ask_rows[0].body.contains("Which option?"),
        "ask text: {}",
        ask_rows[0].body
    );
    assert!(
        ask_rows[0].body.contains("Answer in the app:"),
        "ask link: {}",
        ask_rows[0].body
    );
    assert_eq!(
        ext_status(&pool, &fx).await,
        "running",
        "asks do not settle"
    );
    // Answer the ask and finish: the final answer posts, no new ask.
    sqlx::query("UPDATE messages SET blocks = '[{\"kind\":\"ask\",\"askType\":\"question\",\"detail\":\"Which option?\",\"status\":\"answered\"}]'::jsonb WHERE id = $1")
        .bind(&ask_msg)
        .execute(&pool)
        .await
        .expect("answer ask");
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"final"}]),
        None,
    )
    .await;
    sqlx::query("UPDATE runs SET status = 'completed' WHERE id = $1")
        .bind(&fx.run_id)
        .execute(&pool)
        .await
        .expect("finish");
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.iter().filter(|r| r.key.contains(":ask:")).count(), 1);
    assert!(
        rows.iter().any(|r| r.body.contains("final")),
        "final answer posted"
    );
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    // A late ask after delivery posts nothing.
    add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([serde_json::from_str::<Value>(ASK_BLOCK).unwrap()]),
        None,
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.iter().filter(|r| r.key.contains(":ask:")).count(), 1);
    unsafe { std::env::remove_var("WEB_ORIGIN") };
    cleanup(&pool, &fx).await;
}

/// Seeds one delegated run in its own thread.
async fn seed_delegated(
    pool: &PgPool,
    fx: &Fx,
    run_id: &str,
    trigger: &str,
    delegated_from: &str,
    status: &str,
) -> String {
    let thread = format!("thread_{}", uniq("d"));
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "helperBotId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,1) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&fx.user)
    .execute(pool)
    .await
    .expect("thread");
    let task_id = format!("task_{}", uniq("d"));
    sqlx::query(
        r#"INSERT INTO tasks (id, "spaceId", "botId", "threadId", "userId", prompt, status, "updatedAt")
           VALUES ($1,$2,$3,$4,$5,'p','running',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&thread)
    .bind(&fx.user)
    .execute(pool)
    .await
    .expect("task");
    let fx_threaded = Fx {
        space: fx.space.clone(),
        user: fx.user.clone(),
        bot: fx.bot.clone(),
        bot_name: fx.bot_name.clone(),
        conv_db: fx.conv_db.clone(),
        thread: thread.clone(),
        ext_id: fx.ext_id.clone(),
        run_id: run_id.to_owned(),
        source_id: String::new(),
    };
    let source = add_message(
        pool,
        &fx_threaded,
        run_id,
        "user",
        json!([{"kind": "text", "text": "delegated"}]),
        None,
    )
    .await;
    sqlx::query(
        r#"INSERT INTO runs (id, "spaceId", "botId", "threadId", "taskId", "userId",
             status, trigger, "sourceMessageId", "delegatedFromRunId", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space)
    .bind(&fx.bot)
    .bind(&thread)
    .bind(&task_id)
    .bind(&fx.user)
    .bind(status)
    .bind(trigger)
    .bind(&source)
    .bind(delegated_from)
    .execute(pool)
    .await
    .expect("delegated run");
    source
}

fn threaded(fx: &Fx, thread: String, run_id: &str) -> Fx {
    Fx {
        space: fx.space.clone(),
        user: fx.user.clone(),
        bot: fx.bot.clone(),
        bot_name: fx.bot_name.clone(),
        conv_db: fx.conv_db.clone(),
        thread,
        ext_id: fx.ext_id.clone(),
        run_id: run_id.to_owned(),
        source_id: String::new(),
    }
}

/// Acceptance 8: a delegation chain of two answers in
/// the origin thread once; a reply-to cycle answers
/// nothing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn delegation_chain_and_cycle() {
    let pool = connect().await;
    let base = start_loopback().await;
    let fx = setup(
        &pool,
        "tcr8",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    let origin_answer = add_message(
        &pool,
        &fx,
        &fx.run_id,
        "bot",
        json!([{"kind":"text","text":"origin answer"}]),
        None,
    )
    .await;
    let run2 = format!("run_{}", uniq("mid"));
    let source2 = seed_delegated(&pool, &fx, &run2, "helper", &fx.run_id, "completed").await;
    sqlx::query("UPDATE messages SET \"replyToMessageId\" = $2 WHERE id = $1")
        .bind(&source2)
        .bind(&origin_answer)
        .execute(&pool)
        .await
        .expect("link2");
    let run3 = format!("run_{}", uniq("leaf"));
    let source3 = seed_delegated(&pool, &fx, &run3, "helper_result", &run2, "completed").await;
    sqlx::query("UPDATE messages SET \"replyToMessageId\" = $2 WHERE id = $1")
        .bind(&source3)
        .bind(&source2)
        .execute(&pool)
        .await
        .expect("link3");
    let leaf_thread: String = sqlx::query_scalar("SELECT \"threadId\" FROM runs WHERE id = $1")
        .bind(&run3)
        .fetch_one(&pool)
        .await
        .expect("leaf thread");
    let leaf_fx = threaded(&fx, leaf_thread, &run3);
    add_message(
        &pool,
        &leaf_fx,
        &run3,
        "bot",
        json!([{"kind":"text","text":"delegated answer"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &run3).await;
    let rows: Vec<(String, String, Option<String>)> = sqlx::query(
        r#"SELECT "idempotencyKey", body, "threadId" FROM messaging_outbound
           WHERE "idempotencyKey" = $1"#,
    )
    .bind(format!("team-chat-run:{run3}"))
    .fetch_all(&pool)
    .await
    .expect("delegated rows")
    .iter()
    .map(|row| {
        (
            row.get::<String, _>(0),
            row.get::<String, _>(1),
            row.get::<Option<String>, _>(2),
        )
    })
    .collect();
    assert_eq!(rows.len(), 1, "one delegated answer: {rows:?}");
    assert_eq!(rows[0].0, format!("team-chat-run:{run3}"));
    assert!(rows[0].1.contains("delegated answer"));
    assert_eq!(
        rows[0].2.as_deref(),
        Some("slack:C1"),
        "in the origin thread"
    );
    cleanup(&pool, &fx).await;

    // Cycle: reply-to links loop without reaching the
    // origin's external message.
    let fx = setup(
        &pool,
        "tcr8",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    let run2 = format!("run_{}", uniq("mid"));
    let source2 = seed_delegated(&pool, &fx, &run2, "helper", &fx.run_id, "completed").await;
    let run3 = format!("run_{}", uniq("leaf"));
    let source3 = seed_delegated(&pool, &fx, &run3, "helper_result", &run2, "completed").await;
    sqlx::query("UPDATE messages SET \"replyToMessageId\" = $2 WHERE id = $1")
        .bind(&source2)
        .bind(&source3)
        .execute(&pool)
        .await
        .expect("cycle2");
    sqlx::query("UPDATE messages SET \"replyToMessageId\" = $2 WHERE id = $1")
        .bind(&source3)
        .bind(&source2)
        .execute(&pool)
        .await
        .expect("cycle3");
    let leaf_thread: String = sqlx::query_scalar("SELECT \"threadId\" FROM runs WHERE id = $1")
        .bind(&run3)
        .fetch_one(&pool)
        .await
        .expect("leaf thread");
    let leaf_fx = threaded(&fx, leaf_thread, &run3);
    add_message(
        &pool,
        &leaf_fx,
        &run3,
        "bot",
        json!([{"kind":"text","text":"never posted"}]),
        None,
    )
    .await;
    deliver(&pool, &base, &run3).await;
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
    )
    .bind(format!("team-chat-run:{run3}"))
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(count, 0, "a cycle answers nothing");
    cleanup(&pool, &fx).await;
}

/// Acceptance 9/10: a sent broadcast row makes a
/// silent answer record nothing; without one the
/// answer posts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn broadcast_row_suppresses_silent_answer() {
    let pool = connect().await;
    let base = start_loopback().await;
    let fx = setup(
        &pool,
        "tcr9",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    sqlx::query(
        r#"INSERT INTO messaging_outbound (id, "idempotencyKey", kind, "threadId", body, status, "providerHandle", "createdAt", "updatedAt")
           VALUES ($1,$2,'team','slack:C1','broadcast text','sent','handle-1',now(),now())"#,
    )
    .bind(format!("out_{}", uniq("b")))
    .bind(format!("team-chat-broadcast:{}:{}:1", fx.conv_db, fx.run_id))
    .execute(&pool)
    .await
    .expect("broadcast row");
    deliver(&pool, &base, &fx.run_id).await;
    assert!(
        out_rows(&pool, &fx).await.is_empty(),
        "broadcast already answered"
    );
    assert_eq!(ext_status(&pool, &fx).await, "delivered");
    cleanup(&pool, &fx).await;

    let fx = setup(
        &pool,
        "tcr9",
        "slack:C1",
        None,
        "mention",
        "completed",
        "messaging",
    )
    .await;
    deliver(&pool, &base, &fx.run_id).await;
    let rows = out_rows(&pool, &fx).await;
    assert_eq!(rows.len(), 1, "no broadcast row: the answer posts");
    assert_eq!(
        rows[0].body,
        "Bot completed the request without a written reply."
    );
    cleanup(&pool, &fx).await;
}
