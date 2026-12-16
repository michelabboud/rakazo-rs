//! `rakazo_migrate`: bring a database up to date (OPS-2 M1-M7).
//! TS source: ~/projects/rakazo/apps/api/src/cli/migrate-database.ts
//!
//! Without arguments: adopt a TS-made database or create a fresh one,
//! apply Rust's own steps, then create/update the runtime login and
//! register its bypass key — all as the role of
//! `DATABASE_MIGRATION_URL` (else `DATABASE_URL`). `--check` changes
//! nothing and prints what would run. Neither URL nor password nor
//! key is ever printed; driver errors are reduced to SQLSTATE.

use std::process::ExitCode;

use rakazo_db::adopt::{AdoptMode, adopt};
use rakazo_db::error::DbError;
use rakazo_db::migrate::migrate_with;
use rakazo_db::own_migrations::{ensure_current, shipped_migrations};
use rakazo_db::pool::{DatabaseUrls, SINGLE_DATABASE_URL_WARNING};
use rakazo_db::runtime_role::{RUNTIME_ROLE, provision_runtime_role};

const USAGE: &str = "Usage: rakazo_migrate [--check]";

#[tokio::main]
async fn main() -> ExitCode {
    let check = match std::env::args().skip(1).collect::<Vec<String>>().as_slice() {
        [] => false,
        [arg] if arg == "--check" => true,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(check).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

async fn run(check: bool) -> Result<(), String> {
    let urls = DatabaseUrls::from_env().map_err(|e| failure_text(&e))?;
    let pool = urls
        .migration_pool(None)
        .await
        .map_err(|e| failure_text(&e))?;

    if check {
        // M7: adoption refused is the only failure; nothing changes.
        adopt(&pool, AdoptMode::Check)
            .await
            .map_err(|e| failure_text(&e))?;
        let currency = ensure_current(&pool).await.map_err(|e| failure_text(&e))?;
        if currency.missing.is_empty() {
            println!("up to date");
        } else {
            println!(
                "{} steps to apply: {}",
                currency.missing.len(),
                currency.missing.join(", ")
            );
        }
        return Ok(());
    }

    // M2 order: settings (DatabaseUrls::from_env; wrapped settings are
    // OPS-13's seam) → adopt or create → own steps → runtime login.
    let outcome = adopt(&pool, AdoptMode::Apply)
        .await
        .map_err(|e| failure_text(&e))?;
    for warning in &outcome.warnings {
        eprintln!("WARNING: {warning}");
    }

    let report = migrate_with(&pool, &shipped_migrations(), None)
        .await
        .map_err(|e| failure_text(&e))?;
    for name in &report.applied_now {
        println!("{name}");
    }

    if !urls.separate {
        // M3: one login for both roles; nothing is created.
        eprintln!("WARNING: {SINGLE_DATABASE_URL_WARNING}");
        return Ok(());
    }
    let outcome = provision_runtime_role(&pool, &urls.app_url)
        .await
        .map_err(|e| failure_text(&e))?;
    match outcome.warning {
        Some(warning) => eprintln!("WARNING: {warning}"),
        None => println!("Runtime login is ready (member of {RUNTIME_ROLE})."),
    }
    Ok(())
}

/// Operator-facing error text: migration refusals verbatim, driver
/// errors reduced to SQLSTATE so no credential can leak (OPS-2 Access).
fn failure_text(error: &DbError) -> String {
    match error {
        DbError::Message(text) => text.clone(),
        DbError::MissingEnv(name) => format!("{name} is required"),
        DbError::InvalidUrl(_) => "DATABASE_URL is not a valid postgres URL".to_owned(),
        DbError::Sqlx(sqlx_error) => match sqlx_error.as_database_error() {
            Some(db) => format!(
                "database error (SQLSTATE {})",
                db.code().as_deref().unwrap_or("?????")
            ),
            None => "database error".to_owned(),
        },
        other => format!("{other}"),
    }
}
