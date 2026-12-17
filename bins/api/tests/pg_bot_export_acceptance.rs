//! ACC-18 gated PG acceptance: one bot's manifest (sealed chat
//! and memory, routine visibility, file encodings), the private
//! bot's own-chat rule, POST validation and the too-large
//! refusal, the one-time link lifecycle and its 410s, the zip
//! of chosen bots, and history paging. The routes are mounted
//! here with fakes because production mounting waits for
//! TOOL-40 (plan step 3).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_api::account_export_routes::{WorkspaceFile, WorkspaceFiles, WorkspaceLimits};
use rakazo_api::auth_routes::AuthStore;
use rakazo_api::bot_export_pg::{BotExportDeps, SessionActor, export_bot, mounted};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-bot-export-secret!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-bots-export";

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

/// The session actor from test headers (the production resolver
/// lands with the mount).
struct FakeSessionActor;

impl SessionActor for FakeSessionActor {
    fn actor<'a>(
        &'a self,
        headers: &'a HeaderMap,
    ) -> Pin<Box<dyn Future<Output = Option<Actor>> + Send + 'a>> {
        let user = headers
            .get("x-test-user")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let space = headers
            .get("x-test-space")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        Box::pin(async move {
            match (user, space) {
                (Some(user), Some(space)) => Some(Actor {
                    user_id: rakazo_contracts::ids::Id::new(user.clone()).ok()?,
                    space_id: rakazo_contracts::ids::Id::new(space).ok()?,
                    email: format!("{user}@example.test"),
                    is_deployment_owner: false,
                }),
                _ => None,
            }
        })
    }
}

/// Workspace files by (homeKey, folder); oversized files are
/// reported and left out, like the real store.
#[derive(Clone, Default)]
struct FakeWorkspace {
    files: Arc<Mutex<HashMap<String, Vec<WorkspaceFile>>>>,
}

