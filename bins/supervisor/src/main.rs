//! TS source: ~/projects/rakazo/infra/sandboxes/supervisor/src/index.ts
//! Wave 5: Axum supervisor on SUPERVISOR_PORT (default 7091), bearer-token
//! auth, Docker or fake computer backend (see lib.rs).
#[tokio::main]
async fn main() {
    rakazo_logging::init_redaction();
    if let Err(error) = rakazo_supervisor::run().await {
        eprintln!("rakazo-supervisor: {error}");
        std::process::exit(1);
    }
}
