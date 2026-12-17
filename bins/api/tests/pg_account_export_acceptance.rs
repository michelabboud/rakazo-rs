//! ACC-17 gated PG acceptance: the one-time export token, the
//! download's refusals, manifest and records content, sealed
//! columns, artifact storage failures, ZIP64, home path rules,
//! and client-stop streaming. The route is mounted here with
//! fakes because production mounting waits for TOOL-40
//! (plan step 5).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_api::account_export_routes::{
    ArtifactBytes, ArtifactReadError, ExportDeps, WorkspaceFile, WorkspaceFiles, WorkspaceLimits,
    is_account_home_path, issue_account_token, mounted,
};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::export_links;
use rakazo_auth::content_rows::ContentKeyRing;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-account-export-secret!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-export-tests";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before stores build.
unsafe fn set_env() {
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("BETTER_AUTH_SECRET", SECRET);
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
    }
}

fn nonce() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() % 1_000_000_000)
            .unwrap_or(0)
    )
}

#[derive(Clone, Default)]
struct FakeWorkspace {
    files: Arc<Mutex<HashMap<String, Vec<WorkspaceFile>>>>,
    calls: Arc<AtomicUsize>,
}

impl FakeWorkspace {
    fn with(home_key: &str, folder: &str, files: Vec<WorkspaceFile>) -> Self {
        let fake = Self::default();
        fake.files
            .lock()
            .unwrap()
            .insert(format!("{home_key}|{folder}"), files);
        fake
    }
}

impl WorkspaceFiles for FakeWorkspace {
    fn export<'a>(
        &'a self,
        home_key: &'a str,
        folder: &'a str,
        limits: WorkspaceLimits,
        on_oversized: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Pin<Box<dyn Future<Output = Result<Vec<WorkspaceFile>, String>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let key = format!("{home_key}|{folder}");
            let all = self
                .files
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default();
            let mut kept = Vec::new();
            for file in all {
                if file.content.len() as u64 > limits.max_file_bytes {
                    on_oversized(file.content.len() as u64);
                    continue;
                }
                kept.push(file);
            }
            Ok(kept)
        })
    }
}

/// Artifacts that always refuse as unavailable (test 6).
#[derive(Clone, Default)]
struct FakeArtifacts {
    calls: Arc<AtomicUsize>,
}

impl ArtifactBytes for FakeArtifacts {
    fn get<'a>(
        &'a self,
        _space_id: &'a str,
        _storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ArtifactReadError>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(ArtifactReadError::Unavailable("storage down".to_string()))
        })
    }
}

/// Counts reads while delegating to the real local store.
struct CountingArtifacts {
    inner: Arc<dyn ArtifactBytes>,
    calls: Arc<AtomicUsize>,
}

impl ArtifactBytes for CountingArtifacts {
    fn get<'a>(
        &'a self,
        space_id: &'a str,
        storage_key: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, ArtifactReadError>> + Send + 'a>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.get(space_id, storage_key).await
        })
    }
}

struct Fixture {
    base: String,
    pool: PgPool,
    auth: AuthStore,
    org: String,
    space: String,
    user: String,
    session: String,
    bot: String,
    other_bot: String,
    home_key: String,
    thread: String,
    ring: Arc<ContentKeyRing>,
    artifact_root: std::path::PathBuf,
}

