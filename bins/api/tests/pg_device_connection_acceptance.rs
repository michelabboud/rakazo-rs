//! ACC-14 gated PG acceptance over real WebSockets: the live
//! connection of a paired computer (connect, replace, revoke,
//! heartbeat, shutdown) and forwarding between two in-process
//! API processes plus a worker-style client. Test 14 (address
//! rules) lives in the adapters forward unit tests; the
//! revoked-during-record close (C6) in the hub unit tests.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;

use rakazo_adapters::paired_computer::client::{ClientError, PairedComputers};
use rakazo_adapters::paired_computer::forward::forward_secret;
use rakazo_adapters::paired_computer::hub::DeviceHub;
use rakazo_adapters::paired_computer::protocol::HostComputerRequest;
use rakazo_db::device_connections::PgDeviceStore;

#[path = "../src/pg_test_schema.rs"]
mod pg_test_schema;

const SECRET: &str = "pg-device-connection-secret!";
const ENCRYPTION_KEY: &str = "test-encryption-key-for-device-tests";
const BASE_ENV: &[(&str, &str)] = &[
    ("RAKAZO_STORE", "postgres"),
    ("NODE_ENV", "test"),
    ("BETTER_AUTH_SECRET", SECRET),
    ("ENCRYPTION_KEY", ENCRYPTION_KEY),
];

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

fn forward_http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

/// One API process on this database: its own hub at its own
/// loopback address, serving the live router.
async fn serve_with_hub(
    url: &str,
    pool: &PgPool,
    ping: Duration,
) -> (
    String,
    std::net::SocketAddr,
    Arc<DeviceHub>,
    Arc<PairedComputers>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> =
        Arc::new(PgDeviceStore::new(pool.clone()));
    let hub = DeviceHub::new(store.clone(), format!("http://{addr}"), ping);
    let computers = Arc::new(PairedComputers::new(
        store,
        Some(hub.clone()),
        ENCRYPTION_KEY,
        forward_http(),
    ));
    let state = rakazo_api::app::AppState {
        database_url: Some(url.to_owned()),
        pool: Some(pool.clone()),
        device_hub: Some(hub.clone()),
        paired_computers: Some(computers.clone()),
    };
    tokio::spawn(async move {
        axum::serve(listener, rakazo_api::app::live_router(state))
            .await
            .unwrap();
    });
    (format!("http://{addr}"), addr, hub, computers)
}

/// A worker-style client: store and forwarder, no hub.
fn worker_client(pool: &PgPool) -> Arc<PairedComputers> {
    let store: Arc<dyn rakazo_adapters::paired_computer::hub::DeviceStore> =
        Arc::new(PgDeviceStore::new(pool.clone()));
    Arc::new(PairedComputers::new(
        store,
        None,
        ENCRYPTION_KEY,
        forward_http(),
    ))
}

struct Account {
    user_id: String,
    cookie: String,
}

