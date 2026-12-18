//! API wrapper over the shared artifact store (PAG-19 F2): the
//! bytes live in `rakazo_db::artifact_files::ArtifactFiles`;
//! this wrapper only maps its `FileError`s back to the RpcError
//! texts API callers have always seen. With `OBJECT_STORAGE_*`
//! configured (TOOL-47), new files go to object storage sealed
//! under `object:<uuid>` ids and those ids read back from there;
//! everything else stays on the local disk (T47-10).

use std::{
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use bytes::Bytes;
use rakazo_adapters::object_storage::{
    ByteStream, ObjectStorage, StorageError, create_object_storage, env_from_process,
};
use rakazo_auth::{content_crypto::seal_artifact, content_rows::ContentKeyRing};
use rakazo_contracts::threads_attachments::attachment_size_label;
use rakazo_db::{
    artifact_files::{ArtifactFiles, FileError, StoredFile},
    space_keys::ensure_current_key,
};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

pub use rakazo_db::artifact_files::ArtifactReader;

use crate::artifact_object_store::{
    ObjectReader, WriteStats, new_storage_key, object_key, open_object_stream, sealed_stream,
};
use crate::rpc::RpcError;
use crate::rpc_artifacts2::bad_request;

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: message.to_owned(),
        status: 500,
    }
}

fn storage_unavailable() -> RpcError {
    RpcError {
        code: "SERVICE_UNAVAILABLE",
        message: "File storage is not responding. Try again in a moment.".to_owned(),
        status: 503,
    }
}

fn storage_write_error(err: StorageError) -> RpcError {
    match err {
        StorageError::Unavailable => storage_unavailable(),
        other => {
            tracing::warn!(error = %other, "object storage write failed");
            internal_error("Internal server error")
        }
    }
}

fn io_err(context: &str, err: impl std::fmt::Display) -> RpcError {
    tracing::warn!(context, error = %err, "artifact storage error");
    internal_error("Internal server error")
}

fn local_key() -> Result<String, RpcError> {
    let mut buf = [0u8; 16];
    getrandom::fill(&mut buf).map_err(|err| {
        tracing::error!(error = %err, "getrandom failed");
        internal_error("Internal server error")
    })?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// One opened artifact, local or object, read as a stream.
pub enum ArtifactRead {
    Local(ArtifactReader),
    Object(ObjectReader),
}

impl AsyncRead for ArtifactRead {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            ArtifactRead::Local(reader) => Pin::new(reader).poll_read(cx, buf),
            ArtifactRead::Object(reader) => Pin::new(reader).poll_read(cx, buf),
        }
    }
}

/// Local object storage under `<DATA_DIR>/artifacts/<spaceId>/<storageKey>`,
/// or object storage for new files when configured.
#[derive(Clone)]
pub struct LocalArtifactStorage {
    inner: ArtifactFiles,
    object: Option<Arc<dyn ObjectStorage>>,
}

impl LocalArtifactStorage {
    pub fn new(root: PathBuf) -> Self {
        Self {
            inner: ArtifactFiles::new(root),
            object: None,
        }
    }

    /// Production choice from `OBJECT_STORAGE_*`: a wrong setting
    /// stops the program at start (TS throws while mounting).
    pub fn from_env() -> Self {
        let object = match create_object_storage(&env_from_process()) {
            Ok(object) => object,
            Err(err) => panic!("{err}"),
        };
        Self {
            inner: ArtifactFiles::from_env(),
            object,
        }
    }

    pub fn with_object_storage(mut self, object: Option<Arc<dyn ObjectStorage>>) -> Self {
        self.object = object;
        self
    }

    pub fn has_object(&self) -> bool {
        self.object.is_some()
    }

    pub fn root(&self) -> &Path {
        self.inner.root()
    }

