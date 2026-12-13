//! H2 thread-send content proof (memory store over HTTP + gated PG):
//! artifact-only sends persist attachment blocks, multi-quotes persist
//! verified passages with comments leading the text, stale passages drop
//! (comment kept), all-invalid sends reject before any write, missing
//! single parents clear to the server-owned empty quote, and the schema
//! validator refuses malformed sends at the route.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use rakazo_api::{
    auth_guard::{ActorContext, ActorResolver, SignedInGuard},
    rpc_bts::router_with_guard,
    store::{InMemoryStore, MemoryArtifact},
};
use rakazo_contracts::ids::{Actor, Id};
use serde_json::{Value, json};
use tower::ServiceExt;

fn actor(user: &str, space: &str) -> Actor {
    Actor {
        user_id: Id::new(user).unwrap(),
        space_id: Id::new(space).unwrap(),
        email: format!("{user}@example.com"),
        is_deployment_owner: false,
    }
}

fn context(user: &str, space: &str) -> ActorContext {
    ActorContext {
        actor: actor(user, space),
        session_id: Some("session_1".into()),
        space_paused: Some(false),
        user_labs: vec![],
        browser_session_cookie: None,
        native_session_id: None,
    }
}

fn guarded_app() -> (Router, Arc<InMemoryStore>) {
    let store = Arc::new(InMemoryStore::new());
    store.seed_space("space_1", "Work", &["user_1"], true);
    let mut tokens = HashMap::new();
    tokens.insert("tok1".to_owned(), context("user_1", "space_1"));
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    (router_with_guard(store.clone(), guard), store)
}

async fn call(app: &Router, path: &str, body: Value) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("authorization", "Bearer tok1")
                .header("x-rakazo-space-id", "space_1")
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    (status, serde_json::from_slice(&bytes).expect("body is JSON"))
}

async fn create_bot(app: &Router) -> String {
    let (status, body) = call(app, "/rpc/bots/create", json!({"json": {"name": "Chief"}})).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["json"]["id"].as_str().expect("bot id").to_owned()
}

async fn send(app: &Router, payload: Value) -> (StatusCode, Value) {
    call(app, "/rpc/threads/send", payload).await
}

