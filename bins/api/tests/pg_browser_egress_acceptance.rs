//! ACC-15 gated PG acceptance: browser egress consent routes
//! and procedures, tickets, and the tunnel relay end to end
//! over real WebSockets with a fake paired computer.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

use rakazo_adapters::paired_computer::egress_ticket::{
    BrowserEgressTicket, DesktopEgressTicket, Tickets,
};
use rakazo_adapters::paired_computer::forward::forward_secret;
use rakazo_adapters::paired_computer::hub::DeviceHub;
use rakazo_adapters::paired_computer::{EgressClock, EgressRelay, PairedComputers, SystemClock};
use rakazo_db::browser_egress::{RouteRun, route_for_run};
use rakazo_db::device_connections::PgDeviceStore;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-browser-egress-secret!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-egress-tests";
const HTTPS_ORIGIN: &str = "https://app.example.com";
const HTTP_ORIGIN: &str = "http://127.0.0.1:5173";

fn test_url() -> String {
    std::env::var("TEST_DATABASE_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .expect("TEST_DATABASE_URL must be set and non-empty to run this test")
}

/// SAFETY: gated tests own the process env; set before routers build.
unsafe fn set_env(vars: &[(&str, &str)]) {
    for (key, value) in vars {
        unsafe { std::env::set_var(key, value) };
    }
}

fn base_env(origin: &str) -> [(&'static str, &'static str); 5] {
    [
        ("RAKAZO_STORE", "postgres"),
        ("NODE_ENV", "test"),
        ("BETTER_AUTH_SECRET", SECRET),
        ("ENCRYPTION_KEY", ENCRYPTION_KEY),
        (
            "WEB_ORIGIN",
            Box::leak(origin.to_string().into_boxed_str()) as &str,
        ),
    ]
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

fn uuid() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let a = (nanos ^ u128::from(std::process::id()) << 64) as u64;
    let b = (nanos >> 64) ^ 0x9e37_79b9_7f4a_7c15;
    format!(
        "{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}",
        a as u32,
        (a >> 32) as u16,
        (b & 0xfff) as u16,
        ((b >> 12) & 0xfff) as u16,
        b >> 24,
    )
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A clock the test can advance (test 11's 60 s cap).
struct ManualClock {
    now: Mutex<i64>,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            now: Mutex::new(now_ms()),
        })
    }
    fn advance(&self, millis: i64) {
        *self.now.lock().unwrap() += millis;
    }
}

impl EgressClock for ManualClock {
    fn now_ms(&self) -> i64 {
        *self.now.lock().unwrap()
    }
}

fn forward_http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// One API process on this database with hub and egress relay.
async fn serve(
    url: &str,
    pool: &PgPool,
    origin: &str,
    clock: Option<Arc<ManualClock>>,
) -> (String, std::net::SocketAddr, Arc<PairedComputers>) {
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(&base_env(origin)) };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> =
        Arc::new(PgDeviceStore::new(pool.clone()));
    let hub = DeviceHub::new(
        store.clone(),
        format!("http://{addr}"),
        Duration::from_secs(2),
    );
    let computers = Arc::new(PairedComputers::new(
        store,
        Some(hub.clone()),
        ENCRYPTION_KEY,
        forward_http(),
    ));
    let authorizer: Arc<dyn rakazo_adapters::paired_computer::EgressAuthorizer> = Arc::new(
        rakazo_api::browser_egress_routes::DbEgressAuthorizer::new(pool.clone()),
    );
    let clock: Arc<dyn EgressClock> = match clock {
        Some(clock) => clock,
        None => Arc::new(SystemClock),
    };
    let relay = EgressRelay::new(
        &forward_secret(ENCRYPTION_KEY),
        format!("http://{addr}"),
        computers.clone(),
        authorizer,
        clock,
    );
    computers.set_relay(relay);
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: Some(hub),
        paired_computers: Some(computers.clone()),
    };
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    (format!("http://{addr}"), addr, computers)
}

