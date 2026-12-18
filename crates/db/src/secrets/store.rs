//! The saved-secrets store (MOD-3, S1-S6, S14):
//! sealing and opening through the server key, with an
//! optional remote store. A sealed text is its own
//! reference; a remote reference is written ahead with a
//! cleanup job before the remote write, so a process
//! that dies between write and save leaves nothing.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::Utc;
use serde_json::json;
use sqlx::PgPool;

use rakazo_auth::secret_seal::{SecretSealError, open_secret, seal_secret};

use crate::queue::{Job, PgJobQueue};

use super::cleanup::job_key;
use super::holders::CleanupKind;
use super::holders::STORE_WRITE_MS;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A sealed or loaded value. Never logged or formatted.
pub struct SecretText(String);

impl SecretText {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_string(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for SecretText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[secret]")
    }
}

#[derive(Clone, Debug)]
pub struct StoredSecret {
    pub id: String,
    pub reference: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretError {
    /// Damaged text, wrong key or record id: retrying
    /// will not change the answer.
    Unreadable,
    /// The store did not answer, or no remote store is
    /// configured for a remote reference.
    Unavailable,
    /// The remote store has no such entry.
    NotFound,
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreadable => f.write_str("stored secret cannot be opened"),
            Self::Unavailable => f.write_str("secret store unavailable"),
            Self::NotFound => f.write_str("stored secret not found"),
        }
    }
}

impl std::error::Error for SecretError {}

#[derive(Debug)]
pub enum SecretConfigError {
    MissingKey,
    RemoteStoreRequired,
}

impl std::fmt::Display for SecretConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingKey => f.write_str("ENCRYPTION_KEY is not configured"),
            Self::RemoteStoreRequired => {
                f.write_str("SECRET_STORE names a remote store that is not configured")
            }
        }
    }
}

impl std::error::Error for SecretConfigError {}

/// The remote store's surface (MOD-18 implements the
/// Infisical store; until then a remote reference is a
/// clear error). `reference_for` names the entry before
/// it is written, so the write-ahead job can be queued.
pub trait RemoteSecrets: Send + Sync {
    fn reference_for(&self, record_id: &str) -> String;
    fn put<'a>(
        &'a self,
        record_id: &'a str,
        plaintext: &'a str,
    ) -> BoxFut<'a, Result<StoredSecret, SecretError>>;
    fn load<'a>(
        &'a self,
        reference: &'a str,
        record_id: &'a str,
    ) -> BoxFut<'a, Result<SecretText, SecretError>>;
    fn delete<'a>(
        &'a self,
        reference: &'a str,
        record_id: &'a str,
    ) -> BoxFut<'a, Result<(), SecretError>>;
    fn owns(&self, reference: &str) -> bool;
}

#[derive(Clone, Default)]
pub struct PutOptions {
    pub record_id: Option<String>,
    /// Always sealed locally, also with a remote store.
    pub ephemeral: bool,
}

/// The store: the server key seals locally; a configured
/// remote store takes non-ephemeral writes. Clone is cheap.
#[derive(Clone)]
pub struct SecretStore {
    key: Arc<String>,
    remote: Option<Arc<dyn RemoteSecrets>>,
    queue: Option<Arc<PgJobQueue>>,
    warned_remote_ref: Arc<AtomicBool>,
}

impl SecretStore {
    pub fn from_process_env() -> Result<Self, SecretConfigError> {
        let key = std::env::var("ENCRYPTION_KEY")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or(SecretConfigError::MissingKey)?;
        let remote_setting = std::env::var("SECRET_STORE").unwrap_or_default();
        if !remote_setting.is_empty() && remote_setting != "encrypted" {
            return Err(SecretConfigError::RemoteStoreRequired);
        }
        Ok(Self::with_key(key))
    }

    pub fn with_key(key: String) -> Self {
        Self {
            key: Arc::new(key),
            remote: None,
            queue: None,
            warned_remote_ref: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn with_remote(mut self, remote: Arc<dyn RemoteSecrets>) -> Self {
        self.remote = Some(remote);
        self
    }

    /// The job queue write-ahead entries are recorded on
    /// (S14). Without one, remote writes go ahead unrecorded.
    pub fn with_queue(mut self, queue: Arc<PgJobQueue>) -> Self {
        self.queue = Some(queue);
        self
    }

    /// Whether a remote store is configured (the local
    /// store seals everything itself).
    pub fn remote_configured(&self) -> bool {
        self.remote.is_some()
    }

    /// The queue write-ahead backups are recorded on.
    pub fn queue(&self) -> Option<Arc<PgJobQueue>> {
        self.queue.clone()
    }

    pub fn is_remote(&self, reference: &str) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|remote| remote.owns(reference))
    }

