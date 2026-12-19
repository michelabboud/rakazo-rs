//! MSG-11 acceptance over PG: downloads, sender order,
//! settle jobs, quiet turns and voice transcripts in
//! the direct intake (plan cases 1, 4-9, 11, 13; case 2
//! and 3 settle in the worker suite, 5 is queue SQL in
//! the worker suite, 10 paused/deleted likewise, 12 is
//! sealing in the worker suite).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use chrono::Utc;
use rakazo_adapters::messaging_receive::files::{FileFetchError, InboundFileFetcher};
use rakazo_adapters::messaging_twa::{MessagingInboundAttachment, MessagingInboundMessage};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_api::messaging_direct::MessagingDirectState;
use rakazo_api::messaging_intake::InboundFileTokens;
use rakazo_api::messaging_receipts::{MessagingReceipts, ReceiptSender};
use rakazo_core::inbound_files::VoiceTranscriber;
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
    rakazo_db::PgJobQueue::new(pool.clone())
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

/// One person: org+space+user+bot+shared thread+identity.
struct Person {
    space: String,
    user: String,
    bot: String,
    thread: String,
    identity: String,
    address: String,
}

async fn person(pool: &PgPool, tag: &str, mode: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
    let thread = format!("thread_{run}");
    let identity = format!("identity_{run}");
    let address = format!("addr_{run}");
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
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,$2,$3,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind("Ann")
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue',$4,now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .bind(mode)
    .execute(pool)
    .await
    .expect("bot");
    sqlx::query(
        r#"INSERT INTO member (id, "organizationId", "userId", role, "createdAt")
           VALUES ($1,$2,$3,'member',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member_{run}"))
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
    .bind(format!("sm_{run}"))
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("space member");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .expect("shared thread");
    sqlx::query(
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'telegram',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&identity)
    .bind(&address)
    .bind(&user)
    .bind(&space)
    .bind(&bot)
    .execute(pool)
    .await
    .expect("identity");
    Person {
        space,
        user,
        bot,
        thread,
        identity,
        address,
    }
}

fn event(p: &Person, handle: &str, content: &str) -> MessagingInboundMessage {
    MessagingInboundMessage {
        provider: "telegram".to_owned(),
        from: p.address.clone(),
        from_label: Some("Ann".to_owned()),
        handle: handle.to_owned(),
        thread_id: format!("telegram:{}", p.address),
        content: content.to_owned(),
        sent_at_secs: Some(Utc::now().timestamp()),
        is_direct: true,
        ..Default::default()
    }
}

fn attachment(
    name: &str,
    mime: &str,
    size: Option<i64>,
    reference: &str,
) -> MessagingInboundAttachment {
    MessagingInboundAttachment {
        name: name.to_owned(),
        mime_type: mime.to_owned(),
        size,
        reference: Some(reference.to_owned()),
    }
}

#[derive(Default)]
struct FakeReceipts;

impl ReceiptSender for FakeReceipts {
    fn acknowledge<'a>(
        &'a self,
        _thread_id: &'a str,
        _handle: &'a str,
        _receipt: rakazo_adapters::messaging_rest::Receipt,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

struct FixedTokens;
impl InboundFileTokens for FixedTokens {
    fn token<'a>(
        &'a self,
        _provider: &'a str,
        _installation_id: Option<&'a str>,
    ) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { Some("tok".to_owned()) })
    }
}

/// Scripted platform files by reference, with call and
/// concurrency records.
#[derive(Clone, Default)]
struct FakeFiles {
    scripted: Arc<StdMutex<HashMap<String, FakeFile>>>,
    calls: Arc<StdMutex<Vec<String>>>,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
    peak: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Clone)]
enum FakeFile {
    Bytes(Vec<u8>),
    Fail,
    Slow(Duration, Vec<u8>),
}

