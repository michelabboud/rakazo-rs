#![allow(dead_code, clippy::too_many_arguments)]

//! PAG-4 gated PG acceptance: the byte routes
//! (`POST`/`GET /api/artifacts`), the upload MIME/name rules,
//! nonce replay, version-family races, space listing, and family
//! removal, against PostgreSQL + sealed local storage. Cases
//! mirror the plan's fifteen acceptance checks.

use std::sync::Arc;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use sqlx::{Acquire, PgPool};
use tower::ServiceExt;

use rakazo_api::artifact_storage::LocalArtifactStorage;
use rakazo_api::artifacts_pg::PgArtifactsStore;
use rakazo_api::auth_guard::ActorContext;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::ids::Actor;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

fn test_url() {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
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

/// Point storage and sealing at a fresh temp dir. The suite runs
/// serially (`--test-threads=1`), so process env is safe to set.
fn env_setup(tag: &str, upload_limit_mb: Option<&str>) -> std::path::PathBuf {
    let data_dir =
        std::env::temp_dir().join(format!("rakazo-pg-artifact-routes-{tag}-{}", nonce()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();
    // SAFETY: serial suite; set before any store is built.
    unsafe {
        std::env::set_var("DATA_DIR", data_dir.to_str().unwrap());
        std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32));
        std::env::set_var(
            "BETTER_AUTH_SECRET",
            "test-secret-for-pg-tests-only-0123456789",
        );
        std::env::remove_var("WEB_ORIGIN");
        std::env::remove_var("RAKAZO_WEB_ORIGIN");
        match upload_limit_mb {
            Some(mb) => std::env::set_var("MAX_UPLOAD_SIZE_MB", mb),
            None => std::env::remove_var("MAX_UPLOAD_SIZE_MB"),
        }
    }
    data_dir
}

struct Fx {
    org: String,
    user: String,
    user2: String,
    user_space2: String,
    space: String,
    space2: String,
    bot_a: String,
    bot_b: String,
    bot_priv: String,
    thread_a: String,
    thread_b: String,
    thread_priv: String,
    group: String,
    group_thread: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        user2: format!("user2_{tag}_{run}"),
        user_space2: format!("userx_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        space2: format!("space2_{tag}_{run}"),
        bot_a: format!("botA_{tag}_{run}"),
        bot_b: format!("botB_{tag}_{run}"),
        bot_priv: format!("botP_{tag}_{run}"),
        thread_a: format!("threadA_{tag}_{run}"),
        thread_b: format!("threadB_{tag}_{run}"),
        thread_priv: format!("threadP_{tag}_{run}"),
        group: format!("group_{tag}_{run}"),
        group_thread: format!("gthread_{tag}_{run}"),
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    for user in [&fx.user, &fx.user2, &fx.user_space2] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(format!("member_{user}")).bind(&fx.org).bind(user).execute(pool).await.unwrap();
    }
    for space in [&fx.space, &fx.space2] {
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
    }
    for (id, space, user) in [
        (format!("sm_{}", fx.user), fx.space.clone(), fx.user.clone()),
        (
            format!("sm2_{}", fx.user2),
            fx.space.clone(),
            fx.user2.clone(),
        ),
        (
            format!("smx_{}", fx.user_space2),
            fx.space2.clone(),
            fx.user_space2.clone(),
        ),
    ] {
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(&id).bind(&space).bind(&fx.org).bind(&user).execute(pool).await.unwrap();
    }
    for (bot, mode) in [
        (&fx.bot_a, "shared"),
        (&fx.bot_b, "shared"),
        (&fx.bot_priv, "private"),
    ] {
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', $4, now(), now())"#)
            .bind(bot).bind(&fx.space).bind(&fx.user).bind(mode).execute(pool).await.unwrap();
    }
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread_a).bind(&fx.space).bind(&fx.user).bind(&fx.bot_a).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.thread_b).bind(&fx.space).bind(&fx.user).bind(&fx.bot_b).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "memberBotId", "memberUserId", "createdAt") VALUES ($1, $2, $3, $4, $5, now())"#)
        .bind(&fx.thread_priv).bind(&fx.space).bind(&fx.user).bind(&fx.bot_priv).bind(&fx.user).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO chat_groups (id, "spaceId", "userId", name, "createdAt", "updatedAt") VALUES ($1, $2, $3, 'G', now(), now())"#)
        .bind(&fx.group).bind(&fx.space).bind(&fx.user).execute(pool).await.unwrap();
    // bot_a joined first (explicit older timestamp), then bot_b.
    sqlx::query(r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now() - interval '1 minute')"#)
        .bind(format!("gmA_{run}")).bind(&fx.group).bind(&fx.bot_a).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO chat_group_members (id, "groupId", "botId", "createdAt") VALUES ($1, $2, $3, now())"#)
        .bind(format!("gmB_{run}")).bind(&fx.group).bind(&fx.bot_b).execute(pool).await.unwrap();
    sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "groupId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
        .bind(&fx.group_thread).bind(&fx.space).bind(&fx.user).bind(&fx.group).execute(pool).await.unwrap();
    fx
}

