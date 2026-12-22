//! `rakazo_admin`, the operator program (OPS-3): full
//! database access for whoever can run a program on the
//! server with the API's settings; no listener, no role
//! check. Later packages add commands (OPS-4, OPS-5, OPS-7,
//! OPS-8, BIL-20, ORG-20, ACC-25) — one args-table row, one
//! match arm, one module. TS source:
//! `apps/api/src/cli/admin.ts` (P6/P7 wrapper) and
//! `cli/admin/commands.ts` (P1–P4).

pub mod access;
pub mod account;
pub mod args;
pub mod backfill;
pub mod cancel;
pub mod caps;
mod bot_email_policy;
mod bot_webhook_key;
pub mod account_delete;
pub mod refund;

use std::error::Error;
use std::io::Write;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::Value;
use sqlx::PgPool;

use rakazo_adapters::billing::{BillingProvider, StripeBillingProvider, billing_config_from_env};

use args::{Command, Invocation};

/// The system-transaction reason for operator work (TS
/// `runAsSystem("run an operator admin command", …)`).
pub(crate) const RUN_REASON: &str = "run an operator admin command";

/// Everything a command needs: the pool, the settings it
/// reads, and the secret material error text must never
/// carry (P4).
pub struct AdminContext {
    pub pool: PgPool,
    pub database_url: String,
    pub encryption_key: Option<String>,
    /// `INGRESS_PUBLIC_URL` (published inbound origin).
    pub inbound_origin: Option<String>,
    /// `API_URL`.
    pub api_url: Option<String>,
    /// The billing provider for the billing commands,
    /// when Stripe is configured (BIL-20
    /// `adminBillingProvider`: Stripe only, never the
    /// emulator). Tests set it directly.
    pub billing_provider: Option<Arc<dyn BillingProvider>>,
}

/// What a command reports: text for a person, JSON for a
/// program (P3).
pub struct AdminResult {
    pub text: String,
    pub json: Value,
}

/// A finished command. `then_error` is a failure that
/// happened after the result was already earned (the
/// webhook-key event): the result still prints, then the
/// text goes to stderr and the exit code is 1.
pub struct AdminOutcome {
    pub result: AdminResult,
    pub then_error: Option<String>,
}

/// A refusal (its text only, exit 1) or any other failure
/// (its sanitised chain, exit 1; P4).
pub enum AdminError {
    Refused(String),
    Other(String),
}

impl AdminError {
    /// The one-line stderr text (no trailing newline).
    pub fn redacted_text(&self) -> String {
        match self {
            AdminError::Refused(text) | AdminError::Other(text) => text.clone(),
        }
    }
}

impl AdminContext {
    /// Wrap an error as its sanitised chain (P4: no key, no
    /// connection string, no SQL values).
    pub fn other<E: Error + 'static>(&self, error: &E) -> AdminError {
        AdminError::Other(self.redact(&chain_text(error)))
    }

    pub fn redact(&self, text: &str) -> String {
        redact_secrets(text, &self.secrets())
    }

    fn secrets(&self) -> Vec<String> {
        let mut secrets = vec![self.database_url.clone()];
        if let Some(password) = url_password(&self.database_url) {
            secrets.push(password);
        }
        if let Some(key) = &self.encryption_key {
            secrets.push(key.clone());
        }
        secrets
    }
}

