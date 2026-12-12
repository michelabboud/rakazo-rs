//! E1 (docs/qa-comparison.md): dev boot seam.
//!
//! TS `pnpm dev` (scripts/dev.mjs) picks the first free port block
//! (web 5173 / api 3100 / supervisor 7091, step 10 x50) and boots the
//! stack. There is no Rust port-block chooser; the Rust binary boots
//! from env (`API_HOST`/`API_PORT`, bins/api/src/main.rs over
//! `env::AppEnv`). This drives that boot path at the deepest seam
//! available offline: resolve the bind address from env exactly as
//! `main` does, bind a real TCP listener there, serve the same
//! `live_router` the binary mounts, and answer real HTTP requests.
//! The free-port-block search and the web port have no Rust twin.

use std::time::Duration;

use rakazo_api::{app::AppState, env::AppEnv};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn http_get(addr: &str, path: &str) -> String {
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connect to booted api");
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.expect("read response");
    String::from_utf8_lossy(&raw).into_owned()
}

#[tokio::test]
async fn booted_api_answers_health_and_ready_on_env_port() {
    // Port 0 keeps the env-resolved host with an ephemeral port, the
    // same shape `main` binds (main.rs: TcpListener::bind(socket_addr)).
    let env = AppEnv::from_vars(|key| match key {
        "API_HOST" => Some("127.0.0.1".into()),
        "API_PORT" => Some("0".into()),
        _ => None,
    });
    assert_eq!(env.socket_addr().to_string(), "127.0.0.1:0");
    let listener = tokio::net::TcpListener::bind(env.socket_addr())
        .await
        .expect("bind env socket addr");
    let addr = listener.local_addr().expect("bound addr").to_string();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            rakazo_api::app::live_router(AppState::without_database()),
        )
        .with_graceful_shutdown(async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
        })
        .await
        .expect("serve");
    });

    let health = http_get(&addr, "/health").await;
    assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    assert!(health.contains(r#"{"ok":true}"#), "{health}");

    // Without a database the booted stack reports degraded /ready
    // instead of crashing (RUNBOOK: rakazo-api section).
    let ready = http_get(&addr, "/ready").await;
    assert!(ready.starts_with("HTTP/1.1 503"), "{ready}");
    assert!(ready.contains(r#""database":"unreachable""#), "{ready}");

    server.abort();
}

#[test]
fn dev_boot_defaults_match_ts_port_block_heads() {
    // TS scripts/dev.mjs DEFAULT_PORTS api head is 3100; supervisor
    // resolves its own 7091 default in bins/supervisor/src/config.rs
    // (`SUPERVISOR_PORT` default) and the updater 7092 likewise.
    assert_eq!(
        AppEnv::default().socket_addr().to_string(),
        "127.0.0.1:3100"
    );
    let overridden = AppEnv::from_vars(|key| match key {
        "API_PORT" => Some("3110".into()),
        _ => None,
    });
    assert_eq!(overridden.socket_addr().to_string(), "127.0.0.1:3110");
    // Unparseable port falls back to the default (env.rs from_vars).
    let garbage = AppEnv::from_vars(|key| match key {
        "API_PORT" => Some("notaport".into()),
        _ => None,
    });
    assert_eq!(garbage.api_port, 3100);
}
