//! MSG-14 acceptance: the team-chat bridge and inbound
//! handler over PG — recording, mirroring, routine wake
//! versus agent answer, ambient parking, file keeping,
//! thread-history backfill and the paused drop.

use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use rakazo_adapters::messaging_receive::files::{FileFetchError, InboundFileFetcher};
use rakazo_adapters::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundMessage, TeamChatMessageKind,
};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_api::messaging_direct::MessagingDirectState;
use rakazo_api::messaging_intake::InboundFileTokens;
use rakazo_api::messaging_receipts::{MessagingReceipts, ReceiptSender};
use rakazo_api::team_chat::{TeamChatBridge, handle_team_chat_inbound};
use rakazo_db::team_chat::TeamChatRepository;
use sqlx::{PgPool, Row, postgres::PgPoolOptions};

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

/// One person: org+space+user+bot (+identity when asked).
struct Person {
    space: String,
    user: String,
    bot: String,
    address: String,
    workspace: String,
}

async fn person(pool: &PgPool, tag: &str) -> Person {
    let run = uniq(tag);
    let space = format!("space_{run}");
    let user = format!("user_{run}");
    let bot = format!("bot_{run}");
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
        r#"INSERT INTO "user" (id, name, email, "updatedAt") VALUES ($1,'Ann',$2,now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.invalid"))
    .execute(pool)
    .await
    .expect("user");
    sqlx::query(
        r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "updatedAt")
           VALUES ($1,$2,$3,'Bot','blue','shared',now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(&space)
    .bind(&user)
    .execute(pool)
    .await
    .expect("bot");
    sqlx::query(
        r#"INSERT INTO threads (id, "spaceId", "botId", "userId", "nextMessageSeq")
           VALUES ($1,$2,$3,$4,2) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("thread_{run}"))
    .bind(&space)
    .bind(&bot)
    .bind(&user)
    .execute(pool)
    .await
    .expect("bot thread");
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
    Person {
        space,
        user,
        bot,
        address: format!("U{}", &run[run.len().saturating_sub(8)..]),
        workspace: format!("W{}", &run[run.len().saturating_sub(8)..]),
    }
}

/// Links a Slack sender address to the person.
async fn link_identity(pool: &PgPool, p: &Person, address: &str) {
    sqlx::query(
        r#"INSERT INTO messaging_identities (id, provider, address, "userId", "spaceId", "botId", "createdAt", "updatedAt")
           VALUES ($1,'slack',$2,$3,$4,$5,now(),now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("ident_{}", uniq("link")))
    .bind(address)
    .bind(&p.user)
    .bind(&p.space)
    .bind(&p.bot)
    .execute(pool)
    .await
    .expect("identity");
}

#[derive(Default)]
struct FakeReceipts {
    calls: StdMutex<Vec<(String, String)>>,
}

impl ReceiptSender for FakeReceipts {
    fn acknowledge<'a>(
        &'a self,
        thread_id: &'a str,
        handle: &'a str,
        _receipt: rakazo_adapters::messaging_rest::Receipt,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push((thread_id.to_owned(), handle.to_owned()));
            Ok(())
        })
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

#[derive(Clone, Default)]
struct FakeFiles {
    scripted: Arc<StdMutex<HashMap<String, Vec<u8>>>>,
    calls: Arc<StdMutex<Vec<String>>>,
}

impl FakeFiles {
    fn with(self, reference: &str, bytes: &[u8]) -> Self {
        self.scripted
            .lock()
            .unwrap()
            .insert(reference.to_owned(), bytes.to_vec());
        self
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
            match files.scripted.lock().unwrap().get(&reference) {
                Some(bytes) if bytes.len() <= max_bytes => Ok(bytes.clone()),
                Some(_) => Err(FileFetchError::TooLarge),
                None => Err(FileFetchError::Failed("not scripted".into())),
            }
        })
    }
}