fn chain_text(error: &(dyn Error + 'static)) -> String {
    let mut parts = vec![error.to_string()];
    let mut source = error.source();
    while let Some(next) = source {
        parts.push(next.to_string());
        source = next.source();
    }
    parts.join(": ")
}

/// The password segment of a `scheme://user:password@host`
/// URL, for redaction only (never printed itself).
fn url_password(url: &str) -> Option<String> {
    let authority = url.split("://").nth(1)?;
    let userinfo = authority.split('@').next()?;
    let password = userinfo.split(':').nth(1)?;
    (!password.is_empty()).then(|| password.to_owned())
}

fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if !secret.is_empty() {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

struct Executed {
    stdout: String,
    stderr: String,
    code: u8,
}

impl Executed {
    fn fail(error: AdminError) -> Self {
        Executed {
            stdout: String::new(),
            stderr: format!("{}\n", error.redacted_text()),
            code: 1,
        }
    }
}

/// Entry point for the `rakazo_admin` binary: parse first
/// (usage errors exit 2 before settings or the database),
/// then race the command against SIGTERM (143) and Ctrl-C
/// (130) (P7). Stdout is one JSON line or the report text
/// (P3); logs and errors stay on stderr (P8, trap: a closed
/// pipe is success, never a panic).
pub async fn run(argv: Vec<String>) -> ExitCode {
    init_logging();
    let Some(invocation) = args::parse(&argv) else {
        write_stderr(&args::usage_text());
        return ExitCode::from(2);
    };
    tokio::select! {
        executed = execute(invocation) => {
            if !executed.stdout.is_empty() {
                write_stdout(&executed.stdout);
            }
            if !executed.stderr.is_empty() {
                write_stderr(&executed.stderr);
            }
            ExitCode::from(executed.code)
        }
        () = wait_sigterm() => ExitCode::from(143),
        () = wait_sigint() => ExitCode::from(130),
    }
}

async fn execute(invocation: Invocation) -> Executed {
    let Some(database_url) = crate::env::AppEnv::from_process().database_url else {
        return Executed::fail(AdminError::Other(
            "DATABASE_URL is not set".to_owned(),
        ));
    };
    let encryption_key = std::env::var("ENCRYPTION_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let pool = match sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        // Matches the API pool's acquire timeout (app.rs).
        .acquire_timeout(std::time::Duration::from_secs(10))
        .connect(&database_url)
        .await
    {
        Ok(pool) => pool,
        Err(error) => {
            let mut secrets = vec![database_url.clone()];
            if let Some(password) = url_password(&database_url) {
                secrets.push(password);
            }
            if let Some(key) = &encryption_key {
                secrets.push(key.clone());
            }
            return Executed::fail(AdminError::Other(redact_secrets(
                &chain_text(&error),
                &secrets,
            )));
        }
    };
    let billing_env = crate::billing_pg::provider::BillingProviderEnv::from_process();
    let billing_provider = match billing_config_from_env(
        billing_env.stripe_secret_key.as_deref(),
        billing_env.stripe_webhook_secret.as_deref(),
        billing_env.stripe_price_id.as_deref(),
    ) {
        Ok(Some(config)) => {
            Some(Arc::new(StripeBillingProvider::new(config)) as Arc<dyn BillingProvider>)
        }
        _ => None,
    };
    let ctx = AdminContext {
        pool: pool.clone(),
        database_url,
        encryption_key,
        inbound_origin: crate::rpc_bots2::pg_published_inbound_origin(),
        api_url: std::env::var("API_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .map(|value| value.trim().to_owned()),
        billing_provider,
    };
    let outcome = match &invocation.command {
        Command::BotEmailPolicy {
            action,
            email,
            value,
        } => {
            bot_email_policy::run(&ctx, *action, email, value.as_ref()).await
        }
        Command::BotWebhookKey { bot_id, rotate } => {
            bot_webhook_key::run(&ctx, bot_id, *rotate).await
        }
        Command::AccountDelete { email, confirm } => {
            account_delete::run(&ctx, email, *confirm).await
        }
        Command::CreditCapSet { email, cap_micros } => {
            caps::run_set(&ctx, email, *cap_micros).await
        }
        Command::CreditCapClear { email } => caps::run_clear(&ctx, email).await,
        Command::CreditCapStatus { email } => caps::run_status(&ctx, email).await,
        Command::ComputerAllowanceGrant {
            organization_id,
            extra_cents,
        } => caps::run_allowance_grant(&ctx, organization_id, *extra_cents).await,
        Command::ComputerAllowanceStatus { organization_id } => {
            caps::run_allowance_status(&ctx, organization_id).await
        }
        Command::AccessGrant {
            email,
            free_months,
            tier,
        } => access::run(&ctx, email, *free_months, *tier).await,
        Command::BillingCancel {
            email,
            organization_id,
            confirm,
        } => cancel::run(&ctx, email, organization_id.as_deref(), *confirm).await,
        Command::BillingRefund {
            email,
            invoice,
            full,
            confirm,
        } => refund::run(&ctx, email, invoice.as_deref(), *full, *confirm).await,
        Command::BillingAnalyticsBackfill { dry_run } => {
            backfill::run_analytics(&ctx, *dry_run).await
        }
        Command::BillingModelCreditRequeue {
            started_after,
            started_before,
            dry_run,
        } => backfill::run_requeue(&ctx, *started_after, *started_before, *dry_run).await,
    };
    pool.close().await;
    match outcome {
        Ok(outcome) => {
            let stdout = render(&outcome.result, invocation.json);
            match outcome.then_error {
                Some(text) => Executed {
                    stdout,
                    stderr: format!("{text}\n"),
                    code: 1,
                },
                None => Executed {
                    stdout,
                    stderr: String::new(),
                    code: 0,
                },
            }
        }
        Err(error) => Executed::fail(error),
    }
}

fn render(result: &AdminResult, json: bool) -> String {
    if json {
        format!(
            "{}\n",
            serde_json::to_string(&result.json).unwrap_or_default()
        )
    } else {
        format!("{}\n", result.text)
    }
}

fn write_stdout(text: &str) {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

fn write_stderr(text: &str) {
    let mut stderr = std::io::stderr().lock();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .try_init();
}

async fn wait_sigint() {
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(unix)]
async fn wait_sigterm() {
    match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        Ok(mut signal) => {
            signal.recv().await;
        }
        Err(_) => std::future::pending::<()>().await,
    }
}

#[cfg(not(unix))]
async fn wait_sigterm() {
    std::future::pending::<()>().await;
}
