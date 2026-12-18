#![allow(dead_code, clippy::too_many_arguments)]

//! TOOL-47 acceptance at the API seam: with `OBJECT_STORAGE_*`
//! configured, uploads seal into object storage under
//! `object:<uuid>` ids and download back through the byte
//! routes; an `object:` row without object storage is an
//! internal error, never a 404; object storage without content
//! keys refuses to start. The fake S3 endpoint here does not
//! verify signatures (the adapters suite owns that) — it stores,
//! serves, and deletes objects in memory.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tower::ServiceExt;

use rakazo_api::auth_guard::ActorContext;
use rakazo_auth::content_crypto::is_sealed_artifact;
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

/// Point storage, sealing, and (optionally) object storage at
/// fixtures. The suite runs serially (`--test-threads=1`).
fn env_setup(tag: &str, object_port: Option<u16>, with_keys: bool) -> std::path::PathBuf {
    let data_dir =
        std::env::temp_dir().join(format!("rakazo-pg-artifact-object-{tag}-{}", nonce()));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();
    unsafe {
        std::env::set_var("DATA_DIR", data_dir.to_str().unwrap());
        std::env::set_var(
            "BETTER_AUTH_SECRET",
            "test-secret-for-pg-tests-only-0123456789",
        );
        std::env::remove_var("MAX_UPLOAD_SIZE_MB");
        if with_keys {
            std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32));
        } else {
            std::env::remove_var("ENCRYPTION_KEY");
        }
        match object_port {
            Some(port) => {
                std::env::set_var("OBJECT_STORAGE_PROTOCOL", "s3");
                std::env::set_var(
                    "OBJECT_STORAGE_ENDPOINT",
                    format!("http://127.0.0.1:{port}"),
                );
                std::env::set_var("OBJECT_STORAGE_BUCKET", "test-bucket");
                std::env::set_var("OBJECT_STORAGE_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE");
                std::env::set_var(
                    "OBJECT_STORAGE_SECRET_ACCESS_KEY",
                    "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
                );
                std::env::set_var("OBJECT_STORAGE_PATH_STYLE", "true");
                std::env::set_var("OBJECT_STORAGE_REGION", "us-east-1");
            }
            None => {
                for key in [
                    "OBJECT_STORAGE_PROTOCOL",
                    "OBJECT_STORAGE_ENDPOINT",
                    "OBJECT_STORAGE_BUCKET",
                    "OBJECT_STORAGE_ACCESS_KEY_ID",
                    "OBJECT_STORAGE_SECRET_ACCESS_KEY",
                    "OBJECT_STORAGE_PATH_STYLE",
                    "OBJECT_STORAGE_REGION",
                    "OBJECT_STORAGE_AUTH",
                    "OBJECT_STORAGE_PREFIX",
                ] {
                    std::env::remove_var(key);
                }
            }
        }
    }
    data_dir
}

struct Fx {
    org: String,
    user: String,
    space: String,
    bot: String,
    thread: String,
    user_b: String,
    space_b: String,
    bot_b: String,
    thread_b: String,
}