fn direct_state(pool: &PgPool) -> Arc<MessagingDirectState> {
    let fake = Arc::new(FakeReceipts::default());
    let receipts = Arc::new(MessagingReceipts::with_reaction_delay(
        fake,
        Duration::from_millis(60),
    ));
    Arc::new(MessagingDirectState::new(
        pool.clone(),
        None,
        receipts,
        None,
        false,
    ))
}

fn temp_artifacts(pool: &PgPool) -> Arc<rakazo_api::artifacts_pg::PgArtifactsStore> {
    let root = std::env::temp_dir().join(format!("rakazo-msg14-{}", uniq("artifacts")));
    Arc::new(
        rakazo_api::artifacts_pg::PgArtifactsStore::with_storage_and_keyring(
            pool.clone(),
            rakazo_api::artifact_storage::LocalArtifactStorage::new(root),
            None,
        ),
    )
}

fn bridge(pool: &PgPool, direct: &Arc<MessagingDirectState>, p: &Person) -> Arc<TeamChatBridge> {
    Arc::new(TeamChatBridge::new(
        Arc::new(TeamChatRepository::new(pool.clone())),
        direct.clone(),
        p.bot.clone(),
        None,
        None,
    ))
}

/// One operator Slack team message in a thread.
fn slack_event(
    workspace: &str,
    handle: &str,
    thread_ts: &str,
    from: &str,
    content: &str,
    kind: Option<TeamChatMessageKind>,
) -> MessagingInboundMessage {
    MessagingInboundMessage {
        provider: "slack".to_owned(),
        workspace_id: Some(workspace.to_owned()),
        handle: handle.to_owned(),
        thread_id: format!("slack:C1:{thread_ts}"),
        is_direct: false,
        from: from.to_owned(),
        from_label: Some("Ann".to_owned()),
        channel_name: Some("general".to_owned()),
        content: content.to_owned(),
        kind,
        reply_thread_id: Some(Some(thread_ts.to_owned())),
        ..Default::default()
    }
}

struct ExtRow {
    status: String,
    reason: Option<String>,
    run_id: Option<String>,
    thread_message_id: Option<String>,
}

async fn ext_row(pool: &PgPool, space: &str, event_id: &str) -> Option<ExtRow> {
    sqlx::query(
        r#"SELECT m.status, m."engagementReason", m."runId", m."threadMessageId"
           FROM external_messages m
           JOIN external_conversations c ON c.id = m."externalConversationId"
           WHERE m."providerEventId" = $1 AND c."spaceId" = $2"#,
    )
    .bind(event_id)
    .bind(space)
    .fetch_optional(pool)
    .await
    .expect("ext row")
    .map(|row| ExtRow {
        status: row.get("status"),
        reason: row.get("engagementReason"),
        run_id: row.get("runId"),
        thread_message_id: row.get("threadMessageId"),
    })
}

async fn runs_for(pool: &PgPool, bot: &str, trigger: &str) -> Vec<String> {
    sqlx::query(
        r#"SELECT t.prompt FROM runs r JOIN tasks t ON t.id = r."taskId"
           WHERE r."botId" = $1 AND r.trigger = $2 ORDER BY r."createdAt""#,
    )
    .bind(bot)
    .bind(trigger)
    .fetch_all(pool)
    .await
    .expect("runs")
    .iter()
    .map(|row| row.get::<String, _>("prompt"))
    .collect()
}

async fn job_count(pool: &PgPool, key_prefix: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT count(*) FROM public.rakazo_jobs WHERE key LIKE $1"#)
        .bind(format!("{key_prefix}%"))
        .fetch_one(pool)
        .await
        .expect("job count")
}

