//! Session-storage probing for the auth guard: telling a
//! database outage apart from an ordinary lookup failure.

use std::time::Duration;

use sqlx::PgPool;

use crate::auth_guard::AuthGuardError;

const SESSION_STORAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

pub(super) async fn session_storage_unavailable(pool: &PgPool) -> bool {
    // The auth store erases the database error type. Probe the same pool without session data.
    match tokio::time::timeout(
        SESSION_STORAGE_PROBE_TIMEOUT,
        sqlx::query("SELECT 1").execute(pool),
    )
    .await
    {
        Ok(Ok(_)) => false,
        Ok(Err(error)) => database_unavailable(&error),
        Err(_) => true,
    }
}

pub(crate) fn database_unavailable(error: &sqlx::Error) -> bool {
    // PostgreSQL codes from the TypeScript outage classifier.
    matches!(
        error,
        sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::PoolTimedOut
            | sqlx::Error::PoolClosed
    ) || error
        .as_database_error()
        .and_then(|error| error.code())
        .is_some_and(|code| {
            matches!(
                code.as_ref(),
                "25006"
                    | "53300"
                    | "57P01"
                    | "57P02"
                    | "57P03"
                    | "08000"
                    | "08001"
                    | "08003"
                    | "08004"
                    | "08006"
            )
        })
}

pub(super) fn auth_lookup_failure(operation: &'static str, unavailable: bool) -> AuthGuardError {
    if unavailable {
        tracing::warn!(
            operation,
            failure_class = "storage_unavailable",
            "authentication lookup failed"
        );
        AuthGuardError::StorageUnavailable
    } else {
        tracing::error!(
            operation,
            failure_class = "internal",
            "authentication lookup failed"
        );
        AuthGuardError::Internal
    }
}