async fn seed(pool: &PgPool, tag: &str) -> Fx {
    let run = nonce();
    let fx = Fx {
        org: format!("org_{tag}_{run}"),
        user: format!("user_{tag}_{run}"),
        space: format!("space_{tag}_{run}"),
        bot: format!("bot_{tag}_{run}"),
        thread: format!("thread_{tag}_{run}"),
        user_b: format!("userb_{tag}_{run}"),
        space_b: format!("spaceb_{tag}_{run}"),
        bot_b: format!("botb_{tag}_{run}"),
        thread_b: format!("threadb_{tag}_{run}"),
    };
    sqlx::query(
        r#"INSERT INTO "organization" (id, slug, name, "createdAt") VALUES ($1, $1, $1, now())"#,
    )
    .bind(&fx.org)
    .execute(pool)
    .await
    .unwrap();
    for (user, space, bot, thread) in [
        (&fx.user, &fx.space, &fx.bot, &fx.thread),
        (&fx.user_b, &fx.space_b, &fx.bot_b, &fx.thread_b),
    ] {
        sqlx::query(r#"INSERT INTO "user" (id, email, name, "createdAt", "updatedAt") VALUES ($1, $2, $1, now(), now())"#)
            .bind(user).bind(format!("{user}@example.test")).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO "member" (id, "organizationId", "userId", role, "createdAt") VALUES ($1, $2, $3, 'owner', now())"#)
            .bind(format!("member_{user}")).bind(&fx.org).bind(user).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'S')"#)
            .bind(space)
            .bind(&fx.org)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(r#"INSERT INTO space_members (id, "spaceId", "organizationId", "userId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(format!("sm_{user}")).bind(space).bind(&fx.org).bind(user).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO bots (id, "spaceId", "userId", name, color, "conversationMode", "createdAt", "updatedAt") VALUES ($1, $2, $3, 'B', 'blue', 'shared', now(), now())"#)
            .bind(bot).bind(space).bind(user).execute(pool).await.unwrap();
        sqlx::query(r#"INSERT INTO threads (id, "spaceId", "userId", "botId", "createdAt") VALUES ($1, $2, $3, $4, now())"#)
            .bind(thread).bind(space).bind(user).bind(bot).execute(pool).await.unwrap();
    }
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

fn make_app(pool: &PgPool, actor: ActorContext) -> axum::Router {
    rakazo_api::artifacts_pg::router_with_guard(pool.clone(), None).layer(axum::Extension(actor))
}

async fn body_bytes(resp: axum::response::Response) -> axum::body::Bytes {
    axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap()
}

type Objects = Arc<Mutex<std::collections::HashMap<String, Vec<u8>>>>;

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Minimal fake S3: PUT/GET/DELETE objects, multipart lifecycle,
/// no signature verification (asserts the header is present).
async fn start_fake(objects: Objects) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let (mut socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => continue,
            };
            let objects = Arc::clone(&objects);
            tokio::spawn(async move {
                let _ = serve(&mut socket, objects).await;
            });
        }
    });
    port
}

