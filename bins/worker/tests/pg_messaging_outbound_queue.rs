//! MSG-4 acceptance: the outbound queue completed (TS
//! `messaging-outbound-queue.ts` Q1-Q19 + delivery status). A
//! recording fake `ChatSender` drives the real drain against
//! Postgres: Q2 refusals per attempt, the sendblue counter (Q3/Q14),
//! direct-thread opening (Q4), file rows and their notice (Q5/Q6),
//! invites under the connection lock (Q7/Q8), the paused hold
//! (Q10), late settlement (Q12), settlement retry (Q11/Q13),
//! status application (Q15/Q16/Q18), the sweep (Q17) and lane
//! independence (Q19).

use std::collections::{HashMap, VecDeque};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use rakazo_db::PgJobQueue;
use rakazo_db::messaging_delivery_status::{
    DeliveryStatusEvent, apply_status, prune_stale_receipts,
};
use rakazo_db::messaging_outbound::{
    Lane, MessagingOutboundRepository, NewOutboundRow, SEND_MAX_ATTEMPTS,
};
use rakazo_worker::messaging_delivery::port::{
    ChatSendError, ProviderCapabilities, SendRequest, SenderFuture, SentMessage,
};
use rakazo_worker::messaging_delivery::{ArtifactReader, ChatSender, MessagingDelivery};
use rakazo_worker::queue::WorkerQueue;
use sqlx::PgPool;
use std::sync::Mutex as StdMutex;
use tokio::sync::{Mutex, Notify};

/// The recording fake sender: scripted outcomes, optional hold of
/// the next send, optional delay before answering.
#[derive(Clone, Default)]
struct FakeSender {
    requests: Arc<Mutex<Vec<SendRequest>>>,
    opens: Arc<Mutex<Vec<(String, String)>>>,
    outcomes: Arc<StdMutex<VecDeque<Result<SentMessage, ChatSendError>>>>,
    caps: Arc<StdMutex<HashMap<String, ProviderCapabilities>>>,
    can_direct: Arc<AtomicBool>,
    hold_next: Arc<AtomicBool>,
    delay_next_ms: Arc<AtomicU64>,
    entered: Arc<Notify>,
    release: Arc<Notify>,
    counter: Arc<AtomicUsize>,
}

impl FakeSender {
    fn new() -> Self {
        Self {
            can_direct: Arc::new(AtomicBool::new(true)),
            ..Default::default()
        }
    }

    fn script(&self, outcomes: Vec<Result<SentMessage, ChatSendError>>) {
        self.outcomes
            .lock()
            .expect("uncontended at setup")
            .extend(outcomes);
    }

    fn set_caps(&self, provider: &str, caps: ProviderCapabilities) {
        self.caps
            .lock()
            .expect("uncontended at setup")
            .insert(provider.to_owned(), caps);
    }

    async fn request_count(&self) -> usize {
        self.requests.lock().await.len()
    }

    async fn requests(&self) -> Vec<SendRequest> {
        self.requests.lock().await.clone()
    }

    async fn opens(&self) -> Vec<(String, String)> {
        self.opens.lock().await.clone()
    }

    async fn wait_for_sends(&self, n: usize) {
        let start = std::time::Instant::now();
        while self.request_count().await < n {
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(
                start.elapsed() < Duration::from_secs(20),
                "timed out waiting for {n} sends"
            );
        }
    }
}

fn ok(handle: &str) -> Result<SentMessage, ChatSendError> {
    Ok(SentMessage {
        handle: handle.to_owned(),
        transport: None,
    })
}

fn permanent_err(message: &str) -> Result<SentMessage, ChatSendError> {
    Err(ChatSendError::permanent(message.to_owned()))
}

fn transient_err(message: &str) -> Result<SentMessage, ChatSendError> {
    Err(ChatSendError::transient(message.to_owned()))
}

impl ChatSender for FakeSender {
    fn send<'a>(
        &'a self,
        request: SendRequest,
    ) -> SenderFuture<'a, Result<SentMessage, ChatSendError>> {
        let fake = self.clone();
        Box::pin(async move {
            fake.requests.lock().await.push(request);
            fake.entered.notify_waiters();
            if fake.hold_next.swap(false, Ordering::SeqCst) {
                fake.release.notified().await;
            }
            let delay = fake.delay_next_ms.swap(0, Ordering::SeqCst);
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            match fake.outcomes.lock().expect("outcomes poisoned").pop_front() {
                Some(outcome) => outcome,
                None => {
                    let n = fake.counter.fetch_add(1, Ordering::SeqCst);
                    ok(&format!("h{n}"))
                }
            }
        })
    }

    fn open_direct_thread<'a>(
        &'a self,
        provider: &'a str,
        address: &'a str,
    ) -> SenderFuture<'a, Result<String, ChatSendError>> {
        let fake = self.clone();
        let provider = provider.to_owned();
        let address = address.to_owned();
        Box::pin(async move {
            fake.opens
                .lock()
                .await
                .push((provider.clone(), address.clone()));
            Ok(format!("{provider}:{address}"))
        })
    }

    fn capabilities(&self, provider: &str) -> ProviderCapabilities {
        self.caps
            .lock()
            .expect("caps poisoned")
            .get(provider)
            .copied()
            .unwrap_or(ProviderCapabilities {
                reply_only: false,
                window_ms: None,
            })
    }

    fn can_send_direct<'a>(
        &'a self,
        _provider: &'a str,
        _address: &'a str,
        _last_inbound_at: Option<DateTime<Utc>>,
    ) -> SenderFuture<'a, bool> {
        let allowed = self.can_direct.load(Ordering::SeqCst);
        Box::pin(async move { allowed })
    }
}

/// The fake artifact reader: recorded reads, scripted bytes.
#[derive(Clone, Default)]
struct FakeArtifacts {
    reads: Arc<Mutex<Vec<(String, String)>>>,
    data: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
}

impl FakeArtifacts {
    fn put(&self, storage_key: &str, bytes: &[u8]) {
        self.data
            .lock()
            .expect("uncontended at setup")
            .insert(storage_key.to_owned(), bytes.to_vec());
    }

    async fn reads(&self) -> Vec<(String, String)> {
        self.reads.lock().await.clone()
    }
}

