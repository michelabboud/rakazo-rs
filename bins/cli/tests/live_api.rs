//! Live-seam integration test: the real `rakazo` CLI binary driven
//! against a local fake API server over real HTTP. The fake implements
//! the exact `/api/v1` wire shapes the Rust API serves
//! (`bins/api/src/public_api.rs`: `GET /models` list, `POST /tasks`
//! created-task with one-time `callback_secret`, `GET /tasks/{id}`,
//! `GET /tasks/{id}/events` SSE `event: task` frames, task-surface
//! `{error:{message,status}}` refusals) and the shapes the CLI client
//! deserializes (`bins/cli/src/client.rs`). The flow covered is the
//! scripted one: `login` (proves the key against `/models`, then saves
//! config) -> `bots` -> `task create --wait` (follows the SSE task
//! stream to completion) -> `task get`.
//!
//! The fake server thread accepts until the test process exits; the
//! CLI children are waited on and reaped by `Command::output`, so no
//! process is left running.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

const KEY: &str = "rkz_live_test";

const WORKING_TASK: &str = r#"{"id":"task_1","object":"task","bot_id":"bot_chief","status":"working","output":"","question":null,"error":null,"created_at":"1","updated_at":"1"}"#;
const COMPLETED_TASK: &str = r#"{"id":"task_1","object":"task","bot_id":"bot_chief","status":"completed","output":"done reply","question":null,"error":null,"created_at":"1","updated_at":"2"}"#;
const MODELS: &str = r#"{"object":"list","data":[{"id":"bot_chief","object":"model","created":0,"owned_by":"Home","name":"Chief"}]}"#;

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break buf.len(),
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = find(&buf, b"\r\n\r\n") {
                    break pos + 4;
                }
            }
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end.min(buf.len())]).to_lowercase();
    let content_length: usize = head
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .map(|v| v.trim().parse().unwrap_or(0))
        })
        .unwrap_or(0);
    while buf.len() < head_end + content_length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Start the fake API; returns (base_url, recorded raw requests).
fn start_fake_api() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake api");
    let addr = listener.local_addr().expect("fake api addr");
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let raw = read_request(&mut stream);
            recorded.lock().expect("record lock").push(raw.clone());
            let request_line = raw.lines().next().unwrap_or_default();
            let mut parts = request_line.split_whitespace();
            let method = parts.next().unwrap_or_default();
            let path = parts.next().unwrap_or_default();

            let (status, content_type, body): (&str, &str, String) = match (method, path) {
                ("GET", "/api/v1/models") => ("200 OK", "application/json", MODELS.to_string()),
                ("POST", "/api/v1/tasks") => {
                    // CreatedTask: flattened task + one-time secret.
                    let created = format!(
                        "{}}}",
                        WORKING_TASK.strip_suffix('}').unwrap_or(WORKING_TASK)
                    );
                    let created = created.replace(
                        "\"updated_at\":\"1\"}",
                        "\"updated_at\":\"1\",\"callback_secret\":\"sekret_1\"}",
                    );
                    ("200 OK", "application/json", created)
                }
                ("GET", "/api/v1/tasks/task_1/events") => (
                    "200 OK",
                    "text/event-stream",
                    format!("event: task\ndata: {COMPLETED_TASK}\n\n"),
                ),
                ("GET", "/api/v1/tasks/task_1") => {
                    ("200 OK", "application/json", COMPLETED_TASK.to_string())
                }
                _ => (
                    "404 Not Found",
                    "application/json",
                    "{\"error\":{\"message\":\"Not found\",\"status\":404}}".to_string(),
                ),
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (format!("http://{addr}"), requests)
}

fn run_cli(args: &[&str], config_home: &std::path::Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_rakazo-cli"))
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", config_home)
        .env("XDG_CONFIG_HOME", config_home)
        .output()
        .expect("run rakazo cli")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn cli_login_bots_task_wait_get_against_fake_api() {
    let (base_url, requests) = start_fake_api();
    // Unique-ish dir without a random crate: pid + wall nanos.
    let config_home = std::env::temp_dir().join(format!(
        "rakazo-cli-live-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&config_home);
    std::fs::create_dir_all(&config_home).expect("config home");

    // login: proves the key via GET /models, then saves config 0600.
    let login = run_cli(&["login", "--url", &base_url, "--key", KEY], &config_home);
    let login_out = stdout(&login);
    assert!(
        login.status.success(),
        "login exit {:?}:\n{login_out}\n{}",
        login.status.code(),
        String::from_utf8_lossy(&login.stderr)
    );
    assert!(login_out.contains("Saved to"), "login saved: {login_out}");
    assert!(
        login_out.contains("1 bot available"),
        "login counted bots: {login_out}"
    );
    let saved = std::fs::read_to_string(config_home.join("rakazo").join("config.json"))
        .expect("config saved by login");
    assert!(saved.contains(KEY), "saved key present: {saved}");
    assert!(saved.contains(&base_url), "saved url present: {saved}");

    // bots: lists the one bot, text form `{name}  ({owned_by})  {id}`.
    let bots = run_cli(&["bots"], &config_home);
    let bots_out = stdout(&bots);
    assert!(bots.status.success(), "bots exit: {bots_out}");
    assert!(
        bots_out.contains("Chief  (Home)  bot_chief"),
        "bots listing: {bots_out}"
    );

    // task create --wait: creates, follows SSE to completed, prints it,
    // and (non-JSON) shows the one-time callback secret line first.
    let created = run_cli(
        &["task", "create", "--wait", "Chief", "do", "the", "thing"],
        &config_home,
    );
    let created_out = stdout(&created);
    assert!(
        created.status.success(),
        "task create --wait exit {:?}:\n{created_out}\n{}",
        created.status.code(),
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(
        created_out.contains("Callback secret: sekret_1"),
        "callback secret printed: {created_out}"
    );
    assert!(
        created_out.contains("task_1  completed"),
        "task settled line: {created_out}"
    );
    assert!(
        created_out.contains("done reply"),
        "task output printed: {created_out}"
    );

    // task get: settled task re-read, exit 0.
    let got = run_cli(&["task", "get", "task_1"], &config_home);
    let got_out = stdout(&got);
    assert!(got.status.success(), "task get exit: {got_out}");
    assert!(got_out.contains("task_1  completed"), "task get: {got_out}");

    // Wire proof: bearer key on every call, create body names the bot.
    let recorded = requests.lock().unwrap();
    assert!(
        recorded.len() >= 4,
        "models(login)+models(bots)+create+events+get: {} requests",
        recorded.len()
    );
    for raw in recorded.iter() {
        let head = raw
            .split("\r\n\r\n")
            .next()
            .unwrap_or_default()
            .to_lowercase();
        assert!(
            head.contains(&format!("bearer {KEY}").to_lowercase()),
            "bearer key presented: {head}"
        );
    }
    let create_raw = recorded
        .iter()
        .find(|r| r.starts_with("POST /api/v1/tasks "))
        .expect("create request recorded");
    assert!(
        create_raw.contains("\"bot\":\"Chief\""),
        "create bot: {create_raw}"
    );
    assert!(
        create_raw.contains("do the thing"),
        "create input joined: {create_raw}"
    );
    assert!(
        recorded
            .iter()
            .any(|r| r.starts_with("GET /api/v1/tasks/task_1/events ")),
        "SSE follow happened"
    );
    drop(recorded);

    let _ = std::fs::remove_dir_all(&config_home);
}
