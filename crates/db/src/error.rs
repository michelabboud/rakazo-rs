//! TS source: ~/projects/rakazo/packages/db/src/database/client.ts
//! Pool/config errors for the three-role pool split.

use std::time::Duration;

/// Check-out deadline from client.ts (`CHECKOUT_TIMEOUT_MS = 10_000`).
pub const CHECKOUT_TIMEOUT: Duration = Duration::from_secs(10);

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
}

pub type Result<T> = std::result::Result<T, DbError>;

impl From<sqlx::error::BoxDynError> for DbError {
    fn from(e: sqlx::error::BoxDynError) -> Self {
        DbError::InvalidUrl(sqlx::Error::Configuration(e))
    }
}