fn actor_ctx(user: &str, space: &str) -> ActorContext {
    ActorContext {
        actor: Actor {
            user_id: rakazo_contracts::ids::Id::new(user.to_owned()).unwrap(),
            space_id: rakazo_contracts::ids::Id::new(space.to_owned()).unwrap(),
            email: format!("{user}@example.test"),
            is_deployment_owner: false,
        },
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

fn store(pool: &PgPool) -> PgArtifactsStore {
    PgArtifactsStore::with_storage_and_keyring(
        pool.clone(),
        LocalArtifactStorage::from_env(),
        ContentKeyRing::from_process_env().map(Arc::new),
    )
}

fn app(pool: &PgPool, actor: Option<ActorContext>) -> axum::Router {
    let router = rakazo_api::artifacts_pg::router_with_guard(pool.clone(), None);
    match actor {
        Some(ctx) => router.layer(axum::Extension(ctx)),
        None => router,
    }
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

async fn body_bytes(resp: axum::response::Response) -> Bytes {
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
}

async fn artifact_rows(pool: &PgPool, space: &str) -> i64 {
    sqlx::query_scalar(r#"SELECT COUNT(*) FROM "artifacts" WHERE "spaceId" = $1"#)
        .bind(space)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn space_files(data_dir: &std::path::Path, space: &str) -> Vec<std::path::PathBuf> {
    let dir = data_dir.join("artifacts").join(space);
    match std::fs::read_dir(&dir) {
        Err(_) => Vec::new(),
        Ok(entries) => entries
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>(),
    }
}

async fn upload(
    app: &axum::Router,
    target_query: &str,
    name: &str,
    mime_type: &str,
    bytes: Vec<u8>,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/artifacts?{target_query}&mimeType={mime_type}"
                ))
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", percent_encode(name))
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn insert_artifact(
    pool: &PgPool,
    fx: &Fx,
    id: &str,
    root: Option<&str>,
    version: i32,
    created_at: &str,
    run_id: Option<&str>,
    meeting: Option<&str>,
    storage_key: &str,
) {
    sqlx::query(
        r#"INSERT INTO "artifacts"
           (id, "spaceId", "botId", "userId", name, "mimeType", size, hash,
            "storageKey", "rootArtifactId", version, "runId", "meetingSessionId", "createdAt")
           VALUES ($1,$2,$3,$4,$5,'text/plain',3,$6,$7,$8,$9,$10,$11, $12::timestamp)"#,
    )
    .bind(id)
    .bind(&fx.space)
    .bind(&fx.bot_a)
    .bind(&fx.user)
    .bind(format!("file-{id}.txt"))
    .bind(format!("hash-{id}"))
    .bind(storage_key)
    .bind(root)
    .bind(version)
    .bind(run_id)
    .bind(meeting)
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap();
}

// Case 1: upload by route, restart, download — same bytes, H7
// headers, sealed bytes on disk.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn route_upload_restart_download_sealed() {
    test_url();
    let data_dir = env_setup("roundtrip", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "rt").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let payload = b"quarterly plan bytes, not plain at rest".to_vec();
        let app1 = app(&pool, Some(actor.clone()));
        let resp = upload(
            &app1,
            &format!("botId={}", fx.bot_a),
            "plan.txt",
            "text/plain",
            payload.clone(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("cache-control").unwrap(), "no-store");
        let created: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let artifact_id = created["id"].as_str().unwrap().to_owned();
        let key: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(&artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let on_disk = std::fs::read(data_dir.join("artifacts").join(&fx.space).join(&key)).unwrap();
        assert_ne!(on_disk, payload, "file on disk is not the plaintext");
        assert!(rakazo_auth::content_crypto::is_sealed_artifact(&on_disk));

        // Restart: a fresh router (new store) over the same DATA_DIR.
        let app2 = app(&pool, Some(actor));
        let resp = app2
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/artifacts/{artifact_id}?botId={}", fx.bot_a))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let headers = resp.headers().clone();
        assert_eq!(headers.get("content-type").unwrap(), "text/plain");
        assert_eq!(headers.get("content-disposition").unwrap(), "attachment");
        assert_eq!(
            headers.get("content-security-policy").unwrap(),
            "default-src 'none'; sandbox"
        );
        assert_eq!(headers.get("cache-control").unwrap(), "private, no-cache");
        assert!(
            headers
                .get("vary")
                .unwrap()
                .to_str()
                .unwrap()
                .contains("Cookie"),
            "vary names Cookie"
        );
        assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
        let etag = headers.get("etag").unwrap().to_str().unwrap().to_owned();
        let db_hash: String = sqlx::query_scalar(r#"SELECT hash FROM "artifacts" WHERE id = $1"#)
            .bind(&artifact_id)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(etag, format!("\"{db_hash}\""));
        assert_eq!(body_bytes(resp).await.as_ref(), payload.as_slice());
    })
    .await;
}

// Case 2: 304 for `*`, a weak tag, and a list; 200 for another tag.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn etag_304_variants() {
    test_url();
    let _data_dir = env_setup("etag", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "etag").await;
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let resp = upload(
            &app,
            &format!("botId={}", fx.bot_a),
            "etag.txt",
            "text/plain",
            b"etag body".to_vec(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let created: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let artifact_id = created["id"].as_str().unwrap().to_owned();
        let get = |tag: Option<String>| {
            let app = app.clone();
            let fx_bot = fx.bot_a.clone();
            let id = artifact_id.clone();
            async move {
                let mut req = Request::builder()
                    .method("GET")
                    .uri(format!("/api/artifacts/{id}?botId={fx_bot}"));
                if let Some(tag) = tag {
                    req = req.header("if-none-match", tag);
                }
                app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap()
            }
        };
        let first = get(None).await;
        assert_eq!(first.status(), StatusCode::OK);
        let etag = first
            .headers()
            .get("etag")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(body_bytes(first).await.as_ref(), b"etag body");
        for tag in [
            "*".to_owned(),
            format!("W/{etag}"),
            format!("\"other\", {etag}"),
        ] {
            let resp = get(Some(tag.clone())).await;
            assert_eq!(resp.status(), StatusCode::NOT_MODIFIED, "tag {tag}");
            assert!(
                body_bytes(resp).await.is_empty(),
                "304 body empty for {tag}"
            );
        }
        let resp = get(Some("\"a-different-tag\"".to_owned())).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await.as_ref(), b"etag body");
    })
    .await;
}

// Case 3: every 400/401/403/413 of H1-H5 with its exact body, and
// no row and no file afterwards.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn route_refusals_leave_nothing() {
    test_url();
    let data_dir = env_setup("refuse", Some("1"));
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "ref").await;
        let signed_out = app(&pool, None);
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let bot_q = format!("botId={}", fx.bot_a);
        let upload_uri = format!("/api/artifacts?{bot_q}&mimeType=text/plain");

        async fn expect(resp: axum::response::Response, status: StatusCode, error: &str) {
            assert_eq!(resp.status(), status, "status for {error}");
            let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
            assert_eq!(body["error"].as_str().unwrap(), error);
        }

        // Cross-site cookie POST (H1).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&upload_uri)
                    .header("content-type", "application/octet-stream")
                    .header("x-rakazo-file-name", "a.txt")
                    .header("cookie", "session=x")
                    .header("origin", "https://evil.example")
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
        expect(
            resp,
            StatusCode::FORBIDDEN,
            "Request origin is not allowed.",
        )
        .await;

        // Signed out (H2).
        let resp = signed_out
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&upload_uri)
                    .header("content-type", "application/octet-stream")
                    .header("x-rakazo-file-name", "a.txt")
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
        expect(resp, StatusCode::UNAUTHORIZED, "Unauthorized").await;

        let bad_uploads: Vec<Request<Body>> = vec![
            // Wrong content type.
            Request::builder()
                .method("POST")
                .uri(&upload_uri)
                .header("content-type", "text/plain")
                .header("x-rakazo-file-name", "a.txt")
                .body(Body::from("x"))
                .unwrap(),
            // Missing file-name header.
            Request::builder()
                .method("POST")
                .uri(&upload_uri)
                .header("content-type", "application/octet-stream")
                .body(Body::from("x"))
                .unwrap(),
            // Name over 255 units.
            Request::builder()
                .method("POST")
                .uri(&upload_uri)
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", "a".repeat(256))
                .body(Body::from("x"))
                .unwrap(),
            // Missing mimeType.
            Request::builder()
                .method("POST")
                .uri(format!("/api/artifacts?{bot_q}"))
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", "a.txt")
                .body(Body::from("x"))
                .unwrap(),
            // Both targets.
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/artifacts?botId={}&groupId={}&mimeType=text/plain",
                    fx.bot_a, fx.group
                ))
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", "a.txt")
                .body(Body::from("x"))
                .unwrap(),
            // Neither target.
            Request::builder()
                .method("POST")
                .uri("/api/artifacts?mimeType=text/plain")
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", "a.txt")
                .body(Body::from("x"))
                .unwrap(),
            // Nonce over 200 units.
            Request::builder()
                .method("POST")
                .uri(format!("{upload_uri}&clientNonce={}", "n".repeat(201)))
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", "a.txt")
                .body(Body::from("x"))
                .unwrap(),
        ];
        for req in bad_uploads {
            let resp = app.clone().oneshot(req).await.unwrap();
            expect(resp, StatusCode::BAD_REQUEST, "Invalid attachment upload.").await;
        }

        // Declared length over the 1 MiB env limit (H3 precheck).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&upload_uri)
                    .header("content-type", "application/octet-stream")
                    .header("x-rakazo-file-name", "a.txt")
                    .header("content-length", "2097152")
                    .body(Body::from("x"))
                    .unwrap(),
            )
            .await
            .unwrap();
        expect(
            resp,
            StatusCode::PAYLOAD_TOO_LARGE,
            "Attachment exceeds the 1 MiB limit",
        )
        .await;

        // GET cross-site by fetch metadata (H5), and GET without a
        // target (400 of its own text).
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/artifacts/art_x?{bot_q}"))
                    .header("cookie", "session=x")
                    .header("sec-fetch-site", "cross-site")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        expect(
            resp,
            StatusCode::FORBIDDEN,
            "Request origin is not allowed.",
        )
        .await;

        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/api/artifacts/art_x")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        expect(resp, StatusCode::BAD_REQUEST, "Invalid artifact request.").await;

        assert_eq!(artifact_rows(&pool, &fx.space).await, 0, "no rows left");
        assert!(
            space_files(&data_dir, &fx.space).is_empty(),
            "no files left"
        );
    })
    .await;
}