async fn serve(socket: &mut tokio::net::TcpStream, objects: Objects) -> std::io::Result<()> {
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 16384];
    let header_end = loop {
        if let Some(at) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break at + 4;
        }
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut content_length = 0usize;
    let mut has_auth = false;
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
            if name.eq_ignore_ascii_case("authorization") {
                has_auth = true;
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut tmp).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);

    let (raw_path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path.to_owned(), query.to_owned()),
        None => (target.clone(), String::new()),
    };
    let decoded = percent_decode(&raw_path);
    let key = decoded
        .strip_prefix("/test-bucket/")
        .unwrap_or("")
        .to_owned();

    let write = |status: u16, ctype: Option<&str>, payload: &[u8]| -> Vec<u8> {
        let reason = match status {
            200 => "OK",
            204 => "No Content",
            404 => "Not Found",
            _ => "Error",
        };
        let mut out = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n",
            payload.len()
        )
        .into_bytes();
        if let Some(ctype) = ctype {
            out.extend_from_slice(format!("Content-Type: {ctype}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(payload);
        out
    };

    let out: Vec<u8> = if !has_auth {
        write(
            403,
            Some("application/xml"),
            b"<Error><Code>AccessDenied</Code><Message>no auth</Message></Error>",
        )
    } else if method == "PUT" && raw_query.contains("partNumber") {
        let number: u32 = raw_query
            .split('&')
            .find_map(|pair| pair.strip_prefix("partNumber="))
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let upload_id = raw_query
            .split('&')
            .find_map(|pair| pair.strip_prefix("uploadId="))
            .unwrap_or("")
            .to_owned();
        objects
            .lock()
            .unwrap()
            .insert(format!("part:{upload_id}:{number}"), body);
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"etag-{number}\"\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    } else if method == "PUT" {
        objects.lock().unwrap().insert(key, body);
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nETag: \"etag-single\"\r\nConnection: close\r\n\r\n".to_vec()
    } else if method == "POST" && raw_query.contains("uploads") {
        let xml = format!(
            "<?xml version=\"1.0\"?><InitiateMultipartUploadResult><Bucket>test-bucket</Bucket><Key>{key}</Key><UploadId>upload-1</UploadId></InitiateMultipartUploadResult>"
        );
        write(200, Some("application/xml"), xml.as_bytes())
    } else if method == "POST" && raw_query.contains("uploadId") {
        let mut assembled = Vec::new();
        for number in 1..=64u32 {
            let part_key = format!("part:upload-1:{number}");
            if let Some(bytes) = objects.lock().unwrap().remove(&part_key) {
                assembled.extend_from_slice(&bytes);
            }
        }
        objects.lock().unwrap().insert(key.clone(), assembled);
        let xml = format!(
            "<?xml version=\"1.0\"?><CompleteMultipartUploadResult><Bucket>test-bucket</Bucket><Key>{key}</Key></CompleteMultipartUploadResult>"
        );
        write(200, Some("application/xml"), xml.as_bytes())
    } else if method == "DELETE" && raw_query.contains("uploadId") {
        write(204, None, &[])
    } else if method == "DELETE" {
        objects.lock().unwrap().remove(&key);
        write(204, None, &[])
    } else if method == "GET" {
        match objects.lock().unwrap().get(&key).cloned() {
            Some(bytes) => write(200, None, &bytes),
            None => write(
                404,
                Some("application/xml"),
                b"<Error><Code>NoSuchKey</Code><Message>gone</Message></Error>",
            ),
        }
    } else {
        write(
            400,
            Some("application/xml"),
            b"<Error><Code>InvalidRequest</Code><Message>unsupported</Message></Error>",
        )
    };
    socket.write_all(&out).await?;
    Ok(())
}

async fn route_upload(
    app: &axum::Router,
    bot: &str,
    name: &str,
    bytes: Vec<u8>,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/artifacts?botId={bot}&mimeType=text/plain"))
                .header("content-type", "application/octet-stream")
                .header("x-rakazo-file-name", name)
                .body(Body::from(bytes))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn route_download(
    app: &axum::Router,
    artifact_id: &str,
    bot: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/artifacts/{artifact_id}?botId={bot}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

// Route upload -> object storage (sealed, object: id) -> restart
// -> download; nothing on the local disk for the object row.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn route_upload_download_via_object_storage() {
    test_url();
    let objects: Objects = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let port = start_fake(Arc::clone(&objects)).await;
    let data_dir = env_setup("roundtrip", Some(port), true);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "obj").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let payload = b"object stored chat file".to_vec();
        let app1 = make_app(&pool, actor.clone());
        let resp = route_upload(&app1, &fx.bot, "plan.txt", payload.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = route_upload(&app1, &fx.bot, "plan2.txt", payload.clone()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let created: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let artifact_id = created["id"].as_str().unwrap().to_owned();

        let storage_key: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(&artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(
            storage_key.starts_with("object:"),
            "object id recorded: {storage_key}"
        );
        let uuid = storage_key.strip_prefix("object:").unwrap();
        let object_key = format!("artifacts/{}/{uuid}", fx.space);
        let stored = objects.lock().unwrap().get(&object_key).cloned();
        let stored = stored.expect("object exists in the fake store");
        assert_ne!(stored, payload, "object bytes are sealed, not plaintext");
        assert!(is_sealed_artifact(&stored));
        assert!(
            !data_dir
                .join("artifacts")
                .join(&fx.space)
                .join(&storage_key)
                .exists(),
            "no local file for an object row"
        );

        // Restart: a fresh router over the same env and fake store.
        let app2 = make_app(&pool, actor);
        let resp = route_download(&app2, &artifact_id, &fx.bot).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body_bytes(resp).await.as_ref(), payload.as_slice());
    })
    .await;
}

// An object: row with no object storage configured is an
// internal error on every read path, never a 404 (T47-10).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn object_row_without_storage_is_internal_error() {
    test_url();
    let _data_dir = env_setup("nostore", None, true);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "nostore").await;
        sqlx::query(
            r#"INSERT INTO "artifacts"
               (id, "spaceId", "botId", "userId", name, "mimeType", size, hash, "storageKey")
               VALUES ('art_obj1', $1, $2, $3, 'ghost.txt', 'text/plain', 4, 'h', 'object:123e4567-e89b-42d3-a456-426614174000')"#,
        )
        .bind(&fx.space)
        .bind(&fx.bot)
        .bind(&fx.user)
        .execute(&pool)
        .await
        .unwrap();
        let app = make_app(&pool, actor_ctx(&fx.user, &fx.space));
        let resp = route_download(&app, "art_obj1", &fx.bot).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "route read of object: without storage"
        );
    })
    .await;
}

