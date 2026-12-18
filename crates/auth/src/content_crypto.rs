//! TS source: ~/projects/rakazo/packages/db/src/encryption/content-crypto.ts
//!
//! Versioned content ciphertext: `rkz1:<space key id>:<base64url(iv | ciphertext | tag)>`.
//! AES-256-GCM with a fresh 96-bit IV per value. The AAD binds the table, column,
//! row id, the row's owner (thread, document or user) and the key's space, so a
//! value copied, or a row moved, anywhere else fails authentication.
//!
//! Byte-parity rules ported exactly: AAD is the NUL-joined
//! `rakazo/content/v1, table, column, rowId, owner, spaceId`; body layout is
//! `iv(12) | ct | tag(16)` base64url-encoded without padding.

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::collections::HashSet;
use std::io::Read as _;

pub const CIPHERTEXT_PREFIX: &str = "rkz1:";
/// JSON values keep query-relevant scalar keys beside the sealed original.
pub const SEALED_FIELD: &str = "$sealed";

const IV_BYTES: usize = 12;
const TAG_BYTES: usize = 16;
const AAD_VERSION: &str = "rakazo/content/v1";

#[derive(Clone, Debug)]
pub struct DataKey {
    /// SpaceKey row id; travels in every ciphertext header.
    pub id: String,
    pub space_id: String,
    pub version: i64,
    pub key: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentLocation {
    pub table: String,
    pub column: String,
    pub row_id: String,
    /// The parent the row belongs to (thread, document or user), so moving the row fails.
    pub owner: String,
}

#[derive(Debug, thiserror::Error)]
#[error("Encrypted content could not be decrypted")]
pub struct ContentDecryptionError(pub String);

impl Default for ContentDecryptionError {
    fn default() -> Self {
        Self("Encrypted content could not be decrypted".to_string())
    }
}

pub type Result<T> = std::result::Result<T, ContentDecryptionError>;

fn content_aad(location: &ContentLocation, space_id: &str) -> Vec<u8> {
    [
        AAD_VERSION,
        location.table.as_str(),
        location.column.as_str(),
        location.row_id.as_str(),
        location.owner.as_str(),
        space_id,
    ]
    .join("\0")
    .into_bytes()
}

pub fn ciphertext_key_id(value: &str) -> Option<&str> {
    let rest = value.strip_prefix(CIPHERTEXT_PREFIX)?;
    let end = rest.find(':')?;
    if end == 0 { None } else { Some(&rest[..end]) }
}

pub fn is_ciphertext(value: &str) -> bool {
    ciphertext_key_id(value).is_some()
}

pub(crate) fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("read from /dev/urandom");
    buf
}

pub fn seal_text(key: &DataKey, location: &ContentLocation, plaintext: &str) -> String {
    let cipher = Aes256Gcm::new_from_slice(&key.key).expect("32-byte AES-256 key");
    let iv = random_bytes(IV_BYTES);
    let aad = content_aad(location, &key.space_id);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: plaintext.as_bytes(),
                aad: &aad,
            },
        )
        .expect("AES-GCM encrypt");
    // aes-gcm appends the 16-byte tag to the ciphertext, matching Node's
    // Buffer.concat([iv, enc, cipher.getAuthTag()]).
    let mut body = Vec::with_capacity(IV_BYTES + ct.len());
    body.extend_from_slice(&iv);
    body.extend_from_slice(&ct);
    format!(
        "{CIPHERTEXT_PREFIX}{}:{}",
        key.id,
        URL_SAFE_NO_PAD.encode(body)
    )
}

pub fn open_text(key: &DataKey, location: &ContentLocation, value: &str) -> Result<String> {
    let key_id = ciphertext_key_id(value).ok_or_else(ContentDecryptionError::default)?;
    if key_id != key.id {
        return Err(ContentDecryptionError(
            "Encrypted content names another key".into(),
        ));
    }
    let body_str = &value[CIPHERTEXT_PREFIX.len() + key_id.len() + 1..];
    let body = URL_SAFE_NO_PAD
        .decode(body_str)
        .map_err(|_| ContentDecryptionError::default())?;
    if body.len() < IV_BYTES + TAG_BYTES {
        return Err(ContentDecryptionError::default());
    }
    let cipher =
        Aes256Gcm::new_from_slice(&key.key).map_err(|_| ContentDecryptionError::default())?;
    let aad = content_aad(location, &key.space_id);
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&body[..IV_BYTES]),
            Payload {
                msg: &body[IV_BYTES..],
                aad: &aad,
            },
        )
        .map_err(|_| ContentDecryptionError::default())?;
    String::from_utf8(pt).map_err(|_| ContentDecryptionError::default())
}

