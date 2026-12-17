//! `rakazo_admin`: the operator program (OPS-3). All logic
//! lives in `rakazo_api::admin`; this binary only forwards
//! the process arguments.

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    rakazo_api::admin::run(argv).await
}