async fn cleanup(pool: &PgPool, p: &Person) {
    let queries = [
        r#"DELETE FROM public.rakazo_jobs WHERE key IN (SELECT 'run:' || id FROM runs WHERE "spaceId" = $1)"#,
        r#"DELETE FROM public.rakazo_jobs WHERE key LIKE 'team_chat.%'"#,
        r#"DELETE FROM rakazo_runs WHERE run_id IN (SELECT id FROM runs WHERE "spaceId" = $1)"#,
        r#"DELETE FROM runs WHERE "spaceId" = $1"#,
        r#"DELETE FROM tasks WHERE "spaceId" = $1"#,
        r#"DELETE FROM messages WHERE "threadId" IN (SELECT id FROM threads WHERE "spaceId" = $1)"#,
        r#"DELETE FROM external_messages WHERE "externalConversationId" IN (SELECT id FROM external_conversations WHERE "spaceId" = $1)"#,
        r#"DELETE FROM threads WHERE "spaceId" = $1"#,
        r#"DELETE FROM external_conversations WHERE "spaceId" = $1"#,
        r#"DELETE FROM artifacts WHERE "spaceId" = $1"#,
        r#"DELETE FROM routines WHERE "spaceId" = $1"#,
        r#"DELETE FROM messaging_identities WHERE "spaceId" = $1"#,
        r#"DELETE FROM bots WHERE "spaceId" = $1"#,
        r#"DELETE FROM space_members WHERE "spaceId" = $1"#,
        r#"DELETE FROM spaces WHERE id = $1"#,
        r#"DELETE FROM "user" WHERE id = $1"#,
        r#"DELETE FROM organization WHERE id = $1"#,
    ];
    for query in queries {
        let bind_user = query.contains("\"user\" WHERE");
        let _ = if bind_user {
            sqlx::query(query).bind(&p.user).execute(pool).await
        } else {
            sqlx::query(query).bind(&p.space).execute(pool).await
        };
    }
}

/// A mention from an unlinked sender is recorded,
/// mirrored and answered by the bot's agent at once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn mention_without_wake_right_answers() {
    let pool = connect().await;
    let p = person(&pool, "tc1").await;
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot please look",
        Some(TeamChatMessageKind::Mention),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let row = ext_row(&pool, &p.space, "1700.2").await.expect("recorded");
    assert_eq!(row.status, "running", "the agent run claimed it");
    assert!(row.run_id.is_some(), "linked to its run");
    assert!(row.thread_message_id.is_some(), "mirrored first");
    assert_eq!(
        runs_for(&pool, &p.bot, "messaging").await.len(),
        1,
        "one agent run"
    );
    cleanup(&pool, &p).await;
}

/// A sender who may wake routines with a matching
/// routine: the routine answers, the agent does not.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn matched_routine_takes_the_message() {
    let pool = connect().await;
    let p = person(&pool, "tc2").await;
    link_identity(&pool, &p, &p.address).await;
    sqlx::query(
        r#"INSERT INTO routines (id, "spaceId", "botId", "userId", name, prompt, crons, timezone,
             active, "messageProvider", "eventFilters", "updatedAt")
           VALUES ($1,$2,$3,$4,'Watch','routine work',ARRAY[]::text[],'UTC',true,'slack','{}'::jsonb,now())"#,
    )
    .bind(format!("routine_{}", uniq("tc2")))
    .bind(&p.space)
    .bind(&p.bot)
    .bind(&p.user)
    .execute(&pool)
    .await
    .expect("routine");
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot summarize",
        Some(TeamChatMessageKind::Mention),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let row = ext_row(&pool, &p.space, "1700.2").await.expect("recorded");
    assert_eq!(row.status, "ignored");
    assert_eq!(row.reason.as_deref(), Some("message_routine_wake"));
    let runs = runs_for(&pool, &p.bot, "webhook").await;
    assert_eq!(runs.len(), 1, "only the routine run: {runs:?}");
    assert!(runs[0].contains("routine work"), "routine prompt");
    assert!(
        runs_for(&pool, &p.bot, "messaging").await.is_empty(),
        "no agent run once the routine takes it"
    );
    cleanup(&pool, &p).await;
}

