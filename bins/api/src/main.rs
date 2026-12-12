//! TS sources: ~/projects/rakazo/apps/api/src/index.ts (boot + listen) and
//! app.ts (`createApp`). Binds `API_HOST`/`API_PORT` (default 127.0.0.1:3100,
//! env.ts) and serves the Axum app from `app.rs`.
//! TODO(wave-5+): TS's connection tracking, run drain and dual ingress
//! listener; graceful shutdown here is plain Axum drain on SIGINT/SIGTERM.

use rakazo_api::{app, env::AppEnv};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let env = AppEnv::from_process();
    let addr = env.socket_addr();
    let state = app::AppState::new(env.database_url.clone());
    let application = app::live_router(state);

    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(%addr, error = %err, "api bind failed");
            std::process::exit(1);
        }
    };
    info!(%addr, "rakazo-api listening");
    let server = axum::serve(listener, application).with_graceful_shutdown(async {
        let _ = tokio::signal::ctrl_c().await;
        warn!("shutdown signal received");
    });
    if let Err(err) = server.await {
        tracing::error!(error = %err, "api server error");
        std::process::exit(1);
    }
}