/// TS names, kept as aliases of the seal/open pair.
pub fn encrypt_text(key: &DataKey, location: &ContentLocation, plaintext: &str) -> String {
    seal_text(key, location, plaintext)
}
pub fn decrypt_text(key: &DataKey, location: &ContentLocation, value: &str) -> Result<String> {
    open_text(key, location, value)
}

// ---------------------------------------------------------------------------
// Sealed JSON columns
// ---------------------------------------------------------------------------

fn is_sealed_json(value: &serde_json::Value) -> bool {
    value
        .as_object()
        .and_then(|o| o.get(SEALED_FIELD))
        .and_then(|v| v.as_str())
        .is_some_and(is_ciphertext)
}

/// Seals a JSON column. Arrays seal per element (message blocks), anything else
/// as one value. Each sealed element keeps copies of `plain_keys` scalars so
/// existing JSON filters (`array_contains`, `path`) still match; the sealed
/// copy is the source of truth on read.
pub fn seal_json(
    value: &serde_json::Value,
    plain_keys: &HashSet<String>,
    seal: &dyn Fn(&str) -> String,
) -> serde_json::Value {
    fn one(
        item: &serde_json::Value,
        plain_keys: &HashSet<String>,
        seal: &dyn Fn(&str) -> String,
    ) -> serde_json::Value {
        let mut sealed = serde_json::Map::new();
        if let Some(obj) = item.as_object() {
            for key in plain_keys {
                if let Some(field) = obj.get(key)
                    && (field.is_null()
                        || field.is_string()
                        || field.is_number()
                        || field.is_boolean())
                {
                    sealed.insert(key.clone(), field.clone());
                }
            }
        }
        sealed.insert(
            SEALED_FIELD.to_string(),
            serde_json::Value::String(seal(&serde_json::to_string(item).expect("serialize json"))),
        );
        serde_json::Value::Object(sealed)
    }
    match value {
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|i| one(i, plain_keys, seal)).collect())
        }
        other => one(other, plain_keys, seal),
    }
}

/// Plaintext values pass through, so rows written before encryption stay readable.
pub fn open_json(
    value: &serde_json::Value,
    open: &dyn Fn(&str) -> Result<String>,
) -> Result<serde_json::Value> {
    fn one(
        item: &serde_json::Value,
        open: &dyn Fn(&str) -> Result<String>,
    ) -> Result<serde_json::Value> {
        let sealed = item
            .as_object()
            .and_then(|o| o.get(SEALED_FIELD))
            .and_then(|v| v.as_str());
        match sealed.filter(|_| is_sealed_json(item)) {
            Some(ct) => {
                Ok(serde_json::from_str(&open(ct)?)
                    .map_err(|_| ContentDecryptionError::default())?)
            }
            None => Ok(item.clone()),
        }
    }
    match value {
        serde_json::Value::Array(items) => items.iter().map(|i| one(i, open)).collect(),
        other => one(other, open),
    }
}

pub fn json_key_ids(value: &serde_json::Value) -> Vec<String> {
    let items: Vec<&serde_json::Value> = match value {
        serde_json::Value::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    items
        .iter()
        .filter_map(|item| {
            let ct = item.as_object()?.get(SEALED_FIELD)?.as_str()?;
            if !is_sealed_json(item) {
                return None;
            }
            ciphertext_key_id(ct).map(|id| id.to_string())
        })
        .collect()
}

/// True when a JSON column holds anything not yet sealed. Empty arrays count as sealed.
pub fn json_needs_sealing(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Array(items) => items.iter().any(|i| !is_sealed_json(i)),
        other => !is_sealed_json(other),
    }
}

// ---------------------------------------------------------------------------
// Blind index for search over encrypted messages
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SearchTokenDomain {
    Word,
    Prefix,
    HanPair,
}

