//! Live-seam integration tests: the real `run.continue` dispatch path
//! (memory queue -> handler registry -> `WorkerRuntime` -> run store)
//! driven against a local fake OpenAI-compatible model server over real
//! HTTP. The fake implements the exact wire shape `PiAgentRuntime`
//! sends and parses (see `crates/adapters/src/pi_runtime.rs`
//! `build_body`/`run_pi` and `pi_sse.rs`): `POST /v1/chat/completions`
//! with `stream: true` + `stream_options.include_usage`, SSE
//! `data:` chunks carrying `choices[].delta.content`, a choiceless
//! `usage` chunk, a `finish_reason: "stop"` chunk, and `[DONE]`.
//! Provider `local` resolves its base URL from
//! `RAKAZO_LOCAL_MODELS_URL` and sends the placeholder `local` key
//! (TS local-provider rule), which the tests assert on the wire.
//!
//! The binary-boot test spawns the real `rakazo-worker` binary with
//! `WAKEUP_DRIVER=memory` / `AGENT_RUNTIME=scripted`, waits for its
//! `worker ready` log line and heartbeat file, then kill()s it by pid
//! (the child handle) so nothing is left running.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rakazo_adapters::AbortSignal;
use rakazo_adapters::PiAgentRuntime;
use rakazo_contracts::ids::RunStatus;
use rakazo_worker::dispatch::{DispatchConfig, default_registry, enqueue_run, run_dispatch_loop};
use rakazo_worker::health::{HealthStatus, WORKER_HEALTH_FILE, now_ms};
use rakazo_worker::queue::WorkerQueue;
use rakazo_worker::run_store::{PgRunStore, RunRecord, RunStore, ensure_run_schema};
use rakazo_worker::runtime::WorkerRuntime;

/// One fake model server: accepts connections on a thread until the
/// test process exits, records each raw request, and answers with the
/// scripted SSE body (or an HTTP error in `Fail` mode).
#[derive(Clone, Copy, PartialEq)]
enum FakeMode {
    StreamOk,
    Fail500,
}