async fn seed_user_space(pool: &PgPool, tag: &str) -> (String, String, String) {
    let run = nonce();
    let org = format!("org-{tag}-{run}");
    let space = format!("space-{tag}-{run}");
    let user = format!("user-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'ExportOrg', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1, $2, $3, '2026-01-02 03:04:05') ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&org)
    .bind("Export Space")
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", timezone, "updatedAt")
           VALUES ($1, 'Export User', $2, 'Europe/Paris', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'owner', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("orgmember-{tag}-{run}"))
    .bind(&org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'owner', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-{tag}-{run}"))
    .bind(&space)
    .bind(&org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    (org, space, user)
}

async fn serve(
    pool: &PgPool,
    auth: AuthStore,
    ring: Arc<ContentKeyRing>,
    artifacts: Arc<dyn ArtifactBytes>,
    workspace: Arc<dyn WorkspaceFiles>,
) -> String {
    // SAFETY: gated test owns the process env; set before deps build.
    unsafe { set_env() };
    let deps = Arc::new(ExportDeps {
        pool: pool.clone(),
        auth,
        ring: Some(ring),
        artifacts,
        workspace,
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, mounted(deps)).await.unwrap();
    });
    format!("http://{addr}")
}

async fn fixture(tag: &str, pool: &PgPool) -> Fixture {
    // SAFETY: gated test owns the process env; set before deps build.
    unsafe { set_env() };
    let (org, space, user) = seed_user_space(pool, tag).await;
    let run = nonce();
    let bot = format!("bot-{tag}-{run}");
    let other_bot = format!("bot-other-{tag}-{run}");
    let computer = format!("computer-{tag}-{run}");
    let home_key = format!("home-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO computers
           (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, 'dedicated', $4, $5, 'home', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&computer)
    .bind(&space)
    .bind(&user)
    .bind(format!("scope-{tag}-{run}"))
    .bind(&home_key)
    .execute(pool)
    .await
    .unwrap();
    for (id, name, parent) in [
        (&bot, "Export Bot", None),
        (&other_bot, "Other Bot", Some(bot.as_str())),
    ] {
        sqlx::query(
            r#"INSERT INTO bots
               (id, "spaceId", "userId", name, description, instructions, color,
                "avatarSet", "notifyOnFinish", pinned, position, "parentBotId",
                "memoryScope", "autoSpeak", "teamChatAmbientEnabled", "teamChatRules",
                "crossSpaceCommunication", "replyMode", "conversationMode",
                "disabledBuiltinTools", "updatedAt", "computerId")
               VALUES ($1, $2, $3, $4, 'desc', 'do things', 'blue', 'organic',
                true, false, 0, $5, NULL, false, false, '', false, 'chat', 'shared',
                ARRAY[]::text[], now(), $6)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(id)
        .bind(&space)
        .bind(&user)
        .bind(name)
        .bind(parent)
        .bind(if id == &bot {
            Some(computer.as_str())
        } else {
            None
        })
        .execute(pool)
        .await
        .unwrap();
    }
    let thread = format!("thread-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO threads
           (id, "spaceId", "userId", "botId", "createdAt")
           VALUES ($1, $2, $3, $4, now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&thread)
    .bind(&space)
    .bind(&user)
    .bind(&bot)
    .execute(pool)
    .await
    .unwrap();

    let ring = Arc::new(ContentKeyRing::from_process_env().expect("ring from ENCRYPTION_KEY"));
    let artifact_root = std::env::temp_dir().join(format!("rakazo-export-test-{}", nonce()));
    tokio::fs::create_dir_all(artifact_root.join("artifacts").join(&space))
        .await
        .unwrap();
    Fixture {
        base: String::new(),
        pool: pool.clone(),
        auth: AuthStore::new_in_memory().with_pg_backend(Arc::new(
            rakazo_api::auth_store_pg::PgAuthStore::new(pool.clone()),
        )),
        org,
        space,
        user,
        session: format!("session-export-{run}"),
        bot,
        other_bot,
        home_key,
        thread,
        ring,
        artifact_root,
    }
}

async fn confirm_now(pool: &PgPool, session_id: &str, user_id: &str) {
    let now_ms = chrono::Utc::now().timestamp_millis();
    rakazo_api::auth_store_pg::PgAuthStore::new(pool.clone())
        .put_verification(
            &rakazo_auth::identity_confirmation_key(session_id),
            user_id,
            now_ms + rakazo_auth::IDENTITY_CONFIRMATION_MS,
            now_ms,
        )
        .await
        .expect("record identity confirmation");
}

/// A stored-entry ZIP reader for assertions.
fn read_zip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
    // Find the end-of-central-directory record.
    let mut eocd = None;
    for at in (0..bytes.len().saturating_sub(21)).rev() {
        if bytes[at..at + 4] == [0x50, 0x4b, 0x05, 0x06] {
            eocd = Some(at);
            break;
        }
    }
    let eocd = eocd.expect("end of central directory");
    let count = u16::from_le_bytes([bytes[eocd + 10], bytes[eocd + 11]]) as usize;
    let cd_offset = u32::from_le_bytes([
        bytes[eocd + 16],
        bytes[eocd + 17],
        bytes[eocd + 18],
        bytes[eocd + 19],
    ]) as usize;
    let mut out = Vec::new();
    let mut at = cd_offset;
    for _ in 0..count {
        assert_eq!(
            &bytes[at..at + 4],
            &[0x50, 0x4b, 0x01, 0x02],
            "central header"
        );
        let name_len = u16::from_le_bytes([bytes[at + 28], bytes[at + 29]]) as usize;
        let extra_len = u16::from_le_bytes([bytes[at + 30], bytes[at + 31]]) as usize;
        let comment_len = u16::from_le_bytes([bytes[at + 32], bytes[at + 33]]) as usize;
        let local_offset = u32::from_le_bytes([
            bytes[at + 42],
            bytes[at + 43],
            bytes[at + 44],
            bytes[at + 45],
        ]) as usize;
        let name = String::from_utf8_lossy(&bytes[at + 46..at + 46 + name_len]).to_string();
        // Local header: skip to data, read size from the
        // descriptor is complex; stored entries here always
        // carry sizes in the central record instead.
        let size32 = u32::from_le_bytes([
            bytes[at + 20],
            bytes[at + 21],
            bytes[at + 22],
            bytes[at + 23],
        ]);
        let lname =
            u16::from_le_bytes([bytes[local_offset + 26], bytes[local_offset + 27]]) as usize;
        let lextra =
            u16::from_le_bytes([bytes[local_offset + 28], bytes[local_offset + 29]]) as usize;
        let data_at = local_offset + 30 + lname + lextra;
        let size = if size32 == 0xFFFF_FFFF {
            // ZIP64 extra: first u64 is uncompressed size.
            let extra_at = at + 46 + name_len;
            assert_eq!(&bytes[extra_at..extra_at + 2], &[0x01, 0x00]);
            u64::from_le_bytes(bytes[extra_at + 4..extra_at + 12].try_into().unwrap()) as usize
        } else {
            size32 as usize
        };
        out.push((name, bytes[data_at..data_at + size].to_vec()));
        at += 46 + name_len + extra_len + comment_len;
    }
    out
}

fn zip_entry<'a>(entries: &'a [(String, Vec<u8>)], path: &str) -> Option<&'a [u8]> {
    entries
        .iter()
        .find(|(name, _)| name == path)
        .map(|(_, data)| data.as_slice())
}

async fn download(client: &reqwest::Client, base: &str, token: &str) -> reqwest::Response {
    client
        .get(format!("{base}/api/account/export?token={token}"))
        .send()
        .await
        .unwrap()
}

async fn add_member_space(fx: &Fixture, tag: &str) -> String {
    let run = nonce();
    let space = format!("space-member-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1, $2, 'Member Space', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&fx.org)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now()) ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("orgmember-row-{run}"))
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(&fx.pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(format!("member-row-{run}"))
    .bind(&space)
    .bind(&fx.org)
    .bind(&fx.user)
    .execute(&fx.pool)
    .await
    .unwrap();
    space
}

async fn write_artifact_file(fx: &Fixture, space: &str, key: &str, bytes: &[u8]) {
    let path = fx.artifact_root.join("artifacts").join(space).join(key);
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.unwrap();
    }
    tokio::fs::write(&path, bytes).await.unwrap();
}

fn local_artifacts(fx: &Fixture) -> Arc<dyn ArtifactBytes> {
    Arc::new(rakazo_api::account_export_routes::LocalArtifactBytes::new(
        rakazo_api::artifact_storage::LocalArtifactStorage::new(fx.artifact_root.clone()),
        fx.pool.clone(),
        Some(fx.ring.clone()),
    ))
}

async fn issue_token(fx: &Fixture) -> String {
    confirm_now(&fx.pool, &fx.session, &fx.user).await;
    let value = issue_account_token(&fx.auth, &fx.session, &fx.user)
        .await
        .expect("confirmed token");
    value["token"].as_str().unwrap().to_string()
}

/// Tests 1-2, 11: no confirmation, no token (403); confirmed
/// issues a 43-char token; the download needs no session and
/// the token works once; unknown and expired links are 410.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_token_lifecycle() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t1", &pool).await;
        let workspace: Arc<dyn WorkspaceFiles> = Arc::new(FakeWorkspace::default());
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            workspace,
        )
        .await;
        let client = reqwest::Client::new();

        // No confirmation yet.
        let err = issue_account_token(&fx.auth, &fx.session, &fx.user)
            .await
            .unwrap_err();
        assert_eq!(err.status, 403, "unconfirmed: {err:?}");
        assert_eq!(err.code, "IDENTITY_CONFIRMATION_REQUIRED");

        let token = issue_token(&fx).await;
        assert_eq!(token.len(), 43, "token shape");

        // Unknown token: 410 with the fixed text.
        let res = download(&client, &fx.base, "no-such-token").await;
        assert_eq!(res.status(), 410);
        assert_eq!(res.text().await.unwrap(), "Export link expired");

        // The real token works with no session cookie at all.
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200, "download with only the token");
        assert_eq!(res.headers()["content-type"], "application/zip");
        assert_eq!(res.headers()["cache-control"], "no-store");
        let bytes = res.bytes().await.unwrap();
        assert!(bytes.len() > 22, "archive bytes present");

        // Spent: the second use is 410.
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 410, "spent token");

        // Expired: reads as expired even before spending.
        let token2 = issue_token(&fx).await;
        sqlx::query(
            r#"UPDATE verification SET "expiresAt" = now() - interval '1 second'
               WHERE value = $1"#,
        )
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let res = download(&client, &fx.base, &token2).await;
        assert_eq!(res.status(), 410, "expired token");
    })
    .await;
}

