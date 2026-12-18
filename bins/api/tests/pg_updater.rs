#![allow(dead_code, clippy::too_many_arguments, clippy::redundant_closure)]

//! TOOL-60 acceptance: `updater.status|check|apply` in Postgres
//! mode — administrators only, checked before the sidecar is
//! called (TS `updater-routes.ts`), and the sidecar client
//! behavior of `updater-client.test.ts` end to end through a stub
//! sidecar. No database is touched: the PG dispatch reads no
//! tables, so the suite runs unignored.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tower::ServiceExt;

use rakazo_api::auth_guard::{ActorContext, ActorResolver, SignedInGuard};
use rakazo_api::rpc_updater_pg::{UpdaterPgState, router_with_guard};
use rakazo_api::updater_client::UpdaterClient;
use rakazo_contracts::ids::{Actor, Id};

const ADMIN_TOKEN: &str = "admin-token";
const MEMBER_TOKEN: &str = "member-token";
const SIDECAR_TOKEN: &str = "fake-updater-token-00000000000000000000";

fn actor(user: &str, email: &str) -> Actor {
    Actor {
        user_id: Id::new(user.to_owned()).unwrap(),
        space_id: Id::new("space_updater".to_owned()).unwrap(),
        email: email.to_owned(),
        is_deployment_owner: false,
    }
}

fn app(client: UpdaterClient) -> axum::Router {
    let mut tokens = HashMap::new();
    for (token, who) in [
        (
            ADMIN_TOKEN,
            actor("user_admin", "admin@example.test"),
        ),
        (
            MEMBER_TOKEN,
            actor("user_member", "member@example.test"),
        ),
    ] {
        tokens.insert(
            token.to_owned(),
            ActorContext {
                actor: who,
                session_id: Some("session_1".into()),
                space_paused: Some(false),
                user_labs: vec![],
                browser_session_cookie: None,
                native_session_id: None,
            },
        );
    }
    let guard = SignedInGuard::new(ActorResolver::static_map(tokens));
    router_with_guard(
        UpdaterPgState {
            client,
            admin_emails: vec!["admin@example.test".to_owned()],
        },
        guard,
    )
}

async fn post(app: &axum::Router, token: &str, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from("{}"))
        .expect("request builds");
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    let value = value.get("json").cloned().unwrap_or(value);
    (status, value)
}

// -- stub sidecar ----------------------------------------------------

#[derive(Clone, Debug)]
struct Recorded {
    method: String,
    path: String,
    auth: Option<String>,
    body: Value,
}

#[derive(Clone, Copy, PartialEq)]
enum Script {
    Supported,
    Unsupported,
    Refusing,
}

fn state_json(supported: bool) -> Value {
    let mut state = json!({
        "running": false,
        "currentTag": "sha-1111111111111111111111111111111111111111",
        "previousTag": "v0.17.0",
        "lastRun": null,
    });
    if supported {
        state["capabilities"] = json!({ "mainChannel": true, "asyncApply": true });
    }
    state
}

fn scripted_response(script: Script, path: &str) -> (u16, Value) {
    match script {
        Script::Supported => {
            if path == "/state" {
                (200, state_json(true))
            } else if path == "/plan" {
                (
                    200,
                    json!({
                        "upToDate": false,
                        "currentTag": "sha-1111111111111111111111111111111111111111",
                        "targetTag": "sha-2222222222222222222222222222222222222222",
                        "targetCommit": "2222222222222222222222222222222222222222",
                        "reason": "Official repository; pulls published images.",
                    }),
                )
            } else {
                (202, json!({ "started": true }))
            }
        }
        Script::Unsupported => (200, state_json(false)),
        Script::Refusing => {
            if path == "/state" {
                (200, state_json(true))
            } else {
                (400, json!({ "error": "An update is already running." }))
            }
        }
    }
}

async fn read_request(stream: &mut TcpStream) -> Option<(String, String, Option<String>, Value)> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            break end + 4;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.lines();
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_owned();
    let path = parts.next()?.to_owned();
    let mut auth = None;
    let mut content_length = 0usize;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("authorization") {
            auth = Some(value.trim().to_owned());
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    while buffer.len() < header_end + content_length {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    let body_bytes = &buffer[header_end..(header_end + content_length).min(buffer.len())];
    let body: Value = if body_bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(body_bytes).unwrap_or(Value::Null)
    };
    Some((method, path, auth, body))
}

