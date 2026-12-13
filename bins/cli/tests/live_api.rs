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
use std::process::{Command, Output, Stdio};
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

// ---------------------------------------------------------------------------
// Real-binary lifecycle (gated): the actual rakazo-api + rakazo-worker
// + rakazo-cli binaries over real HTTP/TCP. Gated on
// RAKAZO_LIVE_BINARIES=1 (plus built sibling binaries in target/debug)
// because spawning three processes and picking free ports is too
// slow/flaky for the default suite; set the env flag after
// `cargo build -p rakazo-api -p rakazo-worker -p rakazo-cli`.
// The memory variant drives the seeded API key (RAKAZO_SEED_API_KEY)
// through login -> task create --wait -> get with the API's inline
// scripted turn, with the worker binary booted beside it (memory
// queue, pointed at the same fake model). The PG variant
// (TEST_DATABASE_URL) dispatches the turn to the worker, whose Pi
// runtime answers from the local fake model server.

const SEED_KEY: &str = "rkz_lifecycle_seed_key";

struct KillOnDrop(Option<std::process::Child>);

impl KillOnDrop {
    fn kill(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        self.kill();
    }
}

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().expect("test exe");
    // target/debug/deps/live_api-<hash> -> target/debug/<name>
    exe.parent()
        .and_then(|deps| deps.parent())
        .map(|debug| debug.join(name))
        .unwrap_or_else(|| std::path::PathBuf::from(name))
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind free port")
        .local_addr()
        .expect("free port addr")
        .port()
}

fn wait_for_log(path: &std::path::Path, needle: &str, child: &mut KillOnDrop) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        let output = std::fs::read_to_string(path).unwrap_or_default();
        if output.contains(needle) {
            return output;
        }
        if let Some(inner) = child.0.as_mut()
            && inner.try_wait().expect("poll child").is_some()
        {
            panic!("child exited before {needle:?}:\n{output}");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {needle:?}:\n{output}"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn wait_for_port(port: u16) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "api port {port} never opened"
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn start_fake_model() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake model");
    let addr = listener.local_addr().expect("fake model addr");
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let _ = read_request(&mut stream);
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"from fake\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
                "data: [DONE]\n\n",
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    format!("http://{addr}")
}

