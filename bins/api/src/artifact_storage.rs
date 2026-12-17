//! Local object storage for Postgres-backed artifacts:
//! `<DATA_DIR>/artifacts/<spaceId>/<storageKey>`, sealed per-space via
//! `rakazo_auth::content_crypto::seal_artifact` when `ENCRYPTION_KEY`
//! is configured.

use std::path::{Path, PathBuf};

use rakazo_auth::{
    content_crypto::{ContentDecryptionError, is_sealed_artifact, open_artifact, seal_artifact},
    content_rows::ContentKeyRing,
};
use rakazo_db::space_keys::{ensure_current_key, load_space_keys};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;

use crate::rpc::RpcError;
use crate::rpc_artifacts2::bad_request;

const DEFAULT_DATA_DIR: &str = "./data";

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
    root: PathBuf,
}

impl LocalArtifactStorage {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn from_env() -> Self {
        let root = std::env::var("DATA_DIR")
            .ok()
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| DEFAULT_DATA_DIR.to_owned());
        Self::new(PathBuf::from(root))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn validate_segment(segment: &str) -> Result<(), RpcError> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.contains(':')
            || segment.contains('\0')
        {
            return Err(bad_request("Invalid artifact storage location"));
        }
        Ok(())
    }

    /// Whether the object is there to read (the export's
    /// unreadable-vs-unavailable split).
    pub async fn object_exists(&self, space_id: &str, storage_key: &str) -> bool {
        match self.object_path(space_id, storage_key) {
            Ok(path) => tokio::fs::metadata(path).await.is_ok(),
            Err(_) => false,
        }
    }

    fn object_path(&self, space_id: &str, storage_key: &str) -> Result<PathBuf, RpcError> {
        Self::validate_segment(space_id)?;
        Self::validate_segment(storage_key)?;
        Ok(self.root.join("artifacts").join(space_id).join(storage_key))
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
        let path = self.object_path(space_id, storage_key)?;
        let bytes = match keyring {
            Some(ring) => {
                let key = ensure_current_key(pool, ring, space_id)
                    .await
                    .map_err(|err| io_err("ensure_current_key", err))?
                    .ok_or_else(|| internal_error("Content encryption key unavailable"))?;
                seal_artifact(&key, storage_key, plaintext).map_err(|err| {
                    tracing::error!(error = %err, "seal_artifact failed");
                    internal_error("Failed to seal artifact")
                })?
            }
            None => plaintext.to_vec(),
        };
        let Some(dir) = path.parent() else {
            return Err(internal_error("Invalid artifact directory"));
        };
        tokio::fs::create_dir_all(dir)
            .await
            .map_err(|err| io_err("create artifact dir", err))?;
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts
            .open(&path)
            .await
            .map_err(|err| io_err("open staged artifact", err))?;
        if let Err(err) = async {
            file.write_all(&bytes).await?;
            file.flush().await
        }
        .await
        {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(io_err("write staged artifact", err));
        }
        Ok(())
    }

    pub async fn read_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<Vec<u8>, RpcError> {
        let path = self.object_path(space_id, storage_key)?;
        let raw = tokio::fs::read(&path)
            .await
            .map_err(|err| io_err("read artifact bytes", err))?;
        if !is_sealed_artifact(&raw) {
            return Ok(raw);
        }
        let ring = keyring.ok_or_else(|| {
            tracing::error!("sealed artifact encountered without ENCRYPTION_KEY");
            internal_error("Content encryption key unavailable")
        })?;
        load_space_keys(pool, ring, space_id)
            .await
            .map_err(|err| io_err("load_space_keys", err))?;
        open_artifact(
            &|key_id| {
                ring.key_by_id(key_id)
                    .filter(|k| k.space_id == space_id)
                    .ok_or_else(|| ContentDecryptionError("Artifact space key not found".into()))
            },
            storage_key,
            &raw,
        )
        .map_err(|err| {
            tracing::warn!(error = %err, space_id, "open_artifact failed");
            internal_error("Failed to decrypt artifact")
        })
    }

    pub async fn remove_bytes(&self, space_id: &str, storage_key: &str) {
        let Ok(path) = self.object_path(space_id, storage_key) else {
            return;
        };
        if let Err(err) = tokio::fs::remove_file(&path).await
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(error = %err, ?path, "artifact file cleanup failed");
        }
    }

    /// Fallible removal (ACC-25 C11): a stored file that
    /// is already gone counts as removed; any other
    /// failure is the caller's to surface.
    pub async fn try_remove_bytes(
        &self,
        space_id: &str,
        storage_key: &str,
    ) -> Result<(), String> {
        let path = self
            .object_path(space_id, storage_key)
            .map_err(|error| error.message.clone())?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_segment_rejects_traversal_and_separators() {
        for bad in ["", ".", "..", "a/b", "a\\b", "c:d", "a\0b"] {
            assert!(
                LocalArtifactStorage::validate_segment(bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(LocalArtifactStorage::validate_segment("space_123").is_ok());
        assert!(LocalArtifactStorage::validate_segment("0123abcd").is_ok());
    }
}
