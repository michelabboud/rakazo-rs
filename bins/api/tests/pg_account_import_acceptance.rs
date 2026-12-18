//! ACC-19 acceptance: importing an account ZIP through
//! the served route on Postgres with fake seams for
//! artifact bytes, home staging and the page checker
//! (cases 1–14). Bot creation runs the real PgStore
//! adapter; space deletion for rollback deletes rows for
//! real and clears the fake artifact store.

#![allow(dead_code, clippy::redundant_closure)]

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use rakazo_adapters::EmulatorEmail;
use rakazo_api::account_import_routes::{ImportDeps, PgStoreBotFactory, mounted};
use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::auth_routes::{AuthStore, auth_router_with_mailer};
use rakazo_api::auth_store_pg::PgAuthStore;
use rakazo_api::client_ip::ClientIp;
use rakazo_core::zip_write::{DosTime, ZipLimits, ZipWriter};
use rakazo_db::account_import::{
    ArtifactStore, BotCreate, BotFactory, BoxFuture, HomeStaging, ImportActor,
    ImportFailure, PageChecker, SpaceDeleter,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const SECRET: &str = "pg-account-import-secret-32chars!!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-import-tests";
const PASSWORD: &str = "correct horse battery";
const TS0: &str = "2026-01-01T10:00:00.000Z";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

async fn with_database<F, Fut>(exercise: F)
where
    F: FnOnce(PgPool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let _ = test_url();
   cade_set_env();
    pg_test_schema::with_schema(move |pool| exercise(pool)).await;
}

fn cade_set_env() {
    // SAFETY: tests run serially (--test-threads=1) and
    // nothing else reads these variables concurrently.
    unsafe {
        std::env::set_var("ENCRYPTION_KEY", ENCRYPTION_KEY);
        std::env::set_var("BETTER_AUTH_SECRET", SECRET);
        std::env::set_var("NODE_ENV", "test");
    }
}

#[derive(Default)]
struct FakeArtifacts {
    files: Mutex<HashMap<String, Vec<u8>>>,
    puts: Mutex<usize>,
    fail_put_at: Mutex<Option<usize>>,
}

impl FakeArtifacts {
    fn fail_on_put(&self, n: usize) {
        *self.fail_put_at.lock().unwrap() = Some(n);
    }

    fn keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.files.lock().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    }

    fn contents(&self) -> Vec<Vec<u8>> {
        self.files.lock().unwrap().values().cloned().collect()
    }
}

impl ArtifactStore for FakeArtifacts {
    fn put<'a>(
        &'a self,
        _space_id: &'a str,
        _bot_id: Option<&'a str>,
        _name: &'a str,
        _mime_type: &'a str,
        bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<String, ImportFailure>> {
        Box::pin(async move {
            let mut puts = self.puts.lock().unwrap();
            *puts += 1;
            if *self.fail_put_at.lock().unwrap() == Some(*puts) {
                return Err(ImportFailure::StorageUnavailable(
                    "File storage is not responding. Try again in a moment.".to_owned(),
                ));
            }
            let key = format!("fake-artifact-{puts}");
            self.files.lock().unwrap().insert(key.clone(), bytes.to_vec());
            Ok(key)
        })
    }

    fn remove<'a>(
        &'a self,
        _space_id: &'a str,
        storage_key: &'a str,
    ) -> BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            self.files.lock().unwrap().remove(storage_key);
            Ok(())
        })
    }
}

/// Home staging fake: checkout starts empty (a fresh
/// bot's home), commit records the staged tree by
/// home key as (relative path, bytes, executable).
#[derive(Default)]
struct FakeHomes {
    committed: Mutex<HashMap<String, StagedFiles>>,
}

/// One staged home tree: (relative path, bytes, executable).
type StagedFiles = Vec<(String, Vec<u8>, bool)>;

impl HomeStaging for FakeHomes {
    fn checkout<'a>(
        &'a self,
        _home_key: &'a str,
        staging: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            std::fs::create_dir_all(staging).map_err(ImportFailure::internal)?;
            Ok(())
        })
    }

    fn commit<'a>(
        &'a self,
        home_key: &'a str,
        staging: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            let mut files = Vec::new();
            fn walk(
                root: &std::path::Path,
                dir: &std::path::Path,
                out: &mut Vec<(String, Vec<u8>, bool)>,
            ) -> Result<(), ImportFailure> {
                for entry in std::fs::read_dir(dir).map_err(ImportFailure::internal)? {
                    let entry = entry.map_err(ImportFailure::internal)?;
                    let path = entry.path();
                    if path.is_dir() {
                        walk(root, &path, out)?;
                    } else {
                        use std::os::unix::fs::PermissionsExt as _;
                        let mode = std::fs::metadata(&path)
                            .map_err(ImportFailure::internal)?
                            .permissions()
                            .mode();
                        let rel = path
                            .strip_prefix(root)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/");
                        out.push((rel, std::fs::read(&path).map_err(ImportFailure::internal)?, mode & 0o111 != 0));
                    }
                }
                Ok(())
            }
            walk(staging, staging, &mut files)?;
            files.sort();
            self.committed.lock().unwrap().insert(home_key.to_owned(), files);
            Ok(())
        })
    }
}