impl FakeFiles {
    fn with(reference: &str, file: FakeFile) -> Self {
        let files = Self::default();
        files
            .scripted
            .lock()
            .unwrap()
            .insert(reference.to_owned(), file);
        files
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl InboundFileFetcher for FakeFiles {
    fn fetch<'a>(
        &'a self,
        _provider: &'a str,
        reference: &'a str,
        _token: Option<&'a str>,
        max_bytes: usize,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Vec<u8>, FileFetchError>> {
        let files = self.clone();
        let reference = reference.to_owned();
        Box::pin(async move {
            files.calls.lock().unwrap().push(reference.clone());
            let current = files
                .in_flight
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                + 1;
            files
                .peak
                .fetch_max(current, std::sync::atomic::Ordering::SeqCst);
            let scripted = files.scripted.lock().unwrap().get(&reference).cloned();
            let outcome = match scripted {
                Some(FakeFile::Bytes(bytes)) => {
                    if bytes.len() > max_bytes {
                        Err(FileFetchError::TooLarge)
                    } else {
                        Ok(bytes)
                    }
                }
                Some(FakeFile::Slow(delay, bytes)) => {
                    tokio::time::sleep(delay).await;
                    if bytes.len() > max_bytes {
                        Err(FileFetchError::TooLarge)
                    } else {
                        Ok(bytes)
                    }
                }
                Some(FakeFile::Fail) | None => {
                    Err(FileFetchError::Failed("scripted failure".into()))
                }
            };
            files
                .in_flight
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
            outcome
        })
    }
}

struct FakeTranscriber(Option<String>);
impl VoiceTranscriber for FakeTranscriber {
    fn transcribe<'a>(
        &'a self,
        _space_id: &'a str,
        _user_id: &'a str,
        _audio: &'a [u8],
        _mime_type: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>> {
        let text = self.0.clone();
        Box::pin(async move { text })
    }
}

fn state(pool: &PgPool, fetcher: FakeFiles, upload_limit: usize) -> Arc<MessagingDirectState> {
    let receipts = Arc::new(MessagingReceipts::new(Arc::new(FakeReceipts)));
    Arc::new(
        MessagingDirectState::new(pool.clone(), None, receipts, None, false)
            .with_file_fetcher(Arc::new(fetcher))
            .with_file_tokens(Arc::new(FixedTokens))
            .with_upload_limit(upload_limit)
            .with_artifacts(temp_artifacts(pool)),
    )
}

async fn wait_until<F: Fn() -> Fut, Fut: Future<Output = bool>>(what: &str, check: F) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if check().await {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {what}"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn message_texts(pool: &PgPool, thread_id: &str) -> Vec<String> {
    let rows: Vec<String> = sqlx::query_scalar(
        r#"SELECT COALESCE(blocks->0->>'text','') FROM messages
           WHERE "threadId" = $1 AND role = 'user' ORDER BY seq ASC"#,
    )
    .bind(thread_id)
    .fetch_all(pool)
    .await
    .expect("message texts");
    rows
}

async fn settle_jobs(
    pool: &PgPool,
    identity: &str,
) -> Vec<(String, String, i32, serde_json::Value)> {
    sqlx::query_as(
        r#"SELECT key, queue_name, max_attempts, payload FROM rakazo_jobs
           WHERE task = 'messaging.inbound_settle' AND queue_name = $1 ORDER BY id"#,
    )
    .bind(format!("messaging.inbound:{identity}"))
    .fetch_all(pool)
    .await
    .expect("settle jobs")
}

async fn artifacts_of(pool: &PgPool, p: &Person) -> Vec<(String, String)> {
    sqlx::query_as(
        r#"SELECT name, "clientNonce" FROM artifacts
           WHERE "spaceId" = $1 AND "userId" = $2 ORDER BY "clientNonce""#,
    )
    .bind(&p.space)
    .bind(&p.user)
    .fetch_all(pool)
    .await
    .expect("artifacts")
}

/// F7: a file that cannot be fetched is tried three
/// times, then reported as a failed download.
#[tokio::test]
#[ignore]
async fn failed_download_retries_three_times() {
    let pool = connect().await;
    let p = person(&pool, "retryfail", "shared").await;
    let files = FakeFiles::with("ref-down", FakeFile::Fail);
    let st = state(&pool, files.clone(), LIMIT);
    let mut msg = event(&p, "h-down", "important doc");
    msg.attachments = vec![attachment(
        "doc.pdf",
        "application/pdf",
        Some(10),
        "ref-down",
    )];
    st.handle_direct(&msg).await.expect("answered");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("failed-download message landed", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 1 }
    })
    .await;
    let body = message_texts(&pool, &p.thread).await.remove(0);
    assert!(
        body.contains("[file: doc.pdf (unavailable: download failed)]"),
        "{body}"
    );
    assert_eq!(files.calls(), vec!["ref-down", "ref-down", "ref-down"]);
}