struct Account {
    user_id: String,
    cookie: String,
}

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> Account {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(
            &json!({ "email": email, "password": "correct horse battery", "name": "Egress User" }),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-up over PG");
    let body = res.json::<Value>().await.unwrap();
    Account {
        user_id: body["user"]["id"].as_str().unwrap().to_owned(),
        cookie: format!(
            "better-auth.session_token={}",
            body["token"].as_str().unwrap()
        ),
    }
}

async fn pair_ok(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    name: &str,
) -> (String, String) {
    let res = client
        .post(format!("{base}/api/devices/pair"))
        .header("cookie", cookie)
        .json(&json!({ "name": name, "platform": "darwin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201, "pair over PG");
    let body = res.json::<Value>().await.unwrap();
    (
        body["deviceId"].as_str().unwrap().to_owned(),
        body["token"].as_str().unwrap().to_owned(),
    )
}

async fn rpc(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    path: &str,
    body: Value,
) -> (u16, Value) {
    let resp = client
        .post(format!("{base}{path}"))
        .header("cookie", cookie)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let value = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

/// Error fields may sit at the top level or under `json`.
fn err_field<'a>(body: &'a Value, key: &str) -> Option<&'a str> {
    body[key].as_str().or_else(|| body["json"][key].as_str())
}

struct Fixture {
    base: String,
    addr: std::net::SocketAddr,
    computers: Arc<PairedComputers>,
    user_id: String,
    cookie: String,
    space_id: String,
    bot_id: String,
    thread_id: String,
    device_id: String,
    device_token: String,
}

async fn fixture(url: &str, pool: &PgPool, tag: &str) -> Fixture {
    let (base, addr, computers) = serve(url, pool, HTTPS_ORIGIN, None).await;
    let client = reqwest::Client::new();
    let run = nonce();
    let account = signup(&client, &base, &format!("egress{tag}-{run}@example.com")).await;
    let space_id = format!("space_{}", account.user_id);
    let (device_id, device_token) = pair_ok(&client, &base, &account.cookie, "Egress Mac").await;
    let (status, created) = rpc(
        &client,
        &base,
        &account.cookie,
        "/rpc/bots/create",
        json!({"json": {"name": "Egress Bot", "instructions": "browse things"}}),
    )
    .await;
    assert_eq!(status, 200, "bots.create: {created}");
    let bot_id = created["json"]["id"].as_str().unwrap().to_owned();
    let (status, switched) = rpc(
        &client,
        &base,
        &account.cookie,
        "/rpc/bots/setComputer",
        json!({"json": {"botId": bot_id, "mode": "dedicated"}}),
    )
    .await;
    assert_eq!(status, 200, "setComputer dedicated: {switched}");
    let thread_id: String = sqlx::query_scalar(r#"SELECT "id" FROM "threads" WHERE "botId" = $1"#)
        .bind(&bot_id)
        .fetch_one(pool)
        .await
        .unwrap();
    Fixture {
        base,
        addr,
        computers,
        user_id: account.user_id,
        cookie: account.cookie,
        space_id,
        bot_id,
        thread_id,
        device_id,
        device_token,
    }
}

type WsStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// Dials a WebSocket with extra headers; returns the handshake
/// refusal (status, headers) when the server will not upgrade.
async fn dial_ws(
    addr: std::net::SocketAddr,
    path: &str,
    headers: &[(&str, String)],
) -> Result<WsStream, (u16, Vec<(String, String)>)> {
    let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let mut request = tokio_tungstenite::tungstenite::http::Request::builder()
        .uri(format!("ws://{addr}{path}"))
        .header("host", addr.to_string())
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .header("sec-websocket-version", "13")
        .header(
            "sec-websocket-key",
            tokio_tungstenite::tungstenite::handshake::client::generate_key(),
        );
    for (name, value) in headers {
        request = request.header(*name, value.as_str());
    }
    let request = request.body(()).unwrap();
    match tokio_tungstenite::client_async(request, stream).await {
        Ok((socket, _response)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let status = response.status().as_u16();
            let refusal = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or("").to_string(),
                    )
                })
                .collect();
            Err((status, refusal))
        }
        Err(error) => panic!("websocket dial failed: {error}"),
    }
}

async fn dial_refused(addr: std::net::SocketAddr, path: &str, headers: &[(&str, String)]) -> u16 {
    match dial_ws(addr, path, headers).await {
        Err((status, _)) => status,
        Ok(_) => panic!("upgrade unexpectedly succeeded for {path}"),
    }
}

async fn until_db<F>(label: &str, mut check: impl FnMut() -> F)
where
    F: std::future::Future<Output = bool>,
{
    for _ in 0..600 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {label}");
}

#[derive(Clone)]
enum StatusAnswer {
    Hosts(Vec<Value>),
    Never,
    Delayed(u64, Vec<Value>),
}

#[derive(Clone)]
struct FakeComputer {
    status: Arc<Mutex<StatusAnswer>>,
    join_invites: Arc<AtomicBool>,
    join_port_override: Arc<Mutex<Option<u16>>>,
    seen_status: Arc<Mutex<Vec<Value>>>,
    invites: Arc<Mutex<Vec<Value>>>,
    joins: Arc<Mutex<usize>>,
    server_addr: Arc<Mutex<Option<std::net::SocketAddr>>>,
}

impl FakeComputer {
    fn new(status: StatusAnswer) -> Self {
        Self {
            status: Arc::new(Mutex::new(status)),
            join_invites: Arc::new(AtomicBool::new(true)),
            join_port_override: Arc::new(Mutex::new(None)),
            seen_status: Arc::new(Mutex::new(Vec::new())),
            invites: Arc::new(Mutex::new(Vec::new())),
            joins: Arc::new(Mutex::new(0)),
            server_addr: Arc::new(Mutex::new(None)),
        }
    }
    fn status_count(&self) -> usize {
        self.seen_status.lock().unwrap().len()
    }
}

async fn send_frame(socket: &mut WsStream, id: &str, frame: Value) {
    let message = json!({ "type": "frame", "id": id, "frame": frame });
    let _ = socket.send(Message::Text(message.to_string().into())).await;
}

async fn answer_status(socket: &mut WsStream, id: &str, hosts: Vec<Value>) {
    // The desktop answers with the approved-host list as the value.
    send_frame(socket, id, json!({ "value": Value::Array(hosts) })).await;
    send_frame(socket, id, json!({ "done": true })).await;
}

/// The computer side of a tunnel: dial the join path and echo.
async fn join_and_echo(ticket: String, fake: FakeComputer) {
    let port = fake
        .join_port_override
        .lock()
        .unwrap()
        .or_else(|| fake.server_addr.lock().unwrap().map(|addr| addr.port()))
        .unwrap_or(0);
    let addr: std::net::SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let Ok(mut socket) = dial_ws(
        addr,
        "/api/devices/browser-egress/join",
        &[("authorization", format!("Bearer {ticket}"))],
    )
    .await
    else {
        return;
    };
    *fake.joins.lock().unwrap() += 1;
    while let Some(next) = socket.next().await {
        match next {
            Ok(Message::Binary(bytes)) => {
                if socket.send(Message::Binary(bytes)).await.is_err() {
                    break;
                }
            }
            Ok(Message::Text(text)) => {
                if socket.send(Message::Text(text)).await.is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
}

async fn run_fake(mut socket: WsStream, fake: FakeComputer) {
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if value["type"] != "request" {
                    continue;
                }
                let id = value["id"].as_str().unwrap_or("").to_string();
                let frame = value["request"].clone();
                match frame["method"].as_str().unwrap_or("") {
                    "browserEgressStatus" => {
                        fake.seen_status.lock().unwrap().push(frame);
                        let answer = fake.status.lock().unwrap().clone();
                        match answer {
                            StatusAnswer::Hosts(hosts) => {
                                answer_status(&mut socket, &id, hosts).await;
                            }
                            StatusAnswer::Never => {}
                            StatusAnswer::Delayed(secs, hosts) => {
                                tokio::time::sleep(Duration::from_secs(secs)).await;
                                answer_status(&mut socket, &id, hosts).await;
                            }
                        }
                    }
                    "browserEgress" => {
                        let ticket = frame["ticket"].as_str().unwrap_or("").to_string();
                        fake.invites.lock().unwrap().push(frame);
                        if fake.join_invites.load(Ordering::SeqCst) {
                            let runner = fake.clone();
                            tokio::spawn(async move {
                                join_and_echo(ticket, runner).await;
                            });
                        }
                        // Hold the invite stream open: ending it
                        // would fail the tunnel (spawn_control).
                    }
                    _ => {}
                }
            }
            Some(Ok(_)) => {}
            _ => break,
        }
    }
}

/// Connects the fake computer; aborting the handle drops it
/// offline (used by test 4's offline case).
async fn connect_fake(
    addr: std::net::SocketAddr,
    token: &str,
    fake: FakeComputer,
) -> tokio::task::JoinHandle<()> {
    *fake.server_addr.lock().unwrap() = Some(addr);
    let socket = dial_ws(
        addr,
        "/api/devices/connect",
        &[("authorization", format!("Bearer {token}"))],
    )
    .await
    .expect("computer upgrade succeeds");
    let runner = fake.clone();
    tokio::spawn(async move { run_fake(socket, runner).await })
}

fn egress_path(bot_id: &str) -> String {
    format!("/api/devices/browser-egress/bots/{bot_id}")
}

async fn consent_get(
    client: &reqwest::Client,
    fx: &Fixture,
    bot_id: &str,
    token: &str,
    cookie: &str,
) -> (u16, Value) {
    let res = client
        .get(format!("{}{}", fx.base, egress_path(bot_id)))
        .header("authorization", format!("Bearer {token}"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let value = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

async fn consent_post(
    client: &reqwest::Client,
    fx: &Fixture,
    bot_id: &str,
    activation: Value,
) -> (u16, Value) {
    let res = client
        .post(format!("{}{}", fx.base, egress_path(bot_id)))
        .header("authorization", format!("Bearer {}", fx.device_token))
        .header("cookie", &fx.cookie)
        .json(&activation)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let value = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

async fn consent_delete(
    client: &reqwest::Client,
    fx: &Fixture,
    bot_id: &str,
    proof: Value,
) -> (u16, Value) {
    let res = client
        .delete(format!("{}{}", fx.base, egress_path(bot_id)))
        .header("authorization", format!("Bearer {}", fx.device_token))
        .header("cookie", &fx.cookie)
        .json(&proof)
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let value = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

fn activation(expected_revision: Option<&str>, nonce: &str, hosts: &[&str]) -> Value {
    json!({
        "expectedRevision": expected_revision,
        "nonce": nonce,
        "hosts": hosts,
    })
}

async fn seed_run(pool: &PgPool, fx: &Fixture, run_id: &str, fence: i64) {
    let task_id = format!("task-{run_id}");
    sqlx::query(
        r#"INSERT INTO "tasks"
           ("id", "spaceId", "threadId", "botId", "userId", "status", "prompt", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, 'running', 'egress fixture task', now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&task_id)
    .bind(&fx.space_id)
    .bind(&fx.thread_id)
    .bind(&fx.bot_id)
    .bind(&fx.user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO "runs"
           ("id", "spaceId", "botId", "threadId", "taskId", "userId",
            "status", "trigger", "leaseFence", "leaseExpiresAt",
            "browserEgressRoute", "browserEgressDeviceId", "updatedAt")
           VALUES ($1, $2, $3, $4, $5, $6, 'running', 'chat_turn', $7,
            now() + interval '5 minutes', 'desktop', $8, now())
           ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(run_id)
    .bind(&fx.space_id)
    .bind(&fx.bot_id)
    .bind(&fx.thread_id)
    .bind(&task_id)
    .bind(&fx.user_id)
    .bind(fence)
    .bind(&fx.device_id)
    .execute(pool)
    .await
    .unwrap();
}

async fn route_ticket(
    pool: &PgPool,
    fx: &Fixture,
    computers: &PairedComputers,
    run_id: &str,
    fence: i64,
) -> String {
    let route = route_for_run(
        pool,
        computers,
        HTTPS_ORIGIN,
        &forward_secret(ENCRYPTION_KEY),
        &RouteRun {
            id: run_id.to_string(),
            bot_id: fx.bot_id.clone(),
            user_id: fx.user_id.clone(),
            space_id: fx.space_id.clone(),
            fence,
            follow_up: false,
        },
    )
    .await
    .expect("route_for_run grants a route");
    route.ticket
}

async fn open_browser(addr: std::net::SocketAddr, ticket: &str, host: &str) -> WsStream {
    dial_ws(
        addr,
        "/api/devices/browser-egress",
        &[
            ("authorization", format!("Bearer {ticket}")),
            ("x-rakazo-egress-host", host.to_string()),
        ],
    )
    .await
    .expect("browser upgrade succeeds")
}

/// One echo round trip proves the tunnel carries bytes both ways.
async fn echo_check(socket: &mut WsStream) {
    socket
        .send(Message::Binary(b"ping-egress".to_vec().into()))
        .await
        .unwrap();
    let echoed = tokio::time::timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("echo within deadline")
        .expect("echo frame arrives")
        .unwrap();
    match echoed {
        Message::Binary(bytes) => assert_eq!(&bytes[..], b"ping-egress", "echoed bytes"),
        Message::Text(text) => assert_eq!(text.as_str(), "ping-egress", "echoed bytes"),
        other => panic!("unexpected echo frame: {other:?}"),
    }
}

/// Waits until the peer ends the socket (tunnel torn down).
async fn socket_ends(socket: &mut WsStream) {
    let ended = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match socket.next().await {
                None => break,
                Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "tunnel ends within deadline");
}

async fn publish(pool: &PgPool, space: &str, kind: rakazo_contracts::spaces::SpaceChangeKind) {
    rakazo_db::space_changes::publish(pool, space, kind).await;
}

/// Test 1: consent from start to end (C1, C2, C6, C7): GET null,
/// POST 204 with one desktop question and one space signal,
/// GET shows it, and a restarted process still shows it.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_consent_lifecycle() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "1").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![
            json!("example.com"),
            json!("www.example.com"),
        ]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        // Signal watch: one browserRouting for this space.
        let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        {
            let seen2 = seen.clone();
            let mut listener = sqlx::postgres::PgListener::connect_with(&pool)
                .await
                .unwrap();
            listener.listen("rakazo_events").await.unwrap();
            tokio::spawn(async move {
                while let Ok(notification) = listener.recv().await {
                    if let Ok(value) = serde_json::from_str::<Value>(notification.payload()) {
                        seen2.lock().unwrap().push(value);
                    }
                }
            });
        }

        let (status, view) =
            consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 200, "GET consent: {view}");
        assert_eq!(view["name"], "Egress Bot", "GET name: {view}");
        assert!(view["revision"].is_null(), "initial revision null: {view}");
        assert!(view["setting"].is_null(), "initial setting null: {view}");

        let body = activation(None, &uuid(), &["example.com", "www.example.com"]);
        let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 204, "POST consent: {status} {reply}");
        assert_eq!(fake.status_count(), 1, "desktop asked once");

        let (status, view) =
            consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 200);
        let revision = view["revision"].as_str().unwrap().to_string();
        assert_eq!(view["setting"]["deviceId"], fx.device_id, "setting: {view}");
        assert_eq!(
            view["setting"]["hosts"],
            json!(["example.com", "www.example.com"]),
            "setting hosts: {view}"
        );

        until_db("browserRouting signal published", || async {
            seen.lock().unwrap().iter().any(|value| {
                value["topic"] == format!("space-changes:{}", fx.space_id)
                    && value["payload"] == "browserRouting"
            })
        })
        .await;

        // Restart: a fresh process on the same database.
        let (base2, _addr2, _computers2) = serve(&url, &pool, HTTPS_ORIGIN, None).await;
        let res = client
            .get(format!("{base2}{}", egress_path(&fx.bot_id)))
            .header("authorization", format!("Bearer {}", fx.device_token))
            .header("cookie", &fx.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "GET after restart");
        let view2 = res.json::<Value>().await.unwrap();
        assert_eq!(
            view2["revision"], revision,
            "revision survives restart: {view2}"
        );
        assert_eq!(view2["setting"]["deviceId"], fx.device_id);
    })
    .await;
}

/// Test 2: the same POST again is a quiet replay (C3): 204, no
/// second question to the computer, same revision.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_consent_replay_is_quiet() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "2").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        let body = activation(None, &uuid(), &["example.com"]);
        let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body.clone()).await;
        assert_eq!(status, 204, "first POST: {status} {reply}");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        let revision = view["revision"].clone();

        let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 204, "replay POST: {status} {reply}");
        assert_eq!(fake.status_count(), 1, "no second desktop question");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(view["revision"], revision, "revision unchanged by replay");
    })
    .await;
}