#[derive(Clone, Copy, PartialEq)]
enum PageMode {
    Checked,
    Viewer,
}

struct FakePages {
    mode: Mutex<PageMode>,
}

impl PageChecker for FakePages {
    fn check(&self, source: &str) -> (String, Vec<String>) {
        match *self.mode.lock().unwrap() {
            PageMode::Checked => (format!("checked:{source}"), vec!["ask".to_owned()]),
            PageMode::Viewer => ("viewer-code".to_owned(), Vec::new()),
        }
    }
}

/// Rollback deletion with content: stored files of the
/// space leave the fake store, rows cascade for real.
struct FakeDeleter {
    pool: PgPool,
    artifacts: Arc<FakeArtifacts>,
}

impl SpaceDeleter for FakeDeleter {
    fn delete_space<'a>(
        &'a self,
        _user_id: &'a str,
        _current_space_id: &'a str,
        space_id: &'a str,
    ) -> BoxFuture<'a, Result<(), ImportFailure>> {
        Box::pin(async move {
            let keys: Vec<String> = sqlx::query_scalar(
                r#"SELECT "storageKey" FROM "artifacts" WHERE "spaceId" = $1"#,
            )
            .bind(space_id)
            .fetch_all(&self.pool)
            .await
            .map_err(ImportFailure::internal)?;
            for key in keys {
                self.artifacts.files.lock().unwrap().remove(&key);
            }
            let mut tx = self.pool.begin().await?;
            rakazo_db::row_cascade::delete_space(&mut tx, space_id).await?;
            tx.commit().await?;
            Ok(())
        })
    }
}

struct Fixture {
    pool: PgPool,
    app: Router,
    artifacts: Arc<FakeArtifacts>,
    homes: Arc<FakeHomes>,
    pages: Arc<FakePages>,
    ring: Arc<rakazo_auth::content_rows::ContentKeyRing>,
    temp_root: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.temp_root);
    }
}