// Case 4: a chunked body without length that passes the limit
// mid-stream answers 400 and leaves no file.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn chunked_overflow_mid_body() {
    test_url();
    let data_dir = env_setup("chunked", Some("1"));
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "chunk").await;
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let mib = 1024 * 1024;
        let stream = futures_util::stream::iter(vec![
            Ok::<Bytes, axum::Error>(Bytes::from(vec![b'a'; mib])),
            Ok(Bytes::from(vec![b'b'; 16])),
        ]);
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/artifacts?botId={}&mimeType=text/plain",
                        fx.bot_a
                    ))
                    .header("content-type", "application/octet-stream")
                    .header("x-rakazo-file-name", "big.txt")
                    .body(Body::from_stream(stream))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(
            body["error"].as_str().unwrap(),
            "Attachment exceeds the 1 MiB limit"
        );
        assert_eq!(artifact_rows(&pool, &fx.space).await, 0);
        assert!(
            space_files(&data_dir, &fx.space).is_empty(),
            "partial file discarded"
        );
    })
    .await;
}

// Case 5: MIME inference by route (M1-M4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn mime_inference_by_route() {
    test_url();
    let _data_dir = env_setup("mime", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "mime").await;
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let target = format!("botId={}", fx.bot_a);

        let resp = upload(&app, &target, "clip.mp3", "audio/mp3", b"x".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["mimeType"], "audio/mpeg");

        let resp = upload(
            &app,
            &target,
            "data.csv",
            "application/vnd.ms-excel",
            b"x".to_vec(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(
            body["mimeType"], "application/vnd.ms-excel",
            "M3 keeps Excel"
        );
        // Legacy .xls is not one of the three OOXML types whose
        // stored name is rewritten (TS attachmentStoredName).
        assert_eq!(body["name"], "data.csv");

        let resp = upload(&app, &target, "a.zip", "application/x-zip", b"x".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["mimeType"], "application/zip");

        let resp = upload(
            &app,
            &target,
            "x.exe",
            "application/x-msdownload",
            b"x".to_vec(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(
            body["error"].as_str().unwrap(),
            "Unsupported attachment type: application/x-msdownload"
        );
    })
    .await;
}

// Case 6: stored names by route (M5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn stored_names_by_route() {
    test_url();
    let _data_dir = env_setup("names", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "names").await;
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let target = format!("botId={}", fx.bot_a);
        let word = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";

        let resp = upload(&app, &target, "Invoice.docm", word, b"x".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["name"], "Invoice.docx");

        let resp = upload(&app, &target, ".docx", word, b"x".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["name"], ".docx");

        let long_name = format!("{}.txt", "a".repeat(251));
        assert_eq!(long_name.encode_utf16().count(), 255);
        let resp = upload(&app, &target, &long_name, "text/plain", b"x".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["name"], long_name);
    })
    .await;
}