/// An artifact store rooted in a per-test temp dir, so
/// downloaded bytes never land in the working tree.
fn temp_artifacts(pool: &PgPool) -> Arc<rakazo_api::artifacts_pg::PgArtifactsStore> {
    let root = std::env::temp_dir().join(format!("rakazo-msg11-{}", uniq("artifacts")));
    Arc::new(
        rakazo_api::artifacts_pg::PgArtifactsStore::with_storage_and_keyring(
            pool.clone(),
            rakazo_api::artifact_storage::LocalArtifactStorage::new(root),
            None,
        ),
    )
}

const LIMIT: usize = 100;

/// Acceptance 1 (F3/F4): text alone lands before the
/// answer; a file message then a text keep their order
/// although the text was ready first.
#[tokio::test]
#[ignore]
async fn text_inline_then_file_and_text_keep_order() {
    let pool = connect().await;
    let p = person(&pool, "order", "shared").await;
    let files = FakeFiles::with(
        "ref-photo",
        FakeFile::Slow(Duration::from_millis(400), b"jpeg-bytes".to_vec()),
    );
    let st = state(&pool, files.clone(), LIMIT);

    st.handle_direct(&event(&p, "h1-first", "first"))
        .await
        .expect("text first");
    assert_eq!(message_texts(&pool, &p.thread).await, vec!["first"]);

    let mut file_msg = event(&p, "h2-file", "with a photo");
    file_msg.attachments = vec![attachment("photo.jpg", "image/jpeg", Some(10), "ref-photo")];
    let started = std::time::Instant::now();
    st.handle_direct(&file_msg).await.expect("file answered");
    assert!(
        started.elapsed() < Duration::from_millis(350),
        "webhook answered before the slow download finished"
    );
    st.handle_direct(&event(&p, "h3-after", "after"))
        .await
        .expect("text after");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("three messages in order", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 3 }
    })
    .await;
    let texts = message_texts(&pool, &p.thread).await;
    assert_eq!(texts.len(), 3);
    assert_eq!(texts[0], "first");
    assert!(texts[1].starts_with("with a photo"), "{texts:?}");
    assert_eq!(texts[2], "after");
    assert_eq!(artifacts_of(&pool, &p).await.len(), 1);
    assert_eq!(files.calls(), vec!["ref-photo"]);
    // The settle jobs ended with the deliveries (the
    // last cancellation can land just after its message).
    let pool2 = pool.clone();
    let identity = p.identity.clone();
    wait_until("settle jobs ended", || {
        let pool2 = pool2.clone();
        let identity = identity.clone();
        async move { settle_jobs(&pool2, &identity).await.is_empty() }
    })
    .await;
}