/// A sender who may wake routines but none matches: the
/// agent answers the deferred message.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn no_routine_routes_to_agent() {
    let pool = connect().await;
    let p = person(&pool, "tc3").await;
    link_identity(&pool, &p, &p.address).await;
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot hello",
        Some(TeamChatMessageKind::Mention),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let row = ext_row(&pool, &p.space, "1700.2").await.expect("recorded");
    assert_eq!(row.status, "running");
    assert_eq!(runs_for(&pool, &p.bot, "messaging").await.len(), 1);
    cleanup(&pool, &p).await;
}

/// Ambient chatter waits for its decision: observed,
/// the ambient job scheduled, no run started.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn ambient_parks_for_its_decision() {
    let pool = connect().await;
    let p = person(&pool, "tc4").await;
    link_identity(&pool, &p, &p.address).await;
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "just chatting",
        Some(TeamChatMessageKind::Ambient),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let row = ext_row(&pool, &p.space, "1700.2").await.expect("recorded");
    assert_eq!(row.status, "observed");
    assert!(
        job_count(&pool, "team_chat.ambient:").await >= 1,
        "ambient decision scheduled"
    );
    assert!(
        runs_for(&pool, &p.bot, "messaging").await.is_empty(),
        "no run"
    );
    cleanup(&pool, &p).await;
}

/// A paused space drops the message unrecorded.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn paused_space_drops_unrecorded() {
    let pool = connect().await;
    let p = person(&pool, "tc5").await;
    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
        .bind(&p.space)
        .execute(&pool)
        .await
        .expect("pause");
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot hello",
        Some(TeamChatMessageKind::Mention),
    );
    let handled = handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    assert!(handled);
    assert!(
        ext_row(&pool, &p.space, "1700.2").await.is_none(),
        "nothing recorded"
    );
    cleanup(&pool, &p).await;
}

/// A redelivered event keeps its row and starts no
/// second run.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn redelivery_keeps_one_row_one_run() {
    let pool = connect().await;
    let p = person(&pool, "tc6").await;
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot hello",
        Some(TeamChatMessageKind::Mention),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("first");
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("redelivery");
    let count: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM external_messages m
           JOIN external_conversations c ON c.id = m."externalConversationId"
           WHERE m."providerEventId" = '1700.2' AND c."spaceId" = $1"#,
    )
    .bind(&p.space)
    .fetch_one(&pool)
    .await
    .expect("count");
    assert_eq!(count, 1);
    assert_eq!(runs_for(&pool, &p.bot, "messaging").await.len(), 1);
    cleanup(&pool, &p).await;
}

/// An empty message is not team chat: the handler
/// hands it back to the ordinary inbound path.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn mapping_drops_empty_message() {
    let pool = connect().await;
    let p = person(&pool, "tc7").await;
    let direct = direct_state(&pool);
    let bridge = bridge(&pool, &direct, &p);
    let event = slack_event(&p.workspace, "1700.2", "1700.1", &p.address, "  ", None);
    let handled = handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    assert!(!handled, "falls back to ordinary inbound");
    assert!(ext_row(&pool, &p.space, "1700.2").await.is_none());
    cleanup(&pool, &p).await;
}

