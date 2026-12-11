//! TS source: ~/projects/rakazo/apps/cli/src/main.ts
//!
//! `rakazo` — hand work to bots from the terminal: `login` saves the
//! server and API key, `bots` lists them, `chat` prints a reply as it
//! arrives, and `task create|get|wait|send` delegate work with an
//! optional `--wait` to the settle. `--json` prints one machine-readable
//! object; a task that failed or was cancelled exits 1 so scripts see
//! the failure. `RAKAZO_URL` / `RAKAZO_API_KEY` override the saved login.

#![allow(async_fn_in_trait)]

mod client;
mod config;
mod sse;
mod wait;

use std::io::{IsTerminal, Write};

use clap::{Parser, Subcommand};

use client::{CliError, PublicTask, create_client};
use config::{ConfigEnv, load_config, save_config, strip_trailing_slashes};
use wait::{sleep_delay, wait_for};

const USAGE: &str = "Usage: rakazo <command>

  login [--url <server>] [--key <api key>]   Save the server and API key
  bots                                       List the bots you can use
  chat <bot> <message>                       Send a message and print the reply as it arrives
  task create <bot> <message> [--wait] [--callback <https url>]
  task get <task id>
  task wait <task id>                        Wait until the task finishes or asks something
  task send <task id> <message> [--wait]

<bot> is a bot's id or exact name. RAKAZO_URL and RAKAZO_API_KEY override saved login.
";

/// Hand work to bots from the terminal.
#[derive(Parser, Debug)]
#[command(name = "rakazo", version, about)]
struct Cli {
    /// Server URL (login only; the environment variable of the same
    /// name applies everywhere else).
    #[arg(long, global = true)]
    url: Option<String>,
    /// API key (login only).
    #[arg(long, global = true)]
    key: Option<String>,
    /// Wait until the task finishes or asks something.
    #[arg(long, global = true)]
    wait: bool,
    /// HTTPS callback URL told once a created task settles.
    #[arg(long, global = true)]
    callback: Option<String>,
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Save the server and API key.
    Login,
    /// List the bots you can use.
    Bots,
    /// Send a message and print the reply as it arrives.
    Chat {
        /// A bot's id or exact name.
        bot: String,
        /// The message to send.
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Delegate work as a task.
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
}

#[derive(Subcommand, Debug)]
enum TaskCommand {
    /// Create a task; `--wait` also waits for it to settle.
    Create {
        /// A bot's id or exact name.
        bot: String,
        /// What the bot should do.
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
    /// Print one task's current state.
    Get {
        /// The task id printed by `task create`.
        id: String,
    },
    /// Wait until the task finishes or asks something.
    Wait {
        /// The task id printed by `task create`.
        id: String,
    },
    /// Send a follow-up message to a task; `--wait` also waits.
    Send {
        /// The task id printed by `task create`.
        id: String,
        /// The message to send.
        #[arg(required = true, num_args = 1..)]
        message: Vec<String>,
    },
}

/// Print a task as TS `printTask`: `{id}  {status}`, then any output and
/// any question, each on its own blank-line-separated block; or the whole
/// task as indented JSON, with the callback secret re-attached when the
/// caller holds it.
fn print_task(task: &PublicTask, callback_secret: Option<&str>, json: bool) {
    if json {
        let mut value = serde_json::to_value(task).expect("a task serializes");
        if let Some(secret) = callback_secret {
            value["callback_secret"] = serde_json::json!(secret);
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&value).expect("a task serializes")
        );
        return;
    }
    println!("{}  {}", task.id, task.status);
    if !task.output.is_empty() {
        println!("\n{}", task.output);
    }
    if let Some(question) = task
        .question
        .as_deref()
        .filter(|question| !question.is_empty())
    {
        println!("\n{question}");
    }
}

/// Exit code for a finished command: a task that stopped without
/// finishing is a failure a script should see (TS `ended`).
fn exit_code(task: &PublicTask) -> i32 {
    if task.ended_badly() { 1 } else { 0 }
}

/// Read one line; with `hidden`, what is typed is not echoed, as for a
/// password (TS `ask`). Echo suppression is best-effort on Unix TTYs.
async fn ask(question: &str, hidden: bool) -> Result<String, CliError> {
    print!("{question}");
    std::io::stdout().flush().ok();
    let suppress = hidden && std::io::stdin().is_terminal();
    #[cfg(unix)]
    if suppress {
        set_echo(false);
    }
    let mut line = String::new();
    let read = std::io::stdin().read_line(&mut line);
    #[cfg(unix)]
    if suppress {
        set_echo(true);
        println!();
    }
    read?;
    Ok(line.trim().to_string())
}

#[cfg(unix)]
fn set_echo(on: bool) {
    // SAFETY: tcgetattr/tcsetattr on stdin with a valid termios pointer;
    // failure (not a tty) leaves the terminal alone.
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(libc::STDIN_FILENO, &mut termios) == 0 {
            if on {
                termios.c_lflag |= libc::ECHO;
            } else {
                termios.c_lflag &= !libc::ECHO;
            }
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &termios);
        }
    }
}