impl FakeWorkspace {
    fn set(&self, home_key: &str, folder: &str, files: Vec<WorkspaceFile>) {
        self.files
            .lock()
            .unwrap()
            .insert(format!("{home_key}|{folder}"), files);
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
        let key = format!("{home_key}|{folder}");
        let all = self
            .files
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .unwrap_or_default();
        Box::pin(async move {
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

struct Fixture {
    base: String,
    pool: PgPool,
    auth: AuthStore,
    org: String,
    space: String,
    owner: String,
    other: String,
    ring: Arc<ContentKeyRing>,
    workspace: Arc<FakeWorkspace>,
}

impl Fixture {
    fn actor(&self, user: &str) -> Actor {
        Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_string()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(self.space.clone()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        }
    }

    fn deps(&self) -> Arc<BotExportDeps> {
        Arc::new(BotExportDeps {
            pool: self.pool.clone(),
            auth: self.auth.clone(),
            ring: Some(self.ring.clone()),
            workspace: self.workspace.clone(),
            session_actor: Arc::new(FakeSessionActor),
        })
    }

    async fn serve(&mut self) {
        // SAFETY: gated test owns the process env; set before deps build.
        unsafe { set_env() };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let deps = self.deps();
        tokio::spawn(async move {
            axum::serve(listener, mounted(deps)).await.unwrap();
        });
        self.base = format!("http://{addr}");
    }
}

async fn add_user(
    pool: &PgPool,
    org: &str,
    space: &str,
    tag: &str,
    name: &str,
    run: &str,
) -> String {
    let user = format!("user-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO "user" ("id", "name", "email", timezone, "updatedAt")
           VALUES ($1, $2, $3, 'UTC', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&user)
    .bind(name)
    .bind(format!("{user}@example.test"))
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now()) ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("orgmember-{tag}-{run}"))
    .bind(org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now()) ON CONFLICT DO NOTHING"#,
    )
    .bind(format!("member-{tag}-{run}"))
    .bind(space)
    .bind(org)
    .bind(&user)
    .execute(pool)
    .await
    .unwrap();
    user
}

async fn fixture(tag: &str, pool: &PgPool) -> Fixture {
    // SAFETY: gated test owns the process env; set before deps build.
    unsafe { set_env() };
    let run = nonce();
    let org = format!("org-{tag}-{run}");
    let space = format!("space-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO organization (id, slug, name, "createdAt")
           VALUES ($1, $1, 'BotsOrg', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
           VALUES ($1, $2, 'Bots Space', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&space)
    .bind(&org)
    .execute(pool)
    .await
    .unwrap();
    let owner = add_user(
        pool,
        &org,
        &space,
        &format!("owner-{tag}"),
        "Bot Owner",
        &run,
    )
    .await;
    let other = add_user(
        pool,
        &org,
        &space,
        &format!("other-{tag}"),
        "Other Member",
        &run,
    )
    .await;
    Fixture {
        base: String::new(),
        pool: pool.clone(),
        auth: AuthStore::new_in_memory().with_pg_backend(Arc::new(
            rakazo_api::auth_store_pg::PgAuthStore::new(pool.clone()),
        )),
        org,
        space,
        owner,
        other,
        ring: Arc::new(ContentKeyRing::from_process_env().expect("ring from ENCRYPTION_KEY")),
        workspace: Arc::new(FakeWorkspace::default()),
    }
}

/// One bot with its computer; a shared bot also gets its thread.
/// Returns (bot id, home key, thread id or "").
async fn make_bot(
    pool: &PgPool,
    space: &str,
    owner: &str,
    tag: &str,
    name: &str,
    mode: &str,
    scope: &str,
) -> (String, String, String) {
    let run = nonce();
    let bot = format!("bot-{tag}-{run}");
    let computer = format!("computer-{tag}-{run}");
    let home_key = format!("home-{tag}-{run}");
    sqlx::query(
        r#"INSERT INTO computers
           (id, "spaceId", "userId", scope, "scopeKey", "homeKey", kind, "createdAt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'home', now(), now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&computer)
    .bind(space)
    .bind(owner)
    .bind(scope)
    .bind(format!("scope-{tag}-{run}"))
    .bind(&home_key)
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
           VALUES ($1, $2, $3, $4, 'desc', 'do things', 'blue', 'organic',
            true, false, 0, NULL, NULL, false, false, '', false, 'chat', $5,
            ARRAY[]::text[], now(), $6)
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&bot)
    .bind(space)
    .bind(owner)
    .bind(name)
    .bind(mode)
    .bind(&computer)
    .execute(pool)
    .await
    .unwrap();
    let thread = if mode == "shared" {
        let thread = format!("thread-{tag}-{run}");
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt")
               VALUES ($1, $2, $3, $4, now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&thread)
        .bind(space)
        .bind(owner)
        .bind(&bot)
        .execute(pool)
        .await
        .unwrap();
        thread
    } else {
        String::new()
    };
    (bot, home_key, thread)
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

fn read_zip(bytes: &[u8]) -> Vec<(String, Vec<u8>)> {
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
            let extra_at = at + 46 + name_len;
            u64::from_le_bytes(bytes[extra_at + 4..extra_at + 12].try_into().unwrap()) as usize
        } else {
            size32 as usize
        };
        out.push((name, bytes[data_at..data_at + size].to_vec()));
        at += 46 + name_len + extra_len + comment_len;
    }
    out
}

async fn post_bots(
    client: &reqwest::Client,
    fx: &Fixture,
    user: Option<&str>,
    body: &[u8],
    content_type: &str,
) -> reqwest::Response {
    let mut request = client
        .post(format!("{}/api/bots/export", fx.base))
        .header("content-type", content_type);
    if let Some(user) = user {
        request = request
            .header("x-test-user", user)
            .header("x-test-space", fx.space.clone());
    }
    request.body(body.to_vec()).send().await.unwrap()
}

async fn post_token(fx: &Fixture, client: &reqwest::Client, ids: &[String]) -> String {
    let body = json!({ "botIds": ids }).to_string();
    let res = post_bots(
        client,
        fx,
        Some(&fx.owner.clone()),
        body.as_bytes(),
        "application/json",
    )
    .await;
    assert_eq!(res.status(), 200, "post ok");
    let value: Value = res.json().await.unwrap();
    value["token"].as_str().expect("token").to_string()
}

async fn get_bots(client: &reqwest::Client, fx: &Fixture, token: &str) -> reqwest::Response {
    client
        .get(format!("{}/api/bots/export?token={token}", fx.base))
        .send()
        .await
        .unwrap()
}

/// Test 1: a shared bot's full manifest — sealed chat and
/// memory opened, visible routines only, file encodings.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_full_manifest_shared() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture("t1", &pool).await;
        let (bot, home_key, thread) =
            make_bot(&pool, &fx.space, &fx.owner, "t1", "Alpha", "shared", "dedicated").await;
        // Sealed first message + a reply quoting it.
        let sealed = rakazo_auth::content_rows::seal_message_blocks(
            &rakazo_db::space_keys::ensure_current_key(&pool, &fx.ring, &fx.space)
                .await
                .unwrap()
                .expect("space key"),
            &loc("messages", "blocks", "msg-t1-1", &thread),
            &json!([{ "kind": "text", "text": "sealed hello" }]),
        );
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "authorUserId", "createdAt")
               VALUES ('msg-t1-1', $1, 0, 'user', $2::jsonb, $3, now())"#,
        )
        .bind(&thread)
        .bind(&sealed)
        .bind(&fx.owner)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO messages
               (id, "threadId", seq, role, blocks, "replyToMessageId", "replyQuotes", "createdAt")
               VALUES ('msg-t1-2', $1, 1, 'bot',
                 '[{"kind":"text","text":"answer"}]'::jsonb, 'msg-t1-1',
                 '[{"messageId":"msg-t1-1","quote":"sealed hello"}]'::jsonb, now())"#,
        )
        .bind(&thread)
        .execute(&pool)
        .await
        .unwrap();
        // Sealed memory document of the bot.
        let doc = "memdoc-t1";
        let sealed_doc = seal_text(
            &pool,
            &fx.ring,
            &fx.space,
            loc("memory_documents", "content", doc, &fx.owner),
            "remember the milk",
        )
        .await;
        sqlx::query(
            r#"INSERT INTO memory_documents
               (id, "spaceId", "userId", "botId", scope, path, content, revision, "createdAt", "updatedAt")
               VALUES ($1, $2, $3, $4, 'bot', 'MEMORY.md', $5, 1, now(), now())"#,
        )
        .bind(doc)
        .bind(&fx.space)
        .bind(&fx.owner)
        .bind(&bot)
        .bind(&sealed_doc)
        .execute(&pool)
        .await
        .unwrap();
        // Routines: mine (memberUserId=owner), everyone's
        // (memberUserId null), and the other member's private.
        for (id, member, creator) in [
            ("routine-mine", Some(fx.owner.as_str()), fx.owner.as_str()),
            ("routine-open", None, fx.other.as_str()),
            ("routine-theirs", Some(fx.other.as_str()), fx.other.as_str()),
        ] {
            sqlx::query(
                r#"INSERT INTO routines
                   (id, "spaceId", "botId", "userId", "memberUserId", name, prompt, crons, timezone, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'prompt', ARRAY['0 9 * * *'], 'UTC', now(), now())"#,
            )
            .bind(id)
            .bind(&fx.space)
            .bind(&bot)
            .bind(creator)
            .bind(member)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        // Workspace: text, binary, and a BOM file.
        fx.workspace.set(
            &home_key,
            "",
            vec![
                WorkspaceFile { path: "notes.txt".into(), content: b"plain".to_vec(), executable: false },
                WorkspaceFile { path: "data.bin".into(), content: vec![0xff, 0x00], executable: false },
                WorkspaceFile { path: "bom.txt".into(), content: b"\xef\xbb\xbfhi".to_vec(), executable: false },
            ],
        );
        let deps = fx.deps();
        let actor = fx.actor(&fx.owner.clone());
        let manifest = export_bot(&deps, &actor, &bot).await.unwrap();
        assert_eq!(manifest["version"], 1);
        assert_eq!(manifest["bot"]["name"], "Alpha");
        assert_eq!(manifest["bot"]["avatarSet"], "organic");
        assert_eq!(manifest["memory"], json!([{ "path": "MEMORY.md", "content": "remember the milk" }]));
        let routine_names: Vec<&str> = manifest["routines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(routine_names, ["routine-mine", "routine-open"], "visible routines only");
        let files = manifest["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(files[0], json!({ "path": "notes.txt", "content": "plain" }));
        assert_eq!(files[1], json!({ "path": "data.bin", "content": "/wA=", "encoding": "base64" }));
        assert_eq!(files[2], json!({ "path": "bom.txt", "content": "\u{feff}hi" }));
        let history = manifest["history"].as_array().unwrap();
        assert_eq!(history.len(), 2);
        assert_eq!(history[0]["blocks"][0]["text"], "sealed hello", "sealed blocks opened");
        assert_eq!(history[0]["author"], json!({ "id": fx.owner, "name": "Bot Owner" }));
        assert_eq!(history[1]["replyToMessageId"], "msg-t1-1");
        assert_eq!(
            history[1]["replyQuotes"],
            json!([{ "messageId": "msg-t1-1", "quote": "sealed hello" }])
        );
        assert!(history[1]["replyPreview"].is_object(), "preview from parent: {}", history[1]);
        assert!(history[0].get("replyPreview").is_none(), "no preview without a reply");
    })
    .await;
}

/// Test 2: a private bot gives a non-creator member only their
/// own chat (created on entry), no files, and their routines.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_private_member_own_chat_only() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture("t2", &pool).await;
        let (bot, home_key, _) =
            make_bot(&pool, &fx.space, &fx.owner, "t2", "Priv", "private", "member").await;
        // The owner's own member thread exists with a message.
        sqlx::query(
            r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt")
               VALUES ('thread-owner-t2', $1, $2, $3, $2, now())
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&fx.space)
        .bind(&fx.owner)
        .bind(&bot)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "createdAt")
               VALUES ('msg-owner-t2', 'thread-owner-t2', 0, 'user',
                 '[{"type":"text","text":"owner only"}]'::jsonb, now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        // Routines: owner's private, other's private, null-member mine.
        for (id, member, creator) in [
            ("routine-owner", Some(fx.owner.as_str()), fx.owner.as_str()),
            ("routine-other", Some(fx.other.as_str()), fx.other.as_str()),
            ("routine-nullmine", None, fx.other.as_str()),
        ] {
            sqlx::query(
                r#"INSERT INTO routines
                   (id, "spaceId", "botId", "userId", "memberUserId", name, prompt, crons, timezone, "createdAt", "updatedAt")
                   VALUES ($1, $2, $3, $4, $5, $6, 'prompt', ARRAY['0 9 * * *'], 'UTC', now(), now())"#,
            )
            .bind(id)
            .bind(&fx.space)
            .bind(&bot)
            .bind(creator)
            .bind(member)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        fx.workspace.set(
            &home_key,
            "",
            vec![WorkspaceFile { path: "secret.txt".into(), content: b"x".to_vec(), executable: false }],
        );
        let deps = fx.deps();
        let actor = fx.actor(&fx.other.clone());
        let manifest = export_bot(&deps, &actor, &bot).await.unwrap();
        assert_eq!(manifest["files"], json!([]), "private bot: no files");
        let history = manifest["history"].as_array().unwrap();
        assert!(history.is_empty(), "own chat starts empty, got {history:?}");
        let names: Vec<&str> = manifest["routines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["routine-other", "routine-nullmine"]);
        // The member thread was created for the other member.
        let created: Option<String> = sqlx::query_scalar(
            r#"SELECT "memberUserId" FROM threads WHERE "memberBotId" = $1 AND "memberUserId" = $2"#,
        )
        .bind(&bot)
        .bind(&fx.other)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(created.as_deref(), Some(fx.other.as_str()));
    })
    .await;
}