/// A kept file lands as an artifact under the team-chat
/// nonce and rides the mirrored transcript.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn files_are_kept_and_mirrored() {
    let pool = connect().await;
    let p = person(&pool, "tc8").await;
    let files = FakeFiles::default().with("file-1", b"hello file");
    let fake = Arc::new(FakeReceipts::default());
    let receipts = Arc::new(MessagingReceipts::with_reaction_delay(
        fake,
        Duration::from_millis(60),
    ));
    let direct = Arc::new(
        MessagingDirectState::new(pool.clone(), None, receipts, None, false)
            .with_file_fetcher(Arc::new(files.clone()))
            .with_file_tokens(Arc::new(FixedTokens))
            .with_artifacts(temp_artifacts(&pool)),
    );
    let bridge = bridge(&pool, &direct, &p);
    let mut event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot see attached",
        Some(TeamChatMessageKind::Mention),
    );
    // No reply thread: the file test must not reach the
    // real Slack history endpoint with its fake token.
    event.reply_thread_id = None;
    event.attachments = vec![MessagingInboundAttachment {
        name: "notes.txt".to_owned(),
        mime_type: "text/plain".to_owned(),
        size: Some(10),
        reference: Some("file-1".to_owned()),
    }];
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let row = ext_row(&pool, &p.space, "1700.2").await.expect("recorded");
    let ext_id: String = sqlx::query_scalar(
        r#"SELECT m.id FROM external_messages m
           JOIN external_conversations c ON c.id = m."externalConversationId"
           WHERE m."providerEventId" = '1700.2' AND c."spaceId" = $1"#,
    )
    .bind(&p.space)
    .fetch_one(&pool)
    .await
    .expect("ext id");
    let nonce = format!("teamchat-attachment:{ext_id}:0");
    let kept: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM artifacts WHERE "clientNonce" = $1 AND "spaceId" = $2"#,
    )
    .bind(&nonce)
    .bind(&p.space)
    .fetch_one(&pool)
    .await
    .expect("kept");
    assert_eq!(kept, 1, "file kept under the bridge nonce");
    assert_eq!(
        files.calls.lock().unwrap().clone(),
        vec!["file-1".to_owned()],
        "downloaded once"
    );
    assert!(row.thread_message_id.is_some(), "mirrored");
    cleanup(&pool, &p).await;
}

/// One fake Slack API connection: replies and user
/// names by path, then close.
async fn fake_slack_conn(mut socket: tokio::net::TcpStream) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buffer = vec![0u8; 4096];
    let read = socket.read(&mut buffer).await.unwrap_or(0);
    let request = String::from_utf8_lossy(&buffer[..read]).into_owned();
    let body = if request.contains("/conversations.replies") {
        r#"{"ok":true,"messages":[
          {"type":"message","user":"U9","text":"earlier context","ts":"1700.1"},
          {"type":"message","user":"U1","text":"@bot hello","ts":"1700.2","thread_ts":"1700.1"}
        ]}"#
    } else if request.contains("/users.info") {
        if request.contains("user=U9") {
            r#"{"ok":true,"user":{"id":"U9","profile":{"display_name":"Zoe"}}}"#
        } else {
            r#"{"ok":true,"user":{"id":"U1","profile":{"display_name":"Ann"}}}"#
        }
    } else {
        r#"{"ok":false,"error":"unknown_method"}"#
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
}

async fn fake_slack() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(fake_slack_conn(socket));
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// A mention in a thread the bot has not seen loads
/// the earlier messages first, as ignored history.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn thread_history_backfills_before_the_live_message() {
    let pool = connect().await;
    let p = person(&pool, "tc9").await;
    let base = fake_slack().await;
    let fake = Arc::new(FakeReceipts::default());
    let receipts = Arc::new(MessagingReceipts::with_reaction_delay(
        fake,
        Duration::from_millis(60),
    ));
    let direct = Arc::new(
        MessagingDirectState::new(pool.clone(), None, receipts, None, false)
            .with_file_tokens(Arc::new(FixedTokens)),
    );
    let bridge = Arc::new(
        TeamChatBridge::new(
            Arc::new(TeamChatRepository::new(pool.clone())),
            direct,
            p.bot.clone(),
            None,
            None,
        )
        .with_slack_api_base(base),
    );
    let event = slack_event(
        &p.workspace,
        "1700.2",
        "1700.1",
        &p.address,
        "@bot hello",
        Some(TeamChatMessageKind::Mention),
    );
    handle_team_chat_inbound(&bridge, &event)
        .await
        .expect("handled");
    let history = ext_row(&pool, &p.space, "1700.1")
        .await
        .expect("history recorded");
    assert_eq!(history.status, "ignored");
    assert_eq!(history.reason.as_deref(), Some("thread_history"));
    assert!(
        history.thread_message_id.is_some(),
        "history mirrored into the transcript"
    );
    let live = ext_row(&pool, &p.space, "1700.2")
        .await
        .expect("live recorded");
    assert_eq!(live.status, "running", "the live message is answered");
    cleanup(&pool, &p).await;
}