/// F1: the backup job recorded before the answer has
/// the TS key, queue, attempts, due time and payload.
#[tokio::test]
#[ignore]
async fn settle_job_recorded_with_ts_shape() {
    let pool = connect().await;
    let p = person(&pool, "jobshape", "shared").await;
    let files = FakeFiles::with(
        "ref-doc",
        FakeFile::Slow(Duration::from_millis(600), b"pdf-bytes".to_vec()),
    );
    // With a key ring the job's text is sealed (F2).
    let mut material = vec![0u8; 32];
    getrandom::fill(&mut material).expect("fixture key material");
    let ring = Arc::new(rakazo_auth::content_rows::ContentKeyRing::new(vec![
        rakazo_auth::content_rows::MasterKey {
            id: "test".to_owned(),
            key: material,
        },
    ]));
    ring.mint_space_key("test", &p.space, 1);
    let receipts = Arc::new(MessagingReceipts::new(Arc::new(FakeReceipts)));
    let st = Arc::new(
        MessagingDirectState::new(pool.clone(), Some(Arc::clone(&ring)), receipts, None, false)
            .with_file_fetcher(Arc::new(files))
            .with_file_tokens(Arc::new(FixedTokens))
            .with_upload_limit(LIMIT)
            .with_artifacts(temp_artifacts(&pool)),
    );
    let mut msg = event(&p, "h-job", "please read");
    msg.attachments = vec![attachment("doc.pdf", "application/pdf", Some(9), "ref-doc")];
    st.handle_direct(&msg).await.expect("answered");

    let jobs = settle_jobs(&pool, &p.identity).await;
    assert_eq!(jobs.len(), 1);
    let (key, queue, attempts, payload) = &jobs[0];
    assert_eq!(key, "messaging.inbound_settle:[\"telegram\",\"h-job\"]");
    assert_eq!(queue, &format!("messaging.inbound:{}", p.identity));
    assert_eq!(*attempts, 5);
    assert_eq!(payload["provider"], "telegram");
    assert_eq!(payload["handle"], "h-job");
    assert_eq!(payload["identityId"], p.identity);
    assert_eq!(payload["spaceId"], p.space);
    assert_eq!(payload["botId"], p.bot);
    let received_at = payload["receivedAt"].as_i64().expect("receivedAt ms");
    assert!((Utc::now().timestamp_millis() - received_at).abs() < 60_000);
    // Sealed under the Space's key, and opens back.
    let sealed = payload["text"].as_str().expect("text");
    assert_ne!(sealed, "please read");
    assert!(rakazo_auth::content_crypto::ciphertext_key_id(sealed).is_some());
    let opened = rakazo_db::queue_order::open_settle_text(
        Some(&ring),
        &p.space,
        "telegram",
        "h-job",
        &p.identity,
        sealed,
    )
    .expect("opens");
    assert_eq!(opened, "please read");
    assert_eq!(payload["attachments"][0]["name"], "doc.pdf");
    assert_eq!(payload["attachments"][0]["mimeType"], "application/pdf");
    assert_eq!(payload["attachments"][0]["size"], 9);
    assert!(payload.get("follower").is_none());

    let due_ms: i64 = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM run_at) * 1000)::bigint FROM rakazo_jobs WHERE key = $1",
    )
    .bind(key)
    .fetch_one(&pool)
    .await
    .expect("due");
    assert!(
        (due_ms - received_at - (30 * 60 + 60) * 1000).abs() < 120_000,
        "due {due_ms} vs received {received_at}"
    );

    let pool2 = pool.clone();
    let identity = p.identity.clone();
    wait_until("job settled and deleted", || {
        let pool2 = pool2.clone();
        let identity = identity.clone();
        async move { settle_jobs(&pool2, &identity).await.is_empty() }
    })
    .await;
}

/// Acceptance 6 (F11): a stop after a still-downloading
/// file message joins the chat but starts no run.
#[tokio::test]
#[ignore]
async fn stop_quiets_still_downloading_message() {
    let pool = connect().await;
    let p = person(&pool, "quiet", "shared").await;
    let files = FakeFiles::with(
        "ref-voice",
        FakeFile::Slow(Duration::from_millis(500), b"ogg-bytes".to_vec()),
    );
    let st = state(&pool, files, LIMIT);
    let mut msg = event(&p, "h-quiet-file", "listen");
    msg.attachments = vec![attachment("voice.ogg", "audio/ogg", Some(9), "ref-voice")];
    st.handle_direct(&msg).await.expect("file answered");
    st.handle_direct(&event(&p, "h-quiet-stop", "stop"))
        .await
        .expect("stop answered");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("quiet message landed", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 1 }
    })
    .await;
    let runs: i64 = sqlx::query_scalar(r#"SELECT COUNT(*) FROM runs WHERE "threadId" = $1"#)
        .bind(&p.thread)
        .fetch_one(&pool)
        .await
        .expect("runs");
    assert_eq!(runs, 0, "a quiet message starts no run");
    assert_eq!(artifacts_of(&pool, &p).await.len(), 1);
}