struct FakeModel {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

fn read_request(stream: &mut std::net::TcpStream) -> String {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    // Headers first, then exactly Content-Length body bytes.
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

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn start_fake_model(mode: FakeMode) -> FakeModel {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake model");
    let addr = listener.local_addr().expect("fake model addr");
    let requests: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let request = read_request(&mut stream);
            recorded.lock().expect("record lock").push(request);
            let (status, body) = match mode {
                FakeMode::StreamOk => (
                    "200 OK",
                    concat!(
                        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
                        "data: {\"choices\":[{\"delta\":{\"content\":\"from fake\"},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
                        "data: [DONE]\n\n",
                    )
                    .to_string(),
                ),
                FakeMode::Fail500 => (
                    "500 Internal Server Error",
                    "{\"error\":{\"message\":\"fake boom\"}}".to_string(),
                ),
            };
            let content_type = if mode == FakeMode::StreamOk {
                "text/event-stream"
            } else {
                "application/json"
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    FakeModel {
        url: format!("http://{addr}"),
        requests,
    }
}

/// Drive the real dispatch loop until `run_id` reaches `target` or
/// the deadline passes, then stop it (mirrors the unit-test helper in
/// dispatch.rs).
async fn drive_until(
    queue: Arc<WorkerQueue>,
    registry: rakazo_worker::dispatch::HandlerRegistry,
    store: Arc<RunStore>,
    run_id: &str,
    target: RunStatus,
) {
    let stopping = AbortSignal::new();
    let stopper = stopping.clone();
    let health = HealthStatus::new(now_ms());
    let handle = tokio::spawn(async move {
        run_dispatch_loop(
            queue,
            registry,
            stopper,
            AbortSignal::new(),
            health,
            DispatchConfig {
                poll_interval: Duration::from_millis(10),
                retry_delay_secs: 1,
                worker_id: "live-test-worker".to_string(),
            },
        )
        .await;
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut reached;
    loop {
        reached = matches!(store.status(run_id).await, Ok(Some(s)) if s == target);
        if reached || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    stopping.abort();
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
    assert!(
        reached,
        "run reached its terminal state before the deadline"
    );
}

fn pi_runtime_pointing_at(fake: &FakeModel) -> WorkerRuntime {
    let mut env = HashMap::new();
    env.insert("RAKAZO_LOCAL_MODELS_URL".to_string(), fake.url.clone());
    WorkerRuntime::Pi(PiAgentRuntime::with_env(env))
}

#[tokio::test]
async fn pi_run_lifecycle_against_fake_model_server() {
    let fake = start_fake_model(FakeMode::StreamOk);
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let runtime = pi_runtime_pointing_at(&fake);
    assert_eq!(runtime.kind_id(), "pi");
    let registry = default_registry(Arc::clone(&store), runtime);

    let record = RunRecord::new("run-pi-1", "bot-1", "thread-1", "say hello")
        .with_model("local", "fake-model-1");
    enqueue_run(&queue, &store, record).await.unwrap();

    drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-pi-1",
        RunStatus::Completed,
    )
    .await;

    // Lifecycle: queued -> leased -> running -> completed (core table).
    assert_eq!(
        store.status_history("run-pi-1").await.unwrap().unwrap(),
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::Completed
        ]
    );
    // Events: reasoning surfaced only as thinking lifecycle, content
    // deltas as text, one usage event, then done carrying full text.
    let events = store.events("run-pi-1").await.unwrap().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        vec!["thinking", "thinking", "text", "text", "usage", "done"],
        "{events:?}"
    );
    let joined: String = events
        .iter()
        .filter(|e| e.kind == "text")
        .map(|e| e.payload["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(joined, "hello from fake");
    // Usage event flattens AgentUsage (camelCase) onto the payload.
    assert_eq!(events[4].payload["totalTokens"], 18);
    assert_eq!(events[4].payload["provider"], "local");
    assert_eq!(events[4].payload["model"], "fake-model-1");
    assert_eq!(events[5].payload["text"], "hello from fake");
    assert_eq!(queue.memory_len(), Some(0), "job acked after completion");

    // Wire proof: exactly one POST to the completions endpoint with
    // the provider-local placeholder key and the streaming body.
    let requests = fake.requests.lock().unwrap();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let raw = &requests[0];
    let head = raw.split("\r\n\r\n").next().unwrap_or_default();
    assert!(
        head.starts_with("POST /v1/chat/completions"),
        "request line: {head}"
    );
    assert!(
        head.to_lowercase().contains("bearer local"),
        "local placeholder key on the wire: {head}"
    );
    let body: serde_json::Value =
        serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap_or_default()).unwrap();
    assert_eq!(body["model"], "fake-model-1");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.last().unwrap()["content"], "say hello");
}

#[tokio::test]
async fn pi_http_failure_marks_run_failed() {
    let fake = start_fake_model(FakeMode::Fail500);
    let queue = Arc::new(WorkerQueue::memory());
    let store = Arc::new(RunStore::new());
    let registry = default_registry(Arc::clone(&store), pi_runtime_pointing_at(&fake));

    let record = RunRecord::new("run-pi-2", "bot-1", "thread-1", "say hello")
        .with_model("local", "fake-model-1");
    enqueue_run(&queue, &store, record).await.unwrap();

    drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        "run-pi-2",
        RunStatus::Failed,
    )
    .await;

    assert_eq!(
        store.status_history("run-pi-2").await.unwrap().unwrap(),
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::Failed
        ]
    );
    let events = store.events("run-pi-2").await.unwrap().unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, "error");
    let message = events[0].payload["message"].as_str().unwrap_or_default();
    assert!(message.contains("500"), "status in error: {message}");
    assert!(
        message.contains("fake boom"),
        "provider message kept: {message}"
    );
    assert_eq!(queue.memory_len(), Some(0), "failed job acked, not retried");
    assert_eq!(fake.requests.lock().unwrap().len(), 1);
}