/// Test 3: POST two bots, GET streams two entries; the link is
/// spent. Repeated ids count once.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_post_then_get_zip() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t3", &pool).await;
        let (alpha, _, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t3a",
            "Alpha",
            "shared",
            "dedicated",
        )
        .await;
        let (beta, _, _) =
            make_bot(&pool, &fx.space, &fx.owner, "t3b", "Beta", "shared", "team").await;
        fx.serve().await;
        let client = reqwest::Client::new();
        let token = post_token(&fx, &client, &[alpha.clone(), alpha.clone(), beta.clone()]).await;
        let res = get_bots(&client, &fx, &token).await;
        assert_eq!(res.status(), 200);
        assert!(
            res.headers()
                .get("content-disposition")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("rakazo-bots-")
        );
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["alpha-export.json", "beta-export.json"]);
        let first: Value = serde_json::from_slice(&entries[0].1).unwrap();
        assert_eq!(first["bot"]["name"], "Alpha");
        let again = get_bots(&client, &fx, &token).await;
        assert_eq!(again.status(), 410, "link spent at once");
        assert_eq!(again.text().await.unwrap(), "Export link expired");
    })
    .await;
}

/// Test 4: between POST and GET — member removed, space paused,
/// bot archived, account deactivated — each answers 410.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_get_refusals_after_issue() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let client = reqwest::Client::new();
        for (tag, mutation) in [
            ("removed", "member"),
            ("paused", "paused"),
            ("archived", "archived"),
            ("deactivated", "deactivated"),
        ] {
            let mut fx = fixture(tag, &pool).await;
            let (bot, _, _) = make_bot(
                &pool,
                &fx.space,
                &fx.owner,
                tag,
                "Gamma",
                "shared",
                "dedicated",
            )
            .await;
            fx.serve().await;
            let token = post_token(&fx, &client, std::slice::from_ref(&bot)).await;
            match mutation {
                "member" => {
                    sqlx::query(
                        r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#,
                    )
                    .bind(&fx.space)
                    .bind(&fx.owner)
                    .execute(&pool)
                    .await
                    .unwrap();
                }
                "paused" => {
                    sqlx::query(r#"UPDATE spaces SET "pausedAt" = now() WHERE id = $1"#)
                        .bind(&fx.space)
                        .execute(&pool)
                        .await
                        .unwrap();
                }
                "archived" => {
                    sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
                        .bind(&bot)
                        .execute(&pool)
                        .await
                        .unwrap();
                }
                _ => {
                    sqlx::query(r#"UPDATE "user" SET "deactivatedAt" = now() WHERE id = $1"#)
                        .bind(&fx.owner)
                        .execute(&pool)
                        .await
                        .unwrap();
                }
            }
            let res = get_bots(&client, &fx, &token).await;
            assert_eq!(res.status(), 410, "{mutation} must expire the link");
            assert_eq!(res.text().await.unwrap(), "Export link expired");
        }
    })
    .await;
}