// Case 7: base64 messages of M7, in order, by RPC create.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn base64_messages_by_rpc() {
    test_url();
    let _data_dir = env_setup("b64", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "b64").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool).with_upload_limit(1024 * 1024);
        let create = |content: String,
                      store: PgArtifactsStore,
                      actor: ActorContext,
                      bot: String| async move {
            store
                .dispatch_as(
                    &actor,
                    "artifacts",
                    "create",
                    &json!({
                        "botId": bot,
                        "name": "n.txt",
                        "mimeType": "text/plain",
                        "contentBase64": content,
                    }),
                )
                .await
        };

        // Whitespace-only trims to empty.
        let err = create(
            "   ".to_owned(),
            store.clone(),
            actor.clone(),
            fx.bot_a.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "Attachment content is empty");
        assert_eq!(err.status, 400);

        // Padding in the middle is not well-formed.
        let err = create(
            "AB=C".to_owned(),
            store.clone(),
            actor.clone(),
            fx.bot_a.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "Attachment content is not valid base64");

        // Length is checked before well-formedness: an over-long
        // malformed payload still gets the limit text.
        let err = create(
            "!".repeat(1_398_105),
            store.clone(),
            actor.clone(),
            fx.bot_a.clone(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.message, "Attachment exceeds the 1 MiB limit");

        // One byte past the limit decodes over it.
        let over = B64.encode(vec![7u8; 1024 * 1024 + 1]);
        let err = create(over, store.clone(), actor.clone(), fx.bot_a.clone())
            .await
            .unwrap_err();
        assert_eq!(err.message, "Attachment exceeds the 1 MiB limit");

        // A valid payload still lands.
        let ok = create(B64.encode(b"hello"), store, actor, fx.bot_a.clone())
            .await
            .unwrap();
        assert_eq!(ok["name"], "n.txt");
    })
    .await;
}