async fn signup(client: &reqwest::Client, base: &str, email: &str) -> Account {
    let res = client
        .post(format!("{base}/api/auth/sign-up/email"))
        .json(
            &json!({ "email": email, "password": "correct horse battery", "name": "Device User" }),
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

async fn sign_out(client: &reqwest::Client, base: &str, cookie: &str) {
    let res = client
        .post(format!("{base}/api/auth/sign-out"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "sign-out over PG");
}

async fn connection_row(pool: &PgPool, device_id: &str) -> Option<(String, String)> {
    sqlx::query_as(
        r#"SELECT "connectionId", address FROM user_device_connections WHERE "deviceId" = $1"#,
    )
    .bind(device_id)
    .fetch_optional(pool)
    .await
    .unwrap()
}

async fn until(label: &str, mut check: impl FnMut() -> bool) {
    for _ in 0..600 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("timed out waiting for {label}");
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

type WsStream = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// Connects a WebSocket, returning the handshake refusal (status
/// plus headers) when the server will not upgrade.
async fn ws_connect(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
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
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let request = request.body(()).unwrap();
    match tokio_tungstenite::client_async(request, stream).await {
        Ok((socket, _response)) => Ok(socket),
        Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
            let status = response.status().as_u16();
            let headers = response
                .headers()
                .iter()
                .map(|(name, value)| {
                    (
                        name.as_str().to_string(),
                        value.to_str().unwrap_or("").to_string(),
                    )
                })
                .collect();
            Err((status, headers))
        }
        Err(error) => panic!("websocket dial failed: {error}"),
    }
}

/// The refusal of an upgrade that must not succeed.
async fn ws_refused(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
) -> (u16, Vec<(String, String)>) {
    match ws_connect(addr, path, token).await {
        Err(refusal) => refusal,
        Ok(_) => panic!("upgrade unexpectedly succeeded for {path}"),
    }
}

#[derive(Clone)]
enum Script {
    Values(Vec<Value>),
    FirstValuesThenHold(Vec<Value>),
    Hold,
    Flood { frames: usize, approx: usize },
}

#[derive(Clone, Default)]
struct ComputerLogs {
    seen: Arc<Mutex<Vec<Value>>>,
    closed: Arc<Mutex<Option<(u16, String)>>>,
}

async fn send_frame(socket: &mut WsStream, id: &str, frame: Value) {
    let message = json!({ "type": "frame", "id": id, "frame": frame });
    let _ = socket.send(Message::Text(message.to_string().into())).await;
}

async fn run_computer(mut socket: WsStream, script: Script, logs: ComputerLogs) {
    let mut answering = matches!(script, Script::Values(_) | Script::FirstValuesThenHold(_));
    loop {
        match socket.next().await {
            Some(Ok(Message::Text(text))) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                logs.seen.lock().unwrap().push(value.clone());
                if value["type"] != "request" {
                    continue;
                }
                let id = value["id"].as_str().unwrap_or("").to_string();
                match &script {
                    Script::Values(values) | Script::FirstValuesThenHold(values) if answering => {
                        answering = false;
                        for item in values {
                            send_frame(&mut socket, &id, json!({ "value": item })).await;
                        }
                        send_frame(&mut socket, &id, json!({ "done": true })).await;
                    }
                    Script::Flood { frames, approx } => {
                        let big = "x".repeat(*approx);
                        for _ in 0..*frames {
                            send_frame(&mut socket, &id, json!({ "value": big })).await;
                        }
                        send_frame(&mut socket, &id, json!({ "done": true })).await;
                    }
                    _ => {}
                }
            }
            Some(Ok(Message::Close(frame))) => {
                if let Some(frame) = frame {
                    *logs.closed.lock().unwrap() =
                        Some((frame.code.into(), frame.reason.to_string()));
                }
                break;
            }
            Some(Ok(_)) => {}
            _ => break,
        }
    }
}

fn request_json() -> HostComputerRequest {
    serde_json::from_str(r#"{"method":"provision","botId":"b1"}"#).unwrap()
}

async fn collect(
    computers: &PairedComputers,
    user_id: &str,
    device_id: Option<&str>,
) -> Result<Vec<Value>, ClientError> {
    let mut stream = computers
        .request(user_id, &request_json(), device_id)
        .await?;
    let mut values = Vec::new();
    while let Some(item) = tokio::time::timeout(Duration::from_secs(10), stream.next())
        .await
        .expect("stream item within deadline")
    {
        values.push(item?);
    }
    Ok(values)
}

fn seen_requests(logs: &ComputerLogs) -> Vec<Value> {
    logs.seen
        .lock()
        .unwrap()
        .iter()
        .filter(|v| v["type"] == "request")
        .cloned()
        .collect()
}

/// Test 1: connect writes the row, the list says connected and
/// bound, close removes the row (C5, C9).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_connect_list_and_close() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn1-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;

        let mut socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .expect("upgrade succeeds");
        until_db("connection row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;
        let (connection_id, address) = connection_row(&pool, &device_id).await.unwrap();
        assert!(!connection_id.is_empty());
        assert_eq!(address, format!("http://{addr}"));

        // Tie to this session's space, then the list says bound.
        let res = client
            .post(format!("{base}/api/devices/self/session"))
            .header("cookie", &account.cookie)
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204, "tie over PG");
        let res = client
            .get(format!("{base}/api/devices"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let list = res.json::<Value>().await.unwrap();
        let devices = list["devices"].as_array().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0]["connected"], true, "connected: {list}");
        assert_eq!(devices[0]["bound"], true, "bound: {list}");

        socket.send(Message::Close(None)).await.unwrap();
        drop(socket);
        until_db("connection row removed by connectionId", || async {
            connection_row(&pool, &device_id).await.is_none()
        })
        .await;
    })
    .await;
}

