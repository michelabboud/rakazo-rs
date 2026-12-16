//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts
//! Pool/config errors for the three-role pool split.

use std::time::Duration;

/// Check-out deadline from client.ts (`CHECKOUT_TIMEOUT_MS = 10_000`).
pub const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(10);

/// SQLSTATE raised by the `refuse_runs_in_paused_space` trigger when a
/// run is created in a paused space (00-common.md). The shared check:
/// a request answers SPACE_PAUSED (403) and a job waits without using
/// up an attempt. Never a server error.
pub const SPACE_PAUSED_SQLSTATE: &str = "RKZ01";

/// True when `error` is the database refusing a run in a paused space.
pub fn is_space_paused(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .as_deref()
        == Some(SPACE_PAUSED_SQLSTATE)
}

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("{0} is required")]
    MissingEnv(&'static str),
    #[error("invalid connection URL: {0}")]
    InvalidUrl(sqlx::Error),
    #[error("database error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("content key error: {0}")]
    KeyError(String),
    #[error("content migration could not complete {operation} for {table}")]
    ContentMigrationScan { table: &'static str, operation: &'static str },
    #[error("content migration could not read or process {table} row '{row_id}' ({field})")]
    ContentMigrationRow { table: &'static str, row_id: String, field: &'static str },
    /// A plain operator-facing message (the migrate program's refusals).
    #[error("{0}")]
    Message(String),
}

pub type Result<T> = std::result::Result<T, DbError>;

impl From<sqlx::error::BoxDynError> for DbError {
    fn from(e: sqlx::error::BoxDynError) -> Self {
        DbError::InvalidUrl(sqlx::Error::Configuration(e))
    }
}