// Case 8: concurrent same-name uploads (any case) serialize on
// the version lock into versions 1 and 2 of one family; an insert
// waits while another connection holds the TS lock key.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn concurrent_family_versions_and_lock_wait() {
    test_url();
    let _data_dir = env_setup("race", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "race").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        let create = |name: &'static str, nonce: String| {
            let store = store.clone();
            let actor = actor.clone();
            let bot = fx.bot_a.clone();
            async move {
                store
                    .dispatch_as(
                        &actor,
                        "artifacts",
                        "create",
                        &json!({
                            "botId": bot,
                            "name": name,
                            "mimeType": "text/plain",
                            "contentBase64": B64.encode(b"body"),
                            "clientNonce": nonce,
                        }),
                    )
                    .await
            }
        };
        for round in 0..20 {
            let suffix = format!("r{round}-{}", nonce());
            let (a, b) = tokio::join!(
                create("Plan.md", format!("pa-{suffix}")),
                create("plan.MD", format!("pb-{suffix}")),
            );
            let a = a.unwrap();
            let b = b.unwrap();
            let mut versions = [
                a["version"].as_i64().unwrap(),
                b["version"].as_i64().unwrap(),
            ];
            versions.sort_unstable();
            assert_eq!(versions, [1, 2], "round {round}: {a} / {b}");
            // One root: the v2 row points at the v1 row.
            let (root_id, child_root): (String, Option<String>) = sqlx::query_as(
                r#"SELECT id, "rootArtifactId" FROM "artifacts"
                   WHERE "spaceId" = $1 AND lower(name) = 'plan.md' AND version = 2
                   ORDER BY "createdAt" DESC LIMIT 1"#,
            )
            .bind(&fx.space)
            .fetch_one(&pool)
            .await
            .unwrap();
            let v1_id: String = sqlx::query_scalar(
                r#"SELECT id FROM "artifacts"
                   WHERE "spaceId" = $1 AND lower(name) = 'plan.md' AND version = 1
                   ORDER BY "createdAt" DESC LIMIT 1"#,
            )
            .bind(&fx.space)
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                child_root.as_deref(),
                Some(v1_id.as_str()),
                "round {round} root {root_id}"
            );
            // Fresh family each round: clear for the next pair.
            sqlx::query(r#"DELETE FROM "artifacts" WHERE "spaceId" = $1"#)
                .bind(&fx.space)
                .execute(&pool)
                .await
                .unwrap();
        }

        // The insert waits on the TS advisory lock key.
        let prefix = format!("{}\u{1f}{}\u{1f}\u{1f}", fx.space, fx.bot_a);
        let mut holder = pool.acquire().await.unwrap();
        sqlx::query("SELECT pg_advisory_lock(hashtextextended($1 || lower($2), 0))")
            .bind(&prefix)
            .bind("Held.md")
            .execute(&mut *holder)
            .await
            .unwrap();
        let pending = tokio::spawn(create("held.md", format!("held-{}", nonce())));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(!pending.is_finished(), "insert waits on the family lock");
        sqlx::query("SELECT pg_advisory_unlock(hashtextextended($1 || lower($2), 0))")
            .bind(&prefix)
            .bind("Held.md")
            .execute(&mut *holder)
            .await
            .unwrap();
        let done = tokio::time::timeout(std::time::Duration::from_secs(10), pending)
            .await
            .expect("insert completes after unlock")
            .unwrap()
            .unwrap();
        assert_eq!(done["version"], 1);
    })
    .await;
}

// Case 9: replay rules (S1-S4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn replay_rules() {
    test_url();
    let data_dir = env_setup("replay", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "replay").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        let create = |bot: String, nonce: &str| {
            let store = store.clone();
            let actor = actor.clone();
            let nonce = nonce.to_owned();
            async move {
                store
                    .dispatch_as(
                        &actor,
                        "artifacts",
                        "create",
                        &json!({
                            "botId": bot,
                            "name": "replay.txt",
                            "mimeType": "text/plain",
                            "contentBase64": B64.encode(b"bytes"),
                            "clientNonce": nonce,
                        }),
                    )
                    .await
            }
        };

        let first = create(fx.bot_a.clone(), "nonce-9").await.unwrap();
        let replay = create(fx.bot_a.clone(), "nonce-9").await.unwrap();
        assert_eq!(replay["id"], first["id"], "same nonce, same row");
        assert_eq!(
            space_files(&data_dir, &fx.space).len(),
            1,
            "replay leaves one file"
        );

        // Another bot under the same nonce: 404.
        let err = create(fx.bot_b.clone(), "nonce-9").await.unwrap_err();
        assert_eq!(err.status, 404, "foreign nonce reuse: {err:?}");

        // The bot switches shared -> private: the stale replay is
        // refused as chat-moved rather than served from the other audience.
        sqlx::query(r#"UPDATE bots SET "conversationMode" = 'private' WHERE id = $1"#)
            .bind(&fx.bot_a)
            .execute(&pool)
            .await
            .unwrap();
        let err = create(fx.bot_a.clone(), "nonce-9").await.unwrap_err();
        assert_eq!(err.status, 409, "switched chat replay: {err:?}");
        assert_eq!(err.message, "This chat changed. Open it again to send.");
    })
    .await;
}