fn spawn_logged(
    binary: &std::path::Path,
    envs: &[(&str, &str)],
    removals: &[&str],
    tag: &str,
) -> (KillOnDrop, std::path::PathBuf) {
    let log_path = std::env::temp_dir().join(format!(
        "rakazo-{tag}-lifecycle-{}-{}.log",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_file(&log_path);
    let log = std::fs::File::create(&log_path).expect("lifecycle log file");
    let mut cmd = Command::new(binary);
    cmd.env("PATH", "/usr/bin:/bin").envs(envs.iter().copied());
    for name in removals {
        cmd.env_remove(name);
    }
    let child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(log)
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap_or_else(|e| panic!("spawn {}: {e}", binary.display()));
    (KillOnDrop(Some(child)), log_path)
}

fn temp_home(tag: &str) -> std::path::PathBuf {
    let home = std::env::temp_dir().join(format!(
        "rakazo-cli-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).expect("temp home");
    home
}

fn live_binaries_enabled() -> bool {
    std::env::var("RAKAZO_LIVE_BINARIES").ok().as_deref() == Some("1")
}

fn assert_sibling_binaries() -> (std::path::PathBuf, std::path::PathBuf) {
    let api = sibling_binary("rakazo-api");
    let worker = sibling_binary("rakazo-worker");
    assert!(
        api.exists() && worker.exists(),
        "sibling binaries missing (api={} worker={}); build first: \
         cargo build -p rakazo-api -p rakazo-worker -p rakazo-cli",
        api.display(),
        worker.display()
    );
    (api, worker)
}

#[test]
#[ignore = "requires RAKAZO_LIVE_BINARIES=1"]
fn real_binaries_memory_api_worker_cli_lifecycle() {
    assert!(
        live_binaries_enabled(),
        "RAKAZO_LIVE_BINARIES=1 must be set to run this test"
    );
    let (api_bin, worker_bin) = assert_sibling_binaries();
    let fake_model = start_fake_model();
    let port = free_port();
    let port_s = port.to_string();
    let (mut api, api_log) = spawn_logged(
        &api_bin,
        &[
            ("API_HOST", "127.0.0.1"),
            ("API_PORT", &port_s),
            ("RAKAZO_SEED_API_KEY", SEED_KEY),
        ],
        &["DATABASE_URL", "RAKAZO_STORE"],
        "api-memory",
    );
    let (mut worker, worker_log) = spawn_logged(
        &worker_bin,
        &[
            ("WAKEUP_DRIVER", "memory"),
            ("AGENT_RUNTIME", "scripted"),
            ("RAKAZO_LOCAL_MODELS_URL", &fake_model),
        ],
        &["DATABASE_URL"],
        "worker-memory",
    );
    let worker_out = wait_for_log(&worker_log, "worker ready", &mut worker);
    assert!(worker_out.contains("scripted"), "worker log:\n{worker_out}");
    wait_for_port(port);
    let base_url = format!("http://127.0.0.1:{port}");
    let home = temp_home("memory-binaries");

    let login = run_cli(&["login", "--url", &base_url, "--key", SEED_KEY], &home);
    let login_out = stdout(&login);
    assert!(
        login.status.success(),
        "login:\n{login_out}\n{}",
        String::from_utf8_lossy(&login.stderr)
    );
    assert!(login_out.contains("1 bot available"), "login: {login_out}");

    let created = run_cli(
        &["task", "create", "--wait", "Chief", "say", "hello"],
        &home,
    );
    let created_out = stdout(&created);
    assert!(
        created.status.success(),
        "task create --wait:\n{created_out}\n{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert!(
        created_out.contains("completed"),
        "task settled: {created_out}"
    );
    assert!(
        created_out.contains("done"),
        "scripted reply printed: {created_out}"
    );

    worker.kill();
    api.kill();
    let _ = std::fs::remove_file(&api_log);
    let _ = std::fs::remove_file(&worker_log);
    let _ = std::fs::remove_dir_all(&home);
}

struct PostgresFixture {
    url: String,
    user_id: String,
    email: String,
    space_id: String,
    cleanup_pending: bool,
}

impl PostgresFixture {
    fn new(url: String) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock is after the Unix epoch")
            .as_nanos();
        let user_id = format!("cli-live-{}-{nanos}", std::process::id());
        let mut fixture = Self {
            url,
            email: format!("{user_id}@example.test"),
            space_id: format!("space_{user_id}"),
            user_id,
            cleanup_pending: false,
        };
        let rows = fixture.sql(r#"SELECT count(*) FROM "user"
            WHERE "id" = :'user_id' OR "email" = :'email';"#).expect("verify unused PostgreSQL fixture identity");
        assert_eq!(rows, b"0\n");
        fixture.cleanup_pending = true;
        fixture
    }

    fn sql(&self, sql: &str) -> std::io::Result<Vec<u8>> {
        let mut child = Command::new("psql")
            .args(["-X", "-qAt", "-v", "ON_ERROR_STOP=1"])
            .arg("-v").arg(format!("user_id={}", self.user_id))
            .arg("-v").arg(format!("email={}", self.email))
            .arg("-v").arg(format!("space_id={}", self.space_id))
            .arg("--dbname").arg(&self.url)
            .env("PGCONNECT_TIMEOUT", "10")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let written = child.stdin.take().expect("psql stdin").write_all(sql.as_bytes());
        let output = child.wait_with_output()?;
        written?;
        if !output.status.success() {
            return Err(std::io::Error::other(format!("fixture SQL exited with {}", output.status)));
        }
        Ok(output.stdout)
    }

    fn cleanup(&mut self) -> std::io::Result<()> {
        self.sql(r#"BEGIN;
            SET LOCAL lock_timeout = '5s';
            SET LOCAL statement_timeout = '30s';
            SELECT to_regclass('public.rakazo_runs') IS NOT NULL AS runs,
                   to_regclass('public.rakazo_jobs') IS NOT NULL AS jobs \gset
            \if :runs
                \if :jobs
                    DELETE FROM public.rakazo_jobs WHERE key IN (
                        SELECT 'run:' || run_id FROM public.rakazo_runs
                        WHERE bot_id IN (SELECT "id" FROM "bots" WHERE "spaceId" = :'space_id'));
                \endif
                DELETE FROM public.rakazo_runs
                WHERE bot_id IN (SELECT "id" FROM "bots" WHERE "spaceId" = :'space_id');
            \endif
            DELETE FROM "events" WHERE "spaceId" = :'space_id';
            DELETE FROM "messages" WHERE "threadId" IN
                (SELECT "id" FROM "threads" WHERE "spaceId" = :'space_id');
            DELETE FROM "thread_reads" WHERE "spaceId" = :'space_id';
            DELETE FROM "runs" WHERE "spaceId" = :'space_id';
            DELETE FROM "tasks" WHERE "spaceId" = :'space_id';
            DELETE FROM "threads" WHERE "spaceId" = :'space_id';
            DELETE FROM "bots" WHERE "spaceId" = :'space_id';
            DELETE FROM "memory_documents" WHERE "spaceId" = :'space_id';
            DELETE FROM "notification_preferences" WHERE "spaceId" = :'space_id';
            DELETE FROM "space_keys" WHERE "spaceId" = :'space_id';
            DELETE FROM "space_members" WHERE "spaceId" = :'space_id';
            DELETE FROM "spaces" WHERE "id" = :'space_id';
            DELETE FROM "member" WHERE "organizationId" = :'space_id';
            DELETE FROM "organization" WHERE "id" = :'space_id';
            DELETE FROM "user" WHERE "id" = :'user_id' AND "email" = :'email';
            COMMIT;"#)?;
        self.cleanup_pending = false;
        Ok(())
    }
}

impl Drop for PostgresFixture {
    fn drop(&mut self) {
        if self.cleanup_pending && let Err(error) = self.cleanup() {
            eprintln!("could not clean the PostgreSQL CLI fixture: {error}");
        }
    }
}

#[test]
#[ignore = "requires RAKAZO_LIVE_BINARIES=1, TEST_DATABASE_URL, and psql"]
fn real_binaries_pg_api_worker_cli_fake_model_lifecycle() {
    assert!(
        live_binaries_enabled(),
        "RAKAZO_LIVE_BINARIES=1 must be set to run this test"
    );
    let db_url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let (api_bin, worker_bin) = assert_sibling_binaries();
    let mut fixture = PostgresFixture::new(db_url);
    let fake_model = start_fake_model();
    let port = free_port();
    let port_s = port.to_string();
    let (mut api, api_log) = spawn_logged(
        &api_bin,
        &[
            ("API_HOST", "127.0.0.1"),
            ("API_PORT", &port_s),
            ("RAKAZO_SEED_API_KEY", SEED_KEY),
            ("RAKAZO_SEED_USER_ID", &fixture.user_id),
            ("RAKAZO_SEED_USER_EMAIL", &fixture.email),
            ("DATABASE_URL", &fixture.url),
            ("RAKAZO_STORE", "postgres"),
            ("NODE_ENV", "test"),
            ("MODEL_PROVIDER", "local"),
            ("MODEL_ID", "fake-model-1"),
        ],
        &[],
        "api-pg",
    );
    let (mut worker, worker_log) = spawn_logged(
        &worker_bin,
        &[
            ("DATABASE_URL", &fixture.url),
            ("MODEL_PROVIDER", "local"),
            ("MODEL_ID", "fake-model-1"),
            ("RAKAZO_LOCAL_MODELS_URL", &fake_model),
        ],
        &["WAKEUP_DRIVER", "AGENT_RUNTIME"],
        "worker-pg",
    );
    let worker_out = wait_for_log(&worker_log, "worker ready", &mut worker);
    assert!(
        worker_out.contains("postgres"),
        "PG worker stores selected:\n{worker_out}"
    );
    assert!(
        worker_out.contains("pi"),
        "Pi runtime selected via local model:\n{worker_out}"
    );
    wait_for_port(port);
    let rows = fixture.sql(r#"SELECT count(*) FROM "user" u
        JOIN "member" m ON m."userId" = u."id" AND m."role" = 'owner'
        JOIN "organization" o ON o."id" = m."organizationId"
        JOIN "spaces" s ON s."organizationId" = o."id" AND s."isDefault"
        JOIN "space_members" sm ON sm."spaceId" = s."id" AND sm."userId" = u."id"
        JOIN "bots" b ON b."spaceId" = s."id" AND b."userId" = u."id"
        WHERE u."id" = :'user_id' AND s."id" = :'space_id' AND sm."role" = 'owner'
            AND b."name" = 'Chief';"#).expect("inspect the PostgreSQL CLI fixture");
    assert_eq!(rows, b"1\n", "the CLI fixture has a real home and bot");
    let base_url = format!("http://127.0.0.1:{port}");
    let home = temp_home("pg-binaries");

    let login = run_cli(&["login", "--url", &base_url, "--key", SEED_KEY], &home);
    assert!(login.status.success(), "CLI login failed");

    let created = run_cli(
        &["task", "create", "--wait", "Chief", "say", "hello"],
        &home,
    );
    let created_out = stdout(&created);
    assert!(created.status.success(), "CLI task creation failed");
    assert!(
        created_out.contains("completed"),
        "task settled"
    );
    assert!(
        created_out.contains("hello from fake"),
        "fake-model reply through the worker"
    );

    worker.kill();
    api.kill();
    fixture.cleanup().expect("clean the PostgreSQL CLI fixture");
    let _ = std::fs::remove_file(&api_log);
    let _ = std::fs::remove_file(&worker_log);
    let _ = std::fs::remove_dir_all(&home);
}