impl ArtifactReader for FakeArtifacts {
    fn read<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn std::future::Future<Output = Result<Vec<u8>, String>> + Send + 'a>> {
        let fake = self.clone();
        let space_id = space_id.to_owned();
        let storage_key = storage_key.to_owned();
        Box::pin(async move {
            fake.reads
                .lock()
                .await
                .push((space_id, storage_key.clone()));
            fake.data
                .lock()
                .expect("data poisoned")
                .get(&storage_key)
                .cloned()
                .ok_or_else(|| "artifact bytes missing".to_owned())
        })
    }
}

async fn pool() -> PgPool {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pool = PgPool::connect(&url).await.unwrap();
    rakazo_db::migrate::migrate_all(&pool).await.unwrap();
    PgJobQueue::new(pool.clone()).migrate().await.unwrap();
    pool
}

async fn cleanup(pool: &PgPool, pattern: &str) {
    for stmt in [
        format!("DELETE FROM \"messaging_outbound\" WHERE \"id\" LIKE '%{pattern}%'"),
        // Notice rows carry generated ids; their identityId ties
        // them to this test's identity (rerun hygiene).
        format!("DELETE FROM \"messaging_outbound\" WHERE \"identityId\" LIKE '%{pattern}%'"),
        format!("DELETE FROM \"messaging_identities\" WHERE \"id\" LIKE '%{pattern}%'"),
        format!("DELETE FROM \"agent_connections\" WHERE \"requesterBotId\" LIKE '%{pattern}%'"),
        format!("DELETE FROM \"bots\" WHERE \"id\" LIKE '%{pattern}%'"),
        format!("DELETE FROM \"user\" WHERE \"id\" LIKE '%{pattern}%'"),
        format!("DELETE FROM \"artifacts\" WHERE \"id\" LIKE '%{pattern}%'"),
        format!("DELETE FROM public.rakazo_jobs WHERE \"key\" LIKE '%{pattern}%'"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(stmt.as_str()))
            .execute(pool)
            .await
            .unwrap();
    }
}

async fn seed_space(pool: &PgPool, space_id: &str) {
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
}

struct IdentitySeed {
    user_id: String,
    identity_id: String,
}