// Case 10: a group upload is stored under the first member's bot.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn group_upload_first_member_bot() {
    test_url();
    let _data_dir = env_setup("group", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "group").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        let created = store
            .dispatch_as(
                &actor,
                "artifacts",
                "create",
                &json!({
                    "groupId": fx.group,
                    "name": "group.txt",
                    "mimeType": "text/plain",
                    "contentBase64": B64.encode(b"group bytes"),
                    "clientNonce": format!("group-{}", nonce()),
                }),
            )
            .await
            .unwrap();
        assert_eq!(created["botId"], fx.bot_a, "first member's bot: {created}");
        assert_eq!(created["groupId"], fx.group);
        let stored_bot: Option<String> =
            sqlx::query_scalar(r#"SELECT "botId" FROM "artifacts" WHERE id = $1"#)
                .bind(created["id"].as_str().unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(stored_bot.as_deref(), Some(fx.bot_a.as_str()));

        // And the route download scopes by group too.
        let app = app(&pool, Some(actor));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!(
                        "/api/artifacts/{}?groupId={}",
                        created["id"].as_str().unwrap(),
                        fx.group
                    ))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await.as_ref(), b"group bytes");
    })
    .await;
}

// Case 11: listSpace paging (L1-L4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn list_space_paging() {
    test_url();
    let _data_dir = env_setup("list", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "list").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        // 31 single-version families, newest first by id order f00..f30
        // (f30 newest). Plus a meeting family (latest by meeting) and a
        // run family (latest by run; older version by neither).
        for i in 0..31 {
            let id = format!("fam{i:02}");
            insert_artifact(
                &pool,
                &fx,
                &id,
                None,
                1,
                &format!("2026-01-01 00:{:02}:00", i),
                None,
                None,
                &format!("key-{id}"),
            )
            .await;
        }
        sqlx::query(
            r#"INSERT INTO meeting_sessions
               (id, "spaceId", "botId", "userId", provider, platform, status, "expiresAt")
               VALUES ('meeting_1', $1, $2, $3, 'test', 'test', 'live', now() + interval '1 day')"#,
        )
        .bind(&fx.space)
        .bind(&fx.bot_a)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        insert_artifact(
            &pool,
            &fx,
            "meet1",
            None,
            1,
            "2026-01-01 01:00:00",
            None,
            None,
            "key-meet1",
        )
        .await;
        insert_artifact(
            &pool,
            &fx,
            "meet2",
            Some("meet1"),
            2,
            "2026-01-01 01:01:00",
            None,
            Some("meeting_1"),
            "key-meet2",
        )
        .await;
        insert_artifact(
            &pool,
            &fx,
            "runfam1",
            None,
            1,
            "2026-01-01 02:00:00",
            None,
            None,
            "key-run1",
        )
        .await;
        insert_artifact(
            &pool,
            &fx,
            "runfam2",
            Some("runfam1"),
            2,
            "2026-01-01 02:01:00",
            Some("run_1"),
            None,
            "key-run2",
        )
        .await;

        let list = |input: Value, store: PgArtifactsStore, actor: ActorContext| async move {
            store
                .dispatch_as(&actor, "artifacts", "listSpace", &input)
                .await
        };

        let page1 = list(json!({"limit": 30}), store.clone(), actor.clone())
            .await
            .unwrap();
        let items1 = page1["items"].as_array().unwrap();
        assert_eq!(items1.len(), 30);
        let cursor = page1["nextCursor"].as_str().unwrap().to_owned();
        // Newest families lead: runfam (02:01), meet (01:01), then f30..
        assert_eq!(items1[0]["id"], "runfam1");
        assert_eq!(items1[1]["id"], "meet1");
        assert_eq!(items1[2]["id"], "fam30");
        let meet_item = items1.iter().find(|i| i["id"] == "meet1").unwrap();
        assert_eq!(meet_item["version"], 2);
        assert_eq!(meet_item["versionCount"], 2);

        // A new version between pages does not move entries: the
        // frozen bound keeps fam30's family out of page 2.
        insert_artifact(
            &pool,
            &fx,
            "fam30v2",
            Some("fam30"),
            2,
            "2027-01-01 00:00:00",
            None,
            None,
            "key-fam30v2",
        )
        .await;
        let page2 = list(
            json!({"limit": 30, "cursor": cursor.clone()}),
            store.clone(),
            actor.clone(),
        )
        .await
        .unwrap();
        let items2 = page2["items"].as_array().unwrap();
        assert_eq!(items2.len(), 3, "remaining families: {items2:?}");
        assert!(
            items2.iter().all(|i| i["id"] != "fam30"),
            "bound froze page 1 set"
        );
        assert!(page2["nextCursor"].is_null());

        // Deleting the cursor row does not replay page 1.
        let last_id = items1[29]["id"].as_str().unwrap().to_owned();
        sqlx::query(r#"DELETE FROM "artifacts" WHERE id = $1"#)
            .bind(&last_id)
            .execute(&pool)
            .await
            .unwrap();
        let page2b = list(
            json!({"limit": 30, "cursor": cursor}),
            store.clone(),
            actor.clone(),
        )
        .await
        .unwrap();
        assert_eq!(page2b["items"], page2["items"]);

        // madeByBots counts the latest row's run or meeting (L2).
        let bots = list(
            json!({"limit": 60, "madeByBots": true}),
            store.clone(),
            actor.clone(),
        )
        .await
        .unwrap();
        let bot_ids: Vec<&str> = bots["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["id"].as_str().unwrap())
            .collect();
        assert_eq!(bot_ids, ["runfam1", "meet1"], "got {bot_ids:?}");

        // A cursor minted under a bot scope is foreign unscoped (L4).
        let scoped = list(
            json!({"limit": 30, "botId": fx.bot_a}),
            store.clone(),
            actor.clone(),
        )
        .await
        .unwrap();
        let scoped_cursor = scoped["nextCursor"].as_str().unwrap().to_owned();
        let err = list(json!({"limit": 30, "cursor": scoped_cursor}), store, actor)
            .await
            .unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.message, "Invalid artifact cursor");
    })
    .await;
}