fn fixture(pool: PgPool) -> Fixture {
    let emulator = EmulatorEmail::new();
    let pg = Arc::new(PgAuthStore::new(pool.clone()));
    let store = AuthStore::new_in_memory()
        .with_pg_backend(pg)
        .with_signup_policy(true, vec![])
        .with_secret(Some(SECRET.to_string()));
    let ring = Arc::new(
        rakazo_auth::content_rows::ContentKeyRing::from_process_env()
            .expect("ring from ENCRYPTION_KEY"),
    );
    let masters = rakazo_auth::content_rows::master_keys_from_env(&|name| {
        std::env::var(name).ok()
    })
    .expect("masters from ENCRYPTION_KEY");
    let artifacts = Arc::new(FakeArtifacts::default());
    let homes = Arc::new(FakeHomes::default());
    let pages = Arc::new(FakePages {
        mode: Mutex::new(PageMode::Checked),
    });
    let temp_root = std::env::temp_dir().join(format!(
        "rakazo-import-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&temp_root);
    std::fs::create_dir_all(&temp_root).unwrap();
    let deps = Arc::new(ImportDeps {
        pool: pool.clone(),
        auth: store.clone(),
        ring: Some(ring.clone()),
        masters: Some(masters),
        bots: Arc::new(PgStoreBotFactory::new(pool.clone())),
        artifacts: artifacts.clone(),
        homes: homes.clone(),
        pages: pages.clone(),
        deleter: Arc::new(FakeDeleter {
            pool: pool.clone(),
            artifacts: artifacts.clone(),
        }),
        spool_dir: temp_root.join("spool"),
        max_artifact_bytes: 10 * 1024 * 1024,
    });
    std::fs::create_dir_all(&deps.spool_dir).unwrap();
    let app = Router::new()
        .nest("/api/auth", auth_router_with_mailer(store, Arc::new(emulator)))
        .merge(mounted(deps));
    Fixture {
        pool,
        app,
        artifacts,
        homes,
        pages,
        ring,
        temp_root,
    }
}

async fn call(
    fx: &Fixture,
    method: Method,
    path: &str,
    body: Vec<u8>,
    cookie: Option<&str>,
    content_type: Option<&str>,
    declared_length: Option<u64>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .extension(ConnectInfo(SocketAddr::from(([203, 0, 113, 31], 443))))
        .extension(ClientIp(Some(Ipv4Addr::new(203, 0, 113, 31).into())));
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    if let Some(len) = declared_length {
        builder = builder.header(header::CONTENT_LENGTH, len.to_string());
    }
    let mut request = builder.body(Body::from(body)).unwrap();
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
    }
    let response: Response = fx.app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn signup(fx: &Fixture, email: &str) -> (String, String, String) {
    let body = json!({"email": email, "password": PASSWORD, "name": "Imp Tester"})
        .to_string()
        .into_bytes();
    let (status, value) = call(
        fx,
        Method::POST,
        "/api/auth/sign-up/email",
        body,
        None,
        Some("application/json"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "sign-up: {value}");
    let token = value["token"].as_str().unwrap().to_owned();
    let user_id = value["user"]["id"].as_str().unwrap().to_owned();
    let space_id: String = sqlx::query_scalar(
        r#"SELECT "spaceId" FROM "space_members" WHERE "userId" = $1
           ORDER BY "createdAt" ASC LIMIT 1"#,
    )
    .bind(&user_id)
    .fetch_one(&fx.pool)
    .await
    .unwrap();
    (format!("better-auth.session_token={token}"), user_id, space_id)
}

async fn import(
    fx: &Fixture,
    cookie: Option<&str>,
    bytes: Vec<u8>,
) -> (StatusCode, Value) {
    call(
        fx,
        Method::POST,
        "/api/account/import",
        bytes,
        cookie,
        Some("application/zip"),
        None,
    )
    .await
}

/// Builds a stored ZIP archive in memory (the export
/// writer's twin).
async fn zip_bytes(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut zip = ZipWriter::new(ZipLimits::EXPORT);
    let mut sink: Vec<u8> = Vec::new();
    let mtime = DosTime::from_ymdhms(2026, 1, 1, 10, 0, 0);
    for (name, bytes) in entries {
        zip.file(&mut sink, name, mtime, std::slice::from_ref(bytes))
            .await
            .unwrap();
    }
    zip.finish(&mut sink).await.unwrap();
    sink
}

fn manifest(spaces: &[(&str, &str, &str)], email: &str) -> Value {
    json!({
        "format": "rakazo-account-export",
        "version": 1,
        "exportedAt": TS0,
        "user": {"name": "Imp Tester", "email": email},
        "spaces": spaces.iter().map(|(id, name, created)| {
            json!({"id": id, "name": name, "createdAt": created})
        }).collect::<Vec<_>>(),
    })
}

fn jsonl(records: &[Value]) -> Vec<u8> {
    let mut out = String::new();
    for record in records {
        out.push_str(&serde_json::to_string(record).unwrap());
        out.push('\n');
    }
    out.into_bytes()
}

fn bot_record(id: &str, name: &str) -> Value {
    json!({
        "type": "bot", "id": id, "name": name,
        "description": "A bot", "instructions": "Do things.",
        "color": "#FFFFFF", "avatarSet": "organic",
        "notifyOnFinish": true, "pinned": false, "position": 0,
        "sectionId": null, "archivedAt": null, "parentBotId": null,
        "memoryScope": null, "voiceId": null, "autoSpeak": false,
        "modelProvider": null, "modelId": null, "thinkingLevel": null,
        "disabledBuiltinTools": [], "teamChatAmbientEnabled": false,
        "teamChatRules": "", "crossSpaceCommunication": false,
        "dailyCheckIns": true, "fleetManagement": true,
        "replyMode": "standard", "conversationMode": null,
        "createdAt": TS0,
    })
}

fn thread_record(id: &str, bot_id: &str) -> Value {
    json!({
        "type": "thread", "id": id, "botId": bot_id, "groupId": null,
        "historyCompactedUpToSeq": null, "historyCompactionSummary": null,
        "createdAt": TS0,
    })
}

async fn space_names(pool: &PgPool, user_id: &str) -> Vec<String> {
    sqlx::query_scalar(
        r#"SELECT s.name FROM "space_members" sm JOIN "spaces" s ON s.id = sm."spaceId"
           WHERE sm."userId" = $1 ORDER BY sm."createdAt" ASC"#,
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn error_text(body: &Value) -> &str {
    body["error"].as_str().unwrap_or_default()
}

/// Case 1: ACC-17's export of a seeded account imports
/// into a new space whose second export matches the
/// first (modulo ids, artifact hashes, routine activity).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_round_trip() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, default_space) = signup(&fx, "roundtrip@example.test").await;

        let factory = PgStoreBotFactory::new(pool.clone());
        let created = factory
            .create_bot(
                &ImportActor {
                    user_id: user_id.clone(),
                    current_space_id: default_space.clone(),
                },
                &default_space,
                &BotCreate {
                    name: "Roundtrip Bot".to_owned(),
                    description: "Seeded".to_owned(),
                    instructions: "Help.".to_owned(),
                    notify_on_finish: true,
                    fleet_management: Some(true),
                    color: Some("#FFFFFF".to_owned()),
                    avatar_set: Some("organic".to_owned()),
                    avatar_family: 3,
                    disabled_builtin_tools: vec![],
                },
            )
            .await
            .unwrap();
        let bot_id = created.id.clone();
        let thread_id = created.thread_id.clone();

        sqlx::query(
            r#"INSERT INTO "pages"
               (id, "spaceId", "userId", "botId", title, icon, "currentVersion", "createdAt", "updatedAt")
               VALUES ('page-seed-1', $1, $2, $3, 'Seed Page', 'sparkles', 1, now(), now())"#,
        )
        .bind(&default_space)
        .bind(&user_id)
        .bind(&bot_id)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "page_versions" (id, "pageId", version, title, source, code, "createdAt")
               VALUES ('pv-seed-1', 'page-seed-1', 1, 'Seed Page', 'export default () => null', 'code', now())"#,
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "messages" (id, "threadId", seq, role, blocks, "searchTokens", "createdAt")
               VALUES ('msg-seed-1', $1, 0, 'user', $2, $3, now())"#,
        )
        .bind(&thread_id)
        .bind(json!([{"kind": "text", "text": "hello roundtrip"}]))
        .bind(Vec::<i32>::new())
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            r#"INSERT INTO "routines"
               (id, "spaceId", "botId", "userId", name, prompt, crons, timezone, active, notify, "inChat", "createdAt", "updatedAt")
               VALUES ('routine-seed-1', $1, $2, $3, 'Daily', 'Ping', '{}', 'UTC', true, false, false, now(), now())"#,
        )
        .bind(&default_space)
        .bind(&bot_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .unwrap();
        let storage = LocalArtifactStorage::new(fx.temp_root.join("objects"));
        storage
            .write_bytes(
                &pool,
                Some(&fx.ring),
                &default_space,
                "seed-artifact-key",
                b"artifact-bytes",
            )
            .await
            .unwrap();
        sqlx::query(
            r#"INSERT INTO "artifacts"
               (id, "spaceId", "userId", "botId", name, "mimeType", size, hash,
                "storageKey", version, standalone, "createdAt")
               VALUES ('artifact-seed-1', $1, $2, $3, 'notes.txt', 'text/plain', 14,
                       'seeded-hash', 'seed-artifact-key', 1, false, now())"#,
        )
        .bind(&default_space)
        .bind(&user_id)
        .bind(&bot_id)
        .execute(&pool)
        .await
        .unwrap();

        let prepared = rakazo_db::account_export::prepare(&pool, &user_id)
            .await
            .unwrap();
        let meta = prepared
            .spaces
            .iter()
            .find(|space| space.id == default_space)
            .unwrap()
            .clone();
        let first = rakazo_db::account_export::space_records(
            &pool,
            Some(&fx.ring),
            &user_id,
            &meta,
        )
        .await
        .unwrap();
        let created_iso = meta.created_at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
        let archive = zip_bytes(&[
            (
                "manifest.json",
                serde_json::to_vec(&manifest(
                    &[(&meta.id, &meta.name, &created_iso)],
                    "roundtrip@example.test",
                ))
                .unwrap(),
            ),
            (
                &format!("spaces/{}/records.jsonl", meta.id),
                jsonl(&first.records),
            ),
            (
                &format!("spaces/{}/artifacts/artifact-seed-1", meta.id),
                b"artifact-bytes".to_vec(),
            ),
            (
                &format!("spaces/{}/homes/{}/docs/readme.md", meta.id, bot_id),
                b"# Roundtrip notes\n".to_vec(),
            ),
        ])
        .await;

        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::OK, "import: {body}");
        let new_space = body["spaces"][0]["id"].as_str().unwrap().to_owned();
        assert_ne!(new_space, default_space);

        let prepared2 = rakazo_db::account_export::prepare(&pool, &user_id)
            .await
            .unwrap();
        let meta2 = prepared2
            .spaces
            .iter()
            .find(|space| space.id == new_space)
            .unwrap()
            .clone();
        let second = rakazo_db::account_export::space_records(
            &pool,
            Some(&fx.ring),
            &user_id,
            &meta2,
        )
        .await
        .unwrap();
        assert_eq!(
            normalize(&first.records, &meta.id),
            normalize(&second.records, &new_space),
            "second export matches the first modulo ids"
        );
        assert!(
            fx.artifacts.contents().contains(&b"artifact-bytes".to_vec()),
            "artifact bytes landed"
        );
        let active: bool = sqlx::query_scalar(
            r#"SELECT active FROM "routines" WHERE "spaceId" = $1"#,
        )
        .bind(&new_space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(!active, "routines land paused");
    })
    .await;
}

/// Replaces every record id (by first appearance), the
/// space id, artifact hashes, and routine activity, so
/// two exports of the same account compare equal.
fn normalize(records: &[Value], space_id: &str) -> Vec<Value> {
    let mut id_set: HashSet<String> = HashSet::new();
    fn collect(value: &Value, out: &mut HashSet<String>) {
        match value {
            Value::Object(fields) => {
                if let Some(Value::String(id)) = fields.get("id") {
                    out.insert(id.clone());
                }
                for item in fields.values() {
                    collect(item, out);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect(item, out);
                }
            }
            _ => {}
        }
    }
    for record in records {
        collect(record, &mut id_set);
    }
    id_set.insert(space_id.to_owned());
    let mut seen: HashMap<String, String> = HashMap::new();
    let mut counter = 0usize;
    fn walk(
        value: &Value,
        id_set: &HashSet<String>,
        seen: &mut HashMap<String, String>,
        counter: &mut usize,
        space_id: &str,
        key: Option<&str>,
    ) -> Value {
        if key == Some("hash") {
            return Value::String("HASH".to_owned());
        }
        match value {
            Value::String(text) => {
                if text == space_id {
                    return Value::String("SPACE".to_owned());
                }
                if !id_set.contains(text) {
                    return value.clone();
                }
                if let Some(place) = seen.get(text) {
                    return Value::String(place.clone());
                }
                *counter += 1;
                let place = format!("ID{counter}");
                seen.insert(text.clone(), place.clone());
                Value::String(place)
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .map(|item| walk(item, id_set, seen, counter, space_id, None))
                    .collect(),
            ),
            Value::Object(fields) => {
                let is_routine = fields.get("type").and_then(Value::as_str) == Some("routine");
                let mut out = serde_json::Map::new();
                for (name, item) in fields {
                    if is_routine && name == "active" {
                        out.insert(name.clone(), Value::Bool(false));
                    } else {
                        out.insert(
                            name.clone(),
                            walk(item, id_set, seen, counter, space_id, Some(name)),
                        );
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    records
        .iter()
        .map(|record| walk(record, &id_set, &mut seen, &mut counter, space_id, None))
        .collect()
}

/// Case 2: an archive with deflated entries (as TS
/// writes) imports the same as a stored one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_compressed_archive() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "compressed@example.test").await;
        let manifest = manifest(&[("old-space-1", "Compressed Space", TS0)], "compressed@example.test");
        let archive = deflated_zip(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ]);
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::OK, "import: {body}");
        assert_eq!(body["spaces"][0]["name"], "Compressed Space");
        assert!(space_names(&pool, &user_id).await.contains(&"Compressed Space".to_owned()));
    })
    .await;
}

fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
        *slot = c;
    }
    let mut c = !0u32;
    for &byte in data {
        c = table[((c ^ u32::from(byte)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// A minimal hand-written ZIP with real deflate streams
/// (stored blocks only), for archives ZipWriter's stored
/// entries cannot produce.
fn deflated_zip(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    fn put16(out: &mut Vec<u8>, v: u16) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    fn put32(out: &mut Vec<u8>, v: u32) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    let mut out: Vec<u8> = Vec::new();
    let mut centrals: Vec<Vec<u8>> = Vec::new();
    for (name, data) in entries {
        // One final stored deflate block.
        let mut payload = vec![0x01u8];
        payload.extend_from_slice(&(data.len() as u16).to_le_bytes());
        payload.extend_from_slice(&(!(data.len() as u16)).to_le_bytes());
        payload.extend_from_slice(data);
        let crc = crc32(data);
        let offset = out.len() as u32;
        put32(&mut out, 0x0403_4b50);
        put16(&mut out, 20);
        put16(&mut out, 0x0800);
        put16(&mut out, 8);
        put16(&mut out, 0);
        put16(&mut out, 0);
        put32(&mut out, crc);
        put32(&mut out, payload.len() as u32);
        put32(&mut out, data.len() as u32);
        put16(&mut out, name.len() as u16);
        put16(&mut out, 0);
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(&payload);
        let mut central = Vec::new();
        put32(&mut central, 0x0201_4b50);
        put16(&mut central, 0x0314);
        put16(&mut central, 20);
        put16(&mut central, 0x0800);
        put16(&mut central, 8);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put32(&mut central, crc);
        put32(&mut central, payload.len() as u32);
        put32(&mut central, data.len() as u32);
        put16(&mut central, name.len() as u16);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put16(&mut central, 0);
        put32(&mut central, 0);
        put32(&mut central, offset);
        central.extend_from_slice(name.as_bytes());
        centrals.push(central);
    }
    let directory_offset = out.len() as u32;
    let mut directory_size = 0u32;
    for central in &centrals {
        out.extend_from_slice(central);
        directory_size += central.len() as u32;
    }
    put32(&mut out, 0x0605_4b50);
    put16(&mut out, 0);
    put16(&mut out, 0);
    put16(&mut out, entries.len() as u16);
    put16(&mut out, entries.len() as u16);
    put32(&mut out, directory_size);
    put32(&mut out, directory_offset);
    put16(&mut out, 0);
    out
}

/// Case 3: a failure in the second space rolls the
/// first one back with its stored files.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_failure_rolls_back() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "rollback@example.test").await;
        let before = space_names(&pool, &user_id).await;
        let manifest = manifest(
            &[
                ("old-space-1", "First Space", TS0),
                ("old-space-2", "Second Space", TS0),
            ],
            "rollback@example.test",
        );
        let artifact_record = json!({
            "type": "artifact", "id": "old-art-1", "botId": "old-bot-1",
            "groupId": null, "name": "a.txt", "description": null,
            "mimeType": "text/plain", "size": 3, "hash": "x",
            "rootArtifactId": null, "version": 1, "standalone": false,
            "createdAt": TS0,
        });
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            (
                "spaces/old-space-1/records.jsonl",
                jsonl(&[
                    bot_record("old-bot-1", "First Bot"),
                    thread_record("old-thread-1", "old-bot-1"),
                    artifact_record,
                ]),
            ),
            ("spaces/old-space-1/artifacts/old-art-1", b"abc".to_vec()),
            (
                "spaces/old-space-2/records.jsonl",
                jsonl(&[
                    bot_record("old-bot-2", "Second Bot"),
                    json!({"type": "bogus", "id": "x"}),
                ]),
            ),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "refused: {body}");
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");
        assert_eq!(
            space_names(&pool, &user_id).await,
            before,
            "no new space stands"
        );
        assert!(fx.artifacts.keys().is_empty(), "stored files removed");
    })
    .await;
}

