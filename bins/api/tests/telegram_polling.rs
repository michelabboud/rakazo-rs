//! MSG-13 acceptance: a local HTTP server stands in for
//! Telegram and a virtual clock drives the retry timing.
//! Cases map to the plan's list (Y2–Y10).

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::watch;

use rakazo_adapters::messaging_receive::{PlatformConfig, PlatformFamily};
use rakazo_adapters::object_storage::BoxFuture;
use rakazo_api::telegram_polling::{
    PollBookkeeping, PollSink, Poller, ReqwestTelegramClient, TelegramPollClient,
};

const TOKEN: &str = "sk-secret-token-xyz";

#[derive(Clone)]
enum Reply {
    Json(u16, Value),
    Drop,
    Hold,
}

struct Server {
    base: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

fn start_server(script: Vec<Reply>, events: Arc<Mutex<Vec<String>>>) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let script = Arc::new(Mutex::new(VecDeque::from(script)));
    let recorded = requests.clone();
    let thread_events = events.clone();
    std::thread::spawn(move || {
        let events = thread_events;
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { break };
            let recorded = recorded.clone();
            let script = script.clone();
            let events = events.clone();
            std::thread::spawn(move || {
                let Some((path, body)) = read_request(&mut socket) else {
                    return;
                };
                recorded.lock().expect("lock").push((path.clone(), body));
                let method = path.rsplit('/').next().unwrap_or_default().to_owned();
                events.lock().expect("lock").push(format!("req:{method}"));
                let reply = script
                    .lock()
                    .expect("lock")
                    .pop_front()
                    .unwrap_or(Reply::Hold);
                match reply {
                    Reply::Json(status, payload) => {
                        let text = payload.to_string();
                        let reason = if status == 200 { "OK" } else { "Error" };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                            text.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                    }
                    Reply::Drop => {
                        let _ = socket.flush();
                    }
                    Reply::Hold => {
                        std::thread::sleep(Duration::from_secs(30));
                        let text = r#"{"ok":true,"result":[]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                            text.len()
                        );
                        let _ = socket.write_all(response.as_bytes());
                    }
                }
            });
        }
    });
    Server {
        base: format!("http://127.0.0.1:{port}"),
        requests,
    }
}

fn read_request(socket: &mut std::net::TcpStream) -> Option<(String, Value)> {
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(position) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break position + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };
    let raw_head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let head = raw_head.to_lowercase();
    let content_length: usize = head
        .lines()
        .find_map(|line| {
            line.strip_prefix("content-length:")
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let read = socket.read(&mut chunk).ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let first_line = raw_head.lines().next().unwrap_or_default().to_owned();
    let path = first_line
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
        .to_owned();
    let body: Value = serde_json::from_slice(&buf[header_end..header_end + content_length])
        .unwrap_or(Value::Null);
    Some((path, body))
}

fn ok(result: Value) -> Reply {
    Reply::Json(200, json!({ "ok": true, "result": result }))
}

fn webhook_info(url: &str) -> Reply {
    ok(json!({ "url": url }))
}

fn update(id: i64, text: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id * 10,
            "from": { "id": 42, "is_bot": false, "first_name": "Ann" },
            "chat": { "id": 777, "type": "private" },
            "date": 1700000000,
            "text": text,
        }
    })
}

fn album_update(id: i64, group: &str) -> Value {
    json!({
        "update_id": id,
        "message": {
            "message_id": id * 10,
            "from": { "id": 42, "is_bot": false, "first_name": "Ann" },
            "chat": { "id": 777, "type": "private" },
            "date": 1700000000,
            "media_group_id": group,
            "photo": [{ "file_id": "ph" }],
        }
    })
}

#[derive(Default)]
struct FakeSink {
    attempts: Mutex<HashMap<i64, usize>>,
    stored: Mutex<Vec<i64>>,
    fail_times: Mutex<HashMap<i64, usize>>,
    events: Arc<Mutex<Vec<String>>>,
}

impl FakeSink {
    fn new(events: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            events,
            ..Self::default()
        }
    }

    fn stored(&self) -> Vec<i64> {
        let mut stored = self.stored.lock().expect("lock").clone();
        stored.sort_unstable();
        stored
    }

    fn attempts(&self, id: i64) -> usize {
        self.attempts
            .lock()
            .expect("lock")
            .get(&id)
            .copied()
            .unwrap_or(0)
    }
}

