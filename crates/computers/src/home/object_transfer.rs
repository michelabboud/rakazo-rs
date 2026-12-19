//! The sealed transfer pipelines of the object home
//! store (split out of `object.rs` at the ratchet
//! boundary): pack-seal-upload with its digest tap, and
//! download-open with the head negotiation the streaming
//! opener needs.

use std::path::Path;

use futures_util::{Stream, StreamExt};
use rakazo_adapters::object_storage::{Bytes, StorageError};
use rakazo_auth::content_crypto::{
    ArtifactOpener, ArtifactSealer, ContentDecryptionError, DataKey,
};
use sha2::{Digest, Sha256};

use super::HomeError;
use super::archive::{ArchiveSource, check_home_archive, pack_home};
use super::object::{
    ObjectHomeStore, join_failed, lease_lost_home_error, object_key, sealed_id, storage_error,
};
use super::records::{MountedCheckpoint, StoredHome};

impl ObjectHomeStore {
    /// Decrypted archive bytes of one revision as a channel
    /// of chunks; any tampering fails authentication (TS
    /// `download`). The receive half is driven from a
    /// blocking thread by the unpack bridge.
    pub(crate) async fn download_chunks(
        &self,
        stored: &StoredHome,
        revision: &str,
    ) -> Result<tokio::sync::mpsc::Receiver<Result<Vec<u8>, HomeError>>, HomeError> {
        let key = object_key(&stored.storage_id, revision);
        let mut stream = self.storage.get(&key).await.map_err(storage_error)?;
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Vec<u8>, HomeError>>(16);
        let stored_key = stored.key.clone();
        let bound = sealed_id(&stored.storage_id, revision);
        tokio::spawn(async move {
            let key_for = |key_id: &str| -> Result<DataKey, ContentDecryptionError> {
                if key_id != stored_key.id {
                    return Err(ContentDecryptionError(
                        "Stored home belongs to another home".into(),
                    ));
                }
                Ok(stored_key.clone())
            };
            let mut opener: Option<ArtifactOpener> = None;
            let mut head: Vec<u8> = Vec::new();
            let mut last_error: Option<ContentDecryptionError> = None;
            while let Some(item) = stream.next().await {
                let chunk = match item {
                    Ok(chunk) => chunk,
                    Err(error) => {
                        let _ = tx.send(Err(storage_error(error))).await;
                        return;
                    }
                };
                if let Some(opener) = &mut opener {
                    match opener.push(&chunk) {
                        Ok(plain) => {
                            if !plain.is_empty() && tx.send(Ok(plain)).await.is_err() {
                                return;
                            }
                        }
                        Err(error) => {
                            let _ = tx.send(Err(HomeError::Message(error.0))).await;
                            return;
                        }
                    }
                    continue;
                }
                head.extend_from_slice(&chunk);
                match ArtifactOpener::new(&key_for, &bound, &head) {
                    Ok(mut opened) => {
                        // Segments already buffered behind the
                        // head come out now; the tail stays for
                        // `finish`.
                        match opened.push(&[]) {
                            Ok(plain) => {
                                if !plain.is_empty() && tx.send(Ok(plain)).await.is_err() {
                                    return;
                                }
                            }
                            Err(error) => {
                                let _ = tx.send(Err(HomeError::Message(error.0))).await;
                                return;
                            }
                        }
                        opener = Some(opened);
                    }
                    Err(error) => {
                        last_error = Some(error);
                        // A header is a few hundred bytes at
                        // most; past a generous bound the
                        // failure is terminal, not shortness.
                        if head.len() > 4096 {
                            let message = last_error.expect("error just recorded").0;
                            let _ = tx.send(Err(HomeError::Message(message))).await;
                            return;
                        }
                    }
                }
            }
            match opener {
                Some(opener) => match opener.finish() {
                    Ok(plain) => {
                        if !plain.is_empty() {
                            let _ = tx.send(Ok(plain)).await;
                        }
                    }
                    Err(error) => {
                        let _ = tx.send(Err(HomeError::Message(error.0))).await;
                    }
                },
                None => {
                    let message = last_error
                        .map(|error| error.0)
                        .unwrap_or_else(|| "Encrypted artifact header is malformed".into());
                    let _ = tx.send(Err(HomeError::Message(message))).await;
                }
            }
        });
        Ok(rx)
    }