    /// Whether the object is there to read (the export's
    /// unreadable-vs-unavailable split). An `object:` id with no
    /// object storage configured counts as present so the read
    /// itself surfaces the internal error (T47-10).
    pub async fn object_exists(&self, space_id: &str, storage_key: &str) -> bool {
        if storage_key.starts_with("object:") {
            let Some(storage) = &self.object else {
                return true;
            };
            return match object_key(space_id, storage_key) {
                Ok(key) => match storage.get(&key).await {
                    Ok(_) => true,
                    Err(StorageError::NotFound) => false,
                    Err(_) => true,
                },
                Err(_) => false,
            };
        }
        self.inner.object_exists(space_id, storage_key).await
    }

    /// Stage bytes outside the SQL transaction; seals with the
    /// space's active data key when `keyring` is present. Goes to
    /// object storage (always sealed) when configured, and then
    /// returns an `object:<uuid>` storage key.
    pub async fn write_bytes_auto(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        plaintext: &[u8],
    ) -> Result<String, RpcError> {
        match &self.object {
            None => {
                let key = local_key()?;
                self.inner
                    .write_bytes(pool, keyring, space_id, &key, plaintext)
                    .await
                    .map_err(file_error_to_rpc_write)?;
                Ok(key)
            }
            Some(storage) => {
                let ring =
                    keyring.ok_or_else(|| internal_error("Content encryption key unavailable"))?;
                let data_key = current_key(pool, ring, space_id).await?;
                let storage_key = new_storage_key();
                let key = object_key(space_id, &storage_key)?;
                let sealed = seal_artifact(&data_key, &storage_key, plaintext).map_err(|err| {
                    tracing::error!(error = %err, "seal_artifact failed");
                    internal_error("Failed to seal artifact")
                })?;
                let stream: ByteStream =
                    Box::pin(futures_util::stream::iter(vec![Ok(Bytes::from(sealed))]));
                storage
                    .put(&key, stream)
                    .await
                    .map_err(storage_write_error)?;
                Ok(storage_key)
            }
        }
    }

    /// Stream plaintext to storage (PAG-4/TOOL-47): seals segment
    /// by segment, counts and hashes as bytes arrive, refuses an
    /// over-limit or empty stream, and returns the storage key
    /// the row records (`object:<uuid>` when object storage is
    /// configured, a local hex key otherwise).
    /// Passthrough for callers that choose their own storage key
    /// (account import); always the local store, as before.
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

    pub async fn write_stream_auto<R>(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        mut reader: R,
        max_bytes: usize,
    ) -> Result<(String, StoredFile), RpcError>
    where
        R: AsyncRead + Unpin + Send + 'static,
    {
        match &self.object {
            None => {
                let key = local_key()?;
                let stored = self
                    .inner
                    .write_stream(pool, keyring, space_id, &key, &mut reader, max_bytes)
                    .await
                    .map_err(|error| match error {
                        FileError::TooLarge => bad_request(format!(
                            "Attachment exceeds the {} limit",
                            attachment_size_label(max_bytes)
                        )),
                        FileError::Empty => bad_request("Attachment content is empty"),
                        other => file_error_to_rpc_write(other),
                    })?;
                Ok((key, stored))
            }
            Some(storage) => {
                let ring =
                    keyring.ok_or_else(|| internal_error("Content encryption key unavailable"))?;
                let data_key = current_key(pool, ring, space_id).await?;
                let storage_key = new_storage_key();
                let key = object_key(space_id, &storage_key)?;
                let stats = Arc::new(WriteStats::default());
                let stream =
                    sealed_stream(reader, &data_key, &storage_key, max_bytes, stats.clone());
                match storage.put(&key, stream).await {
                    Ok(()) => {
                        if stats.size() == 0 {
                            let _ = storage.delete(std::slice::from_ref(&key)).await;
                            return Err(bad_request("Attachment content is empty"));
                        }
                        Ok((
                            storage_key,
                            StoredFile {
                                size: stats.size(),
                                hash: stats.hash_hex(),
                            },
                        ))
                    }
                    Err(err) => {
                        if stats.too_large() {
                            return Err(bad_request(format!(
                                "Attachment exceeds the {} limit",
                                attachment_size_label(max_bytes)
                            )));
                        }
                        Err(storage_write_error(err))
                    }
                }
            }
        }
    }