/// Case 3 (storage): storage down mid-import is a 503
/// and nothing stands.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_storage_down_rolls_back() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "storage@example.test").await;
        let before = space_names(&pool, &user_id).await;
        fx.artifacts.fail_on_put(1);
        let manifest = manifest(&[("old-space-1", "Stored Space", TS0)], "storage@example.test");
        let artifact_record = json!({
            "type": "artifact", "id": "old-art-1", "botId": "old-bot-1",
            "groupId": null, "name": "a.txt", "description": null,
            "mimeType": "text/plain", "size": 3, "hash": "x",
            "rootArtifactId": null, "version": 1, "standalone": false,
            "createdAt": TS0,
        });
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            (
                "spaces/old-space-1/records.jsonl",
                jsonl(&[
                    bot_record("old-bot-1", "Stored Bot"),
                    thread_record("old-thread-1", "old-bot-1"),
                    artifact_record,
                ]),
            ),
            ("spaces/old-space-1/artifacts/old-art-1", b"abc".to_vec()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "storage: {body}");
        assert_eq!(
            error_text(&body),
            "File storage is not responding. Try again in a moment."
        );
        assert_eq!(space_names(&pool, &user_id).await, before);
        assert!(fx.artifacts.keys().is_empty());
    })
    .await;
}

