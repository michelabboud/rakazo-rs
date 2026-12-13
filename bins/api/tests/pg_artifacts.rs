//! H2 remainder gated PG18 proof: `artifacts.*` persistence against
//! PostgreSQL + sealed local object storage (`DATA_DIR`), nonce replay
//! with staged-file compensation, versioning (`listVersions` /
//! `listSpace`), cross-router restart read, attachment-only `threads.send`,
//! cross-space isolation, and family removal deleting both DB rows and
//! sealed disk files.

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgPoolOptions};

async fn spawn_api(url: &str) -> String {
    let state = rakazo_api::app::AppState::new(Some(url.to_owned()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    format!("http://{addr}")
}

async fn post_json(client: &reqwest::Client, url: &str, cookie: Option<&str>, body: Value) -> (u16, Value) {
    let mut req = client.post(url).json(&body);
    if let Some(cookie) = cookie {
        req = req.header("cookie", cookie);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let json = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, json)
}

#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_artifacts_sealed_storage_replay_versions_send_and_remove() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");

    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let data_dir = std::env::temp_dir().join(format!("rakazo-pg-artifacts-{run}"));
    let _ = std::fs::remove_dir_all(&data_dir);
    std::fs::create_dir_all(&data_dir).unwrap();

    // SAFETY: single-test binary process; set before spawning routers.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
        std::env::set_var("DATA_DIR", data_dir.to_str().unwrap());
        std::env::set_var("ENCRYPTION_KEY", "cd".repeat(32));
    }

    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("connect TEST_DATABASE_URL");
    rakazo_db::migrate::migrate_all(&pool)
        .await
        .expect("apply exported base schema");

    let base_a = spawn_api(&url).await;
    let client = reqwest::Client::new();

    // 1. Sign up user A + create a bot.
    let (st, signup_a) = post_json(
        &client,
        &format!("{base_a}/api/auth/sign-up/email"),
        None,
        json!({
            "email": format!("pg-art-a-{run}@example.com"),
            "password": "correct horse battery",
            "name": "Art User A"
        }),
    )
    .await;
    assert_eq!(st, 200, "signup A: {signup_a}");
    let cookie_a = format!("better-auth.session_token={}", signup_a["token"].as_str().unwrap());
    let user_a_id = signup_a["user"]["id"].as_str().unwrap().to_owned();

    let (st, bot_res) = post_json(
        &client,
        &format!("{base_a}/rpc/bots/create"),
        Some(&cookie_a),
        json!({"json": {"name": "ArtBotA"}}),
    )
    .await;
    assert_eq!(st, 200, "bot create A: {bot_res}");
    let bot_id = bot_res["json"]["id"].as_str().unwrap().to_owned();
    let space_id = bot_res["json"]["spaceId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("space_{user_a_id}"));

    // 2. artifacts.create (v1) with sealed bytes on disk.
    let v1_bytes = b"hello sealed artifact bytes";
    let v1_nonce = format!("art-nonce-1-{run}");
    let (st, v1_res) = post_json(
        &client,
        &format!("{base_a}/rpc/artifacts/create"),
        Some(&cookie_a),
        json!({
            "json": {
                "botId": bot_id,
                "name": "notes.txt",
                "mimeType": "text/plain",
                "contentBase64": B64.encode(v1_bytes),
                "clientNonce": v1_nonce
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "artifacts.create v1: {v1_res}");
    let v1_id = v1_res["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v1_res["json"]["version"], 1);
    assert_eq!(v1_res["json"]["size"], v1_bytes.len() as i64);

    let db_row = sqlx::query(
        r#"SELECT "storageKey", "hash", "size", "version" FROM "artifacts" WHERE "id" = $1"#,
    )
    .bind(&v1_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    let storage_key_v1: String = db_row.get("storageKey");
    assert_eq!(db_row.get::<i32, _>("size"), v1_bytes.len() as i32);
    assert_eq!(db_row.get::<i32, _>("version"), 1);
    assert_eq!(db_row.get::<String, _>("hash").len(), 64);

    let disk_v1 = data_dir.join("artifacts").join(&space_id).join(&storage_key_v1);
    let raw_v1 = std::fs::read(&disk_v1).expect("sealed file on disk");
    assert!(
        rakazo_auth::content_crypto::is_sealed_artifact(&raw_v1),
        "disk artifact must carry sealed header"
    );
    assert!(
        !raw_v1.windows(12).any(|w| w == b"hello sealed"),
        "plaintext must not appear on disk"
    );

    // 3. Replay with the same clientNonce returns v1 and compensates any staged duplicate.
    let (st, replay_res) = post_json(
        &client,
        &format!("{base_a}/rpc/artifacts/create"),
        Some(&cookie_a),
        json!({
            "json": {
                "botId": bot_id,
                "name": "notes.txt",
                "mimeType": "text/plain",
                "contentBase64": B64.encode(v1_bytes),
                "clientNonce": v1_nonce
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "artifacts.create replay: {replay_res}");
    assert_eq!(replay_res["json"]["id"], v1_id);
    let files_after_replay: usize = std::fs::read_dir(data_dir.join("artifacts").join(&space_id))
        .unwrap()
        .count();
    assert_eq!(files_after_replay, 1, "staged duplicate compensated on replay");

    // 4. Create v2 of notes.txt; verify listVersions and listSpace.
    let v2_bytes = b"hello v2 artifact payload";
    let (st, v2_res) = post_json(
        &client,
        &format!("{base_a}/rpc/artifacts/create"),
        Some(&cookie_a),
        json!({
            "json": {
                "botId": bot_id,
                "name": "notes.txt",
                "mimeType": "text/plain",
                "contentBase64": B64.encode(v2_bytes),
                "clientNonce": format!("art-nonce-2-{run}")
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "artifacts.create v2: {v2_res}");
    let v2_id = v2_res["json"]["id"].as_str().unwrap().to_owned();
    assert_eq!(v2_res["json"]["version"], 2);

    let (st, vers_res) = post_json(
        &client,
        &format!("{base_a}/rpc/artifacts/listVersions"),
        Some(&cookie_a),
        json!({"json": {"familyId": v1_id}}),
    )
    .await;
    assert_eq!(st, 200, "listVersions: {vers_res}");
    let vers = vers_res["json"].as_array().unwrap();
    assert_eq!(vers.len(), 2);
    assert_eq!(vers[0]["id"], v2_id);
    assert_eq!(vers[0]["version"], 2);
    assert_eq!(vers[1]["id"], v1_id);
    assert_eq!(vers[1]["version"], 1);

    // The database clock can be ahead of the API's: a new file still shows.
    sqlx::query(r#"UPDATE "artifacts" SET "createdAt" = now() + interval '1 hour' WHERE "id" = $1"#)
        .bind(&v2_id)
        .execute(&pool)
        .await
        .unwrap();
    let (st, list_space_res) = post_json(
        &client,
        &format!("{base_a}/rpc/artifacts/listSpace"),
        Some(&cookie_a),
        json!({"json": {}}),
    )
    .await;
    assert_eq!(st, 200, "listSpace: {list_space_res}");
    let items = list_space_res["json"]["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["version"], 2);
    assert_eq!(items[0]["versionCount"], 2);

    // 5. Fresh router B (restart/replica): threads.send attachment-only + artifacts.get/getById.
    let base_b = spawn_api(&url).await;
    let (st, send_res) = post_json(
        &client,
        &format!("{base_b}/rpc/threads/send"),
        Some(&cookie_a),
        json!({
            "json": {
                "botId": bot_id,
                "artifactIds": [v2_id],
                "clientNonce": format!("send-att-{run}")
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "attachment-only threads.send on router B: {send_res}");

    let (st, msgs_res) = post_json(
        &client,
        &format!("{base_b}/rpc/threads/messages"),
        Some(&cookie_a),
        json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(st, 200);
    let blocks = msgs_res["json"]["messages"][0]["blocks"].as_array().unwrap();
    assert_eq!(blocks[0]["kind"], "file");
    assert_eq!(blocks[0]["artifactId"], v2_id);

    let (st, get_res) = post_json(
        &client,
        &format!("{base_b}/rpc/artifacts/get"),
        Some(&cookie_a),
        json!({"json": {"botId": bot_id, "artifactId": v2_id}}),
    )
    .await;
    assert_eq!(st, 200, "artifacts.get on B: {get_res}");
    assert_eq!(
        B64.decode(get_res["json"]["contentBase64"].as_str().unwrap()).unwrap(),
        v2_bytes
    );

    let (st, get_by_id_res) = post_json(
        &client,
        &format!("{base_b}/rpc/artifacts/getById"),
        Some(&cookie_a),
        json!({"json": {"artifactId": v1_id}}),
    )
    .await;
    assert_eq!(st, 200, "artifacts.getById v1 on B: {get_by_id_res}");
    assert_eq!(
        B64.decode(get_by_id_res["json"]["contentBase64"].as_str().unwrap()).unwrap(),
        v1_bytes
    );

    // 6. Isolation: user B in another space receives 404.
    let (st, signup_b) = post_json(
        &client,
        &format!("{base_b}/api/auth/sign-up/email"),
        None,
        json!({
            "email": format!("pg-art-b-{run}@example.com"),
            "password": "correct horse battery",
            "name": "Art User B"
        }),
    )
    .await;
    assert_eq!(st, 200);
    let cookie_b = format!("better-auth.session_token={}", signup_b["token"].as_str().unwrap());
    let (st, iso_res) = post_json(
        &client,
        &format!("{base_b}/rpc/artifacts/getById"),
        Some(&cookie_b),
        json!({"json": {"artifactId": v2_id}}),
    )
    .await;
    assert_eq!(st, 404, "cross-space isolation: {iso_res}");

    // 7. artifacts.remove deletes whole family in PG and both files on disk.
    let (st, rm_res) = post_json(
        &client,
        &format!("{base_b}/rpc/artifacts/remove"),
        Some(&cookie_a),
        json!({"json": {"artifactId": v2_id}}),
    )
    .await;
    assert_eq!(st, 200, "artifacts.remove: {rm_res}");
    assert_eq!(rm_res["json"]["ok"], true);

    let remaining_rows: i64 = sqlx::query_scalar(
        r#"SELECT count(*)::bigint FROM "artifacts" WHERE "spaceId" = $1"#,
    )
    .bind(&space_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(remaining_rows, 0);
    let remaining_files: usize = std::fs::read_dir(data_dir.join("artifacts").join(&space_id))
        .unwrap()
        .count();
    assert_eq!(remaining_files, 0, "all sealed disk files removed");

    let (st, gone_res) = post_json(
        &client,
        &format!("{base_b}/rpc/artifacts/getById"),
        Some(&cookie_a),
        json!({"json": {"artifactId": v2_id}}),
    )
    .await;
    assert_eq!(st, 404, "removed artifact returns 404: {gone_res}");

    // Cleanup.
    let _ = std::fs::remove_dir_all(&data_dir);
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
        std::env::remove_var("DATA_DIR");
        std::env::remove_var("ENCRYPTION_KEY");
    }
    pool.close().await;
}
