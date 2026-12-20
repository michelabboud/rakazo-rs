//! MSG-11 worker acceptance over PG: the backup settle
//! job (F14), paused-space holds (F13), sealed text
//! (F2) and the named-queue order SQL (F5/F10).

use std::sync::Arc;

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, MasterKey};
use rakazo_db::queue_order::{pending_until, release_followers_in};
use rakazo_db::space_hold;
use rakazo_db::{ClaimedJob, PgJobQueue};
use rakazo_worker::dispatch::{HandlerOutcome, JobContext};
use rakazo_worker::messaging_delivery::messaging_send_handler;
use rakazo_worker::messaging_settle::{SETTLE_TASK, SettlePayload, settle_handler};
use rakazo_worker::queue::WorkerQueue;
use sqlx::{PgPool, postgres::PgPoolOptions};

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

struct Person {
    space: String,
    user: String,
    bot: String,
    thread: String,
    identity: String,
}

async fn person(pool: &PgPool, tag: &str, mode: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    let thread = format!("thread_{run}");
    let identity = format!("identity_{run}");
    let address = format!("addr_{run}");
    for sql in [
        r#"INSERT INTO organization (id, slug, name, "createdAt") VALUES ($1,$1,'Org',now()) ON CONFLICT (id) DO NOTHING"#,
        r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1,$2,'Space') ON CONFLICT (id) DO NOTHING"#,
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now()) ON CONFLICT (id) DO NOTHING"#,
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',$4,now()) ON CONFLICT (id) DO NOTHING"#,
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'telegram',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    ] {
        let mut query = sqlx::query(sql);
        query = match sql {
            s if s.contains("organization (id") => query.bind(&space),
            s if s.contains("spaces") => query.bind(&space).bind(&space),
            s if s.contains("\"user\"") => query
                .bind(&user)
                .bind("Ann")
                .bind(format!("{user}@example.invalid")),
            s if s.contains("bots") => query.bind(&bot).bind(&space).bind(&user).bind(mode),
            s if s.contains("threads") => query.bind(&thread).bind(&space).bind(&bot).bind(&user),
            _ => query
                .bind(&identity)
                .bind(&address)
                .bind(&user)
                .bind(&space)
                .bind(&bot),
        };
        query.execute(pool).await.expect("seed row");
    }
    Person {
        space,
        user,
        bot,
        thread,
        identity,
    }
}

fn payload(p: &Person, handle: &str, text: &str) -> SettlePayload {
    SettlePayload {
        provider: "telegram".to_owned(),
        handle: handle.to_owned(),
        identity_id: p.identity.clone(),
        space_id: p.space.clone(),
        bot_id: p.bot.clone(),
        received_at: chrono::Utc::now().timestamp_millis(),
        text: text.to_owned(),
        attachments: vec![],
        follower: None,
    }
}

fn claimed(payload: &SettlePayload) -> ClaimedJob {
    ClaimedJob {
        id: 1,
        name: SETTLE_TASK.to_owned(),
        payload: serde_json::to_value(payload).unwrap(),
        queue_name: Some(format!("messaging.inbound:{}", payload.identity_id)),
        attempts: 1,
        max_attempts: 5,
        replace_key: None,
        locked_by: "test".to_owned(),
    }
}

fn ctx(pool: PgPool) -> JobContext {
    JobContext {
        worker_id: "test".to_owned(),
        stopping: rakazo_adapters::AbortSignal::new(),
        drain: rakazo_adapters::AbortSignal::new(),
        queue: Arc::new(WorkerQueue::pg(PgJobQueue::new(pool))),
    }
}

async fn messages(pool: &PgPool, thread_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT COALESCE(blocks->0->>'text','') FROM messages
           WHERE "threadId" = $1 AND role = 'user' ORDER BY seq ASC"#,
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await
    .expect("messages")
}

async fn seed_artifact(
    pool: &PgPool,
    p: &Person,
    nonce: &str,
    name: &str,
    mime: &str,
    member_user_id: Option<&str>,
) {
    sqlx::query(
        r#"INSERT INTO artifacts (id, "spaceId", "userId", "botId", name, "mimeType", size,
                                  "storageKey", hash, "clientNonce", "memberUserId", "createdAt")
           VALUES ($1,$2,$3,$4,$5,$6,7,'key','hash',$7,$8,now())
           ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("art_{nonce}-{}", uniq("a")))
    .bind(&p.space)
    .bind(&p.user)
    .bind(&p.bot)
    .bind(name)
    .bind(mime)
    .bind(nonce)
    .bind(member_user_id)
    .execute(pool)
    .await
    .expect("artifact seed");
}

