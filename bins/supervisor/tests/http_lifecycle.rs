//! HTTP lifecycle tests for the supervisor (TS `index.test.ts` intent):
//! health is open, everything else needs the bearer token, and the fake
//! backend drives create/list/get/exec/stop/resume/delete over real HTTP.

use std::collections::HashMap;
use std::sync::Arc;

use rakazo_supervisor::backend::FakeBackend;
use rakazo_supervisor::config::SupervisorConfig;
use rakazo_supervisor::routes::{AppState, router};
use serde_json::{Value, json};

const TOKEN: &str = "test-supervisor-token-at-least-32-chars";

struct TestServer {
    base: String,
    data_dir: std::path::PathBuf,
    handle: tokio::task::JoinHandle<()>,
}

async fn spawn() -> TestServer {
    let unique = format!(
        "rakazo-supervisor-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let data_dir = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut env_map: HashMap<String, String> = HashMap::new();
    env_map.insert("SANDBOX_SUPERVISOR_TOKEN".into(), TOKEN.into());
    env_map.insert("DATA_DIR".into(), data_dir.to_string_lossy().into_owned());
    env_map.insert("SANDBOX_SCREEN_NETWORK".into(), "published".into());
    let config = SupervisorConfig::from_env(&|name| env_map.get(name).cloned()).unwrap();
    let state = AppState {
        config,
        backend: Arc::new(FakeBackend::new()),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    TestServer {
        base: format!("http://{addr}"),
        data_dir,
        handle,
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.handle.abort();
        let _ = std::fs::remove_dir_all(&self.data_dir);
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

fn authed(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.bearer_auth(TOKEN)
}

fn identity(request: reqwest::RequestBuilder, bot: &str, space: &str) -> reqwest::RequestBuilder {
    request
        .header("x-rakazo-bot-id", bot)
        .header("x-rakazo-space-id", space)
}

#[tokio::test]
async fn health_is_open_and_everything_else_needs_the_token() {
    let server = spawn().await;
    let client = client();

    // Health answers without any credentials (TS SUPERVISOR_PUBLIC_PATHS).
    let health = client
        .get(format!("{}/health", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(health.status(), 200);
    let body: Value = health.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["image"], "rakazo/computer:local");

    // No token: 401 {error:"unauthorized"} on diagnostics and computers.
    for path in ["/diagnostics/egress", "/computers"] {
        let resp = client
            .get(format!("{}{path}", server.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "{path}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["error"], "unauthorized");
    }
    // Wrong token: also refused.
    let resp = client
        .get(format!("{}/computers", server.base))
        .bearer_auth("wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);

    // Right token: diagnostics is spec-derived JSON.
    let resp = authed(client.get(format!("{}/diagnostics/egress", server.base)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["setting"], "open");
    assert_eq!(body["mode"], "open");
}

#[tokio::test]
async fn fake_computer_lifecycle_over_http() {
    let server = spawn().await;
    let client = client();
    let bot = "bot-1";
    let space = "space-1";
    let home = server.data_dir.join("homes").join(bot);
    let home_str = home.to_string_lossy().into_owned();

    // Create.
    let resp = identity(
        authed(client.post(format!("{}/computers", server.base))),
        bot,
        space,
    )
    .json(&json!({ "botId": bot, "homePath": home_str, "spaceId": space }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let created: Value = resp.json().await.unwrap();
    assert_eq!(created["resumed"], false);
    assert_eq!(created["image"], "rakazo/computer:local");
    let id = created["id"].as_str().unwrap().to_string();
    assert!(!id.is_empty());

    // Identity mismatch on create is the TS 500.
    let resp = identity(
        authed(client.post(format!("{}/computers", server.base))),
        "other-bot",
        space,
    )
    .json(&json!({ "botId": bot, "homePath": home_str, "spaceId": space }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 500);

    // List shows the computer.
    let resp = identity(
        authed(client.get(format!("{}/computers", server.base))),
        bot,
        space,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let list: Value = resp.json().await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id);

    // Get by id: running.
    let resp = identity(
        authed(client.get(format!("{}/computers/{id}", server.base))),
        bot,
        space,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let got: Value = resp.json().await.unwrap();
    assert_eq!(got["running"], true);

    // Exec runs on the fake backend and streams NDJSON event lines.
    let resp = identity(
        authed(client.post(format!("{}/computers/{id}/exec", server.base))),
        bot,
        space,
    )
    .json(&json!({
        "argv": ["/bin/echo", "hello-supervisor"],
        "cwd": server.data_dir.to_string_lossy(),
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(text.contains("hello-supervisor"), "{text}");
    assert!(text.contains(r#""type":"exit","code":0"#), "{text}");

    // Stop, then exec is a 409 and get shows stopped.
    let resp = identity(
        authed(client.post(format!("{}/computers/{id}/stop", server.base))),
        bot,
        space,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["ok"], true);

    let resp = identity(
        authed(client.post(format!("{}/computers/{id}/exec", server.base))),
        bot,
        space,
    )
    .json(&json!({ "argv": ["/bin/echo", "nope"] }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 409);

    // Re-create resumes and starts it.
    let resp = identity(
        authed(client.post(format!("{}/computers", server.base))),
        bot,
        space,
    )
    .json(&json!({ "botId": bot, "homePath": home_str, "spaceId": space }))
    .send()
    .await
    .unwrap();
    let resumed: Value = resp.json().await.unwrap();
    assert_eq!(resumed["resumed"], true);
    assert_eq!(resumed["started"], true);
    assert_eq!(resumed["id"], id);

    // Wrong-space stop is forbidden; delete then removes it.
    let resp = identity(
        authed(client.post(format!("{}/computers/{id}/stop", server.base))),
        bot,
        "wrong-space",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 403);

    let resp = identity(
        authed(client.delete(format!("{}/computers/{id}", server.base))),
        bot,
        space,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["ok"], true);

    let resp = identity(
        authed(client.get(format!("{}/computers/{id}", server.base))),
        bot,
        space,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 404);
}

#[tokio::test]
async fn browser_route_validates_then_falls_back_like_ts() {
    let server = spawn().await;
    let client = client();
    let bot = "bot-1";
    let space = "space-1";

    // Invalid navigate URL: TS 400 invalid_browser_request, before any lookup.
    let resp = identity(
        authed(client.post(format!("{}/computers/some-id/browser", server.base))),
        bot,
        space,
    )
    .json(&json!({ "command": "navigate", "url": "ftp://example.com" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["code"], "invalid_browser_request");
    assert_eq!(body["error"], "Invalid page browser request");

    // Valid snapshot on a missing computer: TS catch answers 200 with the
    // computer_act fallback (uncertain only for act).
    let resp = identity(
        authed(client.post(format!("{}/computers/some-id/browser", server.base))),
        bot,
        space,
    )
    .json(&json!({ "command": "snapshot" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["fallback"], "computer_act");
    assert_eq!(body["uncertain"], false);
    assert_eq!(body["error"], "computer not found");

    let resp = identity(
        authed(client.post(format!("{}/computers/some-id/browser", server.base))),
        bot,
        space,
    )
    .json(&json!({
        "command": "act",
        "actions": [{ "kind": "click", "ref": "buy" }],
    }))
    .send()
    .await
    .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["uncertain"], true);
}