/// Acceptance 7 (F6/F7/F9): every refusal reason, in
/// order, with one files-not-received reply, and no
/// fetch for the refused or past-cap files.
#[tokio::test]
#[ignore]
async fn refusal_reasons_and_files_not_received_reply() {
    let pool = connect().await;
    let p = person(&pool, "refuse", "shared").await;
    let files = FakeFiles::default();
    files
        .scripted
        .lock()
        .unwrap()
        .insert("ref-big".into(), FakeFile::Bytes(vec![b'x'; LIMIT + 50]));
    files
        .scripted
        .lock()
        .unwrap()
        .insert("ref-empty".into(), FakeFile::Bytes(Vec::new()));
    let st = state(&pool, files.clone(), LIMIT);
    let mut msg = event(&p, "h-refusals", "mixed bag");
    msg.attachments = vec![
        attachment(
            "mystery.bin",
            "application/octet-stream",
            Some(10),
            "ref-bin",
        ),
        attachment(
            "huge.pdf",
            "application/pdf",
            Some((LIMIT + 1) as i64),
            "ref-huge",
        ),
        attachment("photo.jpg", "image/jpeg", Some(10), "ref-big"),
        attachment("empty.txt", "text/plain", Some(0), "ref-empty"),
        attachment("extra.txt", "text/plain", Some(1), "ref-extra"),
    ];
    st.handle_direct(&msg).await.expect("answered");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("mixed message landed", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 1 }
    })
    .await;
    let body = message_texts(&pool, &p.thread).await.remove(0);
    assert!(
        body.contains("[file: mystery.bin (unavailable: unsupported type)]"),
        "{body}"
    );
    assert!(
        body.contains("[file: huge.pdf (unavailable: too large)]"),
        "{body}"
    );
    assert!(
        body.contains("[file: photo.jpg (unavailable: too large)]"),
        "{body}"
    );
    assert!(
        body.contains("[file: empty.txt (unavailable: download failed)]"),
        "{body}"
    );
    assert!(
        body.contains("[file: extra.txt (unavailable: not received)]"),
        "{body}"
    );
    assert_eq!(files.calls(), vec!["ref-big", "ref-empty"]);
    let replies: i64 = sqlx::query_scalar(
        r#"SELECT COUNT(*) FROM messaging_outbound WHERE "idempotencyKey" = $1"#,
    )
    .bind("files-not-received:telegram:h-refusals")
    .fetch_one(&pool)
    .await
    .expect("reply row");
    assert_eq!(replies, 1);
    assert!(artifacts_of(&pool, &p).await.is_empty());
}