/// Test 2: credential refusals (C1, C2), the plain-GET 426, and
/// the other-path 404.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_refusals() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn2-{run}@example.com")).await;

        let (status, headers) =
            ws_refused(addr, "/api/devices/connect", Some(&"0".repeat(64))).await;
        assert_eq!(status, 401);
        assert!(
            headers
                .iter()
                .all(|(name, _)| name != "x-rakazo-device-revoked"),
            "no reason header for an unknown token: {headers:?}"
        );

        // Owner-revoked (revokedBy is the user): 401, no header.
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204, "owner revoke over PG");
        let (status, headers) = ws_refused(addr, "/api/devices/connect", Some(&token)).await;
        assert_eq!(status, 401);
        assert!(
            headers
                .iter()
                .all(|(name, _)| name != "x-rakazo-device-revoked")
        );

        // Sign-in ended: 401 with the session-ended header.
        let other = signup(&client, &base, &format!("conn2b-{run}@example.com")).await;
        let (_other_device, other_token) = pair_ok(&client, &base, &other.cookie, "Mac").await;
        sign_out(&client, &base, &other.cookie).await;
        let (status, headers) = ws_refused(addr, "/api/devices/connect", Some(&other_token)).await;
        assert_eq!(status, 401);
        assert!(
            headers
                .iter()
                .any(|(name, value)| name == "x-rakazo-device-revoked" && value == "session-ended"),
            "session-ended header: {headers:?}"
        );

        // Any other path: 404. Plain GET on the path: 426.
        let (status, _) = ws_refused(addr, "/api/devices/nope", Some(&token)).await;
        assert_eq!(status, 404);
        let res = client
            .get(format!("{base}/api/devices/connect"))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 426);
        let body = res.json::<Value>().await.unwrap();
        assert_eq!(body["error"], "Upgrade required");
    })
    .await;
}

/// Test 3: a second connection replaces the first (4000), and
/// the first one's late end keeps the second's row (C4, C9).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_replacement() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn3-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;

        let mut first = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        until_db("first row", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;
        let (first_conn, _) = connection_row(&pool, &device_id).await.unwrap();

        let _second = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        // The first socket is closed with 4000 Replaced.
        let mut close_seen: Option<(u16, String)> = None;
        while let Some(item) = tokio::time::timeout(Duration::from_secs(5), first.next())
            .await
            .expect("replacement close within deadline")
        {
            if let Ok(Message::Close(frame)) = item {
                close_seen = frame.map(|f| (f.code.into(), f.reason.to_string()));
                break;
            }
        }
        assert_eq!(close_seen, Some((4000, "Replaced".to_string())));

        let (second_conn, _) = connection_row(&pool, &device_id).await.unwrap();
        assert_ne!(second_conn, first_conn);
        drop(first);
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (still, _) = connection_row(&pool, &device_id).await.unwrap();
        assert_eq!(still, second_conn, "late end must not remove the new row");
    })
    .await;
}

