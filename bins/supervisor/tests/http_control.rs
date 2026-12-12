//! HTTP tests for the Wave 7 control surface (TS routes.ts from :530):
//! files round-trip, terminal echo flow, screen lease fences, the bearer
//! gate on every control route, and the Docker backend reaching the
//! daemon layer (never a 501). Offline against the fake backend, except
//! the Docker-backend test which points bollard at a dead TCP endpoint.

use std::collections::HashMap;
use std::sync::Arc;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use rakazo_supervisor::backend::FakeBackend;
use rakazo_supervisor::config::SupervisorConfig;
use rakazo_supervisor::docker::DockerBackend;
use rakazo_supervisor::routes::{AppState, router};
use serde_json::{Value, json};

const TOKEN: &str = "test-supervisor-token-at-least-32-chars";
const BOT: &str = "bot-1";
const SPACE: &str = "space-1";

struct TestServer {
    base: String,
    data_dir: std::path::PathBuf,
    handle: tokio::task::JoinHandle<()>,
    fake: Option<Arc<FakeBackend>>,
}

async fn spawn_with(
    backend: Arc<dyn rakazo_supervisor::backend::ComputerBackend>,
    fake: Option<Arc<FakeBackend>>,
) -> TestServer {
    let unique = format!(
        "rakazo-supervisor-control-{}-{}",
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
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = AppState { config, backend };
    let handle = tokio::spawn(async move {
        axum::serve(listener, router(state)).await.unwrap();
    });
    TestServer {
        base: format!("http://{addr}"),
        data_dir,
        handle,
        fake,
    }
}

async fn spawn_fake() -> TestServer {
    let fake = Arc::new(FakeBackend::new());
    spawn_with(fake.clone(), Some(fake)).await
}

async fn spawn_docker() -> TestServer {
    let backend = DockerBackend::connect_http("http://127.0.0.1:2375").unwrap();
    spawn_with(Arc::new(backend), None).await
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

fn identity(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request
        .header("x-rakazo-bot-id", BOT)
        .header("x-rakazo-space-id", SPACE)
}

fn leased(request: reqwest::RequestBuilder, lease: &str) -> reqwest::RequestBuilder {
    identity(request).header("x-rakazo-screen-lease-id", lease)
}

async fn create_computer(server: &TestServer, client: &reqwest::Client) -> String {
    let home = server.data_dir.join("homes").join(BOT);
    let resp = identity(authed(client.post(format!("{}/computers", server.base))))
        .json(&json!({
            "botId": BOT,
            "homePath": home.to_string_lossy(),
            "spaceId": SPACE,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    resp.json::<Value>().await.unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn files_round_trip_over_http() {
    let server = spawn_fake().await;
    let client = client();
    let id = create_computer(&server, &client).await;
    let files_url = format!("{}/computers/{id}/files", server.base);

    // Write notes/hello.txt = "hello", executable=false.
    let resp = identity(authed(client.post(&files_url)))
        .json(&json!({ "path": "notes/hello.txt", "content": BASE64.encode(b"hello") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["ok"], true);

    // Read it back (base64 content), with and without a generous cap.
    for suffix in [
        "?mode=read&path=notes/hello.txt",
        "?mode=read&path=notes/hello.txt&maxBytes=100",
    ] {
        let resp = identity(authed(client.get(format!("{files_url}{suffix}"))))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200, "{suffix}");
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["content"], BASE64.encode(b"hello"));
    }

    // Cap below the size: TS 413 with the exact message.
    let resp = identity(authed(client.get(format!(
        "{files_url}?mode=read&path=notes/hello.txt&maxBytes=2"
    ))))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 413);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "computer file exceeds 2 bytes"
    );

    // Invalid maxBytes is a 400 before any file access.
    let resp = identity(authed(client.get(format!(
        "{files_url}?mode=read&path=notes/hello.txt&maxBytes=abc"
    ))))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "invalid maxBytes"
    );

    // Missing file and missing directory are 404s.
    let resp = identity(authed(
        client.get(format!("{files_url}?mode=read&path=missing.txt")),
    ))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 404);
    let resp = identity(authed(client.get(format!("{files_url}?path=nope"))))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "directory not found"
    );

    // An executable write shows up in the root listing with its flag.
    let resp = identity(authed(client.post(&files_url)))
        .json(&json!({
            "path": "run.sh",
            "content": BASE64.encode(b"#!/bin/sh\n"),
            "executable": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    let resp = identity(authed(client.get(&files_url)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let root: Value = resp.json().await.unwrap();
    let root = root.as_array().unwrap();
    assert_eq!(root.len(), 2);
    assert_eq!(root[0]["path"], "notes");
    assert_eq!(root[0]["kind"], "dir");
    assert_eq!(root[1]["path"], "run.sh");
    assert_eq!(root[1]["kind"], "file");
    assert_eq!(root[1]["size"], 10);
    assert_eq!(root[1]["executable"], true);

    let resp = identity(authed(client.get(format!("{files_url}?path=notes"))))
        .send()
        .await
        .unwrap();
    let notes: Value = resp.json().await.unwrap();
    assert_eq!(notes.as_array().unwrap().len(), 1);
    assert_eq!(notes[0]["path"], "notes/hello.txt");
    assert_eq!(notes[0]["size"], 5);
    // Non-executable files omit the flag, as in TS.
    assert!(notes[0].get("executable").is_none());

    // Escaping writes and undecodable content are 400s.
    let resp = identity(authed(client.post(&files_url)))
        .json(&json!({ "path": "../escape", "content": BASE64.encode(b"x") }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "path escapes the computer workspace"
    );
    let resp = identity(authed(client.post(&files_url)))
        .json(&json!({ "path": "a.txt", "content": "not base64!!" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
}

#[tokio::test]
async fn terminal_echo_flow_over_http() {
    let server = spawn_fake().await;
    let client = client();
    let id = create_computer(&server, &client).await;
    let terminal_url = format!("{}/computers/{id}/terminal", server.base);
    let mode_url = format!("{}/computers/{id}/screen-mode", server.base);

    // No interactive grant: TS 409 screen control is not active.
    let resp = identity(authed(client.post(&terminal_url)))
        .json(&json!({ "controlToken": "tok-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "screen control is not active"
    );

    // Interactive without a token is refused by name.
    let resp = identity(authed(client.post(&mode_url)))
        .json(&json!({ "interactive": true }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "interactive screen requires a control token"
    );

    // Grant control, then a wrong token still cannot open a terminal.
    let resp = identity(authed(client.post(&mode_url)))
        .json(&json!({ "interactive": true, "controlToken": "tok-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["screenUrl"].as_str().unwrap().contains("tok-1"),
        "{body}"
    );

    let resp = identity(authed(client.post(&terminal_url)))
        .json(&json!({ "controlToken": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);

    // The right token opens a terminal whose fake session echoes its cwd.
    let resp = identity(authed(client.post(&terminal_url)))
        .json(&json!({ "controlToken": "tok-1", "cwd": "notes" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    let url = body["terminalUrl"].as_str().unwrap().to_string();
    let token = url.rsplit("token%3D").next().unwrap();
    let fake = server.fake.as_ref().expect("fake backend");
    assert_eq!(
        fake.terminal_echo(token),
        Some("/home/rakazo/notes".to_string())
    );

    // Revoking control (interactive:false) closes the gate again.
    let resp = identity(authed(client.post(&mode_url)))
        .json(&json!({ "interactive": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = identity(authed(client.post(&terminal_url)))
        .json(&json!({ "controlToken": "tok-1" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 409);
}

#[tokio::test]
async fn screen_lease_fence_conflicts_over_http() {
    let server = spawn_fake().await;
    let client = client();
    let id = create_computer(&server, &client).await;
    let observe_url = format!("{}/computers/{id}/observe", server.base);
    let screen_url = format!("{}/computers/{id}/screen", server.base);

    // Holder run-1:2 ensures the screen and observes the placeholder.
    let resp = leased(authed(client.post(&observe_url)), "run-1:2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["mimeType"], "image/png");
    assert_eq!(body["width"], 1280);
    assert!(!body["image"].as_str().unwrap().is_empty());
    assert_eq!(body["cursor"]["x"], 0);

    // Older fence run-1:1 is refused with the TS ownership message.
    let resp = leased(authed(client.post(&observe_url)), "run-1:1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);
    let body: Value = resp.json().await.unwrap();
    assert!(
        body["error"].as_str().unwrap().contains("newer execution"),
        "{body}"
    );

    // A stale release answers ok but leaves the holder's fence in place.
    let resp = leased(authed(client.delete(&screen_url)), "run-1:1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.json::<Value>().await.unwrap()["ok"], true);
    let resp = leased(authed(client.post(&observe_url)), "run-1:1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);
    let resp = leased(authed(client.post(&observe_url)), "run-1:2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Actions move the fake cursor, and a newer fence takes over.
    let actions_url = format!("{}/computers/{id}/actions", server.base);
    let resp = leased(authed(client.post(&actions_url)), "run-1:2")
        .json(&json!({
            "actions": [{ "kind": "pointer", "x": 40, "y": 9, "type": "move" }],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["completed"], 1);
    assert_eq!(body["observation"]["cursor"]["x"], 40);
    assert_eq!(body["observation"]["cursor"]["y"], 9);

    let resp = leased(authed(client.post(&observe_url)), "run-1:3")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = leased(authed(client.post(&observe_url)), "run-1:2")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 500);

    // GET screen redirects to the embed URL carrying the view token.
    let no_redirect = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let resp = leased(authed(no_redirect.get(&screen_url)), "run-1:3")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 302);
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(location.contains("/embed.html"), "{location}");
    assert!(location.contains("token%3D"), "{location}");

    // Input echoes the body lease id and applies to the cursor.
    let input_url = format!("{}/computers/{id}/input", server.base);
    let resp = leased(authed(client.post(&input_url)), "run-1:3")
        .json(&json!({
            "input": { "kind": "pointer", "x": 5, "y": 6, "type": "click" },
            "leaseId": "run-1:3",
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["leaseId"], "run-1:3");

    // Release by the owning fence with cancel removes the slot; a
    // lease-free observe then ensures a fresh screen (cursor reset paths
    // stay on the same fake computer, so just assert success).
    let resp = leased(authed(client.delete(&screen_url)), "run-1:3")
        .header("x-rakazo-cancel-run-work", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let resp = identity(authed(client.post(&observe_url)))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);

    // Wrong-space release is the TS 403 identity shape.
    let resp = authed(client.delete(&screen_url))
        .header("x-rakazo-bot-id", BOT)
        .header("x-rakazo-space-id", "wrong-space")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "invalid computer identity"
    );
}

#[tokio::test]
async fn docker_backend_screen_paths_reach_the_daemon_not_501() {
    // No daemon is assumed at 127.0.0.1:2375 and no container "any"
    // exists, so each path fails at the daemon/lookup layer with its
    // TS route shape — never the retired 501 {error, todo}.
    let server = spawn_docker().await;
    let client = client();

    let resp = identity(authed(
        client.post(format!("{}/computers/any/observe", server.base)),
    ))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 500);
    let body: Value = resp.json().await.unwrap();
    assert_ne!(body["error"], "not implemented");
    assert!(body.get("todo").is_none(), "{body}");

    // TS GET screen catch-all: every failure reads as not found.
    let resp = identity(authed(
        client.get(format!("{}/computers/any/screen", server.base)),
    ))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 404);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["error"],
        "computer not found"
    );

    // TS browser catch: a 200 fallback reply naming the failure.
    let resp = identity(authed(
        client.post(format!("{}/computers/any/browser", server.base)),
    ))
    .json(&json!({ "command": "snapshot" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["fallback"], "computer_act");
    assert_eq!(body["uncertain"], false);
    assert!(
        body["error"].as_str().is_some_and(|e| !e.is_empty()),
        "{body}"
    );

    // Invalid browser bodies are refused by route validation (400)
    // before the backend or daemon is touched.
    let resp = identity(authed(
        client.post(format!("{}/computers/any/browser", server.base)),
    ))
    .json(&json!({ "command": "navigate", "url": "ftp://example.test" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["code"], "invalid_browser_request");
    assert_eq!(body["error"], "Invalid page browser request");

    let resp = identity(authed(
        client.delete(format!("{}/computers/any/screen", server.base)),
    ))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 500);

    let resp = identity(authed(
        client.post(format!("{}/computers/any/actions", server.base)),
    ))
    .json(&json!({ "actions": [] }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 500);

    let resp = identity(authed(
        client.post(format!("{}/computers/any/screen-mode", server.base)),
    ))
    .json(&json!({ "interactive": false }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);

    let resp = identity(authed(
        client.post(format!("{}/computers/any/terminal", server.base)),
    ))
    .json(&json!({ "controlToken": "tok-1" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);

    let resp = identity(authed(
        client.post(format!("{}/computers/any/input", server.base)),
    ))
    .json(&json!({ "input": { "kind": "key", "key": "a" } }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 500);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], false);
}

#[tokio::test]
async fn control_routes_require_the_supervisor_token() {
    let server = spawn_fake().await;
    let client = client();
    let id = create_computer(&server, &client).await;

    // No Authorization header: the bearer gate answers 401 before any
    // screen/browser handler runs (TS routes.ts auth middleware).
    for (method, suffix, body) in [
        ("POST", "observe", None),
        ("POST", "browser", Some(json!({ "command": "snapshot" }))),
        ("POST", "actions", Some(json!({ "actions": [] }))),
        ("POST", "screen-mode", Some(json!({ "interactive": false }))),
        ("POST", "terminal", Some(json!({ "controlToken": "tok-1" }))),
        (
            "POST",
            "input",
            Some(json!({ "input": { "kind": "key", "key": "a" } })),
        ),
        ("GET", "screen", None),
        ("DELETE", "screen", None),
    ] {
        let url = format!("{}/computers/{id}/{suffix}", server.base);
        let request = match method {
            "POST" => identity(client.post(&url)),
            "GET" => identity(client.get(&url)),
            _ => identity(client.delete(&url)),
        };
        let request = match body {
            Some(body) => request.json(&body),
            None => request,
        };
        let resp = request.send().await.unwrap();
        assert_eq!(resp.status(), 401, "{method} {suffix}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["error"],
            "unauthorized",
            "{method} {suffix}"
        );
    }
}

#[tokio::test]
async fn browser_navigate_and_actions_over_http() {
    let server = spawn_fake().await;
    let client = client();
    let id = create_computer(&server, &client).await;

    let resp = identity(authed(
        client.post(format!("{}/computers/{id}/browser", server.base)),
    ))
    .json(&json!({ "command": "navigate", "url": "https://example.com/path" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["url"], "https://example.com/path");

    let resp = identity(authed(
        client.post(format!("{}/computers/{id}/browser", server.base)),
    ))
    .json(&json!({ "command": "snapshot" }))
    .send()
    .await
    .unwrap();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["url"], "https://example.com/path");

    // A card fill without its origin fails the TS refines.
    let resp = identity(authed(
        client.post(format!("{}/computers/{id}/browser", server.base)),
    ))
    .json(&json!({
        "command": "act",
        "actions": [{ "kind": "fill", "field": "card", "cardField": "number", "text": "4111" }],
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 400);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["code"],
        "invalid_browser_request"
    );
}