/// Test 3: manifest.json is the written-out export summary.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_manifest_shape() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t3", &pool).await;
        let member_space = add_member_space(&fx, "t3").await;
        let _ = member_space;
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        let manifest: Value =
            serde_json::from_slice(zip_entry(&entries, "manifest.json").unwrap()).unwrap();
        assert_eq!(manifest["format"], "rakazo-account-export");
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["user"]["name"], "Export User");
        assert_eq!(
            manifest["user"]["email"],
            format!("{}@example.test", fx.user)
        );
        assert_eq!(manifest["user"]["timezone"], "Europe/Paris");
        let spaces = manifest["spaces"].as_array().unwrap().clone();
        assert_eq!(spaces.len(), 2, "owned and member spaces: {manifest}");
        assert_eq!(spaces[0]["id"], fx.space);
        assert_eq!(spaces[0]["name"], "Export Space");
        assert_eq!(spaces[0]["createdAt"], "2026-01-02T03:04:05.000Z");
        assert_eq!(spaces[1]["id"], member_space);
    })
    .await;
}

async fn seal_text(
    pool: &PgPool,
    ring: &ContentKeyRing,
    space: &str,
    loc: rakazo_auth::content_crypto::ContentLocation,
    plain: &str,
) -> String {
    let key = rakazo_db::space_keys::ensure_current_key(pool, ring, space)
        .await
        .unwrap()
        .expect("space key");
    rakazo_auth::content_crypto::seal_text(&key, &loc, plain)
}