async fn messages(app: &Router, bot_id: &str) -> Vec<Value> {
    let (status, body) = call(
        app,
        "/rpc/threads/messages",
        json!({"json": {"botId": bot_id}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["json"]["messages"]
        .as_array()
        .expect("messages array")
        .clone()
}

#[tokio::test]
async fn send_content_attachments_quotes_and_rejections() {
    let (app, store) = guarded_app();
    let me = actor("user_1", "space_1");
    let bot_id = create_bot(&app).await;

    // Parent message to quote (seq 0).
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "text": "alpha beta gamma"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let parent_id = messages(&app, &bot_id).await[0]["id"].as_str().unwrap().to_owned();

    store.seed_artifact(MemoryArtifact {
        id: "art_img".to_string(),
        space_id: "space_1".to_string(),
        bot_id: Some(bot_id.clone()),
        group_id: None,
        member_user_id: None,
        name: "photo.png".to_string(),
        mime_type: "image/png".to_string(),
        size: 2048,
    });
    store.seed_artifact(MemoryArtifact {
        id: "art_pdf".to_string(),
        space_id: "space_1".to_string(),
        bot_id: Some(bot_id.clone()),
        group_id: None,
        member_user_id: None,
        name: "notes.pdf".to_string(),
        mime_type: "application/pdf".to_string(),
        size: 4096,
    });

    // Artifact-only send: an image block, no empty text bubble.
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "artifactIds": ["art_img"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let msgs = messages(&app, &bot_id).await;
    let last = msgs.last().unwrap();
    let blocks = last["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 1, "{last}");
    assert_eq!(blocks[0]["kind"], "image");
    assert_eq!(blocks[0]["artifactId"], "art_img");

    // Mixed text + file with imageHandling=file: image becomes file block.
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "text": "see attached", "artifactIds": ["art_img", "art_pdf"], "imageHandling": "file"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let msgs = messages(&app, &bot_id).await;
    let last = msgs.last().unwrap();
    let blocks = last["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 3, "{last}");
    assert_eq!(blocks[0]["text"], "see attached");
    assert_eq!(blocks[1]["kind"], "file");
    assert_eq!(blocks[1]["size"], 2048);
    assert_eq!(blocks[2]["kind"], "file");
    assert_eq!(blocks[2]["artifactId"], "art_pdf");

    // Two verified quotes: comments lead the saved text, quotes persist.
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "text": "mine", "replyQuotes": [
            {"messageId": parent_id, "text": "beta", "comment": "c1"},
            {"messageId": parent_id, "text": "gamma"}
        ]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let msgs = messages(&app, &bot_id).await;
    let last = msgs.last().unwrap();
    let quotes = last["replyQuotes"].as_array().expect("replyQuotes");
    assert_eq!(quotes.len(), 2, "{last}");
    assert_eq!(quotes[0]["quote"], "beta");
    assert_eq!(quotes[0]["comment"], "c1");
    assert_eq!(quotes[1]["quote"], "gamma");
    assert_eq!(last["replyToMessageId"], parent_id);
    assert_eq!(last["replyQuote"], "beta");
    let blocks = last["blocks"].as_array().unwrap();
    assert_eq!(blocks[0]["text"], "c1\n\nmine", "{last}");

    // Stale passage drops but its comment still sends.
    let before = messages(&app, &bot_id).await.len();
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "replyQuotes": [
            {"messageId": parent_id, "text": "not present here", "comment": "still here"}
        ]}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let msgs = messages(&app, &bot_id).await;
    assert_eq!(msgs.len(), before + 1);
    let last = msgs.last().unwrap();
    assert!(last["replyQuotes"].is_null() || last["replyQuotes"].as_array().is_none_or(|a| a.is_empty()), "{last}");
    assert_eq!(last["blocks"][0]["text"], "still here");

    // All-invalid quotes reject with no write.
    let before = messages(&app, &bot_id).await.len();
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "replyQuotes": [
            {"messageId": parent_id, "text": "not present here"}
        ]}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("no longer in their messages"),
        "{body}"
    );
    assert_eq!(messages(&app, &bot_id).await.len(), before);

    // Missing single parent: send succeeds, id cleared, empty quote stored.
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "text": "replying anyway", "replyToMessageId": "msg_missing"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let last = messages(&app, &bot_id).await.last().unwrap().clone();
    assert!(last["replyToMessageId"].is_null(), "{last}");
    assert_eq!(last["replyQuote"], "");

    // Unknown artifact: rejection before any write.
    let before = messages(&app, &bot_id).await.len();
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "artifactIds": ["art_nope"]}}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(messages(&app, &bot_id).await.len(), before);

    // Schema validator at the route: no content and dual target refuse.
    let (status, body) = send(&app, json!({"json": {"botId": bot_id}})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = send(
        &app,
        json!({"json": {"botId": bot_id, "groupId": "g1", "text": "hi"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(
        body["message"].as_str().unwrap_or_default().contains("exactly one"),
        "{body}"
    );
    let _ = me;
}

/// Gated PG twin: artifact-only send persists an image block, a
/// two-quote send persists sealed `replyQuotes`, and reads open both.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_send_content_artifacts_and_quotes() {
    use sqlx::{Row, postgres::PgPoolOptions};
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    // SAFETY: this gated test shares the test binary process env; set
    // before the router builds its PG stores.
    unsafe {
        std::env::set_var("RAKAZO_STORE", "postgres");
        std::env::set_var("NODE_ENV", "test");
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
    let state = rakazo_api::app::AppState::new(Some(url.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    let base = format!("http://{addr}");
    let client = reqwest::Client::new();
    let run = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let email = format!("pgsend-{run}@example.com");
    let signup = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(&json!({"email": email, "password": "correct horse battery", "name": "Pg Send"}))
        .send()
        .await
        .unwrap();
    assert_eq!(signup.status(), 200, "sign-up over PG");
    let signup_body = signup.json::<Value>().await.unwrap();
    let token = signup_body["token"].as_str().unwrap().to_owned();
    let user_id = signup_body["user"]["id"].as_str().unwrap().to_owned();
    let cookie = format!("better-auth.session_token={token}");
    let created = client
        .post(format!("{base}/rpc/bots/create"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"name": "PgSendBot"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "bots.create over PG");
    let bot = created.json::<Value>().await.unwrap()["json"].clone();
    let bot_id = bot["id"].as_str().unwrap().to_owned();
    let space_id = bot["spaceId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("space_{user_id}"));

    // Parent message + artifact row (direct SQL: object staging is the
    // artifacts port's job; send resolution reads the metadata row).
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id.clone(), "text": "alpha beta gamma", "clientNonce": format!("parent-{run}")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "parent send");
    let parent_row: Value = {
        let row = sqlx::query(
            r#"SELECT m."id" AS id FROM "messages" m JOIN "threads" t ON t."id" = m."threadId"
               WHERE t."spaceId" = $1 ORDER BY m."seq" ASC LIMIT 1"#,
        )
        .bind(&space_id)
        .fetch_one(&pool)
        .await
        .unwrap();
        json!({"id": row.get::<String, _>("id")})
    };
    let parent_id = parent_row["id"].as_str().unwrap().to_owned();
    sqlx::query(
        r#"INSERT INTO "artifacts"
           ("id", "spaceId", "botId", "userId", "name", "mimeType", "size", "hash", "storageKey")
           VALUES ($1, $2, $3, $4, 'photo.png', 'image/png', 2048, 'h', 'k')"#,
    )
    .bind(format!("art_pg_{run}"))
    .bind(&space_id)
    .bind(&bot_id)
    .bind(&user_id)
    .execute(&pool)
    .await
    .expect("insert artifact row");

    // Artifact-only send.
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id.clone(), "artifactIds": [format!("art_pg_{run}")], "clientNonce": format!("art-{run}")}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "artifact-only send");

    // Two-quote send.
    let sent = client
        .post(format!("{base}/rpc/threads/send"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id.clone(), "text": "mine", "clientNonce": format!("quotes-{run}"), "replyQuotes": [
            {"messageId": parent_id, "text": "beta", "comment": "c1"},
            {"messageId": parent_id, "text": "gamma"}
        ]}}))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200, "two-quote send");

    // At rest: image block sealed, replyQuotes sealed with verified text.
    let rows = sqlx::query(
        r#"SELECT m."blocks"::text AS blocks, m."replyQuotes"::text AS quotes, m."replyQuote" AS reply_quote
           FROM "messages" m JOIN "threads" t ON t."id" = m."threadId"
           WHERE t."spaceId" = $1 ORDER BY m."seq" ASC"#,
    )
    .bind(&space_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3, "parent + artifact + quote messages");
    let art_blocks: String = rows[1].get("blocks");
    assert!(art_blocks.contains("image"), "image block persisted: {art_blocks}");
    assert!(!art_blocks.contains("photo.png\"") || art_blocks.contains("$sealed"), "{art_blocks}");
    let quotes_text: Option<String> = rows[2].get("quotes");
    let quotes_text = quotes_text.expect("replyQuotes persisted");
    assert!(quotes_text.contains("$sealed"), "replyQuotes sealed: {quotes_text}");
    assert!(!quotes_text.contains("beta"), "quote text sealed at rest");

    // Reads open everything back.
    let read = client
        .post(format!("{base}/rpc/threads/messages"))
        .header("cookie", &cookie)
        .json(&json!({"json": {"botId": bot_id}}))
        .send()
        .await
        .unwrap();
    assert_eq!(read.status(), 200, "threads.messages");
    let read_body = read.json::<Value>().await.unwrap();
    let text = serde_json::to_string(&read_body).unwrap();
    assert!(text.contains("photo.png"), "image block opens: {text}");
    assert!(text.contains("beta"), "verified quote opens: {text}");
    assert!(text.contains("c1"), "quote comment opens: {text}");

    let _ = sqlx::query("DELETE FROM \"artifacts\" WHERE \"spaceId\" = $1")
        .bind(&space_id)
        .execute(&pool)
        .await;
    let _ = sqlx::query(
        r#"DELETE FROM "messages" WHERE "threadId" IN
           (SELECT "id" FROM "threads" WHERE "spaceId" = $1)"#,
    )
    .bind(&space_id)
    .execute(&pool)
    .await;
    let _ = sqlx::query("DELETE FROM \"threads\" WHERE \"spaceId\" = $1")
        .bind(&space_id)
        .execute(&pool)
        .await;
    let _ = sqlx::query("DELETE FROM \"space_keys\" WHERE \"spaceId\" = $1")
        .bind(&space_id)
        .execute(&pool)
        .await;
    // SAFETY: same env access as above.
    unsafe {
        std::env::remove_var("RAKAZO_STORE");
        std::env::remove_var("NODE_ENV");
        std::env::remove_var("ENCRYPTION_KEY");
    }
    pool.close().await;
}
