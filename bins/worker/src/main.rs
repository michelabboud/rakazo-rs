//! TS source: ~/projects/rakazo/apps/worker/src/index.ts
//! Wave 1 skeleton — job host port pending (docs/04 Wave 5).
use tracing::info;
#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    info!(ts_source = "apps/worker/src/index.ts", "rakazo-worker skeleton");
}