/// Case 4: garbage and CRC-damaged archives are refused
/// as unreadable.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_damaged_zip_refused() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, _user, _space) = signup(&fx, "damaged@example.test").await;
        let (status, body) = import(&fx, Some(&cookie), b"this is not a zip archive".to_vec()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");

        let manifest = manifest(&[("old-space-1", "Damaged Space", TS0)], "damaged@example.test");
        let mut archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ])
        .await;
        // Flip a byte of the manifest data (first entry).
        let at = archive.windows(6).position(|w| w == b"rakazo").unwrap();
        archive[at] = b'X';
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "damaged: {body}");
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");
    })
    .await;
}

/// Cases 5–6: the declared size cap, the content type,
/// and the signed-in guard.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_request_guards() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, _user, _space) = signup(&fx, "guards@example.test").await;

        let (status, body) = call(
            &fx,
            Method::POST,
            "/api/account/import",
            b"tiny".to_vec(),
            Some(&cookie),
            Some("application/zip"),
            Some(4 * 1024 * 1024 * 1024 + 1),
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "declared: {body}");
        assert_eq!(error_text(&body), "The export is too large.");

        let (status, body) = call(
            &fx,
            Method::POST,
            "/api/account/import",
            b"tiny".to_vec(),
            Some(&cookie),
            Some("text/plain"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE, "type: {body}");
        assert_eq!(error_text(&body), "Send the export as application/zip.");

        let (status, _) = call(
            &fx,
            Method::POST,
            "/api/account/import",
            b"tiny".to_vec(),
            None,
            Some("application/zip"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "no session");
    })
    .await;
}