/// Test 3: wrong expected revision 409s unchanged; two different
/// POSTs at once produce one 204 and one 409 (C4, C6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_consent_conflicts() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "3").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        // Wrong expected revision against the empty stored value.
        let body = activation(Some(&uuid()), &uuid(), &["example.com"]);
        let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 409, "stale revision: {status} {reply}");
        assert_eq!(reply["error"], "Browser routing changed. Try again.");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert!(view["setting"].is_null(), "unchanged after 409: {view}");

        // Two different activations race on the same expectation.
        let first = activation(None, &uuid(), &["example.com"]);
        let second = activation(None, &uuid(), &["example.com"]);
        let client2 = client.clone();
        let bot_id = fx.bot_id.clone();
        let (one, two) = tokio::join!(
            consent_post(&client, &fx, &bot_id, first),
            consent_post(&client2, &fx, &bot_id, second),
        );
        let mut statuses = vec![one.0, two.0];
        statuses.sort_unstable();
        assert_eq!(statuses, vec![204, 409], "race outcome: {one:?} {two:?}");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(view["setting"]["hosts"], json!(["example.com"]));
    })
    .await;
}

/// Test 4: the computer says no, covers too little, never
/// answers, or is offline: 403 each time, unchanged (C5).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_consent_desktop_refusals() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "4").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![]));
        let handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        // Says no (empty covers only empty).
        let (status, reply) = consent_attempt(&client, &fx).await;
        assert_eq!(status, 403, "desktop says no: {status} {reply}");
        assert_eq!(
            reply["error"],
            "Confirm browser routing on the paired computer."
        );

        // Covers a shorter, different list.
        *fake.status.lock().unwrap() = StatusAnswer::Hosts(vec![json!("other.example.com")]);
        let (status, reply) = consent_attempt(&client, &fx).await;
        assert_eq!(status, 403, "shorter list: {status} {reply}");

        // Never answers: the 3 s ask times out.
        *fake.status.lock().unwrap() = StatusAnswer::Never;
        let (status, reply) = consent_attempt(&client, &fx).await;
        assert_eq!(status, 403, "no answer: {status} {reply}");

        // Offline: the computer socket drops.
        handle.abort();
        let (status, reply) = consent_attempt(&client, &fx).await;
        assert_eq!(status, 403, "offline: {status} {reply}");

        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert!(view["setting"].is_null(), "nothing saved: {view}");
        assert!(view["revision"].is_null(), "revision untouched: {view}");
    })
    .await;
}