fn loc(
    table: &str,
    column: &str,
    row: &str,
    owner: &str,
) -> rakazo_auth::content_crypto::ContentLocation {
    rakazo_auth::content_crypto::ContentLocation {
        table: table.to_string(),
        column: column.to_string(),
        row_id: row.to_string(),
        owner: owner.to_string(),
    }
}

/// Test 4: records.jsonl lines equal the seeded rows, decrypted,
/// in archive order; the member space has no board records.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_records_match_fixture() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t4", &pool).await;
        let pool = &pool;
        // Sections, groups, pages.
        sqlx::query(
            r#"INSERT INTO bot_sections (id, "spaceId", "userId", name, position, "createdAt", "updatedAt")
               VALUES ('section-t4', $1, $2, 'Work', 3, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
        sqlx::query(
            r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, pinned, "createdAt", "updatedAt")
               VALUES ('group-t4', $1, $2, 'Helpers', true, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
        // A bot owned by someone else: real row (FK), filtered out.
        sqlx::query(
            r#"INSERT INTO "user" ("id", "name", "email", timezone, "updatedAt")
               VALUES ('user-not-owned-t4', 'Other', 'other-t4@example.test', 'UTC', now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO bots
               (id, "spaceId", "userId", name, description, instructions, color,
                "avatarSet", "notifyOnFinish", pinned, position, "parentBotId",
                "memoryScope", "autoSpeak", "teamChatAmbientEnabled", "teamChatRules",
                "crossSpaceCommunication", "replyMode", "conversationMode",
                "disabledBuiltinTools", "updatedAt", "computerId")
               VALUES ('bot-not-owned', $1, 'user-not-owned-t4', 'Not Mine', 'desc',
                'do things', 'blue', 'organic', true, false, 0, NULL, NULL, false,
                false, '', false, 'chat', 'shared', ARRAY[]::text[], now(), NULL)
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&fx.space)
        .execute(pool)
        .await
        .unwrap();
        for (id, bot) in [("gm-1", fx.bot.as_str()), ("gm-2", "bot-not-owned")] {
            sqlx::query(
                r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt")
                   VALUES ($1, 'group-t4', $2, now())"#,
            )
            .bind(id).bind(bot).execute(pool).await.unwrap();
        }
        sqlx::query(
            r#"INSERT INTO pages
               (id, "spaceId", "userId", "botId", title, "iconColor", "currentVersion", "createdAt", "updatedAt")
               VALUES ('page-t4', $1, $2, $3, 'Notes', 'chartreuse', 2, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.user).bind(&fx.bot).execute(pool).await.unwrap();
        for v in [1, 2, 3] {
            sqlx::query(
                r#"INSERT INTO page_versions (id, "pageId", version, title, source, code, "createdAt")
                   VALUES ($1, 'page-t4', $2, $3, $4, $5, now())"#,
            )
            .bind(format!("pv-{v}"))
            .bind(v)
            .bind(format!("T{v}"))
            .bind(format!("src{v}"))
            .bind(format!("code{v}"))
            .execute(pool)
            .await
            .unwrap();
        }
        // Messages: one sealed-blocks with valid quotes, one
        // with unreadable quotes (empty quote -> left out).
        let key = rakazo_db::space_keys::ensure_current_key(pool, &fx.ring, &fx.space)
            .await
            .unwrap()
            .expect("space key");
        let sealed_blocks = rakazo_auth::content_rows::seal_message_blocks(
            &key,
            &loc("messages", "blocks", "msg-t4-1", &fx.thread),
            &json!([{ "type": "text", "text": "sealed hello" }]),
        );
        sqlx::query(
            r#"INSERT INTO messages
               (id, "threadId", seq, role, blocks, "replyQuotes", "pinnedAt", "createdAt")
               VALUES ('msg-t4-1', $1, 1, 'user', $2::jsonb,
                 '[{"messageId":"m0","quote":"earlier"}]'::jsonb, now(), now())"#,
        )
        .bind(&fx.thread)
        .bind(&sealed_blocks)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO messages
               (id, "threadId", seq, role, blocks, "replyQuotes", "createdAt")
               VALUES ('msg-t4-2', $1, 2, 'assistant', '[]'::jsonb,
                 '[{"messageId":"m1","quote":""}]'::jsonb, now())"#,
        )
        .bind(&fx.thread)
        .execute(pool)
        .await
        .unwrap();
        // Memory document (sealed) + revision.
        let doc_id = "memdoc-t4";
        let sealed_doc = seal_text(
            pool,
            &fx.ring,
            &fx.space,
            loc("memory_documents", "content", doc_id, &fx.user),
            "house rules",
        )
        .await;
        sqlx::query(
            r#"INSERT INTO memory_documents
               (id, "spaceId", "userId", "botId", scope, path, content, revision, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'bot', 'rules.md', $5, 1, now(), now())"#,
        )
        .bind(doc_id).bind(&fx.space).bind(&fx.user).bind(&fx.bot).bind(&sealed_doc)
        .execute(pool).await.unwrap();
        // Routine with unreadable filters.
        sqlx::query(
            r#"INSERT INTO routines
               (id, "spaceId", "botId", "userId", name, prompt, crons, timezone, active, notify,
                "inChat", "eventFilters", "createdAt", "updatedAt")
               VALUES ('routine-t4', $1, $2, $3, 'Daily', 'ping me', ARRAY['0 9 * * *'],
                'UTC', true, true, false, '{"bogus": 1}'::jsonb, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.bot).bind(&fx.user).execute(pool).await.unwrap();
        // Board in owned space, board in member space (absent).
        for (board_id, space_id) in [("board-t4", fx.space.as_str())] {
            sqlx::query(
                r#"INSERT INTO boards (id, "spaceId", name, "ticketPrefix", "createdAt", "updatedAt")
                   VALUES ($1, $2, 'Work', 'WK', now(), now())"#,
            )
            .bind(board_id).bind(space_id).execute(pool).await.unwrap();
        }
        sqlx::query(
            r#"INSERT INTO tickets
               (id, "boardId", "spaceId", number, title, description, status, priority,
                "createdByUserId", "createdAt", "updatedAt")
               VALUES ('ticket-t4', 'board-t4', $1, 1, 'First', 'desc', 'open', 'normal', $2, now(), now())"#,
        )
        .bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();

        let member_space = add_member_space(&fx, "t4").await;
        sqlx::query(
            r#"INSERT INTO boards (id, "spaceId", name, "ticketPrefix", "createdAt", "updatedAt")
               VALUES ('board-member-t4', $1, 'Member Board', 'MB', now(), now())"#,
        )
        .bind(&member_space)
        .execute(pool)
        .await
        .unwrap();

        fx.base = serve(
            pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        let path = format!("spaces/{}/records.jsonl", fx.space);
        let text = String::from_utf8(zip_entry(&entries, &path).unwrap().to_vec()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let types: Vec<&str> = lines.iter().map(|l| l["type"].as_str().unwrap()).collect();
        assert_eq!(types.first(), Some(&"bot_section"), "first record: {types:?}");
        assert!(types.contains(&"bot"), "bots: {types:?}");
        assert!(types.contains(&"chat_group"));
        assert!(types.contains(&"page"));
        assert!(types.contains(&"page_version"));
        assert!(types.contains(&"thread"));
        assert!(types.contains(&"message"));
        assert!(types.contains(&"memory_document"));
        assert!(types.contains(&"routine"));
        assert!(types.contains(&"board"));
        assert!(types.contains(&"ticket"));

        let bot = lines.iter().find(|l| l["type"] == "bot" && l["id"] == fx.bot).unwrap();
        assert_eq!(bot["parentBotId"], Value::Null, "own bot parent null: {bot}");
        let other = lines.iter().find(|l| l["type"] == "bot" && l["id"] == fx.other_bot).unwrap();
        assert_eq!(other["parentBotId"], json!(fx.bot), "parent kept: {other}");
        let group = lines.iter().find(|l| l["type"] == "chat_group").unwrap();
        assert_eq!(group["botIds"], json!([fx.bot]), "member filtered: {group}");
        let page = lines.iter().find(|l| l["type"] == "page").unwrap();
        assert_eq!(page["iconColor"], Value::Null, "bad color null: {page}");
        let versions: Vec<i64> = lines
            .iter()
            .filter(|l| l["type"] == "page_version")
            .map(|l| l["version"].as_i64().unwrap())
            .collect();
        assert_eq!(versions, vec![1, 2], "versions capped at current");

        let msg1 = lines.iter().find(|l| l["id"] == "msg-t4-1").unwrap();
        assert_eq!(msg1["blocks"], json!([{ "type": "text", "text": "sealed hello" }]), "sealed blocks opened");
        assert_eq!(msg1["replyQuotes"], json!([{ "messageId": "m0", "quote": "earlier" }]));
        assert!(msg1["pinnedAt"].is_string(), "pinned present");
        let msg2 = lines.iter().find(|l| l["id"] == "msg-t4-2").unwrap();
        assert!(msg2.get("replyQuotes").is_none(), "unreadable quotes omitted: {msg2}");
        assert!(msg2.get("pinnedAt").is_none(), "no pinned key");

        let doc = lines.iter().find(|l| l["type"] == "memory_document").unwrap();
        assert_eq!(doc["content"], "house rules", "sealed doc opened");
        let routine = lines.iter().find(|l| l["type"] == "routine").unwrap();
        assert_eq!(routine["eventFilters"], json!({}), "bad filters empty");

        // Member space: no board lines.
        let mpath = format!("spaces/{member_space}/records.jsonl");
        let mtext = String::from_utf8(zip_entry(&entries, &mpath).unwrap().to_vec()).unwrap();
        assert!(!mtext.contains("\"board\""), "member space has no board: {mtext}");
    })
    .await;
}

async fn seed_artifact(pool: &PgPool, fx: &Fixture, id: &str, root: Option<&str>, version: i32) {
    sqlx::query(
        r#"INSERT INTO artifacts
           (id, "spaceId", "userId", "botId", name, description, "mimeType", size, hash,
            "rootArtifactId", version, standalone, "storageKey", "createdAt")
           VALUES ($1, $2, $3, $4, 'report.txt', NULL, 'text/plain', 5, 'h', $5, $6, $7, $1, now())"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.user)
    .bind(&fx.bot)
    .bind(root)
    .bind(version)
    .bind(root.is_none())
    .execute(pool)
    .await
    .unwrap();
}

/// Test 5: artifact bytes ride along; a missing object is
/// skipped with its record kept.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_artifact_bytes_and_missing() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t5", &pool).await;
        seed_artifact(&pool, &fx, "art-present", None, 1).await;
        seed_artifact(&pool, &fx, "art-missing", None, 1).await;
        write_artifact_file(&fx, &fx.space, "art-present", b"hello").await;
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        assert_eq!(
            zip_entry(
                &entries,
                &format!("spaces/{}/artifacts/art-present", fx.space)
            ),
            Some(b"hello".as_slice()),
            "present bytes ride along"
        );
        assert!(
            zip_entry(
                &entries,
                &format!("spaces/{}/artifacts/art-missing", fx.space)
            )
            .is_none(),
            "missing object skipped"
        );
        let records_text = String::from_utf8(
            zip_entry(&entries, &format!("spaces/{}/records.jsonl", fx.space))
                .unwrap()
                .to_vec(),
        )
        .unwrap();
        assert!(
            records_text.contains("art-missing"),
            "record kept: {records_text}"
        );
    })
    .await;
}

/// Test 6: storage unavailable ends the download; an
/// unreadable sealed column breaks it too.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_unavailable_storage_and_sealed_break() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        // (a) Storage does not answer at all.
        let mut fx = fixture("t6a", &pool).await;
        seed_artifact(&pool, &fx, "art-t6", None, 1).await;
        write_artifact_file(&fx, &fx.space, "art-t6", b"hello").await;
        let fake = FakeArtifacts::default();
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            Arc::new(fake.clone()),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200, "headers already sent");
        let failed = res.bytes().await.is_err();
        assert!(failed, "broken archive fails the download");
        assert!(fake.calls.load(Ordering::SeqCst) >= 1);

        // (b) A sealed column sealed under another space's key.
        let mut fx = fixture("t6b", &pool).await;
        let other_key =
            rakazo_db::space_keys::ensure_current_key(&pool, &fx.ring, "some-other-space")
                .await
                .unwrap()
                .expect("other space key");
        let wrong = rakazo_auth::content_rows::seal_message_blocks(
            &other_key,
            &loc("messages", "blocks", "msg-t6", &fx.thread),
            &json!([{ "type": "text", "text": "secret" }]),
        );
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "createdAt")
               VALUES ('msg-t6', $1, 1, 'user', $2::jsonb, now())"#,
        )
        .bind(&fx.thread)
        .bind(&wrong)
        .execute(&pool)
        .await
        .unwrap();
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let failed = res.bytes().await.is_err();
        assert!(failed, "unreadable sealed column breaks the download");
    })
    .await;
}

