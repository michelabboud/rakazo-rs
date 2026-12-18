//! Saved secrets (MOD-3): one store for sealed values
//! and references to a remote store, the rules for
//! dropping a value nothing refers to, and the durable
//! `secret.cleanup` job behind them.

pub mod cleanup;
pub mod holders;
pub mod store;

pub use cleanup::{
    attempt, clean_up_unsaved, cleanup_job, delete_unreferenced_credential_secret, finish,
    job_key, record_in, saved_in,
};
pub use holders::{Cleanup, CleanupKind, is_held};
pub use store::{
    BoxFut, PutOptions, RemoteSecrets, SecretConfigError, SecretError, SecretStore, SecretText,
    StoredSecret,
};