/// Case 7: manifest rules — first entry, format,
/// version, size.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_manifest_rules() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "manifest@example.test").await;
        let before = space_names(&pool, &user_id).await;
        let good = manifest(&[("old-space-1", "Manifest Space", TS0)], "manifest@example.test");

        // Records first: unreadable.
        let archive = zip_bytes(&[
            ("spaces/old-space-1/records.jsonl", Vec::new()),
            ("manifest.json", serde_json::to_vec(&good).unwrap()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");

        // Wrong format: unreadable.
        let mut wrong = good.clone();
        wrong["format"] = json!("something-else");
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&wrong).unwrap()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");

        // Newer version: its own text.
        let mut newer = good.clone();
        newer["version"] = json!(999);
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&newer).unwrap()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error_text(&body),
            "This export is from a newer version of Rakazo."
        );

        // Oversized manifest: too large.
        let mut big = good.clone();
        big["padding"] = json!("x".repeat(1024 * 1024 + 64));
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&big).unwrap()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "big: {body}");
        assert_eq!(error_text(&body), "The export is too large.");

        assert_eq!(space_names(&pool, &user_id).await, before);
    })
    .await;
}

/// Case 8: order rules — an unknown space's records and
/// files before records.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_order_rules() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "order@example.test").await;
        let before = space_names(&pool, &user_id).await;
        let manifest = manifest(&[("old-space-1", "Order Space", TS0)], "order@example.test");

        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-other/records.jsonl", Vec::new()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_text(&body), "The export contains an unexpected file.");

        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-space-1/artifacts/old-art-1", b"abc".to_vec()),
            ("spaces/old-space-1/records.jsonl", Vec::new()),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error_text(&body),
            "The export's files are out of order."
        );
        assert_eq!(space_names(&pool, &user_id).await, before);
    })
    .await;
}

