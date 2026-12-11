//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/index.ts
//! Wave 1 skeleton — supervisor port pending (docs/04 Wave 5, :7091).
use tracing::info;
#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    info!(ts_source = "infra/sandboxes/supervisor/src", "rakazo-supervisor skeleton");
}