async fn add_member(pool: &PgPool, fx: &Fixture, user_id: &str) -> String {
    let org: String = sqlx::query_scalar(r#"SELECT "organizationId" FROM spaces WHERE id = $1"#)
        .bind(&fx.space_id)
        .fetch_one(pool)
        .await
        .unwrap();
    let member_id = format!("member-egress-{user_id}");
    sqlx::query(
        r#"INSERT INTO member ("id", "organizationId", "userId", role, "createdAt")
           VALUES ($1, $2, $3, 'member', now()) ON CONFLICT (id) DO NOTHING"#,
    )
    .bind(&member_id)
    .bind(&org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        r#"INSERT INTO space_members ("id", "spaceId", "organizationId", "userId", "role", "createdAt")
           VALUES ($1, $2, $3, $4, 'member', now())
           ON CONFLICT ("spaceId", "userId") DO NOTHING"#,
    )
    .bind(&member_id)
    .bind(&fx.space_id)
    .bind(&org)
    .bind(user_id)
    .execute(pool)
    .await
    .unwrap();
    member_id
}

async fn remove_member(pool: &PgPool, fx: &Fixture, user_id: &str) {
    sqlx::query(r#"DELETE FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
        .bind(&fx.space_id)
        .bind(user_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn p1(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    space: Option<&str>,
    bot_id: &str,
) -> (u16, Value) {
    let mut request = client
        .post(format!("{base}/rpc/bots/browserEgress"))
        .header("cookie", cookie)
        .json(&json!({"json": {"botId": bot_id}}));
    if let Some(space) = space {
        request = request.header("x-rakazo-space-id", space);
    }
    let resp = request.send().await.unwrap();
    let status = resp.status().as_u16();
    let value = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, value)
}

/// Test 5: W1 breaks four ways — second member, shared computer,
/// archived bot, another person's bot: 404 in C1/C2, `available`
/// false in P1.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_scope_breaks() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "5").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;
        let other = signup(
            &client,
            &fx.base,
            &format!("egress-other-{}@example.com", nonce()),
        )
        .await;

        // (a) The space gets a second member.
        let _member_id = add_member(&pool, &fx, &other.user_id).await;
        let (status, view) =
            consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 404, "second member GET: {status} {view}");
        let body = activation(None, &uuid(), &["example.com"]);
        let (status, _) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 404, "second member POST");
        let (status, reply) = p1(&client, &fx.base, &fx.cookie, None, &fx.bot_id).await;
        assert_eq!(status, 200, "P1 second member: {reply}");
        assert_eq!(reply["json"]["available"], false, "P1 unavailable: {reply}");
        remove_member(&pool, &fx, &other.user_id).await;

        // (b) The bot's computer becomes shared scope.
        sqlx::query(
            r#"UPDATE computers SET scope = 'team'
               WHERE id = (SELECT "computerId" FROM bots WHERE id = $1)"#,
        )
        .bind(&fx.bot_id)
        .execute(&pool)
        .await
        .unwrap();
        let (status, _) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 404, "shared computer GET");
        let (status, reply) = p1(&client, &fx.base, &fx.cookie, None, &fx.bot_id).await;
        assert_eq!(status, 200, "P1 shared status: {reply}");
        assert_eq!(reply["json"]["available"], false, "P1 shared: {reply}");
        sqlx::query(
            r#"UPDATE computers SET scope = 'dedicated'
               WHERE id = (SELECT "computerId" FROM bots WHERE id = $1)"#,
        )
        .bind(&fx.bot_id)
        .execute(&pool)
        .await
        .unwrap();

        // (c) The bot is archived.
        sqlx::query(r#"UPDATE bots SET "archivedAt" = now() WHERE id = $1"#)
            .bind(&fx.bot_id)
            .execute(&pool)
            .await
            .unwrap();
        let (status, _) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(status, 404, "archived GET");
        let (status, reply) = p1(&client, &fx.base, &fx.cookie, None, &fx.bot_id).await;
        assert_eq!(status, 200, "P1 archived status: {reply}");
        assert_eq!(reply["json"]["available"], false, "P1 archived: {reply}");
        sqlx::query(r#"UPDATE bots SET "archivedAt" = NULL WHERE id = $1"#)
            .bind(&fx.bot_id)
            .execute(&pool)
            .await
            .unwrap();

        // (d) Another person's bot, from a member of the space.
        let (other_device, other_token) =
            pair_ok(&client, &fx.base, &other.cookie, "Other Mac").await;
        let _ = other_device;
        let (status, _) = consent_get(&client, &fx, &fx.bot_id, &other_token, &other.cookie).await;
        assert_eq!(status, 404, "foreign bot GET with foreign device");
        let _member_id = add_member(&pool, &fx, &other.user_id).await;
        let (status, reply) = p1(
            &client,
            &fx.base,
            &other.cookie,
            Some(&fx.space_id),
            &fx.bot_id,
        )
        .await;
        assert_eq!(status, 200, "P1 foreign bot: {reply}");
        assert_eq!(reply["json"]["available"], false, "P1 foreign: {reply}");
        assert!(
            reply["json"]["setting"].is_null(),
            "P1 foreign setting: {reply}"
        );
        remove_member(&pool, &fx, &other.user_id).await;
    })
    .await;
}