/// Test 4: an owner revoke mid-request tells the computer,
/// closes it with 4001, and fails the request with the revoked
/// text (C8, Q6). The C6 half is pinned by the hub unit tests.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_revoke_mid_request() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn4-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(socket, Script::Hold, logs.clone()));
        until_db("connection row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;

        let user_id = account.user_id.clone();
        let request_task = tokio::spawn(async move {
            let stream = computers.request(&user_id, &request_json(), None).await;
            match stream {
                Ok(mut stream) => tokio::time::timeout(
                    Duration::from_secs(10),
                    futures_util::StreamExt::next(&mut stream),
                )
                .await
                .expect("request settles within deadline"),
                Err(error) => Some(Err(error)),
            }
        });
        until("computer saw the request", || {
            !seen_requests(&logs).is_empty()
        })
        .await;

        let res = client
            .delete(format!("{base}/api/devices/{device_id}"))
            .header("cookie", &account.cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204, "owner revoke over PG");

        let outcome = request_task.await.unwrap();
        match outcome {
            Some(Err(ClientError::Message(text))) => {
                assert_eq!(text, "This computer was disconnected from Rakazo.")
            }
            other => panic!("expected the revoked text, got {other:?}"),
        }
        until("computer told revoked", || {
            logs.seen
                .lock()
                .unwrap()
                .iter()
                .any(|v| v["type"] == "revoked")
        })
        .await;
        until("computer closed 4001", || {
            logs.closed.lock().unwrap().is_some()
        })
        .await;
        assert_eq!(
            logs.closed.lock().unwrap().clone(),
            Some((4001, "Revoked".to_string()))
        );
    })
    .await;
}

/// Test 5: two API processes on one database — a request at the
/// second reaches the computer at the first and streams two
/// values; unplugging mid-request fails with the disconnected
/// text and is never repeated (N4, I2, I4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_two_processes_forward() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base_a, addr_a, _hub_a, _comp_a) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let (_base_b, _addr_b, _hub_b, computers_b) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base_a, &format!("conn5-{run}@example.com")).await;
        let (_device_id, token) = pair_ok(&client, &base_a, &account.cookie, "Mac").await;
        let socket = ws_connect(addr_a, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        let computer = tokio::spawn(run_computer(
            socket,
            Script::FirstValuesThenHold(vec![json!(1), json!(2)]),
            logs.clone(),
        ));

        let values = collect(&computers_b, &account.user_id, None).await.unwrap();
        assert_eq!(values, vec![json!(1), json!(2)]);

        // Second request runs; unplug the computer mid-request.
        let user_id = account.user_id.clone();
        let second = tokio::spawn(async move {
            let stream = computers_b.request(&user_id, &request_json(), None).await;
            match stream {
                Ok(mut stream) => tokio::time::timeout(
                    Duration::from_secs(10),
                    futures_util::StreamExt::next(&mut stream),
                )
                .await
                .expect("second request settles within deadline"),
                Err(error) => Some(Err(error)),
            }
        });
        until("second request reached the computer", || {
            seen_requests(&logs).len() == 2
        })
        .await;
        computer.abort();
        match second.await.unwrap() {
            Some(Err(ClientError::Message(text))) => {
                assert_eq!(
                    text,
                    "Your computer disconnected. Check the result before retrying."
                )
            }
            other => panic!("expected disconnected text, got {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(seen_requests(&logs).len(), 2, "never repeated");
    })
    .await;
}

/// Test 6: a worker-style client without a hub forwards the
/// same way; a row with an old heartbeat is not connected
/// (N1, N3).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_worker_client_and_stale_row() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _comp) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn6-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let socket = ws_connect(addr, "/api/devices/connect", Some(&token)).await.unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(socket, Script::Values(vec![json!(3)]), logs));

        let worker = worker_client(&pool);
        let connected = worker.connected(&account.user_id, None).await.unwrap();
        assert_eq!(connected.unwrap().device_id, device_id);
        let values = collect(&worker, &account.user_id, None).await.unwrap();
        assert_eq!(values, vec![json!(3)]);

        sqlx::query(
            "UPDATE user_device_connections SET \"heartbeatAt\" = clock_timestamp() - make_interval(secs => 600) WHERE \"deviceId\" = $1",
        )
        .bind(&device_id)
        .execute(&pool)
        .await
        .unwrap();
        assert!(worker.connected(&account.user_id, None).await.unwrap().is_none());
        let error = collect(&worker, &account.user_id, None).await.unwrap_err();
        assert_eq!(
            error.message(),
            "Your computer is not connected. Open the Rakazo desktop app."
        );
    })
    .await;
}