/// Test 7: a deactivated person's link reads as expired.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_deactivated_user_expired() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t7", &pool).await;
        sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE id = $1"#)
            .bind(&fx.user)
            .execute(&pool)
            .await
            .unwrap();
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = export_links::issue(&fx.auth, &fx.user).await.unwrap();
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 410);
        assert_eq!(res.text().await.unwrap(), "Export link expired");
    })
    .await;
}

/// Test 8: 65,536 tiny workspace files make a real ZIP64
/// archive that unzip accepts.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_zip64_many_files() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t8", &pool).await;
        let files: Vec<WorkspaceFile> = (0..65_536)
            .map(|i| WorkspaceFile {
                path: format!("f{i}.txt"),
                content: Vec::new(),
                executable: false,
            })
            .collect();
        let workspace = FakeWorkspace::with(&fx.home_key.clone(), "", files);
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(workspace),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        // ZIP64 end record signature present.
        let has64 = bytes.windows(4).any(|w| w == [0x50, 0x4b, 0x06, 0x06]);
        assert!(has64, "ZIP64 end record present");
        // unzip -t when the tool exists.
        let probe = std::process::Command::new("unzip").arg("-v").output();
        if probe.is_ok() {
            let dir = std::env::temp_dir().join(format!("export-zip64-{}", nonce()));
            tokio::fs::create_dir_all(&dir).await.unwrap();
            let file = dir.join("export.zip");
            tokio::fs::write(&file, &bytes).await.unwrap();
            let out = std::process::Command::new("unzip")
                .args(["-t", "-q"])
                .arg(&file)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "unzip -t failed: stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    })
    .await;
}