async fn run(cli: Cli) -> Result<i32, CliError> {
    let Some(command) = cli.command else {
        print!("{USAGE}");
        return Ok(1);
    };

    if matches!(command, Command::Login) {
        let url = match &cli.url {
            Some(url) => url.clone(),
            None => ask("Rakazo URL: ", false).await?,
        };
        let key = match &cli.key {
            Some(key) => key.clone(),
            None => ask("API key: ", true).await?,
        };
        if url.is_empty() || key.is_empty() {
            return Err(CliError::message("Both a URL and an API key are needed"));
        }
        let config = config::CliConfig {
            url: strip_trailing_slashes(&url),
            key,
        };
        // Prove the login against the server before saving it (TS order).
        let client = create_client(&config)?;
        let bots = client.bots().await?;
        let file = save_config(&config, &ConfigEnv::from_process_env())?;
        println!(
            "Saved to {}. {} bot{} available.",
            file.display(),
            bots.len(),
            if bots.len() == 1 { "" } else { "s" }
        );
        return Ok(0);
    }

    let config = load_config(&ConfigEnv::from_process_env())?.ok_or_else(|| {
        CliError::message("Run `rakazo login` or set RAKAZO_URL and RAKAZO_API_KEY")
    })?;
    let client = create_client(&config)?;

    match command {
        Command::Login => unreachable!("login handled above"),
        Command::Bots => {
            let bots = client.bots().await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&bots).expect("bots serialize")
                );
            } else {
                for bot in &bots {
                    println!("{}  ({})  {}", bot.name, bot.owned_by, bot.id);
                }
            }
            Ok(0)
        }
        Command::Chat { bot, message } => {
            let mut json_reply = String::new();
            client
                .chat(&bot, &message.join(" "), &mut |text: &str| {
                    if cli.json {
                        json_reply.push_str(text);
                    } else {
                        print!("{text}");
                        std::io::stdout().flush().ok();
                    }
                })
                .await?;
            if cli.json {
                println!("{}", serde_json::json!({ "reply": json_reply }));
            } else {
                println!();
            }
            Ok(0)
        }
        Command::Task { command } => match command {
            TaskCommand::Create { bot, message } => {
                let created = client
                    .create_task(&bot, &message.join(" "), cli.callback.as_deref())
                    .await?;
                let secret = created.callback_secret.clone();
                // The secret is only ever sent now, so it is printed
                // whatever else is asked for (but not into JSON output,
                // where it rides inside the task object instead).
                if let Some(secret) = &secret
                    && !cli.json
                {
                    println!("Callback secret: {secret}");
                }
                let task = if cli.wait {
                    wait_for(&client, created.task, sleep_delay).await?
                } else {
                    created.task
                };
                print_task(&task, secret.as_deref(), cli.json);
                Ok(exit_code(&task))
            }
            TaskCommand::Get { id } => {
                let task = client.task(&id).await?;
                print_task(&task, None, cli.json);
                Ok(exit_code(&task))
            }
            TaskCommand::Wait { id } => {
                let task = wait_for(&client, client.task(&id).await?, sleep_delay).await?;
                print_task(&task, None, cli.json);
                Ok(exit_code(&task))
            }
            TaskCommand::Send { id, message } => {
                let sent = client.send_to_task(&id, &message.join(" ")).await?;
                let task = if cli.wait {
                    wait_for(&client, sent, sleep_delay).await?
                } else {
                    sent
                };
                print_task(&task, None, cli.json);
                Ok(exit_code(&task))
            }
        },
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = match run(cli).await {
        Ok(code) => code,
        Err(error) => {
            match &error {
                CliError::Api(api) => {
                    eprintln!("rakazo: {} ({})", api.message, api.status)
                }
                CliError::Message(_) => eprintln!("rakazo: {error}"),
            }
            1
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(std::iter::once("rakazo").chain(args.iter().copied()))
            .unwrap_or_else(|error| panic!("args {args:?} should parse: {error}"))
    }

    #[test]
    fn parses_bare_invocation_without_a_command() {
        assert!(parse(&[]).command.is_none());
    }

    #[test]
    fn parses_login_with_url_and_key_flags() {
        let cli = parse(&[
            "login",
            "--url",
            "https://rakazo.example.test",
            "--key",
            "rkz_1",
        ]);
        assert!(matches!(cli.command, Some(Command::Login)));
        assert_eq!(cli.url.as_deref(), Some("https://rakazo.example.test"));
        assert_eq!(cli.key.as_deref(), Some("rkz_1"));
    }

    #[test]
    fn parses_bots_with_json_flag_before_the_command() {
        let cli = parse(&["--json", "bots"]);
        assert!(cli.json);
        assert!(matches!(cli.command, Some(Command::Bots)));
    }

    #[test]
    fn parses_chat_bot_and_words() {
        let cli = parse(&["chat", "Scout", "summarize", "this", "please"]);
        match cli.command {
            Some(Command::Chat { bot, message }) => {
                assert_eq!(bot, "Scout");
                assert_eq!(message, ["summarize", "this", "please"]);
            }
            other => panic!("expected chat, got {other:?}"),
        }
    }

    #[test]
    fn parses_task_create_with_wait_and_callback() {
        let cli = parse(&[
            "task",
            "create",
            "--wait",
            "--callback",
            "https://cb.example.test/hook",
            "Scout",
            "compare",
            "vendors",
        ]);
        assert!(cli.wait);
        assert_eq!(
            cli.callback.as_deref(),
            Some("https://cb.example.test/hook")
        );
        match cli.command {
            Some(Command::Task {
                command: TaskCommand::Create { bot, message },
            }) => {
                assert_eq!(bot, "Scout");
                assert_eq!(message, ["compare", "vendors"]);
            }
            other => panic!("expected task create, got {other:?}"),
        }
    }

    #[test]
    fn parses_task_get_wait_and_send() {
        let got = parse(&["task", "get", "task_1"]);
        match got.command {
            Some(Command::Task {
                command: TaskCommand::Get { id },
            }) => assert_eq!(id, "task_1"),
            other => panic!("expected task get, got {other:?}"),
        }
        let waited = parse(&["task", "wait", "task_1", "--json"]);
        assert!(waited.json);
        match waited.command {
            Some(Command::Task {
                command: TaskCommand::Wait { id },
            }) => assert_eq!(id, "task_1"),
            other => panic!("expected task wait, got {other:?}"),
        }
        let sent = parse(&["task", "send", "task_1", "include", "pricing", "--wait"]);
        assert!(sent.wait);
        match sent.command {
            Some(Command::Task {
                command: TaskCommand::Send { id, message },
            }) => {
                assert_eq!(id, "task_1");
                assert_eq!(message, ["include", "pricing"]);
            }
            other => panic!("expected task send, got {other:?}"),
        }
    }

    #[test]
    fn rejects_chat_without_a_message() {
        assert!(Cli::try_parse_from(["rakazo", "chat", "Scout"]).is_err());
        assert!(Cli::try_parse_from(["rakazo", "task", "create", "Scout"]).is_err());
    }
}