/// Test 5: POST validation — no sign-in, wrong content type,
/// over-limit body, bad lists — and a foreign bot answers 404
/// with no link.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_post_validation_and_foreign() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t5", &pool).await;
        let (bot, _, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t5",
            "Alpha",
            "shared",
            "dedicated",
        )
        .await;
        // A bot in another space (same owner user, other space).
        let run = nonce();
        let other_space = format!("space-foreign-{run}");
        sqlx::query(
            r#"INSERT INTO spaces (id, "organizationId", name, "createdAt")
               VALUES ($1, $2, 'Foreign', now()) ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&other_space)
        .bind(&fx.org)
        .execute(&pool)
        .await
        .unwrap();
        let (foreign, _, _) = make_bot(
            &pool,
            &other_space,
            &fx.owner,
            "t5f",
            "Foreign",
            "shared",
            "dedicated",
        )
        .await;
        fx.serve().await;
        let client = reqwest::Client::new();
        let owner = fx.owner.clone();

        let body = json!({ "botIds": [bot] }).to_string();
        let no_actor = post_bots(&client, &fx, None, body.as_bytes(), "application/json").await;
        assert_eq!(no_actor.status(), 401);
        assert_eq!(
            no_actor.json::<Value>().await.unwrap(),
            json!({ "error": "Unauthorized" })
        );

        let wrong_type = post_bots(&client, &fx, Some(&owner), body.as_bytes(), "text/plain").await;
        assert_eq!(wrong_type.status(), 415);
        assert_eq!(
            wrong_type.json::<Value>().await.unwrap(),
            json!({ "error": "Send the bots as application/json." })
        );

        for bad in [
            json!({ "botIds": [] }).to_string(),
            json!({ "botIds": ["x".repeat(65)] }).to_string(),
            json!({ "botIds": [123] }).to_string(),
            "not json".to_string(),
        ] {
            let res = post_bots(
                &client,
                &fx,
                Some(&owner),
                bad.as_bytes(),
                "application/json",
            )
            .await;
            assert_eq!(res.status(), 400, "bad body {bad}");
            assert_eq!(
                res.json::<Value>().await.unwrap(),
                json!({ "error": "Invalid request" })
            );
        }

        let huge = format!("{{\"botIds\":[\"{}\"]}}", "a".repeat(70_000));
        let res = post_bots(
            &client,
            &fx,
            Some(&owner),
            huge.as_bytes(),
            "application/json",
        )
        .await;
        assert_eq!(res.status(), 413);
        assert_eq!(
            res.json::<Value>().await.unwrap(),
            json!({ "error": "Request body is too large." })
        );

        let foreign_body = json!({ "botIds": [foreign] }).to_string();
        let res = post_bots(
            &client,
            &fx,
            Some(&owner),
            foreign_body.as_bytes(),
            "application/json",
        )
        .await;
        assert_eq!(res.status(), 404);
        let value: Value = res.json().await.unwrap();
        assert_eq!(value, json!({ "error": "Not found" }));
        assert!(value.get("token").is_none(), "no link for a foreign bot");
    })
    .await;
}

