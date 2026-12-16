//! PostgreSQL startup preparation (moved out of app.rs for the
//! file-size ratchet): the currency refusal (OPS-2 M6), the personal
//! space backfill, and the development identity seed, all before the
//! listener binds.

use std::io;

use sqlx::PgPool;

use super::app::{SEED_BOT_NAME, database_unavailable, development_identity};

/// Complete the data upgrade before the binary starts serving signed-in routes.
pub async fn prepare_postgres(pool: &PgPool) -> io::Result<()> {
    // M6: refuse to start on a database that is not current, before
    // anything else runs (the caller binds the listener afterwards).
    let currency = rakazo_db::own_migrations::ensure_current(pool)
        .await
        .map_err(|error| match error {
            rakazo_db::DbError::Sqlx(inner) => {
                postgres_startup_error("database currency check", inner)
            }
            other => io::Error::new(io::ErrorKind::InvalidInput, other.to_string()),
        })?;
    for unknown in &currency.unknown {
        tracing::warn!(step = %unknown, "recorded migration step this release does not know; continuing");
    }
    if let Some(text) = currency.refusal() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, text));
    }
    let homes = crate::auth_home_pg::backfill_homes(pool)
        .await
        .map_err(|error| postgres_startup_error("personal space backfill", error))?;
    tracing::info!(
        homes_created = homes.created,
        accounts_skipped = homes.skipped,
        "backfilled PostgreSQL personal spaces"
    );
    if let Some(seed) = development_identity() {
        let email = crate::auth_routes::normalize_email(&seed.email).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid development user email",
            )
        })?;
        crate::auth_home_pg::seed_development_identity(pool, &seed.user_id, &email, SEED_BOT_NAME)
            .await
            .map_err(|error| postgres_startup_error("development identity seed", error))?;
    }
    Ok(())
}

fn postgres_startup_error(operation: &str, error: sqlx::Error) -> io::Error {
    let detail = match &error {
        sqlx::Error::Configuration(_) => "invalid database or workspace configuration".to_owned(),
        _ if database_unavailable(&error) => "database unavailable".to_owned(),
        _ => error
            .as_database_error()
            .and_then(|error| error.code())
            .map_or_else(
                || "database operation failed".to_owned(),
                |code| format!("SQLSTATE {code}"),
            ),
    };
    io::Error::other(format!("PostgreSQL {operation} failed: {detail}"))
}