impl SearchTokenDomain {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Word => "word",
            Self::Prefix => "prefix",
            Self::HanPair => "han-pair",
        }
    }
}

const MAX_PREFIX: usize = 10;
const MIN_PREFIX: usize = 2;
const MAX_HAN_PAIRS: usize = 512;

fn search_key(key: &DataKey) -> Vec<u8> {
    let hk = Hkdf::<Sha256>::new(None, &key.key);
    let mut out = vec![0u8; 32];
    hk.expand(b"rakazo/search/v1", &mut out)
        .expect("hkdf expand");
    out
}

/// Port of JS `text.normalize("NFKC").toLowerCase()` + `/[\p{L}\p{N}]+/gu` dedup.
///
/// NFKC folding and the `\p{L}`/`\p{N}` category test are exact (via
/// `unicode-normalization` / `unicode-properties`), because the blind-index
/// tokens must match tokens TS indexed: compatibility characters fold
/// (`ﬁ` -> `fi`, `①` -> `1`, fullwidth -> ASCII) and marks such as vowel
/// signs split terms just as the JS regex does.
pub fn search_terms(text: &str) -> Vec<String> {
    use unicode_normalization::UnicodeNormalization as _;
    use unicode_properties::{UnicodeGeneralCategory as _, general_category::GeneralCategoryGroup};
    let lowered: String = text.nfkc().collect::<String>().to_lowercase();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in lowered.chars() {
        if matches!(
            ch.general_category_group(),
            GeneralCategoryGroup::Letter | GeneralCategoryGroup::Number
        ) {
            cur.push(ch);
        } else if !cur.is_empty() {
            if seen.insert(cur.clone()) {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && seen.insert(cur.clone()) {
        out.push(cur);
    }
    out
}

fn token(hmac_key: &[u8], domain: SearchTokenDomain, term: &str) -> i32 {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(hmac_key).expect("hmac key");
    mac.update(format!("{}\0{}", domain.as_str(), term).as_bytes());
    let bytes = mac.finalize().into_bytes();
    i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// JS `/\p{Script=Han}/u`: the 21 ranges Node/V8 reports, so pair tokens
/// match TS over the full Han repertoire (radicals, Ext A–I, compatibility
/// ideographs), not just the common unified blocks.
fn is_han(ch: char) -> bool {
    const HAN_RANGES: &[(u32, u32)] = &[
        (0x2e80, 0x2e99),
        (0x2e9b, 0x2ef3),
        (0x2f00, 0x2fd5),
        (0x3005, 0x3005),
        (0x3007, 0x3007),
        (0x3021, 0x3029),
        (0x3038, 0x303b),
        (0x3400, 0x4dbf),
        (0x4e00, 0x9fff),
        (0xf900, 0xfa6d),
        (0xfa70, 0xfad9),
        (0x16fe2, 0x16fe3),
        (0x16ff0, 0x16ff6),
        (0x20000, 0x2a6df),
        (0x2a700, 0x2b81d),
        (0x2b820, 0x2cead),
        (0x2ceb0, 0x2ebe0),
        (0x2ebf0, 0x2ee5d),
        (0x2f800, 0x2fa1d),
        (0x30000, 0x3134a),
        (0x31350, 0x33479),
    ];
    let cp = ch as u32;
    HAN_RANGES.iter().any(|&(lo, hi)| (lo..=hi).contains(&cp))
}

/// JS `term.slice(0, length)` operates on UTF-16 code units, and `term.length`
/// counts them: an astral character is two units, and a slice ending between
/// the halves yields a lone surrogate, which Node's UTF-8 encoding renders
/// as U+FFFD in the HMAC input. Reproduce both so prefix tokens match TS.
fn js_utf16_len(term: &str) -> usize {
    term.encode_utf16().count()
}

fn js_slice_utf16(term: &str, length: usize) -> String {
    let units: Vec<u16> = term.encode_utf16().take(length).collect();
    char::decode_utf16(units)
        .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

fn han_pairs(terms: &[String]) -> HashSet<String> {
    let mut pairs: HashSet<String> = HashSet::new();
    for term in terms {
        if !term.chars().any(is_han) {
            continue;
        }
        let mut previous: Option<char> = None;
        let mut previous_is_han = false;
        for ch in term.chars() {
            let ch_is_han = is_han(ch);
            if let Some(prev) = previous
                && (previous_is_han || ch_is_han)
            {
                let mut pair = String::new();
                pair.push(prev);
                pair.push(ch);
                pairs.insert(pair);
                if pairs.len() == MAX_HAN_PAIRS {
                    return pairs;
                }
            }
            previous = Some(ch);
            previous_is_han = ch_is_han;
        }
    }
    pairs
}

/// History words and searchable prefixes, with optional adjacent pairs for chat messages.
pub fn search_tokens(
    key: &DataKey,
    words: &str,
    strings: &[String],
    han_pairs_flag: bool,
) -> Vec<i32> {
    let hmac_key = search_key(key);
    let mut tokens: HashSet<i32> = HashSet::new();
    for term in search_terms(words) {
        tokens.insert(token(&hmac_key, SearchTokenDomain::Word, &term));
    }
    let terms = search_terms(&strings.join("\n"));
    for term in &terms {
        for length in MIN_PREFIX..=js_utf16_len(term).min(MAX_PREFIX) {
            tokens.insert(token(
                &hmac_key,
                SearchTokenDomain::Prefix,
                &js_slice_utf16(term, length),
            ));
        }
    }
    if han_pairs_flag {
        for pair in han_pairs(&terms) {
            tokens.insert(token(&hmac_key, SearchTokenDomain::HanPair, &pair));
        }
    }
    let mut out: Vec<i32> = tokens.into_iter().collect();
    out.sort_unstable();
    out
}

/// Tokens every match must contain. Prefix queries use each term's indexed prefix;
/// terms shorter than the minimum prefix cannot be indexed and return none.
pub fn query_search_tokens(key: &DataKey, query: &str, domain: SearchTokenDomain) -> Vec<i32> {
    let hmac_key = search_key(key);
    let terms = search_terms(query);
    match domain {
        SearchTokenDomain::Word => terms.iter().map(|t| token(&hmac_key, domain, t)).collect(),
        SearchTokenDomain::HanPair => han_pairs(&terms)
            .iter()
            .map(|p| token(&hmac_key, domain, p))
            .collect(),
        SearchTokenDomain::Prefix => terms
            .iter()
            .filter(|t| js_utf16_len(t) >= MIN_PREFIX)
            .map(|t| token(&hmac_key, domain, &js_slice_utf16(t, MAX_PREFIX)))
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Artifact files: header naming the key, then 64 KiB AES-GCM segments
// ---------------------------------------------------------------------------

const ARTIFACT_MAGIC: &[u8] = b"RKZA\x01";
const ARTIFACT_CHUNK: usize = 64 * 1024;
const NONCE_PREFIX_BYTES: usize = 8;

pub fn is_sealed_artifact(head: &[u8]) -> bool {
    head.len() >= ARTIFACT_MAGIC.len() && &head[..ARTIFACT_MAGIC.len()] == ARTIFACT_MAGIC
}

pub fn artifact_key_id(head: &[u8]) -> Option<String> {
    if !is_sealed_artifact(head) || head.len() < ARTIFACT_MAGIC.len() + 1 {
        return None;
    }
    let length = head[ARTIFACT_MAGIC.len()] as usize;
    let start = ARTIFACT_MAGIC.len() + 1;
    if head.len() < start + length {
        return None;
    }
    String::from_utf8(head[start..start + length].to_vec()).ok()
}

fn segment_nonce(prefix: &[u8], counter: u32) -> Vec<u8> {
    let mut nonce = vec![0u8; IV_BYTES];
    nonce[..NONCE_PREFIX_BYTES].copy_from_slice(&prefix[..NONCE_PREFIX_BYTES]);
    nonce[NONCE_PREFIX_BYTES..].copy_from_slice(&counter.to_be_bytes());
    nonce
}

fn segment_aad(header: &[u8], space_id: &str, file_id: &str, is_final: bool) -> Vec<u8> {
    let mut aad = Vec::with_capacity(header.len() + space_id.len() + file_id.len() + 4);
    aad.extend_from_slice(header);
    aad.push(0);
    aad.extend_from_slice(space_id.as_bytes());
    aad.push(0);
    aad.extend_from_slice(file_id.as_bytes());
    aad.push(0);
    aad.push(u8::from(is_final));
    aad
}

/// Slice twin of the TS async-generator `sealArtifact`; output layout is identical.
pub fn seal_artifact(key: &DataKey, file_id: &str, source: &[u8]) -> Result<Vec<u8>> {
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
    let cipher =
        Aes256Gcm::new_from_slice(&key.key).map_err(|_| ContentDecryptionError::default())?;
    let mut out = header.clone();
    let mut counter: u32 = 0;
    let emit = |out: &mut Vec<u8>, plaintext: &[u8], is_final: bool, counter: &mut u32| {
        let aad = segment_aad(&header, &key.space_id, file_id, is_final);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&segment_nonce(&prefix, *counter)),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .expect("segment encrypt");
        *counter += 1;
        out.extend_from_slice(&ct);
    };
    let mut chunks: Vec<&[u8]> = source.chunks(ARTIFACT_CHUNK).collect();
    if chunks.is_empty() {
        chunks.push(&[]);
    }
    // The last segment is always shorter than a full one (possibly empty).
    let last_is_full = chunks.last().is_some_and(|c| c.len() == ARTIFACT_CHUNK);
    let n = chunks.len();
    for (i, chunk) in chunks.iter().enumerate() {
        let is_final_seg = i == n - 1 && !last_is_full;
        emit(&mut out, chunk, is_final_seg, &mut counter);
    }
    if last_is_full {
        emit(&mut out, &[], true, &mut counter);
    }
    Ok(out)
}

/// Slice twin of the TS async-generator `openArtifact`.
pub fn open_artifact(
    key_for: &dyn Fn(&str) -> Result<DataKey>,
    file_id: &str,
    source: &[u8],
) -> Result<Vec<u8>> {
    let key_id = artifact_key_id(source)
        .ok_or_else(|| ContentDecryptionError("Encrypted artifact header is malformed".into()))?;
    let header_len = ARTIFACT_MAGIC.len() + 1 + key_id.len() + NONCE_PREFIX_BYTES;
    if source.len() < header_len {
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
    let header = &source[..header_len];
    let prefix = &source[header_len - NONCE_PREFIX_BYTES..header_len];
    let cipher =
        Aes256Gcm::new_from_slice(&key.key).map_err(|_| ContentDecryptionError::default())?;
    let segment = ARTIFACT_CHUNK + TAG_BYTES;
    let body = &source[header_len..];
    let mut out = Vec::new();
    let mut counter: u32 = 0;
    let mut offset = 0;
    while body.len() - offset > segment {
        let sealed = &body[offset..offset + segment];
        let aad = segment_aad(header, &key.space_id, file_id, false);
        let pt = cipher
            .decrypt(
                Nonce::from_slice(&segment_nonce(prefix, counter)),
                Payload {
                    msg: sealed,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                ContentDecryptionError("Encrypted artifact failed authentication".into())
            })?;
        counter += 1;
        out.extend_from_slice(&pt);
        offset += segment;
    }
    let remaining = &body[offset..];
    if remaining.len() >= segment {
        return Err(ContentDecryptionError(
            "Encrypted artifact is truncated".into(),
        ));
    }
    if remaining.len() < TAG_BYTES {
        return Err(ContentDecryptionError(
            "Encrypted artifact is truncated".into(),
        ));
    }
    let aad = segment_aad(header, &key.space_id, file_id, true);
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&segment_nonce(prefix, counter)),
            Payload {
                msg: remaining,
                aad: &aad,
            },
        )
        .map_err(|_| ContentDecryptionError("Encrypted artifact failed authentication".into()))?;
    out.extend_from_slice(&pt);
    Ok(out)
}

mod stream;

pub use stream::{ArtifactOpener, ArtifactSealer};

#[cfg(test)]
mod tests {
    use super::*;

    fn test_key() -> DataKey {
        DataKey {
            id: "key-1".into(),
            space_id: "space-1".into(),
            version: 1,
            key: vec![7u8; 32],
        }
    }
    fn loc() -> ContentLocation {
        ContentLocation {
            table: "Message".into(),
            column: "content".into(),
            row_id: "row-1".into(),
            owner: "thread-1".into(),
        }
    }

    // Independent TS known-vectors, produced outside Rust by a throwaway
    // node:crypto script reimplementing content-crypto.ts encryptText with
    // fixed inputs: key = bytes 0..32 (hex 000102..1f), iv = bytes 0..12
    // (hex 000102030405060708090a0b), keyId/spaceId = key-1/space-1,
    // location = Message/content/row-1/thread-1. See
    // crates/auth/tests/content_crypto_vector.rs for the full recipe.
    fn ts_vector_key() -> DataKey {
        DataKey {
            id: "key-1".into(),
            space_id: "space-1".into(),
            version: 1,
            key: (0u8..32).collect(),
        }
    }
    const TS_VECTOR_HELLO: &str =
        "rkz1:key-1:AAECAwQFBgcICQoLL2e6d6rFsHrmIO3kmPqMpaCFQ3fLlIJ_NvLzxA";
    const TS_VECTOR_UNICODE: &str =
        "rkz1:key-1:AAECAwQFBgcICQoLL8F_d6mK4vkR0rdvDEmdyD6M0l5DO3oeNnblLixiZVk4";
    const TS_VECTOR_EMPTY: &str = "rkz1:key-1:AAECAwQFBgcICQoLY4QtSTUbiEct_StMYhbxjQ";

    #[test]
    fn round_trip() {
        let key = test_key();
        let ct = seal_text(&key, &loc(), "hello rakazo");
        assert!(ct.starts_with("rkz1:key-1:"));
        assert!(is_ciphertext(&ct));
        assert_eq!(ciphertext_key_id(&ct), Some("key-1"));
        assert_eq!(open_text(&key, &loc(), &ct).unwrap(), "hello rakazo");
    }

    #[test]
    fn ts_node_vectors_decrypt_in_rust() {
        let key = ts_vector_key();
        assert_eq!(
            open_text(&key, &loc(), TS_VECTOR_HELLO).unwrap(),
            "hello rakazo"
        );
        assert_eq!(
            open_text(&key, &loc(), TS_VECTOR_UNICODE).unwrap(),
            "héllo ✓ 你好"
        );
        assert_eq!(open_text(&key, &loc(), TS_VECTOR_EMPTY).unwrap(), "");
    }

    #[test]
    fn ts_node_vector_rejects_wrong_aad_key_and_tamper() {
        let key = ts_vector_key();
        let mut wrong_row = loc();
        wrong_row.row_id = "row-2".into();
        assert!(open_text(&key, &wrong_row, TS_VECTOR_HELLO).is_err());
        let mut wrong_owner = loc();
        wrong_owner.owner = "thread-2".into();
        assert!(open_text(&key, &wrong_owner, TS_VECTOR_HELLO).is_err());
        let mut wrong_space = ts_vector_key();
        wrong_space.space_id = "space-2".into();
        assert!(open_text(&wrong_space, &loc(), TS_VECTOR_HELLO).is_err());
        let mut wrong_key = ts_vector_key();
        wrong_key.key[0] ^= 0xff;
        assert!(open_text(&wrong_key, &loc(), TS_VECTOR_HELLO).is_err());
        let mut wrong_id = ts_vector_key();
        wrong_id.id = "key-2".into();
        assert_eq!(
            open_text(&wrong_id, &loc(), TS_VECTOR_HELLO).unwrap_err().0,
            "Encrypted content names another key"
        );
        let mut tampered = TS_VECTOR_HELLO.to_string();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(open_text(&key, &loc(), &tampered).is_err());
    }

    #[test]
    fn round_trip_empty_and_unicode() {
        let key = test_key();
        for pt in ["", "héllo ✓ 你好"] {
            let ct = seal_text(&key, &loc(), pt);
            assert_eq!(open_text(&key, &loc(), &ct).unwrap(), pt);
        }
    }

    #[test]
    fn tamper_fails() {
        let key = test_key();
        let mut ct = seal_text(&key, &loc(), "secret");
        let last = ct.pop().unwrap();
        ct.push(if last == 'A' { 'B' } else { 'A' });
        assert!(open_text(&key, &loc(), &ct).is_err());
    }

    #[test]
    fn aad_mismatch_fails() {
        let key = test_key();
        let ct = seal_text(&key, &loc(), "secret");
        let mut wrong_row = loc();
        wrong_row.row_id = "row-2".into();
        assert!(open_text(&key, &wrong_row, &ct).is_err());
        let mut wrong_table = loc();
        wrong_table.table = "Other".into();
        assert!(open_text(&key, &wrong_table, &ct).is_err());
        let mut wrong_owner = loc();
        wrong_owner.owner = "thread-2".into();
        assert!(open_text(&key, &wrong_owner, &ct).is_err());
        let mut wrong_space = test_key();
        wrong_space.space_id = "space-2".into();
        assert!(open_text(&wrong_space, &loc(), &ct).is_err());
    }

    #[test]
    fn wrong_key_id_fails() {
        let key = test_key();
        let ct = seal_text(&key, &loc(), "secret");
        let mut other = test_key();
        other.id = "key-2".into();
        let msg = open_text(&other, &loc(), &ct).unwrap_err().0;
        assert_eq!(msg, "Encrypted content names another key");
    }

    #[test]
    fn short_body_fails() {
        let key = test_key();
        assert!(open_text(&key, &loc(), "rkz1:key-1:AAAA").is_err());
        assert!(open_text(&key, &loc(), "not-ciphertext").is_err());
    }

    #[test]
    fn ciphertext_key_id_edges() {
        assert_eq!(ciphertext_key_id("rkz1:abc:xyz"), Some("abc"));
        assert_eq!(ciphertext_key_id("rkz1::xyz"), None);
        assert_eq!(ciphertext_key_id("rkz1:abc"), None);
        assert_eq!(ciphertext_key_id("plain"), None);
    }

    #[test]
    fn json_round_trip_and_passthrough() {
        let key = test_key();
        let plain: HashSet<String> = ["type".to_string()].into_iter().collect();
        let value = serde_json::json!([{"type": "text", "body": "hi"}, "plain", 3]);
        let sealed = seal_json(&value, &plain, &|pt| seal_text(&key, &loc(), pt));
        assert_eq!(sealed[0]["type"], "text");
        assert!(is_ciphertext(sealed[0]["$sealed"].as_str().unwrap()));
        assert_eq!(json_key_ids(&sealed), vec!["key-1".to_string(); 3]);
        assert!(json_needs_sealing(&value));
        assert!(!json_needs_sealing(&serde_json::json!([])));
        let opened = open_json(&sealed, &|ct| open_text(&key, &loc(), ct)).unwrap();
        assert_eq!(opened, value);
    }

    #[test]
    fn search_tokens_stable_and_query_subset() {
        let key = test_key();
        let words = "Hello hello Rakazo";
        let strings = vec!["Hello world".to_string()];
        let tokens = search_tokens(&key, words, &strings, false);
        assert_eq!(tokens, search_tokens(&key, words, &strings, false));
        let query = query_search_tokens(&key, "rakazo", SearchTokenDomain::Word);
        assert!(!query.is_empty() && query.iter().all(|t| tokens.contains(t)));
        assert!(query_search_tokens(&key, "a", SearchTokenDomain::Prefix).is_empty());
    }

    /// Node vectors from a throwaway script reimplementing TS
    /// `searchTerms`/`searchTokens`/`querySearchTokens` verbatim
    /// (key bytes `(i*7+1)%256`): NFKC folding, `\p{L}\p{N}` term splits,
    /// and JS UTF-16 prefix lengths must reproduce these exact tokens.
    #[test]
    fn search_tokens_match_node_vectors() {
        let key = DataKey {
            id: "key-1".into(),
            space_id: "space-1".into(),
            version: 1,
            key: (0u8..32)
                .map(|i| i.wrapping_mul(7).wrapping_add(1))
                .collect(),
        };
        assert_eq!(
            search_terms("ﬁle ＡＢＣ ①② İ ﬀ"),
            ["file", "abc", "12", "i", "ff"]
        );
        assert_eq!(
            search_terms("का x"),
            ["क", "x"],
            "a vowel sign (Mc) is not \\p{{L}} and splits the term, as in JS"
        );
        let folded = "ﬁle ＡＢＣ ①② İ ﬀ";
        assert_eq!(
            search_tokens(&key, folded, &[folded.to_string()], false),
            vec![
                -1146243140,
                -669177661,
                -586515856,
                224700879,
                1028644724,
                1109991764,
                1206441610,
                1304858506,
                1582129020,
                1639415115,
                1856933102,
                1860593907
            ]
        );
        let astral = "𠀀𠀁 test";
        assert_eq!(
            search_tokens(&key, astral, &[astral.to_string()], true),
            vec![
                -1489488961,
                -1422804173,
                -1225760024,
                -984084100,
                -818786799,
                -136413730,
                1271013368,
                1530363756,
                1762233678
            ]
        );
        assert_eq!(
            query_search_tokens(&key, "𠀀", SearchTokenDomain::Prefix),
            vec![-984084100],
            "one astral char is JS length 2, so it passes the prefix minimum"
        );
        assert_eq!(
            query_search_tokens(&key, "Ｆｉｌｅ", SearchTokenDomain::Word),
            vec![1028644724]
        );
        let han = "a你b好世界";
        assert_eq!(
            search_tokens(&key, han, &[han.to_string()], true),
            vec![
                -1911064373,
                -1816626374,
                -1786148794,
                -1420188294,
                -1089160938,
                -710134122,
                10320231,
                694422434,
                711626481,
                1311617091,
                1570894352
            ]
        );
    }

    #[test]
    fn artifact_round_trip() {
        let key = test_key();
        for payload in [
            Vec::new(),
            b"small".to_vec(),
            vec![9u8; ARTIFACT_CHUNK + 5],
            vec![3u8; ARTIFACT_CHUNK],
        ] {
            let sealed = seal_artifact(&key, "file-1", &payload).unwrap();
            assert!(is_sealed_artifact(&sealed));
            assert_eq!(artifact_key_id(&sealed).as_deref(), Some("key-1"));
            let opened = open_artifact(
                &|id| {
                    assert_eq!(id, "key-1");
                    Ok(test_key())
                },
                "file-1",
                &sealed,
            )
            .unwrap();
            assert_eq!(opened, payload);
        }
    }

    #[test]
    fn artifact_streaming_matches_slice_form() {
        let key = test_key();
        // Awkward piece sizes around the segment boundary.
        let payload: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        for source in [
            Vec::new(),
            b"small".to_vec(),
            vec![9u8; ARTIFACT_CHUNK - 1],
            vec![3u8; ARTIFACT_CHUNK],
            vec![4u8; ARTIFACT_CHUNK + 1],
            payload.clone(),
        ] {
            let mut sealer = ArtifactSealer::new(&key, "file-1").unwrap();
            let mut sealed = Vec::new();
            for piece in source.chunks(7_919) {
                sealed.extend_from_slice(&sealer.push(piece));
            }
            sealed.extend_from_slice(&sealer.finish());
            // Slice opener reads the streamed seal.
            assert_eq!(
                open_artifact(&|_| Ok(test_key()), "file-1", &sealed).unwrap(),
                source
            );
            // Streamed opener reads both streamed and slice seals.
            let sliced = seal_artifact(&key, "file-1", &source).unwrap();
            for body in [&sealed, &sliced] {
                let head_len = body.len().min(300);
                let mut opener =
                    ArtifactOpener::new(&|_| Ok(test_key()), "file-1", &body[..head_len]).unwrap();
                let mut opened = Vec::new();
                let mut rest = &body[head_len..];
                while !rest.is_empty() {
                    let take = rest.len().min(31_337);
                    opened.extend_from_slice(&opener.push(&rest[..take]).unwrap());
                    rest = &rest[take..];
                }
                opened.extend_from_slice(&opener.finish().unwrap());
                assert_eq!(opened, source);
            }
        }
    }

    #[test]
    fn artifact_tamper_fails() {
        let key = test_key();
        let mut sealed = seal_artifact(&key, "file-1", b"data").unwrap();
        let n = sealed.len();
        sealed[n - 1] ^= 0xff;
        assert!(open_artifact(&|_| Ok(test_key()), "file-1", &sealed).is_err());
        let sealed2 = seal_artifact(&key, "file-1", b"data").unwrap();
        assert!(open_artifact(&|_| Ok(test_key()), "file-2", &sealed2).is_err());
    }
}
