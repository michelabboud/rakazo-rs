//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/index.ts
//! (startup: resolve limits before binding, SUPERVISOR_PORT/SUPERVISOR_HOST,
//! graceful SIGTERM/SIGINT shutdown)
//!
//! Rakazo sandbox supervisor (:7091): spawns and drives per-bot computer
//! containers behind a bearer token. The Docker backend is used when a
//! Docker socket/host is reachable; otherwise the in-memory fake backend
//! serves local development and tests.

pub mod backend;
pub mod config;
pub mod desktop;
pub mod docker;
pub mod egress;
pub mod routes;
pub mod screen_logic;
pub mod spec;

use std::path::Path;
use std::sync::Arc;

use backend::ComputerBackend;
use config::{SupervisorConfig, resolve_docker_socket_path};
use docker::DockerBackend;
use routes::AppState;
use tracing::info;

/// Pick the backend: Docker when a socket/host is present, fake otherwise.
/// The Docker backend carries the resolved screen settings (TS context.ts:
/// screen network mode, screen host, team screen limit, loopback control).
fn select_backend(config: &SupervisorConfig) -> Result<Arc<dyn ComputerBackend>, String> {
    let env = |name: &str| std::env::var(name).ok();
    let with_config = |backend: DockerBackend| {
        backend.with_screen_config(
            config.spec.screen_network_mode,
            config.spec.screen_host.clone(),
            config.spec.team_screen_limit,
            config.control_via_loopback,
        )
    };
    if let Some(host) = env("DOCKER_HOST") {
        if let Some(path) = host.strip_prefix("unix://") {
            if Path::new(path).exists() {
                info!(docker_socket = %path, "using Docker backend");
                return Ok(Arc::new(with_config(
                    DockerBackend::connect(Some(path)).map_err(|e| e.to_string())?,
                )));
            }
        } else {
            info!(docker_host = %host, "using Docker backend");
            return Ok(Arc::new(with_config(
                DockerBackend::connect_http(&host).map_err(|e| e.to_string())?,
            )));
        }
    }
    let socket = resolve_docker_socket_path(
        &env,
        std::env::consts::OS,
        env("HOME").as_deref(),
        &|p: &str| Path::new(p).exists(),
    );
    match socket {
        Some(path) if Path::new(&path).exists() => {
            info!(docker_socket = %path, "using Docker backend");
            Ok(Arc::new(with_config(
                DockerBackend::connect(Some(&path)).map_err(|e| e.to_string())?,
            )))
        }
        _ => {
            info!("no Docker socket found; using in-memory fake backend");
            Ok(Arc::new(backend::FakeBackend::new()))
        }
    }
}

/// Build the supervisor app state from the process environment and serve it
/// until SIGTERM/SIGINT (TS `startSupervisor`).
pub async fn run() -> Result<(), String> {
    let config = SupervisorConfig::from_process_env()?;
    // TS resolves the resource ceilings before binding the port so a
    // malformed RAKAZO_COMPUTER_* value fails startup naming the variable;
    // from_process_env already parsed them into config.spec.
    let backend = select_backend(&config)?;
    let app = routes::router(AppState {
        config: config.clone(),
        backend,
    });
    let addr = format!("{}:{}", config.host, config.port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("bind {addr}: {e}"))?;
    info!(http_host = %config.host, http_port = config.port, "supervisor listening");
    let shutdown = async {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    };
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .map_err(|e| format!("serve: {e}"))
}
