//! TS source: ~/projects/rakazo/apps/api/src/app.ts
//! Wave 1 skeleton — Axum server port pending (docs/04 Wave 5).
use axum::{routing::get, Router};
use tracing::info;
#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    info!(ts_source = "apps/api/src/app.ts", "rakazo-api skeleton");
    let app = Router::new().route("/health", get(|| async { "ok" }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    axum::serve(listener, app).await.expect("serve");
}
