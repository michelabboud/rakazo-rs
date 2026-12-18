//! Object-storage arm of the artifact store (TOOL-47 T47-9/
//! T47-10): chat files in object storage are always sealed with
//! the space's current key (the `object:<uuid>` id is the bound
//! data), keyed `artifacts/<space id>/<uuid>`, and read back only
//! under a key that belongs to the space. TS source:
//! `artifact-store-factory.ts` (`ObjectArtifactStore`) and
//! `storage/artifacts.ts` (`sealArtifact`/`openArtifact`).

use std::{
    io,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64},
    },
    task::{Context, Poll},
};

use bytes::Bytes;
use futures_util::StreamExt;
use rakazo_adapters::object_storage::{ByteStream, ObjectStorage, StorageError};
use rakazo_auth::{
    content_crypto::{ArtifactOpener, ArtifactSealer, ContentDecryptionError, DataKey},
    content_rows::ContentKeyRing,
};
use rakazo_db::space_keys::load_space_keys;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

use crate::rpc::RpcError;
use crate::rpc_artifacts2::bad_request;

fn internal_error(message: &str) -> RpcError {
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: message.to_owned(),
        status: 500,
    }
}

/// `object:<uuid>` with the uuid's shape checked exactly as TS
/// `OBJECT_ID` checks it (lowercase hex and dashes, 36 chars).
pub fn object_uuid(storage_key: &str) -> Option<&str> {
    let uuid = storage_key.strip_prefix("object:")?;
    if uuid.len() == 36
        && uuid
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b'-')
    {
        Some(uuid)
    } else {
        None
    }
}

/// The object key for one stored id, or the bad-location error
/// TS throws as `Invalid artifact storage key`.
pub fn object_key(space_id: &str, storage_key: &str) -> Result<String, RpcError> {
    match object_uuid(storage_key) {
        Some(uuid)
            if !space_id.is_empty() && !space_id.contains('/') && !space_id.contains('\\') =>
        {
            Ok(format!("artifacts/{space_id}/{uuid}"))
        }
        _ => Err(bad_request("Invalid artifact storage location")),
    }
}

/// A fresh `object:<uuid>` storage id (v4 layout, as TS
/// `randomUUID` produces).
pub fn new_storage_key() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("getrandom");
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "object:{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

/// What a sealed write counted while streaming: plaintext size,
/// its sha256, and whether the byte limit was passed (the put is
/// then already failing and the row never lands).
#[derive(Default)]
pub struct WriteStats {
    size: AtomicU64,
    too_large: AtomicBool,
    hash_hex: Mutex<String>,
}