/// Test 6: the computer is unpaired between the question and
/// the write: 403, unchanged (C6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_unpair_between_question_and_write() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "6").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Delayed(2, vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        let body = activation(None, &uuid(), &["example.com"]);
        let pending = {
            let client = client.clone();
            let base = fx.base.clone();
            let bot_id = fx.bot_id.clone();
            let token = fx.device_token.clone();
            let cookie = fx.cookie.clone();
            tokio::spawn(async move {
                let res = client
                    .post(format!("{base}{}", egress_path(&bot_id)))
                    .header("authorization", format!("Bearer {token}"))
                    .header("cookie", &cookie)
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                let status = res.status().as_u16();
                (status, res.json::<Value>().await.unwrap_or(Value::Null))
            })
        };
        until_db("desktop question asked", || async {
            fake.status_count() == 1
        })
        .await;
        sqlx::query(r#"UPDATE user_devices SET "revokedAt" = now() WHERE id = $1"#)
            .bind(&fx.device_id)
            .execute(&pool)
            .await
            .unwrap();
        let (status, reply) = pending.await.unwrap();
        assert_eq!(status, 403, "unpaired mid-flight: {status} {reply}");
        assert_eq!(
            reply["error"],
            "Confirm browser routing on the paired computer."
        );
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert!(view["setting"].is_null(), "nothing saved: {view}");
    })
    .await;
}

/// Waits until the hub has registered the fake computer at the
/// given server address (the row the request path reads).
async fn await_connected_at(pool: &PgPool, device_id: &str, addr: std::net::SocketAddr) {
    let want = format!("http://{addr}");
    until_db("computer connection registered", || async {
        let found: Option<String> = sqlx::query_scalar(
            r#"SELECT address FROM user_device_connections WHERE "deviceId" = $1"#,
        )
        .bind(device_id.to_string())
        .fetch_optional(pool)
        .await
        .unwrap_or(None);
        found.as_deref() == Some(want.as_str())
    })
    .await;
}

