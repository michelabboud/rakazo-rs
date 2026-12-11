//! Typed refusal/error boundary for the updater.
//!
//! TS source: `UpdateRefused` in infra/updater/src/updater-logic.ts plus the
//! `refusal()` helper in infra/updater/src/index.ts. A refusal is a plain
//! reason the sidecar will not act and maps to HTTP 400; anything else is an
//! internal failure and maps to 500. Both surface as `{ "error": message }`.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum UpdaterError {
    /// The sidecar will not act; the message is safe to show the operator.
    #[error("{0}")]
    Refused(String),
    /// Unexpected failure (I/O, invalid internal state, command plumbing).
    #[error("{0}")]
    Internal(String),
}

impl UpdaterError {
    pub fn refused(message: impl Into<String>) -> Self {
        UpdaterError::Refused(message.into())
    }

    pub fn internal(message: impl Into<String>) -> Self {
        UpdaterError::Internal(message.into())
    }

    pub fn message(&self) -> &str {
        match self {
            UpdaterError::Refused(message) | UpdaterError::Internal(message) => message,
        }
    }

    pub fn status_code(&self) -> u16 {
        match self {
            UpdaterError::Refused(_) => 400,
            UpdaterError::Internal(_) => 500,
        }
    }
}

impl From<std::io::Error> for UpdaterError {
    fn from(error: std::io::Error) -> Self {
        UpdaterError::Internal(error.to_string())
    }
}

impl From<String> for UpdaterError {
    fn from(message: String) -> Self {
        UpdaterError::Internal(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refusals_are_400_and_internal_is_500() {
        assert_eq!(UpdaterError::refused("nope").status_code(), 400);
        assert_eq!(UpdaterError::internal("boom").status_code(), 500);
        assert_eq!(UpdaterError::refused("nope").message(), "nope");
    }
}