    pub async fn read_bytes(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<Vec<u8>, RpcError> {
        if storage_key.starts_with("object:") {
            let mut reader = self
                .open_stream(pool, keyring, space_id, storage_key)
                .await?;
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.map_err(|err| {
                if err.kind() == io::ErrorKind::InvalidData {
                    internal_error("Failed to decrypt artifact")
                } else {
                    io_err("read artifact bytes", err)
                }
            })?;
            return Ok(bytes);
        }
        self.inner
            .read_bytes(pool, keyring, space_id, storage_key)
            .await
            .map_err(file_error_to_rpc_read)
    }

    /// Open the object for streaming reads; a missing local file
    /// is its own NOT_FOUND error so download paths answer 404
    /// (L7), as is a missing object.
    pub async fn open_stream(
        &self,
        pool: &PgPool,
        keyring: Option<&ContentKeyRing>,
        space_id: &str,
        storage_key: &str,
    ) -> Result<ArtifactRead, RpcError> {
        if storage_key.starts_with("object:") {
            let Some(storage) = &self.object else {
                tracing::warn!("artifact requires the configured object storage");
                return Err(internal_error("Internal server error"));
            };
            let ring =
                keyring.ok_or_else(|| internal_error("Content encryption key unavailable"))?;
            let reader = open_object_stream(storage, pool, ring, space_id, storage_key).await?;
            return Ok(ArtifactRead::Object(reader));
        }
        self.inner
            .open_stream(pool, keyring, space_id, storage_key)
            .await
            .map_err(|error| match error {
                FileError::NotFound => RpcError::not_found("Not found"),
                other => file_error_to_rpc_read(other),
            })
            .map(ArtifactRead::Local)
    }

    pub async fn remove_bytes(&self, space_id: &str, storage_key: &str) {
        if storage_key.starts_with("object:") {
            if let (Some(storage), Ok(key)) = (&self.object, object_key(space_id, storage_key)) {
                let _ = storage.delete(std::slice::from_ref(&key)).await;
            }
            return;
        }
        self.inner.remove_bytes(space_id, storage_key).await
    }

    /// Fallible removal (ACC-25 C11): a stored file that
    /// is already gone counts as removed; any other
    /// failure is the caller's to surface.
    pub async fn try_remove_bytes(&self, space_id: &str, storage_key: &str) -> Result<(), String> {
        if storage_key.starts_with("object:") {
            let Some(storage) = &self.object else {
                return Err("This artifact requires the configured object storage".to_owned());
            };
            let key = object_key(space_id, storage_key).map_err(|err| err.message)?;
            return storage
                .delete(std::slice::from_ref(&key))
                .await
                .map_err(|err| err.to_string());
        }
        self.inner
            .try_remove_bytes(space_id, storage_key)
            .await
            .map_err(|error| match error {
                FileError::BadLocation => "Invalid artifact storage location".to_owned(),
                other => other.to_string(),
            })
    }
}

async fn current_key(
    pool: &PgPool,
    ring: &ContentKeyRing,
    space_id: &str,
) -> Result<rakazo_auth::content_crypto::DataKey, RpcError> {
    ensure_current_key(pool, ring, space_id)
        .await
        .map_err(|err| {
            tracing::warn!(error = %err, "ensure_current_key failed");
            internal_error("Failed to seal artifact")
        })?
        .ok_or_else(|| internal_error("Content encryption key unavailable"))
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
        FileError::Empty => bad_request("Attachment content is empty"),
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
        FileError::Empty | FileError::TooLarge => io_err("read artifact bytes", error),
    }
}