/// Case 9: a record referring to an unrecorded id is
/// refused as missing.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_missing_reference_refused() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "missing@example.test").await;
        let before = space_names(&pool, &user_id).await;
        let manifest = manifest(&[("old-space-1", "Missing Space", TS0)], "missing@example.test");
        let orphan_version = json!({
            "type": "page_version", "id": "old-pv-1", "pageId": "old-page-9",
            "version": 1, "title": "T", "source": "export default () => null",
            "createdAt": TS0,
        });
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-space-1/records.jsonl", jsonl(&[orphan_version])),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "missing: {body}");
        assert_eq!(
            error_text(&body),
            "The export refers to a missing record."
        );
        assert_eq!(space_names(&pool, &user_id).await, before);
    })
    .await;
}

/// Case 10: a page without any version is refused when
/// its records close.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_page_without_version_refused() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "noversion@example.test").await;
        let before = space_names(&pool, &user_id).await;
        let manifest = manifest(&[("old-space-1", "Versionless", TS0)], "noversion@example.test");
        let page = json!({
            "type": "page", "id": "old-page-1", "botId": null, "groupId": null,
            "title": "Lonely", "icon": null, "iconColor": null, "pinnedAt": null,
            "currentVersion": 1, "createdAt": TS0, "updatedAt": TS0,
        });
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("spaces/old-space-1/records.jsonl", jsonl(&[page])),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "no version: {body}");
        assert_eq!(
            error_text(&body),
            "The export refers to a missing record."
        );
        assert_eq!(space_names(&pool, &user_id).await, before);
    })
    .await;
}

/// Case 11: an unknown record type is unreadable.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_unknown_record_type_refused() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, _user, _space) = signup(&fx, "unknown@example.test").await;
        let manifest = manifest(&[("old-space-1", "Unknown Space", TS0)], "unknown@example.test");
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            (
                "spaces/old-space-1/records.jsonl",
                jsonl(&[json!({"type": "mystery", "id": "x"})]),
            ),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_text(&body), "The file is not a readable Rakazo export.");
    })
    .await;
}

/// Case 12: a space with no records entry is created
/// empty; the result follows manifest order.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_empty_space_created() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, user_id, _space) = signup(&fx, "empty@example.test").await;
        let manifest = manifest(
            &[
                ("old-space-1", "Empty First", TS0),
                ("old-space-2", "Empty Second", TS0),
            ],
            "empty@example.test",
        );
        let archive = zip_bytes(&[(
            "manifest.json",
            serde_json::to_vec(&manifest).unwrap(),
        )])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::OK, "import: {body}");
        let names: Vec<&str> = body["spaces"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|space| space["name"].as_str())
            .collect();
        assert_eq!(names, ["Empty First", "Empty Second"]);
        let stored = space_names(&pool, &user_id).await;
        assert!(stored.contains(&"Empty First".to_owned()));
        assert!(stored.contains(&"Empty Second".to_owned()));
    })
    .await;
}

