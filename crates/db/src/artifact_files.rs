//! Local object storage for artifacts (PAG-19 F1): the store
//! moved from the API (`LocalArtifactStorage`) so the worker can
//! attach run files through the same layout: `<DATA_DIR>/artifacts/
//! <spaceId>/<storageKey>`, mode 0600, sealed per space when a key
//! ring is configured. Errors are [`FileError`]; the API wrapper
//! maps them back to its RpcError texts (F2).

use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

use rakazo_auth::{
    content_crypto::{
        ArtifactOpener, ArtifactSealer, ContentDecryptionError, is_sealed_artifact, open_artifact,
        seal_artifact,
    },
    content_rows::ContentKeyRing,
};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt, ReadBuf};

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
    /// A streamed write ended with no bytes at all.
    #[error("artifact content is empty")]
    Empty,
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

    /// Stream plaintext to a new object, sealing segment by
    /// segment when a key ring is present, counting and hashing
    /// as bytes arrive. Exceeding `max_bytes` or ending empty
    /// discards the partial file. Returns the plaintext size and
    /// sha256 the caller records on the artifact row.
    pub async fn write_stream<R>(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
        reader: &mut R,
        max_bytes: usize,
    ) -> Result<StoredFile, FileError>
    where
        R: AsyncRead + Unpin,
    {
        let path = self.object_path(space_id, storage_key)?;
        let mut sealer = match keyring {
            Some(ring) => {
                let key = ensure_current_key(pool, ring, space_id)
                    .await
                    .map_err(|err| {
                        tracing::warn!(error = %err, "ensure_current_key failed");
                        FileError::Sealed(err.to_string())
                    })?
                    .ok_or(FileError::KeyUnavailable)?;
                Some(
                    ArtifactSealer::new(&key, storage_key)
                        .map_err(|err| FileError::Sealed(err.to_string()))?,
                )
            }
            None => None,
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
        let outcome: Result<StoredFile, FileError> = async {
            let mut hasher = Sha256::new();
            let mut size: u64 = 0;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                size += n as u64;
                if size > max_bytes as u64 {
                    return Err(FileError::TooLarge);
                }
                hasher.update(&buf[..n]);
                match &mut sealer {
                    Some(sealer) => {
                        let sealed = sealer.push(&buf[..n]);
                        file.write_all(&sealed).await?;
                    }
                    None => file.write_all(&buf[..n]).await?,
                }
            }
            if size == 0 {
                return Err(FileError::Empty);
            }
            if let Some(sealer) = sealer.take() {
                let tail = sealer.finish();
                file.write_all(&tail).await?;
            }
            file.flush().await?;
            let hash = hasher
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            Ok(StoredFile { size, hash })
        }
        .await;
        if outcome.is_err() {
            drop(file);
            let _ = tokio::fs::remove_file(&path).await;
        }
        outcome
    }

    /// Open an object for streaming reads. The head is read and,
    /// for sealed objects, the key resolved and header checked
    /// before this returns, so a missing or undecryptable file
    /// fails here rather than mid-stream.
    pub async fn open_stream(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<ArtifactReader, FileError> {
        let path = self.object_path(space_id, storage_key)?;
        let mut file = tokio::fs::File::open(&path).await.map_err(|err| {
            if err.kind() == io::ErrorKind::NotFound {
                FileError::NotFound
            } else {
                FileError::Io(err)
            }
        })?;
        let mut first = vec![0u8; 64 * 1024];
        let n = file.read(&mut first).await?;
        first.truncate(n);
        if !is_sealed_artifact(&first) {
            return Ok(ArtifactReader::raw(file, first));
        }
        let Some(ring) = keyring else {
            return Err(FileError::KeyUnavailable);
        };
        load_space_keys(pool, ring, space_id).await.map_err(|err| {
            tracing::warn!(error = %err, "load_space_keys failed");
            FileError::Sealed(err.to_string())
        })?;
        let space_owned = space_id.to_owned();
        let opener = ArtifactOpener::new(
            &|key_id| {
                ring.key_by_id(key_id)
                    .filter(|k| k.space_id == space_owned)
                    .ok_or_else(|| ContentDecryptionError("Artifact space key not found".into()))
            },
            storage_key,
            &first,
        )
        .map_err(|err| FileError::Sealed(err.to_string()))?;
        Ok(ArtifactReader::sealed(file, opener))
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

/// What a streamed write stored: plaintext size and sha256.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredFile {
    pub size: u64,
    pub hash: String,
}

/// Streaming reader over one stored object: plaintext segments
/// out of a sealed file, or raw passthrough for an unsealed one.
pub struct ArtifactReader {
    file: tokio::fs::File,
    opener: Option<ArtifactOpener>,
    sealed_done: bool,
    pending: Vec<u8>,
    pending_pos: usize,
    chunk: Vec<u8>,
}

impl ArtifactReader {
    fn raw(file: tokio::fs::File, first: Vec<u8>) -> Self {
        Self {
            file,
            opener: None,
            sealed_done: false,
            pending: first,
            pending_pos: 0,
            chunk: vec![0u8; 64 * 1024],
        }
    }

    fn sealed(file: tokio::fs::File, opener: ArtifactOpener) -> Self {
        Self {
            file,
            opener: Some(opener),
            sealed_done: false,
            pending: Vec::new(),
            pending_pos: 0,
            chunk: vec![0u8; 64 * 1024],
        }
    }

    fn sealed_error(err: impl std::fmt::Display) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidData, err.to_string())
    }

    /// Refill `pending` when empty. Ready with empty pending is EOF.
    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending_pos < self.pending.len() {
            return Poll::Ready(Ok(()));
        }
        self.pending.clear();
        self.pending_pos = 0;
        if self.sealed_done {
            return Poll::Ready(Ok(()));
        }
        let mut read_buf = ReadBuf::new(&mut self.chunk);
        match Pin::new(&mut self.file).poll_read(cx, &mut read_buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Ready(Ok(())) => {
                let filled = read_buf.filled().len();
                if filled == 0 {
                    match self.opener.take() {
                        None => {
                            self.sealed_done = true;
                            Poll::Ready(Ok(()))
                        }
                        Some(opener) => match opener.finish() {
                            Ok(tail) => {
                                self.pending = tail;
                                self.sealed_done = true;
                                Poll::Ready(Ok(()))
                            }
                            Err(err) => Poll::Ready(Err(Self::sealed_error(err))),
                        },
                    }
                } else {
                    match &mut self.opener {
                        None => {
                            self.pending = self.chunk[..filled].to_vec();
                            Poll::Ready(Ok(()))
                        }
                        Some(opener) => match opener.push(&self.chunk[..filled]) {
                            Ok(plain) => {
                                self.pending = plain;
                                Poll::Ready(Ok(()))
                            }
                            Err(err) => Poll::Ready(Err(Self::sealed_error(err))),
                        },
                    }
                }
            }
        }
    }
}

impl AsyncRead for ArtifactReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            if self.pending_pos < self.pending.len() {
                let available = &self.pending[self.pending_pos..];
                let n = available.len().min(buf.remaining());
                if n == 0 {
                    return Poll::Ready(Ok(()));
                }
                buf.put_slice(&available[..n]);
                self.pending_pos += n;
                return Poll::Ready(Ok(()));
            }
            match self.poll_fill(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
                Poll::Ready(Ok(())) => {
                    if self.pending.is_empty() {
                        return Poll::Ready(Ok(()));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_segment_rejects_traversal_and_separators() {
        for bad in ["", ".", "..", "a/b", "a\\b", "c:d", "a\0b"] {
            assert!(ArtifactFiles::validate_segment(bad).is_err(), "{bad:?}");
        }
        assert!(ArtifactFiles::validate_segment("space_123").is_ok());
        assert!(ArtifactFiles::validate_segment("0123abcd").is_ok());
    }
}