/// Test 7: dropping the caller's stream sends cancel — also
/// through forwarding (Q5, I2).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_cancel_reaches_computer() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base_a, addr_a, _hub_a, computers_a) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let (_base_b, _addr_b, _hub_b, computers_b) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base_a, &format!("conn7-{run}@example.com")).await;
        let (_device_id, token) = pair_ok(&client, &base_a, &account.cookie, "Mac").await;
        let socket = ws_connect(addr_a, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(socket, Script::Hold, logs.clone()));

        // Direct.
        let stream = computers_a
            .request(&account.user_id, &request_json(), None)
            .await
            .unwrap();
        until("direct request seen", || !seen_requests(&logs).is_empty()).await;
        let direct_id = seen_requests(&logs)[0]["id"].as_str().unwrap().to_string();
        drop(stream);
        until("direct cancel seen", || {
            logs.seen
                .lock()
                .unwrap()
                .iter()
                .any(|v| v["type"] == "cancel" && v["id"] == direct_id)
        })
        .await;

        // Forwarded.
        let stream = computers_b
            .request(&account.user_id, &request_json(), None)
            .await
            .unwrap();
        until("forwarded request seen", || seen_requests(&logs).len() == 2).await;
        let forwarded_id = seen_requests(&logs)[1]["id"].as_str().unwrap().to_string();
        drop(stream);
        until("forwarded cancel seen", || {
            logs.seen
                .lock()
                .unwrap()
                .iter()
                .any(|v| v["type"] == "cancel" && v["id"] == forwarded_id)
        })
        .await;
    })
    .await;
}

/// Test 8: person B never reaches A's computer, with or without
/// its id (N1, Access).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_other_person_never_reaches() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let owner = signup(&client, &base, &format!("conn8-{run}@example.com")).await;
        let other = signup(&client, &base, &format!("conn8b-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &owner.cookie, "Mac").await;
        let socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(
            socket,
            Script::Values(vec![json!(1)]),
            logs.clone(),
        ));

        let error = collect(&computers, &other.user_id, Some(&device_id))
            .await
            .unwrap_err();
        assert_eq!(
            error.message(),
            "Your computer is not connected. Open the Rakazo desktop app."
        );
        let error = collect(&computers, &other.user_id, None).await.unwrap_err();
        assert_eq!(
            error.message(),
            "Your computer is not connected. Open the Rakazo desktop app."
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            seen_requests(&logs).is_empty(),
            "nothing reached the computer"
        );
    })
    .await;
}