async fn consent_attempt(client: &reqwest::Client, fx: &Fixture) -> (u16, Value) {
    let body = activation(None, &uuid(), &["example.com"]);
    consent_post(client, fx, &fx.bot_id, body).await
}

async fn browse_refused(addr: std::net::SocketAddr, token: &str) -> u16 {
    dial_refused(
        addr,
        "/api/devices/browser-egress",
        &[
            ("authorization", format!("Bearer {token}")),
            ("x-rakazo-egress-host", "example.com".to_string()),
        ],
    )
    .await
}

async fn join_refused(addr: std::net::SocketAddr, token: &str) -> u16 {
    dial_refused(
        addr,
        "/api/devices/browser-egress/join",
        &[("authorization", format!("Bearer {token}"))],
    )
    .await
}

async fn save_consent(
    client: &reqwest::Client,
    fx: &Fixture,
    expected: Option<String>,
) -> (String, Value) {
    let nonce = uuid();
    let body = activation(expected.as_deref(), &nonce, &["example.com"]);
    let (status, reply) = consent_post(client, fx, &fx.bot_id, body).await;
    assert_eq!(status, 204, "save: {status} {reply}");
    let (_, view) = consent_get(client, fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
    (nonce, view)
}

/// Test 7: DELETE with the same consent, an unknown one, a
/// wrong revision, and while another route is active (C8).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_withdraw_cases() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "7").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        // Save A, then withdraw with A's exact consent.
        let (nonce_a, view) = save_consent(&client, &fx, None).await;
        let rev_a = view["revision"].as_str().unwrap().to_string();
        let proof = json!({"expectedRevision": Value::Null, "nonce": nonce_a});
        let (status, _) = consent_delete(&client, &fx, &fx.bot_id, proof).await;
        assert_eq!(status, 204, "withdraw own consent");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        let rev_b = view["revision"].as_str().unwrap().to_string();
        assert_ne!(rev_b, rev_a, "fence revision written");
        assert!(view["setting"].is_null(), "setting gone: {view}");

        // Unknown consent at the current revision: still fences.
        let proof = json!({"expectedRevision": rev_b, "nonce": uuid()});
        let (status, _) = consent_delete(&client, &fx, &fx.bot_id, proof).await;
        assert_eq!(status, 204, "unknown consent delete");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_ne!(
            view["revision"], rev_b,
            "revision moves even for unknown proof"
        );

        // Wrong expected revision: nothing changes.
        let current = view["revision"].clone();
        let proof = json!({"expectedRevision": rev_b, "nonce": uuid()});
        let (status, _) = consent_delete(&client, &fx, &fx.bot_id, proof).await;
        assert_eq!(status, 204, "stale proof delete");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(view["revision"], current, "stale proof writes nothing");

        // Another route active: a foreign proof keeps it but
        // fences its activation revision.
        let (_, view) =
            save_consent(&client, &fx, Some(current.as_str().unwrap().to_string())).await;
        let rev_c = view["revision"].as_str().unwrap().to_string();
        assert_eq!(view["setting"]["deviceId"], fx.device_id);
        let proof = json!({"expectedRevision": rev_c, "nonce": uuid()});
        let (status, _) = consent_delete(&client, &fx, &fx.bot_id, proof).await;
        assert_eq!(status, 204, "foreign proof delete");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_ne!(view["revision"], rev_c, "activation fenced");
        assert_eq!(
            view["setting"]["deviceId"], fx.device_id,
            "route stays: {view}"
        );
    })
    .await;
}

/// Test 8: host validation through POST (W3): bad spellings
/// refused, case and blanks normalized.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_host_validation() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "8").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("www.example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;

        for bad in [
            "1.2.3.4",
            "0x7f.1",
            "localhost",
            "a.internal",
            "münchen.de",
            "example.com.",
        ] {
            let body = activation(None, &uuid(), &[bad]);
            let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body).await;
            assert_eq!(status, 400, "host {bad} refused: {status} {reply}");
            assert_eq!(reply["error"], "Invalid browser routing approval");
        }
        let many: Vec<String> = (0..21).map(|i| format!("h{i}.example.com")).collect();
        let refs: Vec<&str> = many.iter().map(String::as_str).collect();
        let body = activation(None, &uuid(), &refs);
        let (status, _) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 400, "21 hosts refused");

        let body = activation(None, &uuid(), &["  WWW.Example.COM "]);
        let (status, reply) = consent_post(&client, &fx, &fx.bot_id, body).await;
        assert_eq!(status, 204, "uppercase/blanks accepted: {status} {reply}");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert_eq!(
            view["setting"]["hosts"],
            json!(["www.example.com"]),
            "stored lowercased: {view}"
        );
    })
    .await;
}

/// Test 9: ticket refusals (T2, L1): tampered signature 401,
/// wrong kind 403 both ways, expired invitation 401, oversized
/// payload 401, missing ticket 401.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_ticket_refusals() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "9").await;
        let tickets = Tickets::new(&forward_secret(ENCRYPTION_KEY));
        let browser = tickets.browser(&BrowserEgressTicket {
            device_id: fx.device_id.clone(),
            hosts: vec!["example.com".to_string()],
            revision: uuid(),
            consent: rakazo_contracts::computers::BrowserEgressConsentProof {
                expected_revision: None,
                nonce: uuid(),
            },
            user_id: fx.user_id.clone(),
            space_id: fx.space_id.clone(),
            bot_id: fx.bot_id.clone(),
            run_id: "run_ticket9".to_string(),
            fence: 1,
        });
        let desktop = |expires_at_ms: i64| {
            tickets.desktop(&DesktopEgressTicket {
                id: uuid(),
                address: format!("http://{}", fx.addr),
                expires_at_ms,
            })
        };
        assert_eq!(browse_refused(fx.addr, "").await, 401, "empty ticket");

        let mut tampered = browser.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert_eq!(
            browse_refused(fx.addr, &tampered).await,
            401,
            "changed byte"
        );

        assert_eq!(
            browse_refused(fx.addr, &desktop(now_ms() + 60_000)).await,
            403,
            "desktop kind at browser path"
        );
        assert_eq!(
            join_refused(fx.addr, &browser).await,
            403,
            "browser kind at join path"
        );
        assert_eq!(
            join_refused(fx.addr, &desktop(now_ms() - 1_000)).await,
            401,
            "expired invitation"
        );

        let oversized = format!("{}.{}", "A".repeat(8000), "A".repeat(43));
        assert_eq!(
            browse_refused(fx.addr, &oversized).await,
            401,
            "oversized payload"
        );
    })
    .await;
}