/// Test 6: one bot over the limit — 422 names only it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_too_large_422() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t6", &pool).await;
        let (small, _, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t6s",
            "Small",
            "shared",
            "dedicated",
        )
        .await;
        let (big, big_home, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t6b",
            "Big Bot",
            "shared",
            "dedicated",
        )
        .await;
        fx.workspace.set(
            &big_home,
            "",
            vec![WorkspaceFile {
                path: "huge.bin".into(),
                content: vec![b'x'; 17 * 1024 * 1024],
                executable: false,
            }],
        );
        fx.serve().await;
        let client = reqwest::Client::new();
        let body = json!({ "botIds": [small, big] }).to_string();
        let res = post_bots(
            &client,
            &fx,
            Some(&fx.owner.clone()),
            body.as_bytes(),
            "application/json",
        )
        .await;
        assert_eq!(res.status(), 422);
        let value: Value = res.json().await.unwrap();
        assert_eq!(value["error"], "Too large to export");
        assert_eq!(value["code"], "not_exported");
        assert_eq!(value["tooLarge"], json!(["Big Bot"]));
    })
    .await;
}

/// Test 7: 1,201 messages arrive complete and in order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_history_1201_messages() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture("t7", &pool).await;
        let (bot, _, thread) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t7",
            "Alpha",
            "shared",
            "dedicated",
        )
        .await;
        sqlx::query(
            r#"INSERT INTO messages (id, "threadId", seq, role, blocks, "createdAt")
               SELECT
                 'msg-t7-' || s, $1, s, 'user',
                 jsonb_build_array(jsonb_build_object('kind', 'text', 'text', s::text)),
                 now()
               FROM generate_series(0, 1200) AS s
               ON CONFLICT (id) DO NOTHING"#,
        )
        .bind(&thread)
        .execute(&pool)
        .await
        .unwrap();
        let deps = fx.deps();
        let actor = fx.actor(&fx.owner.clone());
        let manifest = export_bot(&deps, &actor, &bot).await.unwrap();
        let history = manifest["history"].as_array().unwrap();
        assert_eq!(history.len(), 1201);
        for (index, item) in history.iter().enumerate() {
            assert_eq!(item["seq"], index as i64, "seq at {index}");
            assert_eq!(item["id"], format!("msg-t7-{index}"));
        }
    })
    .await;
}