    fn random_record_id() -> String {
        let mut bytes = [0u8; 12];
        getrandom::fill(&mut bytes).expect("system random");
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Seal and store one value (S1, S5, S14).
    pub async fn put(
        &self,
        _pool: &PgPool,
        plaintext: &str,
        options: PutOptions,
    ) -> Result<StoredSecret, SecretError> {
        let PutOptions {
            record_id,
            ephemeral,
        } = options;
        let record_id = record_id.unwrap_or_else(Self::random_record_id);
        if ephemeral || self.remote.is_none() {
            let key = self.key.clone();
            let record_id_for_seal = record_id.clone();
            let plaintext_owned = plaintext.to_string();
            let sealed = tokio::task::spawn_blocking(move || {
                seal_secret(&key, &record_id_for_seal, &plaintext_owned)
            })
            .await
            .map_err(|_| SecretError::Unavailable)?;
            return Ok(StoredSecret {
                id: record_id,
                reference: sealed,
            });
        }
        let remote = self.remote.clone().expect("remote checked above");
        let reference = remote.reference_for(&record_id);
        if let Some(queue) = &self.queue {
            // S14: queue the backup before the remote
            // write; a failure to queue refuses the write.
            let job = write_ahead_job(&record_id, &reference);
            queue.enqueue(&job).await.map_err(|error| {
                tracing::error!(kind = %CleanupKind::StoreWrite.as_str(), "secret backup could not be recorded: {error}");
                SecretError::Unavailable
            })?;
        }
        remote.put(&record_id, plaintext).await
    }

    /// Open one stored value (S2, S3): a remote reference
    /// goes to the remote store; a sealed text opens
    /// locally, off the async thread (scrypt).
    pub async fn load(
        &self,
        reference: &str,
        record_id: &str,
    ) -> Result<SecretText, SecretError> {
        if self.is_remote(reference) {
            let remote = self.remote.clone().expect("remote owns the reference");
            return remote.load(reference, record_id).await;
        }
        if reference.starts_with("infisical:")
            && !self.warned_remote_ref.swap(true, Ordering::SeqCst)
        {
            tracing::warn!(
                "Infisical secret references require SECRET_STORE=infisical; run the reverse migration before switching to encrypted storage (docs/infisical-secrets.md)"
            );
        }
        let key = self.key.clone();
        let reference_owned = reference.to_string();
        let record_id_owned = record_id.to_string();
        let opened = tokio::task::spawn_blocking(move || {
            open_secret(&key, &record_id_owned, &reference_owned)
        })
        .await
        .map_err(|_| SecretError::Unavailable)?;
        opened
            .map(SecretText)
            .map_err(|error| match error {
                SecretSealError::Malformed | SecretSealError::OpenFailed => {
                    SecretError::Unreadable
                }
                SecretSealError::RemoteReference | SecretSealError::Kdf(_) => {
                    SecretError::Unavailable
                }
            })
    }

    /// Drop one entry. A sealed text needs no store call:
    /// it goes with the row that held it.
    pub async fn delete(
        &self,
        reference: &str,
        record_id: &str,
    ) -> Result<(), SecretError> {
        if self.is_remote(reference) {
            let remote = self.remote.clone().expect("remote owns the reference");
            return remote.delete(reference, record_id).await;
        }
        Ok(())
    }
}

fn write_ahead_job(record_id: &str, reference: &str) -> Job {
    // S14 backup timing: the write's own deadline plus the
    // save margin (5.5 minutes from the write).
    let due = Utc::now()
        + chrono::Duration::milliseconds(STORE_WRITE_MS + super::holders::SAVE_MARGIN_MS);
    Job {
        name: "secret.cleanup".to_string(),
        payload: json!({
            "kind": CleanupKind::StoreWrite.as_str(),
            "recordId": record_id,
            "ref": reference,
        }),
        queue_name: None,
        available_at: Some(due),
        max_attempts: Some(20),
        replace_key: Some(job_key(reference)),
    }
}