/// Test 9: home path rules and executables.json.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_home_paths_and_executables() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t9", &pool).await;
        assert!(!is_account_home_path(""));
        assert!(!is_account_home_path("/abs.txt"));
        assert!(!is_account_home_path("a//b"));
        assert!(!is_account_home_path("a/./b"));
        assert!(!is_account_home_path("a/../b"));
        assert!(!is_account_home_path("C:\\evil"));
        assert!(is_account_home_path("ok.txt"));
        assert!(is_account_home_path("sub/ok2.sh"));

        let files = vec![
            WorkspaceFile {
                path: "../evil.txt".into(),
                content: b"x".to_vec(),
                executable: false,
            },
            WorkspaceFile {
                path: "ok.txt".into(),
                content: b"ok".to_vec(),
                executable: false,
            },
            WorkspaceFile {
                path: "sub/run.sh".into(),
                content: b"#!/bin/sh\n".to_vec(),
                executable: true,
            },
            WorkspaceFile {
                path: "big.bin".into(),
                content: vec![0u8; 9 * 1024 * 1024],
                executable: false,
            },
        ];
        let workspace = FakeWorkspace::with(&fx.home_key.clone(), "", files);
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            local_artifacts(&fx),
            Arc::new(workspace),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let res = download(&client, &fx.base, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert!(
            names
                .iter()
                .any(|n| n.contains("/homes/") && n.ends_with("/ok.txt")),
            "ok kept: {names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n.contains("/homes/") && n.ends_with("/sub/run.sh")),
            "nested kept"
        );
        assert!(!names.iter().any(|n| n.contains("evil")), "evil dropped");
        assert!(
            !names.iter().any(|n| n.contains("big.bin")),
            "oversized dropped"
        );
        let exec_path = format!("spaces/{}/executables.json", fx.space);
        let exec: Value = serde_json::from_slice(zip_entry(&entries, &exec_path).unwrap()).unwrap();
        assert_eq!(
            exec,
            json!([{ "botId": fx.bot, "path": "sub/run.sh" }]),
            "executables list"
        );
    })
    .await;
}

