//! Streaming twins of the slice sealing forms: same bytes, fed
//! and drained in pieces (`ArtifactSealer` beside `seal_artifact`,
//! `ArtifactOpener` beside `open_artifact`).

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};

use super::{
    ARTIFACT_CHUNK, ARTIFACT_MAGIC, ContentDecryptionError, DataKey, NONCE_PREFIX_BYTES, Result,
    TAG_BYTES, artifact_key_id, random_bytes, segment_aad, segment_nonce,
};

/// Streaming twin of [`seal_artifact`]: identical bytes, fed in
/// pieces. A full segment is emitted (non-final) only once a
/// further byte proves it is not the last one.
pub struct ArtifactSealer {
    cipher: Aes256Gcm,
    header: Vec<u8>,
    prefix: Vec<u8>,
    space_id: String,
    file_id: String,
    counter: u32,
    buffer: Vec<u8>,
    header_pending: bool,
}

impl ArtifactSealer {
    pub fn new(key: &DataKey, file_id: &str) -> Result<Self> {
        let key_id = key.id.as_bytes();
        if key_id.len() > 255 {
            return Err(ContentDecryptionError("Space key id is too long".into()));
        }
        let prefix = random_bytes(NONCE_PREFIX_BYTES);
        let mut header = Vec::new();
        header.extend_from_slice(ARTIFACT_MAGIC);
        header.push(key_id.len() as u8);
        header.extend_from_slice(key_id);
        header.extend_from_slice(&prefix);
        Ok(Self {
            cipher: Aes256Gcm::new_from_slice(&key.key)
                .map_err(|_| ContentDecryptionError::default())?,
            header,
            prefix,
            space_id: key.space_id.clone(),
            file_id: file_id.to_owned(),
            counter: 0,
            buffer: Vec::new(),
            header_pending: true,
        })
    }

    fn emit(&mut self, out: &mut Vec<u8>, plaintext: &[u8], is_final: bool) {
        if self.header_pending {
            out.extend_from_slice(&self.header);
            self.header_pending = false;
        }
        let aad = segment_aad(&self.header, &self.space_id, &self.file_id, is_final);
        let ct = self
            .cipher
            .encrypt(
                Nonce::from_slice(&segment_nonce(&self.prefix, self.counter)),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .expect("segment encrypt");
        self.counter += 1;
        out.extend_from_slice(&ct);
    }

    /// Seal the next piece; returns any sealed bytes ready to write.
    pub fn push(&mut self, data: &[u8]) -> Vec<u8> {
        self.buffer.extend_from_slice(data);
        let mut out = Vec::new();
        while self.buffer.len() > ARTIFACT_CHUNK {
            let segment: Vec<u8> = self.buffer.drain(..ARTIFACT_CHUNK).collect();
            self.emit(&mut out, &segment, false);
        }
        out
    }

    /// Seal the held-back tail (possibly empty) as the final segment.
    pub fn finish(mut self) -> Vec<u8> {
        let mut out = Vec::new();
        if self.buffer.len() == ARTIFACT_CHUNK {
            let segment = std::mem::take(&mut self.buffer);
            self.emit(&mut out, &segment, false);
            self.emit(&mut out, &[], true);
        } else {
            let tail = std::mem::take(&mut self.buffer);
            self.emit(&mut out, &tail, true);
        }
        out
    }
}

/// Streaming twin of [`open_artifact`]: identical plaintext, fed
/// in pieces. A sealed segment is opened (non-final) only once
/// more than a whole segment is buffered, as in the slice form.
pub struct ArtifactOpener {
    cipher: Aes256Gcm,
    header: Vec<u8>,
    prefix: Vec<u8>,
    space_id: String,
    file_id: String,
    counter: u32,
    buffer: Vec<u8>,
}

impl ArtifactOpener {
    /// Open from the head bytes (magic, key id, nonce prefix) plus
    /// whatever sealed body they already carry.
    pub fn new(
        key_for: &dyn Fn(&str) -> Result<DataKey>,
        file_id: &str,
        head: &[u8],
    ) -> Result<Self> {
        let key_id = artifact_key_id(head).ok_or_else(|| {
            ContentDecryptionError("Encrypted artifact header is malformed".into())
        })?;
        let header_len = ARTIFACT_MAGIC.len() + 1 + key_id.len() + NONCE_PREFIX_BYTES;
        if head.len() < header_len {
            return Err(ContentDecryptionError(
                "Encrypted artifact header is malformed".into(),
            ));
        }
        let key = key_for(&key_id)?;
        if key.id != key_id {
            return Err(ContentDecryptionError(
                "Encrypted artifact names another key".into(),
            ));
        }
        let header = head[..header_len].to_vec();
        Ok(Self {
            cipher: Aes256Gcm::new_from_slice(&key.key)
                .map_err(|_| ContentDecryptionError::default())?,
            prefix: head[header_len - NONCE_PREFIX_BYTES..header_len].to_vec(),
            header,
            space_id: key.space_id.clone(),
            file_id: file_id.to_owned(),
            counter: 0,
            buffer: head[header_len..].to_vec(),
        })
    }

    fn decrypt_segment(&mut self, sealed: &[u8], is_final: bool) -> Result<Vec<u8>> {
        let aad = segment_aad(&self.header, &self.space_id, &self.file_id, is_final);
        let pt = self
            .cipher
            .decrypt(
                Nonce::from_slice(&segment_nonce(&self.prefix, self.counter)),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                ContentDecryptionError("Encrypted artifact failed authentication".into())
            })?;
        self.counter += 1;
        Ok(pt)
    }

    /// Open the next piece; returns any plaintext ready to emit.
    pub fn push(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        self.buffer.extend_from_slice(data);
        let segment = ARTIFACT_CHUNK + TAG_BYTES;
        let mut out = Vec::new();
        while self.buffer.len() > segment {
            let sealed: Vec<u8> = self.buffer.drain(..segment).collect();
            out.extend_from_slice(&self.decrypt_segment(&sealed, false)?);
        }
        Ok(out)
    }

    /// Open the buffered remainder, which must be the final segment.
    pub fn finish(mut self) -> Result<Vec<u8>> {
        let segment = ARTIFACT_CHUNK + TAG_BYTES;
        if self.buffer.len() >= segment || self.buffer.len() < TAG_BYTES {
            return Err(ContentDecryptionError(
                "Encrypted artifact is truncated".into(),
            ));
        }
        let sealed = std::mem::take(&mut self.buffer);
        self.decrypt_segment(&sealed, true)
    }
}