// Case 12: remove order and races (L5, L6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn remove_family_order_and_race() {
    test_url();
    let data_dir = env_setup("remove", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "remove").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        let create = |nonce: &str| {
            let store = store.clone();
            let actor = actor.clone();
            let bot = fx.bot_a.clone();
            let nonce = nonce.to_owned();
            async move {
                store
                    .dispatch_as(
                        &actor,
                        "artifacts",
                        "create",
                        &json!({
                            "botId": bot,
                            "name": "Doc.txt",
                            "mimeType": "text/plain",
                            "contentBase64": B64.encode(b"v"),
                            "clientNonce": nonce,
                        }),
                    )
                    .await
            }
        };
        let remove = |id: String| {
            let store = store.clone();
            let actor = actor.clone();
            async move {
                store
                    .dispatch_as(&actor, "artifacts", "remove", &json!({"artifactId": id}))
                    .await
            }
        };

        let v1 = create(&format!("rm1-{}", nonce())).await.unwrap();
        let v2 = create(&format!("rm2-{}", nonce())).await.unwrap();
        let v3 = create(&format!("rm3-{}", nonce())).await.unwrap();
        assert_eq!(v1["version"], 1);
        assert_eq!(v2["version"], 2);
        assert_eq!(v3["version"], 3);
        let root_id = v1["id"].as_str().unwrap().to_owned();

        // A directory where v2's blob belongs makes its removal
        // fail: the root and v2 survive for a repeat.
        let v2_key: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(v2["id"].as_str().unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        let v2_path = data_dir.join("artifacts").join(&fx.space).join(&v2_key);
        std::fs::remove_file(&v2_path).unwrap();
        std::fs::create_dir(&v2_path).unwrap();
        let err = remove(root_id.clone()).await.unwrap_err();
        assert_eq!(err.status, 500, "storage error surfaces: {err:?}");
        let remaining: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM "artifacts" WHERE id = $1 OR "rootArtifactId" = $1"#,
        )
        .bind(&root_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(
            remaining >= 2,
            "root and the blocked child remain: {remaining}"
        );

        // Clear the blockage; a repeat finishes the family.
        std::fs::remove_dir(&v2_path).unwrap();
        std::fs::write(&v2_path, b"restored").unwrap();
        let ok = remove(root_id.clone()).await.unwrap();
        assert_eq!(ok["ok"], true);
        let remaining: i64 = sqlx::query_scalar(
            r#"SELECT COUNT(*) FROM "artifacts" WHERE id = $1 OR "rootArtifactId" = $1"#,
        )
        .bind(&root_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(remaining, 0);
        assert!(
            space_files(&data_dir, &fx.space).is_empty(),
            "all blobs gone"
        );

        // An upload racing the removal, root lock held: the upload
        // still lands whole (new family or old), never row-without-file.
        let fresh = create(&format!("rm4-{}", nonce())).await.unwrap();
        assert_eq!(fresh["version"], 1);
        let fresh_root = fresh["id"].as_str().unwrap().to_owned();
        let mut holder = pool.acquire().await.unwrap();
        let mut tx = holder.begin().await.unwrap();
        sqlx::query(r#"SELECT id FROM "artifacts" WHERE id = $1 FOR UPDATE"#)
            .bind(&fresh_root)
            .execute(&mut *tx)
            .await
            .unwrap();
        let remove_task = tokio::spawn(remove(fresh_root.clone()));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let upload_task = tokio::spawn(create(&format!("rm5-{}", nonce())));
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        tx.commit().await.unwrap();
        let removed = tokio::time::timeout(std::time::Duration::from_secs(15), remove_task)
            .await
            .expect("remove finishes")
            .unwrap()
            .unwrap();
        assert_eq!(removed["ok"], true);
        let uploaded = tokio::time::timeout(std::time::Duration::from_secs(15), upload_task)
            .await
            .expect("upload finishes")
            .unwrap()
            .unwrap();
        // Invariant: whatever remains has its file; nothing is
        // left as a row without a blob.
        let rows: Vec<(String, String)> =
            sqlx::query_as(r#"SELECT id, "storageKey" FROM "artifacts" WHERE "spaceId" = $1"#)
                .bind(&fx.space)
                .fetch_all(&pool)
                .await
                .unwrap();
        let files = space_files(&data_dir, &fx.space);
        assert_eq!(
            rows.len(),
            files.len(),
            "rows and blobs agree: {rows:?} vs {files:?}"
        );
        for (_, key) in &rows {
            assert!(
                data_dir
                    .join("artifacts")
                    .join(&fx.space)
                    .join(key)
                    .exists(),
                "row {key} has its file"
            );
        }
        let _ = uploaded;
    })
    .await;
}

// Case 13: a row whose file is missing answers 404 in get,
// getById, and by route (L7).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn missing_file_404_everywhere() {
    test_url();
    let _data_dir = env_setup("missing", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "missing").await;
        insert_artifact(
            &pool,
            &fx,
            "gone1",
            None,
            1,
            "2026-01-01 00:00:00",
            None,
            None,
            "missingkey123",
        )
        .await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let store = store(&pool);
        let err = store
            .dispatch_as(
                &actor,
                "artifacts",
                "get",
                &json!({"botId": fx.bot_a, "artifactId": "gone1"}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, 404, "get: {err:?}");
        let err = store
            .dispatch_as(
                &actor,
                "artifacts",
                "getById",
                &json!({"artifactId": "gone1"}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, 404, "getById: {err:?}");

        let app = app(&pool, Some(actor));
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(format!("/api/artifacts/gone1?botId={}", fx.bot_a))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        assert_eq!(body["error"], "Not found");
    })
    .await;
}