async fn seed_identity(
    pool: &PgPool,
    tag: &str,
    space_id: &str,
    provider: &str,
    dm_thread_id: Option<&str>,
    outbound_since_inbound: i32,
    last_inbound_at: Option<DateTime<Utc>>,
) -> IdentitySeed {
    let user_id = format!("user-{tag}");
    let identity_id = format!("identity-{tag}");
    let bot_id = format!("bot-{tag}");
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1,'T',$2,now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(&user_id)
    .bind(format!("{user_id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    seed_space(pool, space_id).await;
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot_id)
    .bind(space_id)
    .bind(&user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "messaging_identities"
             ("id", "provider", "address", "dmThreadId", "userId", "spaceId", "botId",
              "outboundSinceInbound", "lastInboundAt", "updatedAt")
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(&identity_id)
    .bind(provider)
    .bind(format!("addr-{tag}"))
    .bind(dm_thread_id)
    .bind(&user_id)
    .bind(space_id)
    .bind(&bot_id)
    .bind(outbound_since_inbound)
    .bind(last_inbound_at)
    .execute(pool)
    .await
    .unwrap();
    IdentitySeed {
        user_id,
        identity_id,
    }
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

async fn row_status(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar::<_, String>(r#"SELECT "status" FROM "messaging_outbound" WHERE "id" = $1"#)
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn row_handle(pool: &PgPool, id: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(
        r#"SELECT "providerHandle" FROM "messaging_outbound" WHERE "id" = $1"#,
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

fn make_delivery(pool: PgPool, sender: FakeSender, artifacts: FakeArtifacts) -> MessagingDelivery {
    MessagingDelivery::with_sender(
        MessagingOutboundRepository::new(pool),
        Arc::new(sender),
        Arc::new(artifacts),
        None,
    )
}

fn queue(pool: PgPool) -> WorkerQueue {
    WorkerQueue::pg(PgJobQueue::new(pool))
}

async fn run_job(delivery: &MessagingDelivery, pool: &PgPool, row_id: &str) {
    delivery
        .send_job(row_id, Some((1, SEND_MAX_ATTEMPTS)), &queue(pool.clone()))
        .await
        .unwrap();
}

/// Q2: each direct-refusal alone, and the second-attempt recheck
/// after the state changes between attempts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q2_refusals() {
    let pool = pool().await;
    cleanup(&pool, "q4-q2").await;
    let sender = FakeSender::new();
    let delivery = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    let space = "space-q4-q2";

    // No identity row for the row's identityId.
    let mut tx = pool.begin().await.unwrap();
    let repo = MessagingOutboundRepository::new(pool.clone());
    repo.record_in(
        &mut tx,
        &Lane::Dm("identity-q4-q2-ghost".to_owned()),
        &[dm_row(
            "out-q4-q2-ghost",
            "msg:g:text:0",
            "identity-q4-q2-ghost",
            "hi",
        )],
        false,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    run_job(&delivery, &pool, "out-q4-q2-ghost").await;
    assert_eq!(row_status(&pool, "out-q4-q2-ghost").await, "failed");
    assert_eq!(sender.request_count().await, 0);

    // Deactivated person: refused, nothing sent.
    let seed = seed_identity(
        &pool,
        "q4-q2-deact",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE "id" = $1"#)
        .bind(&seed.user_id)
        .execute(&pool)
        .await
        .unwrap();
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q2-deact",
            "msg:d:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q2-deact").await;
    assert_eq!(row_status(&pool, "out-q4-q2-deact").await, "failed");
    assert_eq!(sender.request_count().await, 0);

    // Reply-only provider + unsolicited key.
    sender.set_caps(
        "telegram",
        ProviderCapabilities {
            reply_only: true,
            window_ms: None,
        },
    );
    let seed = seed_identity(
        &pool,
        "q4-q2-reply",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q2-reply",
            "connect:b1:b2",
            &seed.identity_id,
            "invite",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q2-reply").await;
    assert_eq!(row_status(&pool, "out-q4-q2-reply").await, "failed");
    assert_eq!(sender.request_count().await, 0);
    sender.set_caps(
        "telegram",
        ProviderCapabilities {
            reply_only: false,
            window_ms: None,
        },
    );

    // Customer-service window expired (last inbound two minutes ago,
    // window one minute): refused at send time.
    sender.set_caps(
        "telegram",
        ProviderCapabilities {
            reply_only: false,
            window_ms: Some(60_000),
        },
    );
    let stale = Utc::now() - chrono::Duration::seconds(120);
    let seed = seed_identity(
        &pool,
        "q4-q2-window",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        Some(stale),
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q2-window",
            "msg:w:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q2-window").await;
    assert_eq!(row_status(&pool, "out-q4-q2-window").await, "failed");
    assert_eq!(sender.request_count().await, 0);
    sender.set_caps(
        "telegram",
        ProviderCapabilities {
            reply_only: false,
            window_ms: None,
        },
    );

    // can_send_direct says no.
    sender.can_direct.store(false, Ordering::SeqCst);
    let seed = seed_identity(
        &pool,
        "q4-q2-can",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q2-can",
            "msg:c:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q2-can").await;
    assert_eq!(row_status(&pool, "out-q4-q2-can").await, "failed");
    assert_eq!(sender.request_count().await, 0);
    sender.can_direct.store(true, Ordering::SeqCst);

    // Second attempt: first attempt hits a transient provider error
    // (row back to retry); the person is deactivated meanwhile; the
    // retry refuses without another send.
    sender.script(vec![transient_err("boom")]);
    let seed = seed_identity(
        &pool,
        "q4-q2-second",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q2-second",
            "msg:s:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    let first = delivery
        .send_job(
            "out-q4-q2-second",
            Some((1, SEND_MAX_ATTEMPTS)),
            &queue(pool.clone()),
        )
        .await;
    assert!(
        first.is_err(),
        "transient without retry-after surfaces for queue backoff"
    );
    assert_eq!(row_status(&pool, "out-q4-q2-second").await, "retry");
    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE "id" = $1"#)
        .bind(&seed.user_id)
        .execute(&pool)
        .await
        .unwrap();
    run_job(&delivery, &pool, "out-q4-q2-second").await;
    assert_eq!(row_status(&pool, "out-q4-q2-second").await, "failed");
    assert_eq!(
        sender.request_count().await,
        1,
        "only the first attempt reached the provider"
    );
}

/// Q3/Q14: the 139/140 counter boundary and its reset.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q3_q14_sendblue_counter() {
    let pool = pool().await;
    cleanup(&pool, "q4-q3").await;
    let sender = FakeSender::new();
    let delivery = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    let seed = seed_identity(
        &pool,
        "q4-q3",
        "space-q4-q3",
        "sendblue",
        Some("sendblue:+1"),
        139,
        Some(Utc::now()),
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![
            dm_row("out-q4-q3-a", "msg:q3a:text:0", &seed.identity_id, "one"),
            dm_row("out-q4-q3-b", "msg:q3b:text:0", &seed.identity_id, "two"),
        ],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q3-a").await;
    assert_eq!(row_status(&pool, "out-q4-q3-a").await, "sent");
    let counter: i32 = sqlx::query_scalar(
        r#"SELECT "outboundSinceInbound" FROM "messaging_identities" WHERE "id" = $1"#,
    )
    .bind(&seed.identity_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(counter, 140, "a sent direct message counts once (Q14)");
    // At the cap the next row is held, not sent and not failed.
    assert_eq!(row_status(&pool, "out-q4-q3-b").await, "pending");
    assert_eq!(sender.request_count().await, 1);
    // The person's answer resets the counter; the held row goes out.
    sqlx::query(
        r#"UPDATE "messaging_identities" SET "outboundSinceInbound" = 0, "lastInboundAt" = now() WHERE "id" = $1"#,
    )
    .bind(&seed.identity_id)
    .execute(&pool)
    .await
    .unwrap();
    run_job(&delivery, &pool, "out-q4-q3-b").await;
    assert_eq!(row_status(&pool, "out-q4-q3-b").await, "sent");
    assert_eq!(sender.request_count().await, 2);
}

/// Q4: a missing direct thread is opened once, stored, and reused
/// (including by a fresh delivery instance after a restart).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q4_open_direct_thread_once() {
    let pool = pool().await;
    cleanup(&pool, "q4-q4").await;
    let sender = FakeSender::new();
    let delivery = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    let seed = seed_identity(&pool, "q4-q4", "space-q4-q4", "telegram", None, 0, None).await;
    record(
        &pool,
        &seed.identity_id,
        vec![
            dm_row("out-q4-q4-a", "msg:q4a:text:0", &seed.identity_id, "one"),
            dm_row("out-q4-q4-b", "msg:q4b:text:0", &seed.identity_id, "two"),
        ],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q4-a").await;
    assert_eq!(row_status(&pool, "out-q4-q4-a").await, "sent");
    assert_eq!(row_status(&pool, "out-q4-q4-b").await, "sent");
    let opens = sender.opens().await;
    assert_eq!(opens.len(), 1, "opened once for two rows");
    assert_eq!(opens[0], ("telegram".to_owned(), "addr-q4-q4".to_owned()));
    let stored: Option<String> =
        sqlx::query_scalar(r#"SELECT "dmThreadId" FROM "messaging_identities" WHERE "id" = $1"#)
            .bind(&seed.identity_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(stored.as_deref(), Some("telegram:addr-q4-q4"));
    let reqs = sender.requests().await;
    assert_eq!(reqs[1].thread_id, "telegram:addr-q4-q4");

    // Restart: a new delivery sends the next row without reopening.
    let sender2 = FakeSender::new();
    let delivery2 = make_delivery(pool.clone(), sender2.clone(), FakeArtifacts::default());
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q4-c",
            "msg:q4c:text:0",
            &seed.identity_id,
            "three",
        )],
    )
    .await;
    run_job(&delivery2, &pool, "out-q4-q4-c").await;
    assert_eq!(row_status(&pool, "out-q4-q4-c").await, "sent");
    assert_eq!(sender2.opens().await.len(), 0);
    assert_eq!(sender2.requests().await[0].thread_id, "telegram:addr-q4-q4");
}

async fn seed_artifact(
    pool: &PgPool,
    id: &str,
    space_id: &str,
    user_id: &str,
    name: &str,
    key: &str,
) {
    sqlx::query(
        r#"INSERT INTO "artifacts" ("id", "spaceId", "userId", "name", "mimeType", "storageKey", "size", "hash")
           VALUES ($1,$2,$3,$4,'application/pdf',$5,8,'hash-q4')
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(id)
    .bind(space_id)
    .bind(user_id)
    .bind(name)
    .bind(key)
    .execute(pool)
    .await
    .unwrap();
}

/// Q5/Q6: file rows send their artifact; another space's file reads
/// as missing (no read, no notice); a deleted file fails silently;
/// a provider refusal records the notice in the file's place.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q5_q6_file_rows_and_notice() {
    let pool = pool().await;
    cleanup(&pool, "q4-q5").await;
    let sender = FakeSender::new();
    let artifacts = FakeArtifacts::default();
    let delivery = make_delivery(pool.clone(), sender.clone(), artifacts.clone());
    let space = "space-q4-q5";
    let seed = seed_identity(
        &pool,
        "q4-q5",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;

    // Happy path: attachment carries the artifact's name, type, bytes.
    seed_artifact(
        &pool,
        "art-q4-q5-ok",
        space,
        &seed.user_id,
        "report.pdf",
        "key-ok",
    )
    .await;
    artifacts.put("key-ok", b"%PDF-fake");
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q5-ok",
            "msg:q5a:file:art-q4-q5-ok",
            &seed.identity_id,
            "see attached",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q5-ok").await;
    assert_eq!(row_status(&pool, "out-q4-q5-ok").await, "sent");
    let reqs = sender.requests().await;
    let attachment = reqs[0]
        .attachment
        .as_ref()
        .expect("file row sends an attachment");
    assert_eq!(attachment.name, "report.pdf");
    assert_eq!(attachment.mime_type, "application/pdf");
    assert_eq!(attachment.data, b"%PDF-fake");
    assert_eq!(
        artifacts.reads().await,
        vec![(space.to_owned(), "key-ok".to_owned())]
    );

    // Another space's artifact: failed, the reader is never called,
    // and no notice row appears.
    seed_space(&pool, "space-q4-q5-other").await;
    seed_artifact(
        &pool,
        "art-q4-q5-foreign",
        "space-q4-q5-other",
        &seed.user_id,
        "secret.pdf",
        "key-foreign",
    )
    .await;
    artifacts.put("key-foreign", b"secret");
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q5-foreign",
            "msg:q5b:file:art-q4-q5-foreign",
            &seed.identity_id,
            "see attached",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q5-foreign").await;
    assert_eq!(row_status(&pool, "out-q4-q5-foreign").await, "failed");
    assert_eq!(
        artifacts.reads().await.len(),
        1,
        "foreign file bytes are never read"
    );
    let notices: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_outbound" WHERE "idempotencyKey" = 'msg:q5b:file:art-q4-q5-foreign:notice'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(notices, 0);

    // Deleted artifact: failed, no notice.
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q5-gone",
            "msg:q5c:file:art-q4-q5-gone",
            &seed.identity_id,
            "see attached",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q5-gone").await;
    assert_eq!(row_status(&pool, "out-q4-q5-gone").await, "failed");
    let notices: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_outbound" WHERE "idempotencyKey" = 'msg:q5c:file:art-q4-q5-gone:notice'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(notices, 0);

    // Provider refuses the file: the file row fails and the notice
    // goes out ahead of the rows queued behind the file.
    sender.script(vec![permanent_err("provider refused send: HTTP 400")]);
    seed_artifact(
        &pool,
        "art-q4-q5-refused",
        space,
        &seed.user_id,
        "invoice.pdf",
        "key-refused",
    )
    .await;
    artifacts.put("key-refused", b"%PDF-refused");
    record(
        &pool,
        &seed.identity_id,
        vec![
            dm_row(
                "out-q4-q5-ref",
                "msg:q5d:file:art-q4-q5-refused",
                &seed.identity_id,
                "invoice attached",
            ),
            dm_row(
                "out-q4-q5-next",
                "msg:q5e:text:0",
                &seed.identity_id,
                "after",
            ),
        ],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q5-ref").await;
    assert_eq!(row_status(&pool, "out-q4-q5-ref").await, "failed");
    assert_eq!(row_status(&pool, "out-q4-q5-next").await, "sent");
    let notice: Option<String> = sqlx::query_scalar(
        r#"SELECT "body" FROM "messaging_outbound" WHERE "idempotencyKey" = 'msg:q5d:file:art-q4-q5-refused:notice'"#,
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(notice.as_deref(), Some("Could not send \"invoice.pdf\"."));
    // Send order after the refused file attempt: notice, then the
    // row queued behind the file.
    let bodies: Vec<String> = sender
        .requests()
        .await
        .iter()
        .map(|r| r.body.clone())
        .collect();
    let tail = &bodies[bodies.len() - 2..];
    assert_eq!(tail, ["Could not send \"invoice.pdf\".", "after"]);

    // A transient file failure retries without a notice; success on
    // the retry records none either.
    sender.script(vec![transient_err("flaky")]);
    seed_artifact(
        &pool,
        "art-q4-q5-flaky",
        space,
        &seed.user_id,
        "photo.png",
        "key-flaky",
    )
    .await;
    artifacts.put("key-flaky", b"png");
    // mime of the seed helper is pdf; the name is what the notice uses.
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q5-flaky",
            "msg:q5f:file:art-q4-q5-flaky",
            &seed.identity_id,
            "pic",
        )],
    )
    .await;
    let first = delivery
        .send_job(
            "out-q4-q5-flaky",
            Some((1, SEND_MAX_ATTEMPTS)),
            &queue(pool.clone()),
        )
        .await;
    assert!(first.is_err());
    assert_eq!(row_status(&pool, "out-q4-q5-flaky").await, "retry");
    run_job(&delivery, &pool, "out-q4-q5-flaky").await;
    assert_eq!(row_status(&pool, "out-q4-q5-flaky").await, "sent");
    let notices: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_outbound" WHERE "idempotencyKey" = 'msg:q5f:file:art-q4-q5-flaky:notice'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(notices, 0);
}

async fn seed_bot(pool: &PgPool, bot_id: &str, space_id: &str, user_id: &str, cross_space: bool) {
    // The user row the bot belongs to must exist (FK-free fixture
    // inserts user+space first, as seed_identity does).
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1,'T',$2,now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(user_id)
    .bind(format!("{user_id}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    seed_space(pool, space_id).await;
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "crossSpaceCommunication", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(bot_id)
    .bind(space_id)
    .bind(user_id)
    .bind(cross_space)
    .execute(pool)
    .await
    .unwrap();
}

async fn seed_connection(pool: &PgPool, id: &str, requester: &str, target: &str, status: &str) {
    sqlx::query(
        r#"INSERT INTO "agent_connections" ("id", "requesterBotId", "targetBotId", "status", "updatedAt")
           VALUES ($1,$2,$3,$4,now()) ON CONFLICT ("id") DO NOTHING"#,
    )
    .bind(id)
    .bind(requester)
    .bind(target)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
}

/// Q7/Q8: invites go out under the connection lock, at most once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q7_q8_connect_invites() {
    let pool = pool().await;
    cleanup(&pool, "q4-q7").await;
    let sender = FakeSender::new();
    let delivery = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    let space = "space-q4-q7";
    let seed = seed_identity(
        &pool,
        "q4-q7",
        space,
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    seed_bot(&pool, "bot-q4-q7-req", space, "user-q4-q7-req", true).await;
    seed_bot(&pool, "bot-q4-q7-tgt", space, "user-q4-q7-tgt", true).await;

    // Happy path: sent once, without an idempotency key.
    seed_connection(
        &pool,
        "conn-q4-q7-a",
        "bot-q4-q7-req",
        "bot-q4-q7-tgt",
        "pending",
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-a",
            "connect:bot-q4-q7-req:bot-q4-q7-tgt",
            &seed.identity_id,
            "hello from req",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q7-a").await;
    assert_eq!(row_status(&pool, "out-q4-q7-a").await, "sent");
    let reqs = sender.requests().await;
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0].idempotency_key, None,
        "invite sends carry no idempotency key"
    );

    // Revoked before the attempt: failed, never sent.
    seed_bot(&pool, "bot-q4-q7-req2", space, "user-q4-q7-req2", true).await;
    seed_bot(&pool, "bot-q4-q7-tgt2", space, "user-q4-q7-tgt2", true).await;
    seed_connection(
        &pool,
        "conn-q4-q7-b",
        "bot-q4-q7-req2",
        "bot-q4-q7-tgt2",
        "revoked",
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-b",
            "connect:bot-q4-q7-req2:bot-q4-q7-tgt2",
            &seed.identity_id,
            "late invite",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q7-b").await;
    assert_eq!(row_status(&pool, "out-q4-q7-b").await, "failed");
    assert_eq!(sender.request_count().await, 1);

    // Cross-space blocked: both bots must opt in across spaces.
    seed_space(&pool, "space-q4-q7-other").await;
    seed_bot(
        &pool,
        "bot-q4-q7-req3",
        "space-q4-q7-other",
        "user-q4-q7-req3",
        false,
    )
    .await;
    seed_bot(&pool, "bot-q4-q7-tgt3", space, "user-q4-q7-tgt3", false).await;
    seed_connection(
        &pool,
        "conn-q4-q7-c",
        "bot-q4-q7-req3",
        "bot-q4-q7-tgt3",
        "pending",
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-c",
            "connect:bot-q4-q7-req3:bot-q4-q7-tgt3",
            &seed.identity_id,
            "cross invite",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q7-c").await;
    assert_eq!(row_status(&pool, "out-q4-q7-c").await, "failed");
    assert_eq!(sender.request_count().await, 1);

    // Revoke during the call: the revoke waits behind the lock,
    // then finds the invite already sent.
    seed_bot(&pool, "bot-q4-q7-req4", space, "user-q4-q7-req4", true).await;
    seed_bot(&pool, "bot-q4-q7-tgt4", space, "user-q4-q7-tgt4", true).await;
    seed_connection(
        &pool,
        "conn-q4-q7-d",
        "bot-q4-q7-req4",
        "bot-q4-q7-tgt4",
        "pending",
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-d",
            "connect:bot-q4-q7-req4:bot-q4-q7-tgt4",
            &seed.identity_id,
            "slow invite",
        )],
    )
    .await;
    sender.hold_next.store(true, Ordering::SeqCst);
    let pool2 = pool.clone();
    let delivery2 = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let job = tokio::spawn(async move {
        delivery2
            .send_job("out-q4-q7-d", Some((1, SEND_MAX_ATTEMPTS)), &queue(pool2))
            .await
    });
    sender.wait_for_sends(2).await;
    let pool3 = pool.clone();
    let revoke = tokio::spawn(async move {
        sqlx::query(
            r#"UPDATE "agent_connections" SET "status" = 'revoked' WHERE "id" = 'conn-q4-q7-d'"#,
        )
        .execute(&pool3)
        .await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!revoke.is_finished(), "revoke waits behind the invite lock");
    sender.release.notify_waiters();
    let outcome = job.await.unwrap().unwrap();
    assert_eq!(outcome, rakazo_worker::dispatch::HandlerOutcome::Ack);
    revoke.await.unwrap().unwrap();
    assert_eq!(
        row_status(&pool, "out-q4-q7-d").await,
        "sent",
        "the invite went out before the revoke landed"
    );

    // Error after the call started: settles failed, never retried.
    seed_bot(&pool, "bot-q4-q7-req5", space, "user-q4-q7-req5", true).await;
    seed_bot(&pool, "bot-q4-q7-tgt5", space, "user-q4-q7-tgt5", true).await;
    seed_connection(
        &pool,
        "conn-q4-q7-e",
        "bot-q4-q7-req5",
        "bot-q4-q7-tgt5",
        "pending",
    )
    .await;
    sender.script(vec![permanent_err("provider refused send: HTTP 400")]);
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-e",
            "connect:bot-q4-q7-req5:bot-q4-q7-tgt5",
            &seed.identity_id,
            "failing invite",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q7-e").await;
    assert_eq!(row_status(&pool, "out-q4-q7-e").await, "failed");
    let sends_before = sender.request_count().await;
    run_job(&delivery, &pool, "out-q4-q7-e").await;
    assert_eq!(
        sender.request_count().await,
        sends_before,
        "a failed invite is never tried again"
    );

    // Paused provider: held, then sent after resuming.
    seed_bot(&pool, "bot-q4-q7-req6", space, "user-q4-q7-req6", true).await;
    seed_bot(&pool, "bot-q4-q7-tgt6", space, "user-q4-q7-tgt6", true).await;
    seed_connection(
        &pool,
        "conn-q4-q7-f",
        "bot-q4-q7-req6",
        "bot-q4-q7-tgt6",
        "pending",
    )
    .await;
    sender.script(vec![Err(ChatSendError::paused("telegram"))]);
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q7-f",
            "connect:bot-q4-q7-req6:bot-q4-q7-tgt6",
            &seed.identity_id,
            "paused invite",
        )],
    )
    .await;
    run_job(&delivery, &pool, "out-q4-q7-f").await;
    assert_eq!(
        row_status(&pool, "out-q4-q7-f").await,
        "pending",
        "paused invite is held, not failed"
    );
    run_job(&delivery, &pool, "out-q4-q7-f").await;
    assert_eq!(row_status(&pool, "out-q4-q7-f").await, "sent");
}

/// Q10: a paused provider holds a group row; it goes out after
/// resuming.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q10_paused_holds_group_row() {
    let pool = pool().await;
    cleanup(&pool, "q4-q10").await;
    let sender = FakeSender::new();
    let delivery = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    seed_space(&pool, "space-q4-q10").await;
    sqlx::query(
        r#"INSERT INTO "messaging_channels" ("id", "threadId", "provider", "updatedAt")
           VALUES ('chan-q4-q10', 'telegram:chan1', 'telegram', now())
           ON CONFLICT ("id") DO NOTHING"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    let repo = MessagingOutboundRepository::new(pool.clone());
    let mut tx = pool.begin().await.unwrap();
    repo.record_in(
        &mut tx,
        &Lane::Thread("telegram:chan1".to_owned()),
        &[NewOutboundRow {
            id: "out-q4-q10-a".to_owned(),
            idempotency_key: "msg:g1:text:0".to_owned(),
            kind: "group".to_owned(),
            identity_id: None,
            thread_id: Some("telegram:chan1".to_owned()),
            body: "group hello".to_owned(),
            source_message_id: None,
        }],
        false,
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();
    sender.script(vec![Err(ChatSendError::paused("telegram"))]);
    run_job(&delivery, &pool, "out-q4-q10-a").await;
    assert_eq!(
        row_status(&pool, "out-q4-q10-a").await,
        "pending",
        "paused provider holds the row"
    );
    assert_eq!(row_handle(&pool, "out-q4-q10-a").await, None);
    run_job(&delivery, &pool, "out-q4-q10-a").await;
    assert_eq!(row_status(&pool, "out-q4-q10-a").await, "sent");
    assert_eq!(
        row_handle(&pool, "out-q4-q10-a").await.as_deref(),
        Some("h0")
    );
}

/// Q12: an answer five seconds (here: past the virtual deadline)
/// after the claim's deadline still settles against its own claim,
/// exactly one send in total, and the next row goes out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q12_late_settlement() {
    let pool = pool().await;
    cleanup(&pool, "q4-q12").await;
    let sender = FakeSender::new();
    // A two-second claim lifetime makes the drain's deadline
    // already past when the blocked send starts, so the drain
    // returns unsettled immediately while the call keeps running.
    let delivery = Arc::new(
        make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default())
            .with_send_stale_ms(2_000),
    );
    let seed = seed_identity(
        &pool,
        "q4-q12",
        "space-q4-q12",
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![
            dm_row("out-q4-q12-a", "msg:q12a:text:0", &seed.identity_id, "slow"),
            dm_row("out-q4-q12-b", "msg:q12b:text:0", &seed.identity_id, "next"),
        ],
    )
    .await;
    sender.hold_next.store(true, Ordering::SeqCst);
    let pool2 = pool.clone();
    let job_delivery = Arc::clone(&delivery);
    let job = tokio::spawn(async move {
        job_delivery
            .send_job("out-q4-q12-a", Some((1, SEND_MAX_ATTEMPTS)), &queue(pool2))
            .await
    });
    sender.wait_for_sends(1).await;
    // The drain gives up at its deadline and returns; the row is
    // still claimed (in flight, no handle yet).
    let outcome = tokio::time::timeout(Duration::from_secs(10), job).await;
    assert!(
        outcome.is_ok(),
        "drain returns at the deadline, not after the send"
    );
    assert_eq!(
        row_status(&pool, "out-q4-q12-a").await,
        "sent",
        "still claimed (in flight) at the deadline"
    );
    assert_eq!(row_handle(&pool, "out-q4-q12-a").await, None);
    // The call lands late: recorded against its own claim, and the
    // lane carries on to the next row.
    sender.release.notify_waiters();
    let start = std::time::Instant::now();
    loop {
        // The handle lands only at settlement (a claimed row
        // already reads "sent").
        if row_handle(&pool, "out-q4-q12-b").await.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "late settlement never landed"
        );
    }
    assert_eq!(row_status(&pool, "out-q4-q12-a").await, "sent");
    assert!(row_handle(&pool, "out-q4-q12-a").await.is_some());
    assert_eq!(
        sender.request_count().await,
        2,
        "one send for the late row, one for the next"
    );
}

/// Q11/Q13: the database is unavailable at settlement for a few
/// tries; the write retries until it lands, still exactly one send.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q11_q13_settlement_retry() {
    let pool = pool().await;
    cleanup(&pool, "q4-q13").await;
    let sender = FakeSender::new();
    let delivery = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let seed = seed_identity(
        &pool,
        "q4-q13",
        "space-q4-q13",
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q13-a",
            "msg:q13a:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    // The send answers after a delay, leaving the settlement window
    // open for the rename below.
    sender.delay_next_ms.store(400, Ordering::SeqCst);
    let pool2 = pool.clone();
    let job = tokio::spawn(async move {
        delivery
            .send_job("out-q4-q13-a", Some((1, SEND_MAX_ATTEMPTS)), &queue(pool2))
            .await
    });
    sender.wait_for_sends(1).await;
    sqlx::query("ALTER TABLE \"messaging_outbound\" RENAME TO \"messaging_outbound_hidden\"")
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(900)).await;
    sqlx::query("ALTER TABLE \"messaging_outbound_hidden\" RENAME TO \"messaging_outbound\"")
        .execute(&pool)
        .await
        .unwrap();
    let outcome = job.await.unwrap().unwrap();
    assert_eq!(outcome, rakazo_worker::dispatch::HandlerOutcome::Ack);
    assert_eq!(row_status(&pool, "out-q4-q13-a").await, "sent");
    assert_eq!(
        sender.request_count().await,
        1,
        "settlement retry never resends"
    );
}

/// Q15/Q16/Q18: status application before/after the handle, out of
/// order, duplicate, unknown words, another provider, concurrent
/// first reports, and receipt pruning.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q15_q16_q18_status_application() {
    let pool = pool().await;
    cleanup(&pool, "q4-q15").await;
    sqlx::query("DELETE FROM \"messaging_delivery_receipts\" WHERE \"provider\" = 'q4prov'")
        .execute(&pool)
        .await
        .unwrap();
    let seed = seed_identity(
        &pool,
        "q4-q15",
        "space-q4-q15",
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    // One settled row with a known handle.
    record(
        &pool,
        &seed.identity_id,
        vec![dm_row(
            "out-q4-q15-a",
            "msg:q15a:text:0",
            &seed.identity_id,
            "hi",
        )],
    )
    .await;
    sqlx::query(
        r#"UPDATE "messaging_outbound" SET "status" = 'sent', "provider" = 'q4prov',
           "providerHandle" = 'h1', "deliveryStatus" = 'accepted', "claimedAt" = NULL
           WHERE "id" = 'out-q4-q15-a'"#,
    )
    .execute(&pool)
    .await
    .unwrap();

    let apply = |status: &str, provider: &str, handle: &str| DeliveryStatusEvent {
        provider: provider.to_owned(),
        handle: handle.to_owned(),
        status: status.to_owned(),
        transport: Some("wire".to_owned()),
        error_code: Some("E1".to_owned()),
    };
    async fn state(
        pool: &PgPool,
        id: &str,
    ) -> (
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    ) {
        sqlx::query_as::<
            _,
            (
                String,
                String,
                Option<String>,
                Option<String>,
                Option<String>,
            ),
        >(
            r#"SELECT "status", "deliveryStatus", "deliveryTransport", "deliveryErrorCode",
                      "deliveredAt"::text
               FROM "messaging_outbound" WHERE "id" = $1"#,
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    // delivered, then stale sent, then read, then a late failure:
    // monotonic, never downgraded; transport follows the accepted
    // report; the error code only for an accepted failure.
    apply_status(&pool, &apply("DELIVERED", "q4prov", "h1"))
        .await
        .unwrap();
    let (status, delivery_status, transport, error_code, delivered_at) =
        state(&pool, "out-q4-q15-a").await;
    assert_eq!(
        (status.as_str(), delivery_status.as_str()),
        ("sent", "delivered")
    );
    assert_eq!(transport.as_deref(), Some("wire"));
    assert_eq!(error_code, None);
    assert!(delivered_at.is_some());
    apply_status(&pool, &apply("SENT", "q4prov", "h1"))
        .await
        .unwrap();
    assert_eq!(state(&pool, "out-q4-q15-a").await.1, "delivered");
    apply_status(&pool, &apply("READ", "q4prov", "h1"))
        .await
        .unwrap();
    assert_eq!(state(&pool, "out-q4-q15-a").await.1, "read");
    apply_status(&pool, &apply("ERROR", "q4prov", "h1"))
        .await
        .unwrap();
    let after_failure = state(&pool, "out-q4-q15-a").await;
    assert_eq!(
        after_failure.1, "read",
        "a late failure never overwrites read"
    );
    assert_eq!(after_failure.3, None);
    // Unknown word and empty handle are ignored.
    apply_status(&pool, &apply("QUEUED", "q4prov", "h1"))
        .await
        .unwrap();
    apply_status(&pool, &apply("READ", "q4prov", ""))
        .await
        .unwrap();
    assert_eq!(state(&pool, "out-q4-q15-a").await.1, "read");

    // Another provider with the same handle does not touch the row;
    // it buffers a receipt instead.
    apply_status(&pool, &apply("DELIVERED", "q4other", "h1"))
        .await
        .unwrap();
    assert_eq!(state(&pool, "out-q4-q15-a").await.1, "read");
    let receipt_status: String = sqlx::query_scalar(
        r#"SELECT "status" FROM "messaging_delivery_receipts" WHERE "provider" = 'q4other' AND "handle" = 'h1'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt_status, "delivered");

    // Early reports (no row yet) merge into one receipt monotonically.
    apply_status(&pool, &apply("SENT", "q4prov", "early1"))
        .await
        .unwrap();
    apply_status(&pool, &apply("READ", "q4prov", "early1"))
        .await
        .unwrap();
    apply_status(&pool, &apply("DELIVERED", "q4prov", "early1"))
        .await
        .unwrap();
    let receipt_status: String = sqlx::query_scalar(
        r#"SELECT "status" FROM "messaging_delivery_receipts" WHERE "provider" = 'q4prov' AND "handle" = 'early1'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt_status, "read");

    // Two first reports at once: one receipt with the higher state.
    let (p1, p2) = (pool.clone(), pool.clone());
    let e1 = apply("DELIVERED", "q4prov", "race1");
    let e2 = apply("READ", "q4prov", "race1");
    let (r1, r2) = tokio::join!(async move { apply_status(&p1, &e1).await }, async move {
        apply_status(&p2, &e2).await
    },);
    r1.unwrap();
    r2.unwrap();
    let count: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_delivery_receipts" WHERE "provider" = 'q4prov' AND "handle" = 'race1'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let receipt_status: String = sqlx::query_scalar(
        r#"SELECT "status" FROM "messaging_delivery_receipts" WHERE "provider" = 'q4prov' AND "handle" = 'race1'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(receipt_status, "read");

    // Q18: 23-hour receipts stay, 25-hour receipts are pruned.
    sqlx::query(
        r#"INSERT INTO "messaging_delivery_receipts" ("id", "provider", "handle", "status", "occurredAt", "updatedAt")
           VALUES ('receipt-q4-23h', 'q4prov', 'old23', 'sent', now() - interval '23 hours', now() - interval '23 hours'),
                  ('receipt-q4-25h', 'q4prov', 'old25', 'sent', now() - interval '25 hours', now() - interval '25 hours')
           ON CONFLICT ("provider", "handle") DO NOTHING"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    prune_stale_receipts(&pool, Utc::now()).await.unwrap();
    let kept: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_delivery_receipts" WHERE "handle" = 'old23'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let gone: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM "messaging_delivery_receipts" WHERE "handle" = 'old25'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!((kept, gone), (1, 0));
}

/// Q17: the sweep pages 150 stalled rows over two ticks, leaves
/// live jobs alone, never re-sends a previous release's claim, and
/// two sweepers at once still give each row exactly one job.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q17_sweep() {
    let pool = pool().await;
    cleanup(&pool, "q4-q17").await;
    let sender = FakeSender::new();
    let delivery = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let q = queue(pool.clone());
    let now = Utc::now();
    // A year old: the sweep pages database-wide by updatedAt, so
    // these rows must precede other suites' stalled leftovers.
    let old = now - chrono::Duration::days(365);

    // 150 waiting rows, backup jobs lost, unchanged for 10 minutes.
    for i in 0..150 {
        sqlx::query(
            r#"INSERT INTO "messaging_outbound"
                 ("id", "idempotencyKey", "kind", "identityId", "body", "status", "createdAt", "updatedAt")
               VALUES ($1,$2,'dm','identity-q4-q17-sweep','x','pending',$3,$4)"#,
        )
        .bind(format!("out-q4-q17-{i:03}"))
        .bind(format!("key-q4-q17-{i:03}"))
        .bind(old + chrono::Duration::milliseconds(i))
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    }
    // One waiting row whose live job is waiting out a retry: the
    // sweep leaves it alone (job not replaced, run_at unchanged).
    sqlx::query(
        r#"INSERT INTO "messaging_outbound"
             ("id", "idempotencyKey", "kind", "identityId", "body", "status", "createdAt", "updatedAt")
           VALUES ('out-q4-q17-live','key-q4-q17-live','dm','identity-q4-q17-sweep','x','retry',$1,$2)"#,
    )
    .bind(old)
    .bind(old)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO public.rakazo_jobs ("task", "payload", "run_at", "key")
           VALUES ('messaging.send', '{"outboundId":"out-q4-q17-live"}', now() + interval '1 hour', 'messaging.send:out-q4-q17-live')"#,
    )
    .execute(&pool)
    .await
    .unwrap();
    // A previous release's stale claim (no claimedAt): never sent
    // again, so the sweep must not queue it.
    sqlx::query(
        r#"INSERT INTO "messaging_outbound"
             ("id", "idempotencyKey", "kind", "identityId", "body", "status", "createdAt", "updatedAt")
           VALUES ('out-q4-q17-legacy-claim','key-q4-q17-legacy','dm','identity-q4-q17-sweep','x','sent',$1,$2)"#,
    )
    .bind(old)
    .bind(old)
    .execute(&pool)
    .await
    .unwrap();

    delivery.sweep_stalled(&q, now).await.unwrap();
    let first_page: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" LIKE 'messaging.send:out-q4-q17-%'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        first_page, 101,
        "one full page of 100 plus the live row's own job"
    );
    delivery.sweep_stalled(&q, now).await.unwrap();
    let second_page: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" LIKE 'messaging.send:out-q4-q17-%'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(second_page, 151, "second tick pages the remaining 50");
    // Third tick: every stalled row already has its job.
    delivery.sweep_stalled(&q, now).await.unwrap();
    let third: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" LIKE 'messaging.send:out-q4-q17-%'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(third, 151);
    let legacy_jobs: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" = 'messaging.send:out-q4-q17-legacy-claim'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        legacy_jobs, 0,
        "a claim without claimedAt is never queued again"
    );
    let live_run_at: DateTime<Utc> = sqlx::query_scalar(
        r#"SELECT "run_at" FROM public.rakazo_jobs WHERE "key" = 'messaging.send:out-q4-q17-live'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        live_run_at > now + chrono::Duration::minutes(30),
        "the live job was left alone"
    );

    // Two sweepers at once on a fresh stalled set: one job per row.
    sqlx::query(
        "DELETE FROM public.rakazo_jobs WHERE \"key\" LIKE 'messaging.send:out-q4-q17-b-%'",
    )
    .execute(&pool)
    .await
    .unwrap();
    for i in 0..20 {
        sqlx::query(
            r#"INSERT INTO "messaging_outbound"
                 ("id", "idempotencyKey", "kind", "identityId", "body", "status", "createdAt", "updatedAt")
               VALUES ($1,$2,'dm','identity-q4-q17-sweep','x','pending',$3,$4)
               ON CONFLICT ("idempotencyKey") DO NOTHING"#,
        )
        .bind(format!("out-q4-q17-b-{i:02}"))
        .bind(format!("key-q4-q17-b-{i:02}"))
        .bind(old + chrono::Duration::milliseconds(i))
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Clear the first set so the race pages only the fresh rows:
    // two workers means two deliveries (own cursors), as in
    // production processes.
    sqlx::query("DELETE FROM \"messaging_outbound\" WHERE \"id\" LIKE 'out-q4-q17-%' AND \"id\" NOT LIKE 'out-q4-q17-b-%'")
        .execute(&pool)
        .await
        .unwrap();
    let d1 = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let d2 = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let (r1, r2) = tokio::join!(async { d1.sweep_stalled(&q, now).await }, async {
        d2.sweep_stalled(&q, now).await
    },);
    r1.unwrap();
    r2.unwrap();
    let raced: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM public.rakazo_jobs WHERE "key" LIKE 'messaging.send:out-q4-q17-b-%'"#,
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        raced, 20,
        "each row goes out once even when two workers sweep"
    );
}

/// Q19: two lanes, one blocked on a slow send: the other lane's
/// rows still go out.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn q19_lanes_independent() {
    let pool = pool().await;
    cleanup(&pool, "q4-q19").await;
    let sender = FakeSender::new();
    let delivery = Arc::new(make_delivery(
        pool.clone(),
        sender.clone(),
        FakeArtifacts::default(),
    ));
    let a = seed_identity(
        &pool,
        "q4-q19-a",
        "space-q4-q19",
        "telegram",
        Some("telegram:a"),
        0,
        None,
    )
    .await;
    let b = seed_identity(
        &pool,
        "q4-q19-b",
        "space-q4-q19",
        "telegram",
        Some("telegram:b"),
        0,
        None,
    )
    .await;
    record(
        &pool,
        &a.identity_id,
        vec![dm_row(
            "out-q4-q19-a",
            "msg:q19a:text:0",
            &a.identity_id,
            "lane a",
        )],
    )
    .await;
    record(
        &pool,
        &b.identity_id,
        vec![dm_row(
            "out-q4-q19-b",
            "msg:q19b:text:0",
            &b.identity_id,
            "lane b",
        )],
    )
    .await;
    sender.hold_next.store(true, Ordering::SeqCst);
    let pool2 = pool.clone();
    let job_a = tokio::spawn(async move {
        delivery
            .send_job("out-q4-q19-a", Some((1, SEND_MAX_ATTEMPTS)), &queue(pool2))
            .await
    });
    sender.wait_for_sends(1).await;
    // Lane B drains while lane A's send is blocked.
    let other = make_delivery(pool.clone(), sender.clone(), FakeArtifacts::default());
    run_job(&other, &pool, "out-q4-q19-b").await;
    assert_eq!(row_status(&pool, "out-q4-q19-b").await, "sent");
    assert_eq!(
        row_handle(&pool, "out-q4-q19-a").await,
        None,
        "lane A claimed but unsent"
    );
    sender.release.notify_waiters();
    job_a.await.unwrap().unwrap();
    assert_eq!(row_status(&pool, "out-q4-q19-a").await, "sent");
}
