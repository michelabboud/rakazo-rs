//! TS source: ~/projects/rakazo/apps/cli/src/main.ts
//! Wave 1 skeleton — CLI port pending (docs/04 Wave 7).
use clap::Parser;
/// Hand work to bots from the terminal.
#[derive(Parser, Debug)]
#[command(name = "rakazo", version, about = "Rakazo CLI (skeleton)")]
struct Cli {
    /// Prompt to submit (skeleton: echoed only).
    prompt: Option<String>,
}
#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    tracing::info!(ts_source = "apps/cli/src/main.ts", prompt = ?cli.prompt, "rakazo-cli skeleton");
}