// Case 14: a private member's file is 404 to the other member
// and to another space on every path; signed out is 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn private_file_isolation() {
    test_url();
    let _data_dir = env_setup("private", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "priv").await;
        let owner_app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));
        let resp = upload(
            &owner_app,
            &format!("botId={}", fx.bot_priv),
            "diary.txt",
            "text/plain",
            b"mine".to_vec(),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "owner uploads to own private chat"
        );
        let created: Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let artifact_id = created["id"].as_str().unwrap().to_owned();
        let uri = format!("/api/artifacts/{artifact_id}?botId={}", fx.bot_priv);

        let other_app = app(&pool, Some(actor_ctx(&fx.user2, &fx.space)));
        let resp = other_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "other member route");

        let foreign_app = app(&pool, Some(actor_ctx(&fx.user_space2, &fx.space2)));
        let resp = foreign_app
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "other space route");

        let signed_out = app(&pool, None);
        let resp = signed_out
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri(&uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "signed out route");

        let store = store(&pool);
        let err = store
            .dispatch_as(
                &actor_ctx(&fx.user2, &fx.space),
                "artifacts",
                "get",
                &json!({"botId": fx.bot_priv, "artifactId": artifact_id}),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status, 404, "other member rpc get: {err:?}");
    })
    .await;
}

// Case 15: one `artifacts` space-change signal after a route
// upload, none after a failed one.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn space_change_signal() {
    test_url();
    let _data_dir = env_setup("signal", None);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "signal").await;
        // The pool runs against a per-test database copy; the
        // listener joins through it so NOTIFY lands on the same
        // database the uploads publish to.
        let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
            .await
            .unwrap();
        listener.listen("rakazo_events").await.unwrap();
        let app = app(&pool, Some(actor_ctx(&fx.user, &fx.space)));

        // A failed upload publishes nothing.
        let resp = upload(
            &app,
            &format!("botId={}", fx.bot_a),
            "x.exe",
            "application/x-msdownload",
            b"x".to_vec(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let nothing =
            tokio::time::timeout(std::time::Duration::from_millis(300), listener.recv()).await;
        assert!(
            nothing.is_err(),
            "no signal after a failed upload: {nothing:?}"
        );

        let resp = upload(
            &app,
            &format!("botId={}", fx.bot_a),
            "signal.txt",
            "text/plain",
            b"signal".to_vec(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let note = tokio::time::timeout(std::time::Duration::from_secs(5), listener.recv())
            .await
            .expect("signal arrives")
            .unwrap();
        let payload: Value = serde_json::from_str(note.payload()).unwrap();
        assert_eq!(payload["topic"], format!("space-changes:{}", fx.space));
        assert_eq!(payload["payload"], "artifacts");
    })
    .await;
}