/// Case 13: messages land sealed with search tokens and
/// running helpers settled.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_messages_sealed_and_settled() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, _user, _space) = signup(&fx, "sealed@example.test").await;
        let manifest = manifest(&[("old-space-1", "Sealed Space", TS0)], "sealed@example.test");
        let user_message = json!({
            "type": "message", "id": "old-msg-1", "threadId": "old-thread-1",
            "seq": 0, "role": "user",
            "blocks": [{"kind": "text", "text": "the secretword lives here"}],
            "botId": null, "replyToMessageId": null, "replyQuote": null,
            "createdAt": TS0,
        });
        let helper_message = json!({
            "type": "message", "id": "old-msg-2", "threadId": "old-thread-1",
            "seq": 1, "role": "assistant",
            "blocks": [
                {"kind": "subagent", "status": "running", "result": null},
                {"kind": "text", "text": "done"}
            ],
            "botId": "old-bot-1", "replyToMessageId": null, "replyQuote": null,
            "createdAt": TS0,
        });
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            (
                "spaces/old-space-1/records.jsonl",
                jsonl(&[
                    bot_record("old-bot-1", "Sealed Bot"),
                    thread_record("old-thread-1", "old-bot-1"),
                    user_message,
                    helper_message,
                ]),
            ),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::OK, "import: {body}");
        let new_space = body["spaces"][0]["id"].as_str().unwrap().to_owned();

        let (raw_blocks, tokens): (String, Vec<i32>) = sqlx::query_as(
            r#"SELECT m.blocks::text, m."searchTokens" FROM "messages" m
               JOIN "threads" t ON t.id = m."threadId"
               WHERE t."spaceId" = $1 AND m.seq = 0"#,
        )
        .bind(&new_space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(raw_blocks.contains("\"$sealed\"") || raw_blocks.contains("rkz1:"), "sealed: {raw_blocks}");
        assert!(!tokens.is_empty(), "search tokens computed");

        let next_seq: i32 = sqlx::query_scalar(
            r#"SELECT "nextMessageSeq" FROM "threads" WHERE "spaceId" = $1"#,
        )
        .bind(&new_space)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(next_seq, 2, "sequence advanced past the messages");

        // Export decrypts and shows the helper settled.
        let prepared = rakazo_db::account_export::prepare(&pool, &_user.clone())
            .await
            .unwrap();
        let meta = prepared
            .spaces
            .iter()
            .find(|space| space.id == new_space)
            .unwrap()
            .clone();
        let exported = rakazo_db::account_export::space_records(
            &pool,
            Some(&fx.ring),
            &_user,
            &meta,
        )
        .await
        .unwrap();
        let helper = exported
            .records
            .iter()
            .find(|record| record["type"] == "message" && record["seq"] == 1)
            .expect("helper message exported");
        assert_eq!(helper["blocks"][0]["status"], "failed");
        assert_eq!(helper["blocks"][0]["result"], "stopped");
    })
    .await;
}

/// Case 14: workspace files stage into the bot's home
/// and manifest executables are marked.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_import_workspace_files_and_executables() {
    with_database(|pool| async move {
        let fx = fixture(pool.clone());
        let (cookie, _user, _space) = signup(&fx, "workspace@example.test").await;
        let manifest = manifest(&[("old-space-1", "Home Space", TS0)], "workspace@example.test");
        let executables = json!([{"botId": "old-bot-1", "path": "run.sh"}]);
        let archive = zip_bytes(&[
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            (
                "spaces/old-space-1/records.jsonl",
                jsonl(&[
                    bot_record("old-bot-1", "Home Bot"),
                    thread_record("old-thread-1", "old-bot-1"),
                ]),
            ),
            (
                "spaces/old-space-1/homes/old-bot-1/run.sh",
                b"#!/bin/sh\necho hi\n".to_vec(),
            ),
            (
                "spaces/old-space-1/homes/old-bot-1/docs/readme.md",
                b"# Readme\n".to_vec(),
            ),
            (
                "spaces/old-space-1/executables.json",
                serde_json::to_vec(&executables).unwrap(),
            ),
        ])
        .await;
        let (status, body) = import(&fx, Some(&cookie), archive).await;
        assert_eq!(status, StatusCode::OK, "import: {body}");
        let committed = fx.homes.committed.lock().unwrap();
        assert_eq!(committed.len(), 1, "one home committed");
        let files = committed.values().next().unwrap();
        let run = files
            .iter()
            .find(|(path, _, _)| path == "run.sh")
            .expect("run.sh staged");
        assert_eq!(run.1, b"#!/bin/sh\necho hi\n");
        assert!(run.2, "run.sh executable");
        let doc = files
            .iter()
            .find(|(path, _, _)| path == "docs/readme.md")
            .expect("readme staged");
        assert_eq!(doc.1, b"# Readme\n");
        assert!(!doc.2, "readme not executable");
    })
    .await;
}