// Object storage without content keys refuses to start (T47-9).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn object_storage_without_keys_refused_at_start() {
    test_url();
    let objects: Objects = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let port = start_fake(objects).await;
    let _data_dir = env_setup("nokeys", Some(port), false);
    pg_test_schema::with_schema(async |pool| {
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _router = rakazo_api::artifacts_pg::router_with_guard(pool.clone(), None);
        }));
        let err = caught.expect_err("store construction refuses keyless object storage");
        let message = err
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| err.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            message.contains("needs content encryption keys"),
            "got: {message}"
        );
    })
    .await;
}

// A tampered object and a foreign-space object both fail closed.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn tampered_and_foreign_objects_fail_closed() {
    test_url();
    let objects: Objects = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let port = start_fake(Arc::clone(&objects)).await;
    let _data_dir = env_setup("tamper", Some(port), true);
    pg_test_schema::with_schema(async |pool| {
        let fx = seed(&pool, "tamper").await;
        let actor = actor_ctx(&fx.user, &fx.space);
        let app = make_app(&pool, actor.clone());
        let resp = route_upload(&app, &fx.bot, "victim.txt", b"victim bytes".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let created: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let artifact_id = created["id"].as_str().unwrap().to_owned();
        let storage_key: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(&artifact_id)
                .fetch_one(&pool)
                .await
                .unwrap();
        let uuid = storage_key.strip_prefix("object:").unwrap().to_owned();

        // Tamper: flip a sealed byte; the download must not serve it.
        let object_key = format!("artifacts/{}/{uuid}", fx.space);
        {
            let mut map = objects.lock().unwrap();
            let bytes = map.get_mut(&object_key).expect("object present");
            let last = bytes.len() - 1;
            bytes[last] ^= 0xff;
        }
        let resp = route_download(&app, &artifact_id, &fx.bot).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "tampered object"
        );

        // Foreign space: space B's sealed object copied under
        // space A's path still refuses (key belongs to B).
        let actor_b = actor_ctx(&fx.user_b, &fx.space_b);
        let app_b = make_app(&pool, actor_b);
        let resp = route_upload(&app_b, &fx.bot_b, "b.txt", b"b bytes".to_vec()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let created_b: serde_json::Value = serde_json::from_slice(&body_bytes(resp).await).unwrap();
        let storage_key_b: String =
            sqlx::query_scalar(r#"SELECT "storageKey" FROM "artifacts" WHERE id = $1"#)
                .bind(created_b["id"].as_str().unwrap())
                .fetch_one(&pool)
                .await
                .unwrap();
        let uuid_b = storage_key_b.strip_prefix("object:").unwrap().to_owned();
        let sealed_b = objects
            .lock()
            .unwrap()
            .get(&format!("artifacts/{}/{uuid_b}", fx.space_b))
            .cloned()
            .expect("b object present");
        // A's tampered row now points at B's bytes under A's path.
        objects
            .lock()
            .unwrap()
            .insert(format!("artifacts/{}/{uuid}", fx.space), sealed_b);
        let resp = route_download(&app, &artifact_id, &fx.bot).await;
        assert_eq!(
            resp.status(),
            StatusCode::INTERNAL_SERVER_ERROR,
            "foreign-space object"
        );
    })
    .await;
}