async fn stub_sidecar(
    script: Script,
) -> (String, Arc<Mutex<Vec<Recorded>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stub");
    let port = listener.local_addr().expect("stub addr").port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let sink = recorded.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let sink = sink.clone();
            tokio::spawn(async move {
                let Some((method, path, auth, body)) = read_request(&mut stream).await else {
                    return;
                };
                sink.lock().expect("record lock").push(Recorded {
                    method,
                    path: path.clone(),
                    auth,
                    body,
                });
                let bare = path.split('?').next().unwrap_or(&path);
                let (code, payload) = scripted_response(script, bare);
                let text = payload.to_string();
                let response = format!(
                    "HTTP/1.1 {code} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{text}",
                    text.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            });
        }
    });
    (
        format!("http://127.0.0.1:{port}"),
        recorded,
        task,
    )
}

fn client_at(base: &str) -> UpdaterClient {
    UpdaterClient::with_endpoint(
        base,
        SIDECAR_TOKEN,
        Some("1111111111111111111111111111111111111111".to_owned()),
    )
}

fn official_body() -> Value {
    json!({
        "repoUrl": "https://github.com/elie222/rakazo",
        "branch": "main",
        "channel": "main",
    })
}

// -- cases -----------------------------------------------------------

#[tokio::test]
async fn unconfigured_reports_unavailable_and_refuses_check_apply() {
    let client = UpdaterClient::from_getters(&|_| None, Some("abc1234".to_owned()));
    let app = app(client);

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "available": false,
            "running": false,
            "currentTag": null,
            "previousTag": null,
            "revision": "abc1234",
            "lastRun": null,
        })
    );
    for uri in ["/rpc/updater/check", "/rpc/updater/apply"] {
        let (status, body) = post(&app, ADMIN_TOKEN, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(body["code"], "BAD_REQUEST", "{uri}");
        assert_eq!(body["message"], "Server updates are not enabled.", "{uri}");
    }
}

#[tokio::test]
async fn non_admin_is_refused_before_the_sidecar_is_called() {
    let (base, recorded, _stub) = stub_sidecar(Script::Supported).await;
    let app = app(client_at(&base));

    for uri in [
        "/rpc/updater/status",
        "/rpc/updater/check",
        "/rpc/updater/apply",
    ] {
        let (status, body) = post(&app, MEMBER_TOKEN, uri).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
        assert_eq!(body["message"], "Admins only", "{uri}");
    }
    assert!(
        recorded.lock().expect("record lock").is_empty(),
        "no sidecar call may happen before the admin check"
    );
}

#[tokio::test]
async fn admin_proxies_status_check_and_async_apply() {
    let (base, recorded, _stub) = stub_sidecar(Script::Supported).await;
    let app = app(client_at(&base));

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["available"], true);
    assert_eq!(body["running"], false);
    assert_eq!(
        body["currentTag"],
        "sha-1111111111111111111111111111111111111111"
    );
    assert_eq!(body["previousTag"], "v0.17.0");
    assert_eq!(
        body["revision"],
        "1111111111111111111111111111111111111111"
    );

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/check").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["upToDate"], false);
    assert_eq!(
        body["targetTag"],
        "sha-2222222222222222222222222222222222222222"
    );
    assert_eq!(
        body["targetCommit"],
        "2222222222222222222222222222222222222222"
    );

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/apply").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "started": true }));

    let calls = recorded.lock().expect("record lock").clone();
    let bearer = format!("Bearer {SIDECAR_TOKEN}");
    let expected: Vec<(&str, &str, Value)> = vec![
        ("GET", "/state", Value::Null),
        ("GET", "/state", Value::Null),
        ("POST", "/plan", official_body()),
        ("GET", "/state", Value::Null),
        ("POST", "/apply?async=1", official_body()),
    ];
    assert_eq!(calls.len(), expected.len(), "calls: {calls:?}");
    for (call, (method, path, body)) in calls.iter().zip(expected) {
        assert_eq!(call.method, method);
        assert_eq!(call.path, path);
        assert_eq!(call.auth.as_deref(), Some(bearer.as_str()));
        assert_eq!(call.body, body);
    }
}

#[tokio::test]
async fn older_sidecars_without_ui_capabilities_are_refused() {
    let (base, _recorded, _stub) = stub_sidecar(Script::Unsupported).await;
    let app = app(client_at(&base));

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["available"], false);

    for uri in ["/rpc/updater/check", "/rpc/updater/apply"] {
        let (status, body) = post(&app, ADMIN_TOKEN, uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        assert_eq!(
            body["message"],
            "Update the updater sidecar before using UI-triggered updates.",
            "{uri}"
        );
    }
}

#[tokio::test]
async fn sidecar_400_detail_maps_to_bad_request() {
    let (base, _recorded, _stub) = stub_sidecar(Script::Refusing).await;
    let app = app(client_at(&base));

    let (status, body) = post(&app, ADMIN_TOKEN, "/rpc/updater/apply").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["code"], "BAD_REQUEST");
    assert_eq!(body["message"], "An update is already running.");
}