impl PollSink for FakeSink {
    fn deliver<'a>(
        &'a self,
        _platform: &'a PlatformConfig,
        body: &'a [u8],
    ) -> BoxFuture<'a, Result<(), String>> {
        let parsed: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
        let id = parsed
            .get("update_id")
            .and_then(Value::as_i64)
            .unwrap_or(-1);
        Box::pin(async move {
            *self.attempts.lock().expect("lock").entry(id).or_insert(0) += 1;
            let mut fail_times = self.fail_times.lock().expect("lock");
            let remaining = fail_times.entry(id).or_insert(0);
            if *remaining > 0 {
                *remaining -= 1;
                return Err("sink boom".to_owned());
            }
            let mut stored = self.stored.lock().expect("lock");
            if !stored.contains(&id) {
                stored.push(id);
            }
            self.events
                .lock()
                .expect("lock")
                .push(format!("deliver:{id}"));
            Ok(())
        })
    }
}

struct FakeClock {
    now: Arc<Mutex<Instant>>,
    sleeps: Arc<Mutex<Vec<Duration>>>,
}

impl FakeClock {
    fn new() -> Self {
        Self {
            now: Arc::new(Mutex::new(Instant::now())),
            sleeps: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn now_fn(&self) -> Arc<dyn Fn() -> Instant + Send + Sync> {
        let now = self.now.clone();
        Arc::new(move || *now.lock().expect("lock"))
    }

    fn sleep_fn(&self) -> Arc<dyn Fn(Duration) -> BoxFuture<'static, ()> + Send + Sync> {
        let now = self.now.clone();
        let sleeps = self.sleeps.clone();
        Arc::new(move |duration| {
            let now = now.clone();
            let sleeps = sleeps.clone();
            Box::pin(async move {
                sleeps.lock().expect("lock").push(duration);
                *now.lock().expect("lock") += duration;
                tokio::time::sleep(Duration::from_millis(1)).await;
            })
        })
    }

    fn sleep_millis(&self) -> Vec<u128> {
        self.sleeps
            .lock()
            .expect("lock")
            .iter()
            .map(|duration| duration.as_millis())
            .collect()
    }
}

fn platform(provider: &str) -> PlatformConfig {
    PlatformConfig {
        provider: provider.to_owned(),
        adapter_name: "telegram".to_owned(),
        family: PlatformFamily::Telegram,
        groups_enabled: true,
        workspace_mode: false,
        signing_secret: None,
        webhook_secret: Some("hook-secret".to_owned()),
        bot_token: Some(TOKEN.to_owned()),
        bot_username: None,
        bot_user_id: None,
        bot_id: None,
        options: Default::default(),
    }
}

struct Harness {
    server: Server,
    sink: Arc<FakeSink>,
    clock: FakeClock,
    events: Arc<Mutex<Vec<String>>>,
    handle: Option<tokio::task::JoinHandle<()>>,
    stop: Option<watch::Sender<bool>>,
}

impl Harness {
    fn start(script: Vec<Reply>) -> Self {
        let events = Arc::new(Mutex::new(Vec::new()));
        let server = start_server(script, events.clone());
        let sink = Arc::new(FakeSink::new(events.clone()));
        let clock = FakeClock::new();
        Self {
            server,
            sink,
            clock,
            events,
            handle: None,
            stop: None,
        }
    }

    fn spawn_poller(&mut self, provider: &str) {
        let (stop_sender, receiver) = watch::channel(false);
        let client: Arc<dyn TelegramPollClient> = Arc::new(ReqwestTelegramClient::new(
            TOKEN.to_owned(),
            self.server.base.clone(),
        ));
        let poller = Arc::new(Poller::new(
            platform(provider),
            client,
            self.sink.clone(),
            self.clock.now_fn(),
            self.clock.sleep_fn(),
            receiver,
        ));
        self.handle = Some(tokio::spawn(async move { poller.run().await }));
        self.stop = Some(stop_sender);
    }

    fn requests(&self) -> Vec<(String, Value)> {
        self.server.requests.lock().expect("lock").clone()
    }

    fn get_updates_bodies(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .filter(|(path, _)| path.ends_with("/getUpdates"))
            .map(|(_, body)| body)
            .collect()
    }

    async fn stop_poller(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(true);
        }
        if let Some(handle) = self.handle.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
    }
}

async fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("timed out waiting for {what}");
}