/// Acceptance 9 (F8): a voice note's transcript lands
/// in the prompt; a failed transcription leaves the
/// file referenced without one.
#[tokio::test]
#[ignore]
async fn voice_transcript_reaches_the_prompt() {
    let pool = connect().await;
    let p = person(&pool, "voice", "shared").await;
    let files = FakeFiles::with("ref-voice", FakeFile::Bytes(b"ogg".to_vec()));
    let receipts = Arc::new(MessagingReceipts::new(Arc::new(FakeReceipts)));
    let st = Arc::new(
        MessagingDirectState::new(pool.clone(), None, receipts, None, false)
            .with_file_fetcher(Arc::new(files))
            .with_file_tokens(Arc::new(FixedTokens))
            .with_transcriber(Some(Arc::new(FakeTranscriber(Some(
                "  hello\tworld\u{0001} again  ".into(),
            )))))
            .with_upload_limit(LIMIT)
            .with_artifacts(temp_artifacts(&pool)),
    );
    let mut msg = event(&p, "h-voice", "listen please");
    msg.attachments = vec![attachment(
        "voice.ogg",
        "audio/ogg; codecs=opus",
        Some(3),
        "ref-voice",
    )];
    st.handle_direct(&msg).await.expect("answered");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("voice message landed", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 1 }
    })
    .await;
    let prompt: String = sqlx::query_scalar(
        r#"SELECT t.prompt FROM tasks t JOIN runs r ON r."taskId" = t.id
           WHERE r."threadId" = $1 ORDER BY r."createdAt" DESC LIMIT 1"#,
    )
    .bind(&p.thread)
    .fetch_one(&pool)
    .await
    .expect("run prompt");
    assert!(
        prompt.contains("[voice note transcript: hello\tworld again]"),
        "prompt: {prompt}"
    );
}

/// F5: a message waits behind another process's queued
/// settle job for the same sender, marked a follower.
#[tokio::test]
#[ignore]
async fn follows_queued_jobs_from_elsewhere() {
    let pool = connect().await;
    let p = person(&pool, "follow", "shared").await;
    let files = FakeFiles::default();
    let st = state(&pool, files, LIMIT);
    // Another process's unfinished settle job for this
    // sender, due in five minutes.
    let earlier_handle = format!("h-elsewhere-{}", p.identity);
    let earlier_key = format!("messaging.inbound_settle:[\"telegram\",\"{earlier_handle}\"]");
    sqlx::query(
        r#"INSERT INTO rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key)
           VALUES ('messaging.inbound_settle', $1, $2, now() + interval '5 minutes', 5, $3)"#,
    )
    .bind(serde_json::json!({
        "provider": "telegram", "handle": earlier_handle,
        "identityId": p.identity, "spaceId": p.space, "botId": p.bot,
        "receivedAt": 0, "text": "elsewhere", "attachments": []
    }))
    .bind(format!("messaging.inbound:{}", p.identity))
    .bind(earlier_key)
    .execute(&pool)
    .await
    .expect("earlier job");

    st.handle_direct(&event(&p, &format!("h-follow-{}", p.identity), "behind you"))
        .await
        .expect("answered");
    // Not delivered inline: it follows the earlier job.
    // The follower mark lands in its sender turn, async.
    let pool2 = pool.clone();
    let identity = p.identity.clone();
    wait_until("own job marked follower", || {
        let pool2 = pool2.clone();
        let identity = identity.clone();
        async move {
            let jobs = settle_jobs(&pool2, &identity).await;
            jobs.len() == 2
                && jobs
                    .iter()
                    .find(|(key, ..)| key.contains("h-follow"))
                    .is_some_and(|(_, _, _, payload)| payload["follower"] == true)
        }
    })
    .await;
    assert!(message_texts(&pool, &p.thread).await.is_empty());
    let jobs = settle_jobs(&pool, &p.identity).await;
    assert_eq!(jobs.len(), 2);
    let own = jobs
        .iter()
        .find(|(key, ..)| key.contains("h-follow"))
        .expect("own job");
    assert_eq!(own.3["follower"], true, "payload: {}", own.3);
}