/// Test 9: the internal routes (I1-I3): secret wall, size caps,
/// body shapes, not-held 409, disconnect 204/409.
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_internal_routes() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn9-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(socket, Script::Hold, logs.clone()));
        until_db("row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;
        let (connection_id, _) = connection_row(&pool, &device_id).await.unwrap();
        let secret = forward_secret(ENCRYPTION_KEY);
        let valid_body = json!({
            "deviceId": device_id,
            "userId": account.user_id,
            "connectionId": connection_id,
            "request": { "method": "provision", "botId": "b1" },
        });

        // No secret: 401 with the JSON word.
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        assert_eq!(res.json::<Value>().await.unwrap()["error"], "Unauthorized");

        // The device bearer is not the forward secret: 401.
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .header("authorization", format!("Bearer {token}"))
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);

        // 13 MiB + 1: 413.
        let big = vec![b'x'; 13 * 1024 * 1024 + 1];
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .header("authorization", format!("Bearer {secret}"))
            .header("content-type", "application/json")
            .body(big)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 413);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Request too large"
        );

        // Unknown method: 400.
        let mut bad = valid_body.clone();
        bad["request"] = json!({ "method": "nope", "botId": "b1" });
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .header("authorization", format!("Bearer {secret}"))
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "Invalid request"
        );

        // Right shape, connection not held here: 409 empty.
        let mut unheld = valid_body.clone();
        unheld["connectionId"] = json!("00000000-0000-4000-8000-000000000000");
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .header("authorization", format!("Bearer {secret}"))
            .json(&unheld)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 409);
        assert_eq!(res.text().await.unwrap(), "");

        // Held: 200 NDJSON, and the computer saw the request.
        let res = client
            .post(format!("{base}/internal/user-devices/request"))
            .header("authorization", format!("Bearer {secret}"))
            .json(&valid_body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(res.headers()["content-type"], "application/x-ndjson");
        until("forwarded request seen by computer", || {
            !seen_requests(&logs).is_empty()
        })
        .await;
        drop(res);

        // Disconnect: unknown device 409, held device 204 and the
        // computer is told.
        let res = client
            .post(format!("{base}/internal/user-devices/disconnect"))
            .header("authorization", format!("Bearer {secret}"))
            .json(&json!({ "deviceId": "no-such-device" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 409);
        let res = client
            .post(format!("{base}/internal/user-devices/disconnect"))
            .header("authorization", format!("Bearer {secret}"))
            .json(&json!({ "deviceId": device_id }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 204);
        until("computer closed by internal disconnect", || {
            logs.closed.lock().unwrap().is_some()
        })
        .await;
    })
    .await;
}

/// Test 10: with two computers the first paired one is used;
/// naming the disconnected first one gives the offline text,
/// never the other computer (N1).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_first_paired_wins() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn10-{run}@example.com")).await;
        let (first_id, first_token) = pair_ok(&client, &base, &account.cookie, "First").await;
        // Pairing order is by createdAt; keep a visible gap.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (second_id, second_token) = pair_ok(&client, &base, &account.cookie, "Second").await;

        // Connect the second computer first.
        let second_socket = ws_connect(addr, "/api/devices/connect", Some(&second_token))
            .await
            .unwrap();
        let second_logs = ComputerLogs::default();
        tokio::spawn(run_computer(
            second_socket,
            Script::Values(vec![json!("second")]),
            second_logs.clone(),
        ));
        let first_socket = ws_connect(addr, "/api/devices/connect", Some(&first_token))
            .await
            .unwrap();
        let first_logs = ComputerLogs::default();
        tokio::spawn(run_computer(
            first_socket,
            Script::Values(vec![json!("first")]),
            first_logs.clone(),
        ));
        until_db("both rows written", || async {
            connection_row(&pool, &first_id).await.is_some()
                && connection_row(&pool, &second_id).await.is_some()
        })
        .await;

        let values = collect(&computers, &account.user_id, None).await.unwrap();
        assert_eq!(values, vec![json!("first")]);
        assert!(seen_requests(&second_logs).is_empty());

        // Disconnect the first; naming it now is offline, with no
        // fallback to the second computer.
        computers.disconnect(&first_id, None, false).await.unwrap();
        until_db("first row gone", || async {
            connection_row(&pool, &first_id).await.is_none()
        })
        .await;
        let error = collect(&computers, &account.user_id, Some(&first_id))
            .await
            .unwrap_err();
        assert_eq!(
            error.message(),
            "Your computer is not connected. Open the Rakazo desktop app."
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(seen_requests(&second_logs).is_empty());
    })
    .await;
}