/// Test 8: a bot that grew past its limit since POST breaks
/// the download mid-stream.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_get_became_too_large_breaks() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t8", &pool).await;
        let (bot, home_key, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t8",
            "Alpha",
            "shared",
            "dedicated",
        )
        .await;
        fx.workspace.set(
            &home_key,
            "",
            vec![WorkspaceFile {
                path: "ok.txt".into(),
                content: b"ok".to_vec(),
                executable: false,
            }],
        );
        fx.serve().await;
        let client = reqwest::Client::new();
        let token = post_token(&fx, &client, &[bot]).await;
        fx.workspace.set(
            &home_key,
            "",
            vec![WorkspaceFile {
                path: "huge.bin".into(),
                content: vec![b'x'; 17 * 1024 * 1024],
                executable: false,
            }],
        );
        let res = get_bots(&client, &fx, &token).await;
        assert_eq!(res.status(), 200, "headers already sent");
        assert!(
            res.bytes().await.is_err(),
            "broken archive fails the download"
        );
    })
    .await;
}

/// Test 9: two bots whose names clean to the same stem get
/// numbered entries in the zip.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_bot_names_numbered_in_zip() {
    let _url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let mut fx = fixture("t9", &pool).await;
        let (max1, _, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t9a",
            "Max",
            "shared",
            "dedicated",
        )
        .await;
        let (max2, _, _) = make_bot(
            &pool,
            &fx.space,
            &fx.owner,
            "t9b",
            "MAX",
            "shared",
            "dedicated",
        )
        .await;
        fx.serve().await;
        let client = reqwest::Client::new();
        let token = post_token(&fx, &client, &[max1, max2]).await;
        let res = get_bots(&client, &fx, &token).await;
        assert_eq!(res.status(), 200);
        let bytes = res.bytes().await.unwrap();
        let entries = read_zip(&bytes);
        let names: Vec<&str> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["max-export.json", "max-2-export.json"]);
    })
    .await;
}