#[test]
fn worker_binary_boots_memory_scripted_and_shuts_down() {
    // Fresh log file per run; the binary writes tracing to stdout.
    let log_path = std::env::temp_dir().join(format!(
        "rakazo-worker-boot-test-{}.log",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&log_path);
    let log = std::fs::File::create(&log_path).expect("boot log file");

    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_rakazo-worker"))
        .env("WAKEUP_DRIVER", "memory")
        .env("AGENT_RUNTIME", "scripted")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("DATABASE_URL")
        .stdout(log)
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn rakazo-worker");
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut output = String::new();
    while Instant::now() < deadline {
        output = std::fs::read_to_string(&log_path).unwrap_or_default();
        if output.contains("worker ready") {
            break;
        }
        assert!(
            child.try_wait().expect("poll worker").is_none(),
            "worker exited before ready:\n{output}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        output.contains("worker ready"),
        "worker ready line within deadline:\n{output}"
    );
    assert!(
        output.contains("agent_runtime=scripted") || output.contains("\"scripted\""),
        "scripted runtime selected:\n{output}"
    );

    // Heartbeat file is published at boot (30 s cadence, first write now).
    let health_deadline = Instant::now() + Duration::from_secs(5);
    while !std::path::Path::new(WORKER_HEALTH_FILE).exists() && Instant::now() < health_deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        std::path::Path::new(WORKER_HEALTH_FILE).exists(),
        "worker heartbeat file written"
    );

    // Kill by pid via the child handle; reap so nothing is left running.
    child.kill().expect("kill worker");
    let status = child.wait().expect("reap worker");
    let _ = pid;
    assert!(!status.success(), "killed worker does not report success");
    let _ = std::fs::remove_file(&log_path);
}

/// Gated Postgres run-store lifecycle (`TEST_DATABASE_URL`): the real
/// dispatch loop over the PG lease queue + `rakazo_runs` store, so a
/// run enqueued in one store instance completes and its history/events
/// read back from a fresh store instance over the same pool (the
/// restart-survival property the in-memory twin cannot give). Rows use
/// pid+time-unique ids and are left in the disposable test database.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_run_store_lifecycle_persists_across_store_instances() {
    let url = std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test");
    let pg_queue = rakazo_worker::queue::connect_pg(&url, 4)
        .await
        .expect("connect PG queue");
    rakazo_db::migrate::migrate_all(pg_queue.pool())
        .await
        .expect("apply base schema");
    pg_queue.migrate().await.expect("install jobs schema");
    ensure_run_schema(pg_queue.pool())
        .await
        .expect("install runs schema");

    let run_tag = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let run_id = format!("run-pg-{run_tag}");
    let space_id = format!("space-lr-{run_tag}");
    let org_id = format!("org-lr-{run_tag}");
    let user_id = format!("user-lr-{run_tag}");
    let member_id = format!("member-lr-{run_tag}");
    let bot_id = format!("bot-lr-{run_tag}");
    let thread_id = format!("thread-lr-{run_tag}");
    let pool = pg_queue.pool().clone();
    sqlx::query(r#"INSERT INTO spaces (id, "organizationId", name) VALUES ($1, $2, 'LR') ON CONFLICT (id) DO NOTHING"#)
        .bind(&space_id)
        .bind(&org_id)
        .execute(&pool)
        .await
        .expect("seed space");
    sqlx::query(r#"INSERT INTO "user" ("id", "name", "email", "updatedAt") VALUES ($1, 'LR', $2, now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&user_id)
        .bind(format!("{user_id}@example.test"))
        .execute(&pool)
        .await
        .expect("seed user");
    sqlx::query(r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "role", "createdAt") VALUES ($1, $2, $3, $4, 'owner', now()) ON CONFLICT ("id") DO NOTHING"#)
        .bind(&member_id)
        .bind(&space_id)
        .bind(&org_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("seed member");
    sqlx::query(r#"INSERT INTO bots ("id", "spaceId", "userId", "name", "color", "updatedAt") VALUES ($1, $2, $3, 'LR', 'blue', now()) ON CONFLICT (id) DO NOTHING"#)
        .bind(&bot_id)
        .bind(&space_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("seed bot");
    sqlx::query(r#"INSERT INTO threads ("id", "spaceId", "botId", "userId") VALUES ($1, $2, $3, $4) ON CONFLICT (id) DO NOTHING"#)
        .bind(&thread_id)
        .bind(&space_id)
        .bind(&bot_id)
        .bind(&user_id)
        .execute(&pool)
        .await
        .expect("seed thread");

    let queue = Arc::new(WorkerQueue::pg(pg_queue));
    let store = Arc::new(RunStore::Pg(PgRunStore::new(pool)));
    let registry = default_registry(Arc::clone(&store), WorkerRuntime::scripted());
    let record = RunRecord::new(&run_id, &bot_id, &thread_id, "say hello").with_script(vec![
        rakazo_adapters::ScriptedTurn {
            assistant: Some("hello back".to_string()),
            complete: true,
            ..Default::default()
        },
    ]);
    enqueue_run(&queue, &store, record).await.unwrap();

    drive_until(
        Arc::clone(&queue),
        registry,
        Arc::clone(&store),
        &run_id,
        RunStatus::Completed,
    )
    .await;

    // A fresh store instance over a fresh pool reads the same history:
    // the run survived the instance that drove it.
    let pg2 = rakazo_worker::queue::connect_pg(&url, 2)
        .await
        .expect("reconnect PG queue");
    let reread = PgRunStore::new(pg2.pool().clone());
    let record = reread
        .get(&run_id)
        .await
        .expect("reread run")
        .expect("run persisted");
    assert_eq!(record.status, RunStatus::Completed);
    assert_eq!(
        record.status_history,
        vec![
            RunStatus::Queued,
            RunStatus::Leased,
            RunStatus::Running,
            RunStatus::Completed
        ]
    );
    assert_eq!(record.fence, 3);
    let texts: Vec<&str> = record
        .events
        .iter()
        .filter(|e| e.kind == "text")
        .map(|e| e.payload["text"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(texts, vec!["hello back"]);
    assert!(
        queue
            .claim_supported("pg-test-worker", &["run.continue".to_string()])
            .await
            .unwrap()
            .is_none(),
        "run.continue PG job acked after completion"
    );
    let _ = sqlx::query("DELETE FROM rakazo_jobs WHERE key = $1")
        .bind(format!("messaging.reply:{run_id}"))
        .execute(pg2.pool())
        .await;
}