/// Test 11: an oversize message ends the connection and the
/// server lives; binary garbage is ignored and the connection
/// still answers (C3). Unread frames past twice the largest
/// message fail the request as too large (Q4).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_oversize_garbage_and_too_large() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn11-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;

        let mut socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let oversize = "x".repeat(12 * 1024 * 1024 + 64 * 1024 + 1);
        socket.send(Message::Text(oversize.into())).await.unwrap();
        let mut ended = false;
        while let Some(item) = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("oversize ends the connection promptly")
        {
            match item {
                Ok(Message::Close(_)) => {
                    ended = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => {
                    ended = true;
                    break;
                }
            }
        }
        assert!(ended, "oversize message ends this connection");
        let res = client.get(format!("{base}/health")).send().await.unwrap();
        assert_eq!(res.status(), 200, "server lives on");

        // Binary garbage is ignored; the same connection still
        // answers requests afterwards.
        let mut socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        socket
            .send(Message::Binary(vec![0xff, 0xfe, 0x00, 0x01].into()))
            .await
            .unwrap();
        socket
            .send(Message::Text("not json at all".into()))
            .await
            .unwrap();
        let logs = ComputerLogs::default();
        tokio::spawn(run_computer(socket, Script::Values(vec![json!(5)]), logs));
        until_db("garbage-surviving row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;
        let values = collect(&computers, &account.user_id, None).await.unwrap();
        assert_eq!(values, vec![json!(5)]);
        let (values_conn, _) = connection_row(&pool, &device_id).await.unwrap();

        // Q4: flood past twice the largest message unread. The
        // flood socket replaces the values one; wait for its row.
        let socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        let flood_logs = ComputerLogs::default();
        tokio::spawn(run_computer(
            socket,
            Script::Flood {
                frames: 26,
                approx: 1024 * 1024,
            },
            flood_logs.clone(),
        ));
        until_db("flood row replaced", || async {
            connection_row(&pool, &device_id)
                .await
                .is_some_and(|(conn, _)| conn != values_conn)
        })
        .await;
        let mut stream = computers
            .request(&account.user_id, &request_json(), None)
            .await
            .unwrap();
        until("flood request seen", || {
            !seen_requests(&flood_logs).is_empty()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        let first = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("too-large settles within deadline");
        match first {
            Some(Err(ClientError::Message(text))) => {
                assert_eq!(text, "Response from your computer is too large")
            }
            other => panic!("expected the too-large text, got {other:?}"),
        }
    })
    .await;
}

/// Test 12: a connection that never answers a ping is ended at
/// the second beat (C7, short interval injected).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_missed_ping_ends() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, _hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_millis(60)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn12-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let mut socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        until_db("row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;
        // Never poll the socket: no pongs are answered.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut ended = false;
        while let Some(item) = tokio::time::timeout(Duration::from_secs(3), socket.next())
            .await
            .expect("dropped connection settles")
        {
            match item {
                Ok(Message::Close(_)) => {
                    ended = true;
                    break;
                }
                Ok(_) => continue,
                Err(_) => {
                    ended = true;
                    break;
                }
            }
        }
        assert!(ended, "missed ping ends the connection");
        until_db("row forgotten after the drop", || async {
            connection_row(&pool, &device_id).await.is_none()
        })
        .await;
    })
    .await;
}

/// Test 13: server stop closes sockets with 1001 and leaves no
/// row; new upgrades are refused 404 (C1, C8).
#[tokio::test]
#[ignore = "requires TEST_DATABASE_URL"]
async fn pg_conn_server_stop() {
    let url = test_url();
    // SAFETY: gated test owns the process env; set before routers build.
    unsafe { set_env(BASE_ENV) };
    pg_test_schema::with_schema(async |pool| {
        let (base, addr, hub, _computers) =
            serve_with_hub(&url, &pool, Duration::from_secs(3600)).await;
        let client = reqwest::Client::new();
        let run = nonce();
        let account = signup(&client, &base, &format!("conn13-{run}@example.com")).await;
        let (device_id, token) = pair_ok(&client, &base, &account.cookie, "Mac").await;
        let mut socket = ws_connect(addr, "/api/devices/connect", Some(&token))
            .await
            .unwrap();
        until_db("row written", || async {
            connection_row(&pool, &device_id).await.is_some()
        })
        .await;

        hub.close().await;
        let mut close_seen: Option<(u16, String)> = None;
        while let Some(item) = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("shutdown close within deadline")
        {
            if let Ok(Message::Close(frame)) = item {
                close_seen = frame.map(|f| (f.code.into(), f.reason.to_string()));
                break;
            }
        }
        assert_eq!(close_seen, Some((1001, "Server restarting".to_string())));
        assert!(
            connection_row(&pool, &device_id).await.is_none(),
            "no row left"
        );

        let (status, _) = ws_refused(addr, "/api/devices/connect", Some(&token)).await;
        assert_eq!(status, 404);
    })
    .await;
}