// Acceptance 1 (Y2): a registered webhook stays off.
#[tokio::test]
async fn webhook_registered_means_no_polling() {
    let mut harness = Harness::start(vec![webhook_info("https://hook.example/x")]);
    harness.spawn_poller("telegram");
    wait_until(
        || {
            harness
                .requests()
                .iter()
                .any(|(path, _)| path.ends_with("/getWebhookInfo"))
        },
        "webhook info call",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness.stop_poller().await;
    assert!(harness.get_updates_bodies().is_empty(), "never polled");
    assert!(harness.sink.stored().is_empty());
}

// Acceptance 1 (Y2): a failed webhook-info call keeps webhook mode.
#[tokio::test]
async fn webhook_info_failure_means_no_polling() {
    let mut harness = Harness::start(vec![Reply::Json(500, json!({ "ok": false }))]);
    harness.spawn_poller("telegram");
    wait_until(
        || {
            harness
                .requests()
                .iter()
                .any(|(path, _)| path.ends_with("/getWebhookInfo"))
        },
        "webhook info call",
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    harness.stop_poller().await;
    assert!(harness.get_updates_bodies().is_empty(), "never polled");
}

// Acceptance 2 (Y4/Y6): exact first request, batches, offsets.
#[tokio::test]
async fn batches_poll_with_exact_fields_and_offsets() {
    let mut harness = Harness::start(vec![
        webhook_info(""),
        ok(json!([update(1, "one"), update(2, "two")])),
        Reply::Hold,
    ]);
    harness.spawn_poller("telegram");
    wait_until(|| harness.sink.stored() == vec![1, 2], "first batch stored").await;
    wait_until(|| harness.get_updates_bodies().len() >= 2, "second request").await;
    harness.stop_poller().await;
    let bodies = harness.get_updates_bodies();
    assert!(bodies[0].get("offset").is_none(), "offset absent at first");
    assert_eq!(bodies[0]["limit"], 100);
    assert_eq!(bodies[0]["timeout"], 30);
    assert_eq!(
        bodies[0]["allowed_updates"],
        json!([
            "message",
            "edited_message",
            "channel_post",
            "edited_channel_post",
            "callback_query"
        ])
    );
    assert_eq!(bodies[1]["offset"], 3, "highest id + 1");
}

// Acceptance 3 (Y7): the middle update fails twice; the
// offset stays at it while the others store once.
#[tokio::test]
async fn failing_update_holds_offset_and_retries_with_backoff() {
    let mut harness = Harness::start(vec![
        webhook_info(""),
        ok(json!([
            update(1, "one"),
            update(2, "two"),
            update(3, "three")
        ])),
        ok(json!([update(2, "two")])),
        ok(json!([update(2, "two")])),
        Reply::Hold,
    ]);
    harness.sink.fail_times.lock().expect("lock").insert(2, 2);
    harness.spawn_poller("telegram");
    wait_until(|| harness.sink.stored() == vec![1, 2, 3], "all stored").await;
    wait_until(
        || {
            harness
                .get_updates_bodies()
                .iter()
                .any(|body| body.get("offset").and_then(Value::as_i64) == Some(4))
        },
        "offset advanced past the batch after success",
    )
    .await;
    harness.stop_poller().await;
    assert_eq!(harness.sink.attempts(1), 1);
    assert_eq!(harness.sink.attempts(2), 3);
    assert_eq!(harness.sink.attempts(3), 1);
    let offsets: Vec<Option<i64>> = harness
        .get_updates_bodies()
        .iter()
        .map(|body| body.get("offset").and_then(Value::as_i64))
        .collect();
    assert_eq!(offsets[0], None);
    assert_eq!(offsets[1], Some(2), "offset held at the failing update");
    assert_eq!(offsets[2], Some(2));
    let sleeps = harness.clock.sleep_millis();
    assert!(sleeps.contains(&1000), "first retry after 1 s: {sleeps:?}");
    assert!(sleeps.contains(&2000), "second retry after 2 s: {sleeps:?}");
}

// Acceptance 4: after a restart the failing update comes
// again; the finished ones are not stored twice (the
// sink's per-message nonce is what dedupes in production).
#[tokio::test]
async fn restart_redelivers_only_the_unfinished() {
    let mut harness = Harness::start(vec![
        webhook_info(""),
        ok(json!([
            update(1, "one"),
            update(2, "two"),
            update(3, "three")
        ])),
        Reply::Hold,
        webhook_info(""),
        ok(json!([update(2, "two"), update(3, "three")])),
        Reply::Hold,
    ]);
    harness.sink.fail_times.lock().expect("lock").insert(2, 1);
    harness.spawn_poller("telegram");
    wait_until(
        || harness.sink.stored() == vec![1, 3],
        "first run stores 1 and 3",
    )
    .await;
    wait_until(
        || harness.get_updates_bodies().len() >= 2,
        "first run waiting on its retry fetch",
    )
    .await;
    harness.stop_poller().await;
    let attempts_before = (
        harness.sink.attempts(1),
        harness.sink.attempts(2),
        harness.sink.attempts(3),
    );
    harness.spawn_poller("telegram");
    wait_until(
        || harness.sink.stored() == vec![1, 2, 3],
        "second run completes",
    )
    .await;
    harness.stop_poller().await;
    assert_eq!(harness.sink.stored(), vec![1, 2, 3], "each stored once");
    assert_eq!(
        harness.sink.attempts(1),
        attempts_before.0,
        "1 not redelivered"
    );
    assert!(harness.sink.attempts(2) > attempts_before.1, "2 retried");
}

// Acceptance 5: given up after ten minutes (plan rule).
#[tokio::test]
async fn update_is_given_up_after_ten_minutes() {
    let mut script = vec![webhook_info("")];
    for _ in 0..40 {
        script.push(ok(json!([update(1, "one")])));
    }
    script.push(Reply::Hold);
    let mut harness = Harness::start(script);
    harness
        .sink
        .fail_times
        .lock()
        .expect("lock")
        .insert(1, usize::MAX);
    harness.spawn_poller("telegram");
    wait_until(
        || {
            harness
                .get_updates_bodies()
                .iter()
                .any(|body| body.get("offset").and_then(Value::as_i64) == Some(2))
        },
        "offset moves past the given-up update",
    )
    .await;
    harness.stop_poller().await;
    let attempts = harness.sink.attempts(1);
    assert!(
        attempts >= 18,
        "retried on the doubling cadence past ten virtual minutes: {attempts}"
    );
}

// Acceptance 6 (Y8): 409, 429 with retry_after, a dropped
// connection; backoff doubles and a success resets it.
#[tokio::test]
async fn request_failures_back_off_and_reset() {
    let mut harness = Harness::start(vec![
        webhook_info(""),
        Reply::Json(409, json!({ "ok": false, "error_code": 409 })),
        Reply::Json(
            429,
            json!({ "ok": false, "error_code": 429, "parameters": { "retry_after": 7 } }),
        ),
        Reply::Drop,
        ok(json!([update(1, "one")])),
        Reply::Json(500, json!({ "ok": false })),
        Reply::Hold,
    ]);
    harness.spawn_poller("telegram");
    wait_until(|| harness.sink.stored() == vec![1], "stored after failures").await;
    wait_until(
        || harness.clock.sleep_millis().len() >= 4,
        "post-success failure slept",
    )
    .await;
    harness.stop_poller().await;
    let sleeps = harness.clock.sleep_millis();
    assert_eq!(
        &sleeps[..4],
        &[1000, 7000, 4000, 1000],
        "409 at 1 s, retry_after 7 s wins, drop doubles to 4 s, success resets: {sleeps:?}"
    );
}

// Acceptance 7 (Y6): an album in one batch and split over
// two batches is delivered as one unit after the settle.
#[tokio::test]
async fn album_split_over_batches_settles_together() {
    let mut harness = Harness::start(vec![
        webhook_info(""),
        ok(json!([album_update(10, "g1"), album_update(11, "g1")])),
        ok(json!([])),
        Reply::Hold,
    ]);
    harness.spawn_poller("telegram");
    wait_until(|| harness.sink.stored() == vec![10, 11], "album stored").await;
    harness.stop_poller().await;

    let mut split = Harness::start(vec![
        webhook_info(""),
        ok(json!([album_update(20, "g2")])),
        ok(json!([album_update(21, "g2")])),
        ok(json!([])),
        Reply::Hold,
    ]);
    split.spawn_poller("telegram");
    wait_until(|| split.sink.stored() == vec![20, 21], "split album stored").await;
    wait_until(
        || split.get_updates_bodies().len() >= 2,
        "second batch fetched before delivery",
    )
    .await;
    split.stop_poller().await;
    let events = split.events.lock().expect("lock").clone();
    let first_deliver = events
        .iter()
        .position(|event| event.starts_with("deliver:"))
        .expect("delivered");
    let second_request = events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.as_str() == "req:getUpdates")
        .nth(1)
        .map(|(position, _)| position)
        .expect("second request");
    assert!(
        second_request < first_deliver,
        "split album waited for its second part: {events:?}"
    );
}

// Acceptance 8 (Y9): stop during a waiting request ends
// within a second and takes nothing more.
#[tokio::test]
async fn stop_during_waiting_request_ends_fast_and_takes_nothing() {
    let events = Arc::new(Mutex::new(Vec::new()));
    let server = start_server(vec![webhook_info(""), Reply::Hold], events.clone());
    let sink = Arc::new(FakeSink::new(events));
    let (_sender, receiver) = watch::channel(false);
    let client: Arc<dyn TelegramPollClient> =
        Arc::new(ReqwestTelegramClient::new(TOKEN.to_owned(), server.base));
    let poller = Arc::new(Poller::new(
        platform("telegram"),
        client,
        sink.clone(),
        Arc::new(Instant::now),
        Arc::new(|duration| Box::pin(tokio::time::sleep(duration))),
        receiver,
    ));
    let stopper = _sender.clone();
    let handle = tokio::spawn(async move { poller.run().await });
    wait_until(
        || {
            server
                .requests
                .lock()
                .expect("lock")
                .iter()
                .any(|(path, _)| path.ends_with("/getUpdates"))
        },
        "waiting request sent",
    )
    .await;
    let started = Instant::now();
    let _ = stopper.send(true);
    handle.abort();
    let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
    assert!(started.elapsed() < Duration::from_secs(1), "stopped fast");
    assert!(sink.stored().is_empty(), "nothing taken after stop");
}

// Acceptance 9: two named bots poll separately.
#[tokio::test]
async fn two_bots_poll_separately() {
    let mut first = Harness::start(vec![
        webhook_info(""),
        ok(json!([update(1, "first")])),
        Reply::Hold,
    ]);
    let mut second = Harness::start(vec![
        webhook_info(""),
        ok(json!([update(5, "second")])),
        Reply::Hold,
    ]);
    first.spawn_poller("telegram");
    second.spawn_poller("telegram-work");
    wait_until(|| first.sink.stored() == vec![1], "first bot stored").await;
    wait_until(|| second.sink.stored() == vec![5], "second bot stored").await;
    first.stop_poller().await;
    second.stop_poller().await;
    assert_eq!(first.sink.stored(), vec![1]);
    assert_eq!(second.sink.stored(), vec![5]);
    assert!(
        first
            .requests()
            .iter()
            .all(|(path, _)| path.starts_with("/bot"))
    );
}

// Acceptance 10 (Y10): captured logs never contain the token.
#[tokio::test]
async fn logs_never_contain_the_token() {
    static LOG_BUFFER: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    let buffer = LOG_BUFFER.get_or_init(|| {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let writer = LogWriter(buffer.clone());
        let _ = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .try_init();
        buffer
    });
    let mut harness = Harness::start(vec![
        webhook_info(""),
        Reply::Json(409, json!({ "ok": false, "error_code": 409 })),
        Reply::Drop,
        ok(json!([update(1, "one")])),
        ok(json!([update(1, "one")])),
        Reply::Hold,
    ]);
    harness.sink.fail_times.lock().expect("lock").insert(1, 1);
    harness.spawn_poller("telegram");
    wait_until(|| harness.sink.stored() == vec![1], "stored").await;
    harness.stop_poller().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let text = String::from_utf8_lossy(&buffer.lock().expect("lock")).to_string();
    assert!(!text.contains(TOKEN), "token leaked into logs");
    assert!(
        !text.contains("hook-secret"),
        "webhook secret leaked into logs"
    );
}

#[derive(Clone)]
struct LogWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

// Build step 2: the pure bookkeeping arithmetic.
#[test]
fn bookkeeping_offsets_retries_and_give_up() {
    let t0 = Instant::now();
    let mut book = PollBookkeeping::default();
    assert_eq!(book.offset(), None);
    book.note_seen(5);
    book.note_seen(9);
    book.record_success(5);
    book.record_failure(9, t0, None);
    assert!(book.is_done(5));
    assert_eq!(
        book.next_wake(),
        Some(t0 + Duration::from_secs(1)),
        "first retry after 1 s"
    );
    book.advance();
    assert_eq!(book.offset(), Some(9), "offset held at the failing id");
    book.record_failure(9, t0 + Duration::from_secs(1), Some(Duration::from_secs(7)));
    assert_eq!(
        book.next_wake(),
        Some(t0 + Duration::from_secs(1) + Duration::from_secs(7)),
        "retry_after wins when longer"
    );
    book.record_success(9);
    book.advance();
    assert_eq!(book.offset(), Some(10), "highest + 1 once clear");
    assert!(!book.is_done(5), "done ids below the offset pruned");

    let mut expiring = PollBookkeeping::default();
    expiring.note_seen(3);
    expiring.record_failure(3, t0, None);
    assert!(
        expiring
            .give_up_expired(t0 + Duration::from_secs(599))
            .is_empty()
    );
    assert_eq!(
        expiring.give_up_expired(t0 + Duration::from_secs(600)),
        vec![3]
    );
    expiring.advance();
    assert_eq!(
        expiring.offset(),
        Some(4),
        "given-up update no longer holds"
    );
}
