//! API wrapper over the shared artifact store (PAG-19 F2): the
//! bytes live in `rakazo_db::artifact_files::ArtifactFiles`;
//! this wrapper only maps its `FileError`s back to the RpcError
//! texts API callers have always seen.

use std::path::{Path, PathBuf};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::artifact_files::{ArtifactFiles, FileError};
use sqlx::PgPool;

use crate::rpc::RpcError;
use crate::rpc_artifacts2::bad_request;

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: message.to_owned(),
        status: 500,
    }
}

fn io_err(context: &str, err: impl std::fmt::Display) -> RpcError {
    tracing::warn!(context, error = %err, "artifact storage error");
    internal_error("Internal server error")
}

/// Local object storage under `<DATA_DIR>/artifacts/<spaceId>/<storageKey>`.
#[derive(Clone, Debug)]
pub struct LocalArtifactStorage {
    inner: ArtifactFiles,
}

impl LocalArtifactStorage {
    pub fn new(root: PathBuf) -> Self {
        Self {
            inner: ArtifactFiles::new(root),
        }
    }

    pub fn from_env() -> Self {
        Self {
            inner: ArtifactFiles::from_env(),
        }
    }

    pub fn root(&self) -> &Path {
        self.inner.root()
    }

    /// Whether the object is there to read (the export's
    /// unreadable-vs-unavailable split).
    pub async fn object_exists(&self, space_id: &str, storage_key: &str) -> bool {
        self.inner.object_exists(space_id, storage_key).await
    }

    /// Stage bytes outside the SQL transaction; seals with the space's
    /// active data key when `keyring` is present.
    pub async fn write_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
        plaintext: &[u8],
    ) -> Result<(), RpcError> {
        self.inner
            .write_bytes(pool, keyring, space_id, storage_key, plaintext)
            .await
            .map_err(file_error_to_rpc_write)
    }

    pub async fn read_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<Vec<u8>, RpcError> {
        self.inner
            .read_bytes(pool, keyring, space_id, storage_key)
            .await
            .map_err(file_error_to_rpc_read)
    }

    pub async fn remove_bytes(&self, space_id: &str, storage_key: &str) {
        self.inner.remove_bytes(space_id, storage_key).await
    }

    /// Fallible removal (ACC-25 C11): a stored file that
    /// is already gone counts as removed; any other
    /// failure is the caller's to surface.
    pub async fn try_remove_bytes(
        &self,
        space_id: &str,
        storage_key: &str,
    ) -> Result<(), String> {
        self.inner
            .try_remove_bytes(space_id, storage_key)
            .await
            .map_err(|error| match error {
                FileError::BadLocation => "Invalid artifact storage location".to_owned(),
                other => other.to_string(),
            })
    }
}

fn file_error_to_rpc_write(error: FileError) -> RpcError {
    match error {
        FileError::BadLocation => bad_request("Invalid artifact storage location"),
        FileError::KeyUnavailable => internal_error("Content encryption key unavailable"),
        FileError::Sealed(message) => {
            tracing::error!(error = %message, "seal_artifact failed");
            internal_error("Failed to seal artifact")
        }
        FileError::Io(err) => io_err("artifact storage write", err),
        FileError::NotFound | FileError::TooLarge => io_err("artifact storage write", error),
    }
}

fn file_error_to_rpc_read(error: FileError) -> RpcError {
    match error {
        FileError::BadLocation => bad_request("Invalid artifact storage location"),
        FileError::KeyUnavailable => internal_error("Content encryption key unavailable"),
        FileError::Sealed(message) => {
            tracing::warn!(error = %message, "open_artifact failed");
            internal_error("Failed to decrypt artifact")
        }
        FileError::NotFound => io_err("read artifact bytes", error),
        FileError::Io(err) => io_err("read artifact bytes", err),
        FileError::TooLarge => io_err("read artifact bytes", error),
    }
}