/// Acceptance 2/3 (F14): the job posts the stored file
/// and one missing line, once; a second run posts none.
#[tokio::test]
#[ignore]
async fn settle_posts_stored_file_once() {
    let pool = connect().await;
    let p = person(&pool, "settleonce", "shared").await;
    seed_artifact(
        &pool,
        &p,
        "messaging-attachment:telegram:h-settle:0",
        "photo.jpg",
        "image/jpeg",
        None,
    )
    .await;
    let mut payload = payload(&p, "h-settle", "see attached");
    payload.attachments = vec![
        rakazo_worker::messaging_settle::SettleAttachment {
            name: "photo.jpg".into(),
            mime_type: "image/jpeg".into(),
            size: Some(7),
        },
        rakazo_worker::messaging_settle::SettleAttachment {
            name: "lost.pdf".into(),
            mime_type: "application/pdf".into(),
            size: Some(7),
        },
    ];
    let handler = settle_handler(pool.clone(), None);
    let outcome = handler(ctx(pool.clone()), claimed(&payload)).await.unwrap();
    assert!(matches!(outcome, HandlerOutcome::Ack));
    let texts = messages(&pool, &p.thread).await;
    assert_eq!(texts.len(), 1);
    assert!(texts[0].contains("see attached"), "{texts:?}");
    assert!(
        texts[0].contains("[file: lost.pdf (unavailable: not received)]"),
        "{texts:?}"
    );
    let reply: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'files-not-received:telegram:h-settle'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reply, 1);

    // The same job again: already landed, nothing posts.
    let outcome = handler(ctx(pool.clone()), claimed(&payload)).await.unwrap();
    assert!(matches!(outcome, HandlerOutcome::Ack));
    assert_eq!(messages(&pool, &p.thread).await.len(), 1);
    let reply: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = 'files-not-received:telegram:h-settle'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reply, 1);
}