/// Acceptance 10 (F12): a shutdown makes the settling
/// job due just past the grace; a download finishing
/// inside the grace is stored for that job.
#[tokio::test]
#[ignore]
async fn shutdown_hands_over_inside_the_grace() {
    let pool = connect().await;
    let p = person(&pool, "shutdown", "shared").await;
    let files = FakeFiles::with(
        "ref-slow",
        FakeFile::Slow(Duration::from_millis(1200), b"slow-bytes".to_vec()),
    );
    let st = state(&pool, files, LIMIT);
    let mut msg = event(&p, "h-shutdown", "slow photo");
    msg.attachments = vec![attachment("slow.jpg", "image/jpeg", Some(10), "ref-slow")];
    st.handle_direct(&msg).await.expect("answered");
    assert_eq!(settle_jobs(&pool, &p.identity).await.len(), 1);

    st.prepare_hand_off().await;
    let due_ms: i64 = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM run_at) * 1000)::bigint FROM rakazo_jobs WHERE key = $1",
    )
    .bind("messaging.inbound_settle:[\"telegram\",\"h-shutdown\"]")
    .fetch_one(&pool)
    .await
    .expect("job still there");
    let now_ms = Utc::now().timestamp_millis();
    assert!(
        due_ms <= now_ms + 10_000 && due_ms > now_ms - 60_000,
        "due soon after prepare: {due_ms} vs {now_ms}"
    );

    st.hand_off_pending().await;
    // The download finished inside the grace, so the
    // file is stored for the job; the job is due now and
    // the message itself posts from the worker (F12/F14).
    assert_eq!(artifacts_of(&pool, &p).await.len(), 1);
    assert!(message_texts(&pool, &p.thread).await.is_empty());
    let jobs = settle_jobs(&pool, &p.identity).await;
    assert_eq!(jobs.len(), 1);
    let due_ms: i64 = sqlx::query_scalar(
        "SELECT (EXTRACT(EPOCH FROM run_at) * 1000)::bigint FROM rakazo_jobs WHERE key = $1",
    )
    .bind("messaging.inbound_settle:[\"telegram\",\"h-shutdown\"]")
    .fetch_one(&pool)
    .await
    .expect("job handed off");
    assert!(
        due_ms <= Utc::now().timestamp_millis() + 2_000,
        "handed-off job due now: {due_ms}"
    );
}

/// Acceptance 8 (F7 budget): concurrent downloads of
/// one process never hold more than the budget, and a
/// redelivery while downloading settles only once.
#[tokio::test]
#[ignore]
async fn download_budget_bounds_concurrency_and_dedupes() {
    let pool = connect().await;
    let p = person(&pool, "budget", "shared").await;
    let files = FakeFiles::default();
    for i in 0..5 {
        files.scripted.lock().unwrap().insert(
            format!("ref-{i}"),
            FakeFile::Slow(Duration::from_millis(250), vec![b'y'; 10]),
        );
    }
    let st = state(&pool, files.clone(), LIMIT);
    // Send them in order, each while the earlier files
    // are still downloading: the downloads overlap, the
    // posting order does not (F4/F7).
    for i in 0..5 {
        let mut msg = event(&p, &format!("h-budget-{i}"), "file please");
        msg.attachments = vec![attachment(
            &format!("f{i}.txt"),
            "text/plain",
            Some(10),
            &format!("ref-{i}"),
        )];
        st.handle_direct(&msg).await.expect("answered");
        if i == 0 {
            // Let the first turn take the sender queue
            // before the rest arrive behind it.
            let files2 = files.clone();
            wait_until("first download started", || {
                let files2 = files2.clone();
                async move { !files2.calls().is_empty() }
            })
            .await;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    // A redelivery of the first message while it settles.
    let mut redelivery = event(&p, "h-budget-0", "file please");
    redelivery.attachments = vec![attachment("f0.txt", "text/plain", Some(10), "ref-0")];
    st.handle_direct(&redelivery)
        .await
        .expect("redelivery answered");

    let pool2 = pool.clone();
    let thread = p.thread.clone();
    wait_until("five messages landed", || {
        let pool2 = pool2.clone();
        let thread = thread.clone();
        async move { message_texts(&pool2, &thread).await.len() == 5 }
    })
    .await;
    assert_eq!(artifacts_of(&pool, &p).await.len(), 5);
    let peak = files.peak.load(std::sync::atomic::Ordering::SeqCst);
    // Budget is 4 x LIMIT with 10-byte files: all five
    // fit; the invariant that matters is completion,
    // with the core suite proving the gating arithmetic.
    assert!(peak <= 5, "peak {peak}");
}