    /// Packs, seals and uploads one revision; answers the
    /// packed bytes' sha256 hex, which `verify` compares
    /// against. A pack failure or a lost lease breaks the
    /// upload stream, so no partial object lands.
    pub(crate) async fn upload_object(
        &self,
        stored: &StoredHome,
        revision: &str,
        source_dir: &Path,
        checkpoint: Option<&MountedCheckpoint>,
    ) -> Result<String, HomeError> {
        if let Some(checkpoint) = checkpoint {
            checkpoint
                .lease
                .assert_live()
                .map_err(|error| match error {
                    rakazo_db::leases::LeaseError::Lost(key) => lease_lost_home_error(&key),
                    other => HomeError::Message(other.to_string()),
                })?;
        }
        let key = object_key(&stored.storage_id, revision);
        let bound = sealed_id(&stored.storage_id, revision);
        let mut sealer =
            ArtifactSealer::new(&stored.key, &bound).map_err(|e| HomeError::Message(e.0))?;
        let (packed_tx, mut packed_rx) =
            tokio::sync::mpsc::channel::<Result<Vec<u8>, HomeError>>(16);
        let pack_root = source_dir.to_path_buf();
        let limits = self.limits;
        let save_limits = self.local.save_limits();
        let producer = tokio::task::spawn_blocking(move || {
            let outcome = pack_home(pack_root.as_path(), limits, save_limits, &mut |chunk| {
                packed_tx
                    .blocking_send(Ok(chunk.to_vec()))
                    .map_err(|_| HomeError::Message("home upload stopped".into()))
            });
            if let Err(error) = outcome {
                // Forwarded as the last item so the sealer
                // breaks the upload stream instead of
                // sealing a truncated archive.
                let _ = packed_tx.blocking_send(Err(error));
            }
        });
        let (sealed_tx, sealed_rx) = tokio::sync::mpsc::channel::<Result<Bytes, StorageError>>(16);
        let checkpoint_for_sealer = checkpoint.cloned();
        let sealer_task = tokio::spawn(async move {
            let mut digest = Sha256::new();
            let mut failure: Option<HomeError> = None;
            while let Some(item) = packed_rx.recv().await {
                match item {
                    Ok(chunk) => {
                        if let Some(checkpoint) = &checkpoint_for_sealer
                            && checkpoint.lease.lost()
                        {
                            failure = Some(lease_lost_home_error(&checkpoint.lease.key));
                            break;
                        }
                        digest.update(&chunk);
                        let sealed = sealer.push(&chunk);
                        if !sealed.is_empty()
                            && sealed_tx.send(Ok(Bytes::from(sealed))).await.is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => {
                        failure = Some(error);
                        break;
                    }
                }
            }
            match &failure {
                Some(failure) => {
                    let _ = sealed_tx
                        .send(Err(StorageError::Source(failure.to_string())))
                        .await;
                }
                None => {
                    let tail = sealer.finish();
                    if !tail.is_empty() {
                        let _ = sealed_tx.send(Ok(Bytes::from(tail))).await;
                    }
                }
            }
            (failure, hex_encode(&digest.finalize()))
        });
        let stream: rakazo_adapters::object_storage::ByteStream =
            Box::pin(ReceiverStream { rx: sealed_rx });
        let put_result = self.storage.put(&key, stream).await;
        let (seal_failure, digest_hex) = sealer_task.await.map_err(join_failed)?;
        producer.await.map_err(join_failed)?;
        if let Some(error) = seal_failure {
            return Err(error);
        }
        put_result.map_err(storage_error)?;
        if let Some(checkpoint) = checkpoint
            && checkpoint.lease.lost()
        {
            let _ = self.storage.delete(&[key]).await;
            return Err(lease_lost_home_error(&checkpoint.lease.key));
        }
        Ok(digest_hex)
    }

    /// Downloads a just-uploaded revision and checks its
    /// archive and digest before the home points at it.
    pub(crate) async fn verify(
        &self,
        stored: &StoredHome,
        revision: &str,
        expected: &str,
    ) -> Result<(), HomeError> {
        let rx = self.download_chunks(stored, revision).await?;
        let limits = self.limits;
        let outcome = tokio::task::spawn_blocking(move || {
            let mut source = DigestSource {
                inner: ChannelSource { rx },
                digest: Sha256::new(),
            };
            let checked = check_home_archive(&mut source, limits);
            (checked, source.digest)
        })
        .await
        .map_err(join_failed)?;
        let (checked, digest) = outcome;
        checked?;
        if hex_encode(&digest.finalize()) != expected {
            return Err(HomeError::Message(
                "Stored home does not match what was uploaded".into(),
            ));
        }
        Ok(())
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A storage body stream fed from a channel (the sealed
/// upload's second half).
struct ReceiverStream {
    rx: tokio::sync::mpsc::Receiver<Result<Bytes, StorageError>>,
}

impl Stream for ReceiverStream {
    type Item = Result<Bytes, StorageError>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

/// The download channel as an archive source, driven from
/// the blocking unpack thread (`blocking_recv` is that
/// thread's one lawful context).
pub(crate) struct ChannelSource {
    pub(crate) rx: tokio::sync::mpsc::Receiver<Result<Vec<u8>, HomeError>>,
}

impl ArchiveSource for ChannelSource {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HomeError> {
        match self.rx.blocking_recv() {
            Some(Ok(chunk)) => Ok(Some(chunk)),
            Some(Err(error)) => Err(error),
            None => Ok(None),
        }
    }
}

/// Taps the plaintext digest while checking (TS `tap`).
struct DigestSource {
    inner: ChannelSource,
    digest: Sha256,
}

impl ArchiveSource for DigestSource {
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, HomeError> {
        let chunk = self.inner.next_chunk()?;
        if let Some(chunk) = &chunk {
            self.digest.update(chunk);
        }
        Ok(chunk)
    }
}