/// Test 10: tunnel bytes both ways, unlisted host 403, the
/// invitation works once (410 on reuse), and the 33rd tunnel
/// of a run is 429 (L2, L5, L6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_tunnel_flow() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "10").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;
        let (_, reply) = consent_post(
            &client,
            &fx,
            &fx.bot_id,
            activation(None, &uuid(), &["example.com"]),
        )
        .await;
        assert_eq!(reply, Value::Null, "consent POST no body: {reply}");

        seed_run(&pool, &fx, "run_egress10", 1).await;
        let ticket = route_ticket(&pool, &fx, &fx.computers, "run_egress10", 1).await;

        let mut browser = open_browser(fx.addr, &ticket, "example.com").await;
        echo_check(&mut browser).await;
        assert_eq!(*fake.joins.lock().unwrap(), 1, "computer joined once");
        let invite_ticket = fake.invites.lock().unwrap()[0]["ticket"]
            .as_str()
            .unwrap()
            .to_string();

        // The invitation works once.
        let refused = dial_refused(
            fx.addr,
            "/api/devices/browser-egress/join",
            &[("authorization", format!("Bearer {invite_ticket}"))],
        )
        .await;
        assert_eq!(refused, 410, "reused invitation");

        // Unlisted host: 403 before upgrade.
        let refused = dial_refused(
            fx.addr,
            "/api/devices/browser-egress",
            &[
                ("authorization", format!("Bearer {ticket}")),
                ("x-rakazo-egress-host", "other.example.com".to_string()),
            ],
        )
        .await;
        assert_eq!(refused, 403, "unlisted host");

        // 32 tunnels stand (computer stops joining), the 33rd 429s.
        fake.join_invites.store(false, Ordering::SeqCst);
        seed_run(&pool, &fx, "run_egress10b", 1).await;
        let ticket2 = route_ticket(&pool, &fx, &fx.computers, "run_egress10b", 1).await;
        let mut held = Vec::new();
        for _ in 0..32 {
            held.push(open_browser(fx.addr, &ticket2, "example.com").await);
        }
        let refused = dial_refused(
            fx.addr,
            "/api/devices/browser-egress",
            &[
                ("authorization", format!("Bearer {ticket2}")),
                ("x-rakazo-egress-host", "example.com".to_string()),
            ],
        )
        .await;
        assert_eq!(refused, 429, "33rd tunnel");
        drop(held);
        drop(browser);
    })
    .await;
}

/// Seeds a run, mints its route, opens the browser tunnel and
/// proves it carries bytes (tests 11's starting point).
async fn open_echo_tunnel(
    pool: &PgPool,
    fx: &Fixture,
    computers: &PairedComputers,
    run_id: &str,
    browser_addr: std::net::SocketAddr,
) -> (String, WsStream) {
    seed_run(pool, fx, run_id, 3).await;
    let ticket = route_ticket(pool, fx, computers, run_id, 3).await;
    let mut browser = open_browser(browser_addr, &ticket, "example.com").await;
    echo_check(&mut browser).await;
    (run_id.to_string(), browser)
}