/// Test 10: when the client stops reading, reading stops.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_export_client_stop_stops_reading() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t10", &pool).await;
        for a in 0..5 {
            let id = format!("art-stop-{a}");
            seed_artifact(&pool, &fx, &id, None, 1).await;
            write_artifact_file(&fx, &fx.space, &id, &vec![b'x'; 1024 * 1024]).await;
        }
        // Big records (about 9 MiB) so the producer is still in
        // the records phase when the client stops: transport
        // buffers cannot absorb it all.
        for seq in 1..=4000i32 {
            sqlx::query(
                r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "createdAt")
                   VALUES ($1, $2, $3, 'user', $4::jsonb, now())"#,
            )
            .bind(format!("msg-stop-{seq}"))
            .bind(&fx.thread)
            .bind(seq)
            .bind(json!([{ "type": "text", "text": "x".repeat(2000) }]).to_string())
            .execute(&pool)
            .await
            .unwrap();
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let counting = Arc::new(CountingArtifacts {
            inner: local_artifacts(&fx),
            calls: calls.clone(),
        });
        fx.base = serve(
            &pool,
            fx.auth.clone(),
            fx.ring.clone(),
            counting,
            Arc::new(FakeWorkspace::default()),
        )
        .await;
        let client = reqwest::Client::new();
        let token = issue_token(&fx).await;
        let mut resp = download(&client, &fx.base, &token).await;
        assert_eq!(resp.status(), 200);
        let mut got = 0usize;
        while got < 1024 * 8 {
            match resp.chunk().await.unwrap() {
                Some(chunk) => got += chunk.len(),
                None => break,
            }
        }
        assert!(got >= 1024 * 8, "stream started");
        drop(resp);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "artifact reads stopped with the client"
        );
    })
    .await;
}