impl WriteStats {
    pub fn size(&self) -> u64 {
        self.size.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub fn too_large(&self) -> bool {
        self.too_large.load(std::sync::atomic::Ordering::SeqCst)
    }
    pub fn hash_hex(&self) -> String {
        self.hash_hex.lock().expect("stats lock").clone()
    }
    fn set_hash(&self, hash: String) {
        *self.hash_hex.lock().expect("stats lock") = hash;
    }
}

/// Seal a plaintext reader into the byte stream object storage
/// receives, counting size and hashing as bytes pass. Past
/// `max_bytes` the stream fails (the store discards/aborts).
pub fn sealed_stream<R>(
    reader: R,
    key: &DataKey,
    storage_key: &str,
    max_bytes: usize,
    stats: Arc<WriteStats>,
) -> ByteStream
where
    R: AsyncRead + Unpin + Send + 'static,
{
    let sealer =
        ArtifactSealer::new(key, storage_key).expect("artifact sealer for a validated space key");
    let stream = futures_util::stream::unfold(
        SealState {
            reader,
            sealer: Some(sealer),
            hasher: Sha256::new(),
            buf: vec![0u8; 64 * 1024],
            stats,
            max_bytes,
            finished: false,
        },
        |mut state| async move {
            if state.finished {
                return None;
            }
            match state.reader.read(&mut state.buf).await {
                Ok(0) => {
                    state.finished = true;
                    let sealer = state.sealer.take().expect("sealer until EOF");
                    let tail = sealer.finish();
                    let digest = state.hasher.clone().finalize();
                    state
                        .stats
                        .set_hash(digest.iter().map(|b| format!("{b:02x}")).collect());
                    Some((Ok(Bytes::from(tail)), state))
                }
                Ok(n) => {
                    let chunk = state.buf[..n].to_vec();
                    let total = state
                        .stats
                        .size
                        .fetch_add(n as u64, std::sync::atomic::Ordering::SeqCst)
                        + n as u64;
                    if total > state.max_bytes as u64 {
                        state
                            .stats
                            .too_large
                            .store(true, std::sync::atomic::Ordering::SeqCst);
                        state.finished = true;
                        return Some((
                            Err(StorageError::Source(
                                "Attachment exceeds the size limit".to_owned(),
                            )),
                            state,
                        ));
                    }
                    state.hasher.update(&chunk);
                    let sealed = state
                        .sealer
                        .as_mut()
                        .expect("sealer until EOF")
                        .push(&chunk);
                    Some((Ok(Bytes::from(sealed)), state))
                }
                Err(err) => {
                    state.finished = true;
                    Some((
                        Err(StorageError::Source(format!(
                            "Artifact upload source failed: {err}"
                        ))),
                        state,
                    ))
                }
            }
        },
    );
    Box::pin(stream)
}

struct SealState<R> {
    reader: R,
    sealer: Option<ArtifactSealer>,
    hasher: Sha256,
    buf: Vec<u8>,
    stats: Arc<WriteStats>,
    max_bytes: usize,
    finished: bool,
}

/// Streaming reader over one sealed object: segments verified as
/// they open, the final segment authenticated before the stream
/// reports its end.
pub struct ObjectReader {
    stream: ByteStream,
    opener: Option<ArtifactOpener>,
    sealed_done: bool,
    pending: Vec<u8>,
    pending_pos: usize,
}

impl ObjectReader {
    fn new(stream: ByteStream, opener: ArtifactOpener) -> Self {
        Self {
            stream,
            opener: Some(opener),
            sealed_done: false,
            pending: Vec::new(),
            pending_pos: 0,
        }
    }

    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending_pos < self.pending.len() {
            return Poll::Ready(Ok(()));
        }
        self.pending.clear();
        self.pending_pos = 0;
        if self.sealed_done {
            return Poll::Ready(Ok(()));
        }
        match self.stream.as_mut().poll_next_unpin(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Err(err))) => Poll::Ready(Err(io::Error::other(err.to_string()))),
            Poll::Ready(None) => match self.opener.take() {
                Some(opener) => match opener.finish() {
                    Ok(tail) => {
                        self.pending = tail;
                        self.sealed_done = true;
                        Poll::Ready(Ok(()))
                    }
                    Err(err) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        err.to_string(),
                    ))),
                },
                None => {
                    self.sealed_done = true;
                    Poll::Ready(Ok(()))
                }
            },
            Poll::Ready(Some(Ok(chunk))) => match &mut self.opener {
                Some(opener) => match opener.push(&chunk) {
                    Ok(plain) => {
                        self.pending = plain;
                        Poll::Ready(Ok(()))
                    }
                    Err(err) => Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        err.to_string(),
                    ))),
                },
                None => Poll::Ready(Ok(())),
            },
        }
    }
}

impl AsyncRead for ObjectReader {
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

/// Open one sealed object for reading: the key resolves and the
/// header verifies here, so a missing or foreign-space object
/// fails before the caller sees a byte.
pub async fn open_object_stream(
    storage: &Arc<dyn ObjectStorage>,
    pool: &PgPool,
    ring: &ContentKeyRing,
    space_id: &str,
    storage_key: &str,
) -> Result<ObjectReader, RpcError> {
    let key = object_key(space_id, storage_key)?;
    let mut stream = storage.get(&key).await.map_err(|err| match err {
        StorageError::NotFound => RpcError::not_found("Not found"),
        other => internal_error(&other.to_string()),
    })?;
    // Pull until the sealed header is complete (or the stream ends).
    let mut head: Vec<u8> = Vec::new();
    loop {
        if head.len() >= 6 {
            let header_len = 5 + 1 + head[5] as usize + 8;
            if head.len() >= header_len {
                break;
            }
        }
        match stream.next().await {
            Some(Ok(chunk)) => head.extend_from_slice(&chunk),
            Some(Err(err)) => return Err(internal_error(&err.to_string())),
            None => break,
        }
    }
    load_space_keys(pool, ring, space_id).await.map_err(|err| {
        tracing::warn!(error = %err, "load_space_keys failed");
        internal_error("Failed to decrypt artifact")
    })?;
    let space_owned = space_id.to_owned();
    let opener = ArtifactOpener::new(
        &|key_id| {
            ring.key_by_id(key_id)
                .filter(|key| key.space_id == space_owned)
                .ok_or_else(|| {
                    ContentDecryptionError("Encrypted artifact belongs to another space".into())
                })
        },
        storage_key,
        &head,
    )
    .map_err(|err| {
        tracing::warn!(error = %err, "open_artifact failed");
        internal_error("Failed to decrypt artifact")
    })?;
    let mut reader = ObjectReader::new(stream, opener);
    // Surface an already-complete segment failure now rather than
    // mid-download.
    let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
    if let Poll::Ready(Err(err)) = reader.poll_fill(&mut cx) {
        return Err(internal_error(&format!("Failed to decrypt artifact: {err}")));
    }
    Ok(reader)
}
