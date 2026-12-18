//! Local object storage for artifacts (PAG-19 F1): the store
//! moved from the API (`LocalArtifactStorage`) so the worker can
//! attach run files through the same layout: `<DATA_DIR>/artifacts/
//! <spaceId>/<storageKey>`, mode 0600, sealed per space when a key
//! ring is configured. Errors are [`FileError`]; the API wrapper
//! maps them back to its RpcError texts (F2).

use std::path::{Path, PathBuf};

use rakazo_auth::{
    content_crypto::{ContentDecryptionError, is_sealed_artifact, open_artifact, seal_artifact},
    content_rows::ContentKeyRing,
};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;

use crate::space_keys::{ensure_current_key, load_space_keys};

const DEFAULT_DATA_DIR: &str = "./data";

/// One store failure, before any caller dresses it up.
#[derive(Debug, thiserror::Error)]
pub enum FileError {
    /// The object is not there to read.
    #[error("artifact object not found")]
    NotFound,
    /// A space id or storage key is not one path segment.
    #[error("invalid artifact storage location")]
    BadLocation,
    /// Sealing or opening needs the space key and none is available.
    #[error("content encryption key unavailable")]
    KeyUnavailable,
    /// The bytes exceed the caller's limit (the store itself does
    /// not count; attach checks before writing).
    #[error("artifact too large")]
    TooLarge,
    #[error("artifact io error: {0}")]
    Io(#[from] std::io::Error),
    /// Sealing or opening the sealed form failed.
    #[error("artifact seal error: {0}")]
    Sealed(String),
}

/// Local object storage under `<DATA_DIR>/artifacts/<spaceId>/<storageKey>`.
#[derive(Clone, Debug)]
pub struct ArtifactFiles {
    root: PathBuf,
}

impl ArtifactFiles {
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

    pub fn validate_segment(segment: &str) -> Result<(), FileError> {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.contains(':')
            || segment.contains('\0')
        {
            return Err(FileError::BadLocation);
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

    fn object_path(&self, space_id: &str, storage_key: &str) -> Result<PathBuf, FileError> {
        Self::validate_segment(space_id)?;
        Self::validate_segment(storage_key)?;
        Ok(self.root.join("artifacts").join(space_id).join(storage_key))
    }

    /// Stage bytes outside any SQL transaction; seals with the
    /// space's active data key when `keyring` is present. A
    /// `create_new` open keeps two writers of one key from
    /// interleaving; a half-written file is removed again.
    pub async fn write_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
        plaintext: &[u8],
    ) -> Result<(), FileError> {
        let path = self.object_path(space_id, storage_key)?;
        let bytes = match keyring {
            Some(ring) => {
                let key = ensure_current_key(pool, ring, space_id)
                    .await
                    .map_err(|err| {
                        tracing::warn!(error = %err, "ensure_current_key failed");
                        FileError::Sealed(err.to_string())
                    })?
                    .ok_or(FileError::KeyUnavailable)?;
                seal_artifact(&key, storage_key, plaintext)
                    .map_err(|err| FileError::Sealed(err.to_string()))?
            }
            None => plaintext.to_vec(),
        };
        let Some(dir) = path.parent() else {
            return Err(FileError::BadLocation);
        };
        tokio::fs::create_dir_all(dir).await?;
        let mut opts = tokio::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let mut file = opts.open(&path).await?;
        if let Err(err) = async {
            file.write_all(&bytes).await?;
            file.flush().await
        }
        .await
        {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
            return Err(FileError::Io(err));
        }
        Ok(())
    }

    pub async fn read_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<Vec<u8>, FileError> {
        let path = self.object_path(space_id, storage_key)?;
        let raw = tokio::fs::read(&path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                FileError::NotFound
            } else {
                FileError::Io(err)
            }
        })?;
        if !is_sealed_artifact(&raw) {
            return Ok(raw);
        }
        let ring = keyring.ok_or(FileError::KeyUnavailable)?;
        load_space_keys(pool, ring, space_id).await.map_err(|err| {
            tracing::warn!(error = %err, "load_space_keys failed");
            FileError::Sealed(err.to_string())
        })?;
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
            FileError::Sealed(err.to_string())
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

    /// Fallible removal (ACC-25 C11): a stored file that is
    /// already gone counts as removed; any other failure is the
    /// caller's to surface.
    pub async fn try_remove_bytes(
        &self,
        space_id: &str,
        storage_key: &str,
    ) -> Result<(), FileError> {
        let path = self.object_path(space_id, storage_key)?;
        match tokio::fs::remove_file(&path).await {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(FileError::Io(err)),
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
                ArtifactFiles::validate_segment(bad).is_err(),
                "{bad:?}"
            );
        }
        assert!(ArtifactFiles::validate_segment("space_123").is_ok());
        assert!(ArtifactFiles::validate_segment("0123abcd").is_ok());
    }
}