/// Acceptance 10/11 (F14/F9): re-linked drops; a file
/// stored for another audience is `chat changed`.
#[tokio::test]
#[ignore]
async fn settle_drops_relinked_and_marks_chat_changed() {
    let pool = connect().await;
    let p = person(&pool, "settledrop", "shared").await;
    let handler = settle_handler(pool.clone(), None);

    // Re-linked to another bot since arrival.
    let other_bot = format!("bot_{}", uniq("other"));
    sqlx::query(r#"UPDATE messaging_identities SET "botId" = $2 WHERE id = $1"#)
        .bind(&p.identity)
        .bind(&other_bot)
        .execute(&pool)
        .await
        .unwrap();
    let outcome = handler(ctx(pool.clone()), claimed(&payload(&p, "h-relink", "hi")))
        .await
        .unwrap();
    assert!(matches!(outcome, HandlerOutcome::Ack));
    assert!(messages(&pool, &p.thread).await.is_empty());
    sqlx::query(r#"UPDATE messaging_identities SET "botId" = $2 WHERE id = $1"#)
        .bind(&p.identity)
        .bind(&p.bot)
        .execute(&pool)
        .await
        .unwrap();

    // Stored for a member audience, current chat shared.
    seed_artifact(
        &pool,
        &p,
        "messaging-attachment:telegram:h-audience:0",
        "photo.jpg",
        "image/jpeg",
        Some(&p.user),
    )
    .await;
    let mut payload = payload(&p, "h-audience", "look");
    payload.attachments = vec![rakazo_worker::messaging_settle::SettleAttachment {
        name: "photo.jpg".into(),
        mime_type: "image/jpeg".into(),
        size: Some(7),
    }];
    handler(ctx(pool.clone()), claimed(&payload)).await.unwrap();
    let texts = messages(&pool, &p.thread).await;
    assert_eq!(texts.len(), 1);
    assert!(
        texts[0].contains("[file: photo.jpg (unavailable: chat changed)]"),
        "{texts:?}"
    );
}

/// Acceptance 12 (F2): sealed text opens under its
/// Space's key; another Space's key fails the job.
#[tokio::test]
#[ignore]
async fn sealed_text_opens_and_wrong_space_fails() {
    let pool = connect().await;
    let p = person(&pool, "sealed", "shared").await;
    let other_space = format!("space_{}", uniq("other"));
    let mut material_a = vec![11u8; 32];
    let mut material_b = vec![22u8; 32];
    getrandom::fill(&mut material_a).unwrap();
    getrandom::fill(&mut material_b).unwrap();
    let ring = Arc::new(ContentKeyRing::new(vec![
        MasterKey {
            id: "mk-a".into(),
            key: material_a.clone(),
        },
        MasterKey {
            id: "mk-b".into(),
            key: material_b.clone(),
        },
    ]));
    let (key_a, ..) = ring.mint_space_key("key-a", &p.space, 1);
    let (_key_b, ..) = ring.mint_space_key("key-b", &other_space, 1);
    let location = ContentLocation {
        table: "graphile_worker.jobs".into(),
        column: "payload.text".into(),
        row_id: "messaging.inbound_settle:[\"telegram\",\"h-sealed\"]".into(),
        owner: p.identity.clone(),
    };
    let sealed = rakazo_auth::content_crypto::encrypt_text(&key_a, &location, "secret hello");
    let mut payload = payload(&p, "h-sealed", &sealed);
    let handler = settle_handler(pool.clone(), Some(Arc::clone(&ring)));
    handler(ctx(pool.clone()), claimed(&payload)).await.unwrap();
    // Blocks are sealed under the ring; open them back.
    let (message_id, blocks): (String, serde_json::Value) = sqlx::query_as(
        r#"SELECT id, blocks FROM messages WHERE "threadId" = $1 AND role = 'user'"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .unwrap();
    let opened =
        rakazo_db::chat_blocks::open_blocks(Some(&ring), &p.space, &p.thread, &message_id, &blocks)
            .expect("blocks open");
    assert_eq!(opened[0]["kind"], "text");
    assert_eq!(opened[0]["text"], "secret hello");

    // Sealed under the other Space's key, same location:
    // the job fails rather than posting another's text.
    let key_b = ring.current_for_space(&other_space).expect("key b");
    let sealed_b = rakazo_auth::content_crypto::encrypt_text(&key_b, &location, "not yours");
    payload.text = sealed_b;
    payload.handle = "h-sealed-2".into();
    let outcome = handler(ctx(pool.clone()), claimed(&payload)).await;
    assert!(outcome.is_err(), "wrong-space key must fail the job");
    assert_eq!(messages(&pool, &p.thread).await.len(), 1);
}

/// Acceptance 10 (F13): a paused Space holds settle and
/// send jobs without using an attempt.
#[tokio::test]
#[ignore]
async fn paused_space_holds_without_attempt() {
    let pool = connect().await;
    let p = person(&pool, "paused", "shared").await;
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&p.space)
        .execute(&pool)
        .await
        .unwrap();
    assert!(space_hold::space_paused(&pool, &p.space).await.unwrap());

    let handler = settle_handler(pool.clone(), None);
    let outcome = handler(ctx(pool.clone()), claimed(&payload(&p, "h-paused", "hi")))
        .await
        .unwrap();
    assert_eq!(outcome, HandlerOutcome::Hold { delay_secs: 600 });
    assert!(messages(&pool, &p.thread).await.is_empty());

    // The queue's hold gives the claim's attempt back.
    let queue = PgJobQueue::new(pool.clone());
    queue
        .enqueue(&rakazo_db::Job {
            name: SETTLE_TASK.to_owned(),
            payload: serde_json::to_value(payload(&p, "h-paused2", "hi")).unwrap(),
            queue_name: Some(format!("messaging.inbound:{}", p.identity)),
            available_at: None,
            max_attempts: Some(5),
            replace_key: Some("messaging.inbound_settle:[\"telegram\",\"h-paused2\"]".into()),
        })
        .await
        .unwrap();
    let claimed = queue
        .claim(
            "test-worker",
            Some(&format!("messaging.inbound:{}", p.identity)),
        )
        .await
        .unwrap()
        .expect("claimed");
    let job = claimed;
    assert_eq!(job.attempts, 1);
    assert!(queue.hold(&job, 600).await.unwrap());
    let row: (i32, bool) = sqlx::query_as(
        "SELECT attempts, run_at > now() + interval '5 minutes' FROM rakazo_jobs WHERE id = $1",
    )
    .bind(job.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row, (0, true));

    // messaging.send holds the same way (F13).
    let send = messaging_send_handler(Arc::new(
        rakazo_worker::messaging_delivery::MessagingDelivery::new(
            rakazo_db::messaging_outbound::MessagingOutboundRepository::new(pool.clone()),
            {
                let source: std::collections::BTreeMap<String, String> = std::env::vars().collect();
                let registry = Arc::new(
                    rakazo_adapters::messaging_registry::MessagingRegistry::new(
                        &source,
                        rakazo_adapters::messaging_rest::MessagingMountOptions::default(),
                        Arc::new(
                            rakazo_db::messaging_connections::PgMessagingConnections::new(
                                pool.clone(),
                                String::new(),
                            ),
                        ),
                    )
                    .unwrap(),
                );
                Arc::new(rakazo_adapters::messaging_send::PlatformSender::new(
                    registry,
                    Arc::new(rakazo_adapters::messaging_send::ReqwestPlatformHttp::new()),
                ))
            },
            None,
        ),
    ));
    let send_job = ClaimedJob {
        id: 9,
        name: "messaging.send".into(),
        payload: serde_json::json!({ "outboundId": "missing-row" }),
        queue_name: None,
        attempts: 1,
        max_attempts: 3,
        replace_key: None,
        locked_by: "test".into(),
    };
    let outcome = send(ctx(pool.clone()), send_job).await.unwrap();
    // No row: nothing to hold for, the job acks as before.
    assert!(matches!(outcome, HandlerOutcome::Ack));
}

/// Acceptance 5 (F10 queue order): pending-until reads
/// the jobs ahead; releasing followers dues the head
/// followers a millisecond apart, stopped by a runner.
#[tokio::test]
#[ignore]
async fn queue_order_pending_and_release() {
    let pool = connect().await;
    let queue_name = format!("messaging.inbound:identity_{}", uniq("q"));
    let queue = PgJobQueue::new(pool.clone());
    let mk = |key: &str, follower: bool, due_secs: i64| rakazo_db::Job {
        name: SETTLE_TASK.to_owned(),
        payload: serde_json::json!({ "follower": follower }),
        queue_name: Some(queue_name.clone()),
        available_at: Some(chrono::Utc::now() + chrono::Duration::seconds(due_secs)),
        max_attempts: Some(5),
        replace_key: Some(key.to_owned()),
    };
    let run = uniq("k");
    let (k1, k2, k3) = (
        format!("k1-{run}"),
        format!("k2-{run}"),
        format!("k3-{run}"),
    );
    queue.enqueue(&mk(&k1, false, 300)).await.unwrap();
    queue.enqueue(&mk(&k2, true, 301)).await.unwrap();
    queue.enqueue(&mk(&k3, true, 302)).await.unwrap();

    let (until, own) = pending_until(&pool, &queue_name, &k3).await.unwrap();
    assert!(own);
    let until_ms = until.expect("until").timestamp_millis();
    let ahead_due: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT run_at FROM rakazo_jobs WHERE key = $1")
            .bind(&k2)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(until_ms, ahead_due.timestamp_millis());
    let (until_all, own_missing) = pending_until(&pool, &queue_name, "nope").await.unwrap();
    assert!(!own_missing);
    let k3_due_raw: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT run_at FROM rakazo_jobs WHERE key = $1")
            .bind(&k3)
            .fetch_one(&pool)
            .await
            .unwrap();
    let k3_due = k3_due_raw.timestamp_millis();
    assert_eq!(until_all.map(|u| u.timestamp_millis()), Some(k3_due));

    // k1 settles: followers become due now, 1 ms apart.
    let mut tx = pool.begin().await.unwrap();
    release_followers_in(&mut tx, &queue_name, Some(&k1))
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let dues: Vec<i64> = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM run_at) * 1000)::bigint FROM rakazo_jobs \
         WHERE queue_name = $1 ORDER BY id",
    )
    .bind(&queue_name)
    .fetch_all(&pool)
    .await
    .unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    assert!(
        dues[1] <= now_ms + 1 && dues[1] > now_ms - 60_000,
        "{dues:?}"
    );
    assert_eq!(dues[2] - dues[1], 1, "{dues:?}");

    // A running job at the head stops the release.
    sqlx::query("UPDATE rakazo_jobs SET locked_by = 'w', locked_at = now() WHERE key = $1")
        .bind(&k2)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE rakazo_jobs SET run_at = now() + interval '10 minutes' WHERE key = $1")
        .bind(&k3)
        .execute(&pool)
        .await
        .unwrap();
    let mut tx = pool.begin().await.unwrap();
    release_followers_in(&mut tx, &queue_name, None)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    let k3_due: i64 = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM run_at) * 1000)::bigint FROM rakazo_jobs WHERE key = $1",
    )
    .bind(&k3)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        k3_due > now_ms + 60_000,
        "running head blocks release: {k3_due}"
    );
}