/// Test 11: an open tunnel ends when the run ends, the fence
/// changes, the route is cleared, a member joins, the computer
/// is unpaired, or 60 s pass without a good check (L3, L4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_tunnel_ends() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "11").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;
        let (status, _) = consent_post(
            &client,
            &fx,
            &fx.bot_id,
            activation(None, &uuid(), &["example.com"]),
        )
        .await;
        assert_eq!(status, 204, "consent saved");

        // (a) The run ends.
        let (run_id, mut browser) =
            open_echo_tunnel(&pool, &fx, &fx.computers, "run_egress11_a", fx.addr).await;
        sqlx::query(r#"UPDATE runs SET status = 'completed' WHERE id = $1"#)
            .bind(&run_id)
            .execute(&pool)
            .await
            .unwrap();
        publish(
            &pool,
            &fx.space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Runs,
        )
        .await;
        socket_ends(&mut browser).await;

        // (b) The fence changes.
        let (run_id, mut browser) =
            open_echo_tunnel(&pool, &fx, &fx.computers, "run_egress11_b", fx.addr).await;
        sqlx::query(r#"UPDATE runs SET "leaseFence" = 4 WHERE id = $1"#)
            .bind(&run_id)
            .execute(&pool)
            .await
            .unwrap();
        publish(
            &pool,
            &fx.space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Runs,
        )
        .await;
        socket_ends(&mut browser).await;

        // (c) The route is cleared through P2.
        let (_run_id, mut browser) =
            open_echo_tunnel(&pool, &fx, &fx.computers, "run_egress11_c", fx.addr).await;
        let (status, reply) = rpc(
            &client,
            &fx.base,
            &fx.cookie,
            "/rpc/bots/clearBrowserEgress",
            json!({"json": {"botId": fx.bot_id}}),
        )
        .await;
        assert_eq!(status, 200, "clearBrowserEgress: {reply}");
        socket_ends(&mut browser).await;
        // Restore the consent for the remaining cases.
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        let current = view["revision"].as_str().unwrap().to_string();
        let (status, reply) = consent_post(
            &client,
            &fx,
            &fx.bot_id,
            activation(Some(&current), &uuid(), &["example.com"]),
        )
        .await;
        assert_eq!(status, 204, "consent restored: {status} {reply}");

        // (d) A member joins the space.
        let other = signup(
            &client,
            &fx.base,
            &format!("egress-m11-{}@example.com", nonce()),
        )
        .await;
        let (_run_id, mut browser) =
            open_echo_tunnel(&pool, &fx, &fx.computers, "run_egress11_d", fx.addr).await;
        let _member_id = add_member(&pool, &fx, &other.user_id).await;
        let envelope = json!({
            "topic": format!("roster-space:{}", fx.space_id),
            "payload": "",
        })
        .to_string();
        sqlx::query("SELECT pg_notify('rakazo_events', $1)")
            .bind(&envelope)
            .execute(&pool)
            .await
            .unwrap();
        socket_ends(&mut browser).await;
        remove_member(&pool, &fx, &other.user_id).await;

        // (e) The computer is unpaired.
        let (_run_id, mut browser) =
            open_echo_tunnel(&pool, &fx, &fx.computers, "run_egress11_e", fx.addr).await;
        sqlx::query(r#"UPDATE user_devices SET "revokedAt" = now() WHERE id = $1"#)
            .bind(&fx.device_id)
            .execute(&pool)
            .await
            .unwrap();
        publish(
            &pool,
            &fx.space_id,
            rakazo_contracts::spaces::SpaceChangeKind::BrowserRouting,
        )
        .await;
        socket_ends(&mut browser).await;
        sqlx::query(r#"UPDATE user_devices SET "revokedAt" = NULL WHERE id = $1"#)
            .bind(&fx.device_id)
            .execute(&pool)
            .await
            .unwrap();

        // (f) 60 s pass without a good check (injected clock).
        let clock = ManualClock::new();
        let (_base2, addr2, computers2) =
            serve(&url, &pool, HTTPS_ORIGIN, Some(clock.clone())).await;
        let fake2 = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle2 = connect_fake(addr2, &fx.device_token, fake2).await;
        await_connected_at(&pool, &fx.device_id, addr2).await;
        let run_id = "run_egress11_f";
        seed_run(&pool, &fx, run_id, 3).await;
        let ticket = route_ticket(&pool, &fx, &computers2, run_id, 3).await;
        let mut browser = open_browser(addr2, &ticket, "example.com").await;
        echo_check(&mut browser).await;
        clock.advance(61_000);
        publish(
            &pool,
            &fx.space_id,
            rakazo_contracts::spaces::SpaceChangeKind::Runs,
        )
        .await;
        socket_ends(&mut browser).await;
    })
    .await;
}

/// Test 12: two API processes — the browser at one, the
/// computer connected at the other; the join forwards (L6).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_two_processes() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "12").await;
        let client = reqwest::Client::new();
        let (_base_b, addr_b, _computers_b) = serve(&url, &pool, HTTPS_ORIGIN, None).await;
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(addr_b, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, addr_b).await;

        // Consent at A: the desktop question forwards to B.
        let (status, reply) = consent_post(
            &client,
            &fx,
            &fx.bot_id,
            activation(None, &uuid(), &["example.com"]),
        )
        .await;
        assert_eq!(status, 204, "consent across processes: {status} {reply}");

        seed_run(&pool, &fx, "run_egress12", 1).await;
        let ticket = route_ticket(&pool, &fx, &fx.computers, "run_egress12", 1).await;
        let mut browser = open_browser(fx.addr, &ticket, "example.com").await;
        echo_check(&mut browser).await;
        assert!(
            *fake.joins.lock().unwrap() >= 1,
            "computer joined through the second process"
        );
    })
    .await;
}

/// Test 13: clearBrowserEgress by a non-owner member is the
/// 403 text (P2); an http web origin makes P1 unavailable and
/// POST 400 (W2).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_egress_clear_and_http_origin() {
    let url = test_url();
    pg_test_schema::with_schema(async |pool| {
        let fx = fixture(&url, &pool, "13").await;
        let client = reqwest::Client::new();
        let fake = FakeComputer::new(StatusAnswer::Hosts(vec![json!("example.com")]));
        let _handle = connect_fake(fx.addr, &fx.device_token, fake.clone()).await;
        await_connected_at(&pool, &fx.device_id, fx.addr).await;
        let (status, _) = consent_post(
            &client,
            &fx,
            &fx.bot_id,
            activation(None, &uuid(), &["example.com"]),
        )
        .await;
        assert_eq!(status, 204, "consent saved");

        // A space member who is not the owner cannot clear.
        let other = signup(
            &client,
            &fx.base,
            &format!("egress-m13-{}@example.com", nonce()),
        )
        .await;
        let _member_id = add_member(&pool, &fx, &other.user_id).await;
        let resp = client
            .post(format!("{}/rpc/bots/clearBrowserEgress", fx.base))
            .header("cookie", &other.cookie)
            .header("x-rakazo-space-id", &fx.space_id)
            .json(&json!({"json": {"botId": fx.bot_id}}))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403, "non-owner clear refused");
        let reply = resp.json::<Value>().await.unwrap();
        assert_eq!(
            err_field(&reply, "message"),
            Some("Only the bot owner can set browser routing."),
            "P2 text: {reply}"
        );
        remove_member(&pool, &fx, &other.user_id).await;

        // The owner clears: 200, and the stored value fences.
        let (status, reply) = rpc(
            &client,
            &fx.base,
            &fx.cookie,
            "/rpc/bots/clearBrowserEgress",
            json!({"json": {"botId": fx.bot_id}}),
        )
        .await;
        assert_eq!(status, 200, "owner clear: {reply}");
        let (_, view) = consent_get(&client, &fx, &fx.bot_id, &fx.device_token, &fx.cookie).await;
        assert!(view["setting"].is_null(), "cleared: {view}");
        assert!(view["revision"].as_str().is_some(), "fence written: {view}");

        // An http web origin: unavailable, and POST is 400.
        let (base_http, _addr_http, _computers_http) = serve(&url, &pool, HTTP_ORIGIN, None).await;
        let (status, reply) = p1(&client, &base_http, &fx.cookie, None, &fx.bot_id).await;
        assert_eq!(status, 200, "P1 over http: {reply}");
        assert_eq!(
            reply["json"]["available"], false,
            "P1 http unavailable: {reply}"
        );
        let res = client
            .post(format!("{base_http}{}", egress_path(&fx.bot_id)))
            .header("authorization", format!("Bearer {}", fx.device_token))
            .header("cookie", &fx.cookie)
            .json(&activation(None, &uuid(), &["example.com"]))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400, "POST over http refused");
        let reply = res.json::<Value>().await.unwrap();
        assert_eq!(reply["error"], "Browser routing requires HTTPS");
    })
    .await;
}
