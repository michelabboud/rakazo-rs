//! TS sources:
//! - ~/projects/rakazo/infra/updater/src/index.ts (`startUpdater`)
//! - ~/projects/rakazo/infra/updater/src/schedule.ts (`startUpdateSchedule`)
//!
//! Rakazo updater sidecar (port 7092): plans and applies Compose updates
//! against `RAKAZO_DEPLOY_DIR`, flips the `current` release symlink, and
//! answers `/health /state /plan /apply /rollback` behind
//! `RAKAZO_UPDATER_TOKEN`.
//!
//! Runtime verification lives in `runtime_state` (runtime-state.ts):
//! manual plan/apply/rollback verify the supervisor's computer image,
//! and scheduled applies verify the running fleet against published
//! releases before touching anything. Image pruning stays deferred.

#[allow(dead_code)]
mod build_plan;
mod compose;
mod config;
mod engine;
mod envfile;
mod errors;
mod http;
mod releases;
mod runner;
mod runtime_state;
mod secrets;
#[cfg(test)]
mod test_support;
mod validation;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use config::resolve_updater_config;
use engine::{Engine, apply_stable_update};
use runner::{HostCommandRunner, SharedRunner};
use tracing::info;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();

    let env: BTreeMap<String, String> = std::env::vars_os()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect();
    let config = match resolve_updater_config(&env) {
        Ok(config) => config,
        Err(error) => {
            // A rejected startup prints the reason and exits non-zero,
            // matching the TS sidecar's unhandled startup rejection.
            eprintln!("{error}");
            std::process::exit(1);
        }
    };
    if let Some(reason) = &config.auto_update_disabled_reason {
        tracing::warn!("{reason}");
    }

    let engine = Arc::new(Engine::new(
        config,
        Arc::new(HostCommandRunner) as SharedRunner,
    ));

    // Scheduled checks: a restart waits a full interval, and a long-running
    // update never overlaps the next check (schedule.ts semantics).
    let schedule_handle = if engine.config().auto_update_interval_ms > 0 {
        let interval = Duration::from_millis(engine.config().auto_update_interval_ms);
        let scheduled_engine = Arc::clone(&engine);
        Some(tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                match apply_stable_update(&scheduled_engine).await {
                    Ok(()) => info!("scheduled stable update check completed"),
                    Err(error) => {
                        tracing::error!(error = %error, "scheduled stable update failed")
                    }
                }
            }
        }))
    } else {
        None
    };

    let app = http::build_router(Arc::clone(&engine));
    let address = format!("{}:{}", engine.config().host, engine.config().port);
    let listener = match tokio::net::TcpListener::bind(&address).await {
        Ok(listener) => listener,
        Err(error) => {
            eprintln!("Could not bind the updater to {address}: {error}");
            std::process::exit(1);
        }
    };
    info!(
        http_host = engine.config().host.as_str(),
        http_port = engine.config().port,
        updater_deploy_dir = engine.config().deploy_dir.display().to_string().as_str(),
        "updater listening"
    );

    let shutdown_engine = Arc::clone(&engine);
    let graceful = async move {
        wait_for_shutdown_signal().await;
        shutdown_engine.wait_for_active_run().await;
    };
    if let Err(error) = axum::serve(listener, app)
        .with_graceful_shutdown(graceful)
        .await
    {
        eprintln!("Updater server failed: {error}");
        std::process::exit(1);
    }
    if let Some(handle) = schedule_handle {
        handle.abort();
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
