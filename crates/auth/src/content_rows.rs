//! Row-level content codec: master-key resolution, space-key wrapping, and
//! the encrypted-model field specs for chat rows. Ported from
//! `packages/db/src/encryption/content-keys.ts` and the `ENCRYPTED_MODELS`
//! registry in `content-encryption.ts`, plus `historySearchText` from
//! `packages/db/src/history/history-text.ts`.
//!
//! Deviations, kept bounded: `resolveEncryptionKey`'s dev-placeholder
//! allowance is not ported (no `ENCRYPTION_KEY` means plaintext mode, never
//! a shared dev key); `ProductsBlock` validation in `productTextLines` is a
//! manual bounded check instead of the zod schema.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::sync::Mutex;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

use crate::content_crypto::{
    ContentDecryptionError, ContentLocation, DataKey, ciphertext_key_id, open_json, open_text,
    seal_json, seal_text, search_tokens,
};
use crate::content_crypto::Result as ContentResult;

pub const DERIVED_MASTER_KEY_ID: &str = "env";
const MASTER_INFO: &[u8] = b"rakazo/content-master-key/v1";
const MASTER_SALT: &[u8] = b"rakazo";
const WRAP_AAD_PREFIX: &str = "rakazo/space-key/v1";

#[derive(Clone, Debug)]
pub struct MasterKey {
    pub id: String,
    pub key: Vec<u8>,
}

fn parse_key_material(value: &str) -> std::result::Result<Vec<u8>, String> {
    let trimmed = value.trim();
    let bytes = if trimmed.len() == 64 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        let mut out = Vec::with_capacity(32);
        let b = trimmed.as_bytes();
        for i in (0..64).step_by(2) {
            let hi = (b[i] as char).to_digit(16).ok_or("bad hex")? as u8;
            let lo = (b[i + 1] as char).to_digit(16).ok_or("bad hex")? as u8;
            out.push((hi << 4) | lo);
        }
        out
    } else {
        URL_SAFE_NO_PAD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::STANDARD.decode(trimmed))
            .map_err(|_| "Each master key must be 32 bytes as hex or base64".to_string())?
    };
    if bytes.len() != 32 {
        return Err("Each master key must be 32 bytes as hex or base64".to_string());
    }
    Ok(bytes)
}

fn valid_master_key_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 32
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// TS `masterKeysFromEnv`: configured `ENCRYPTION_MASTER_KEYS` first (the
/// first wraps new keys), the `ENCRYPTION_KEY`-derived key last (always
/// available for unwrap). Errs on malformed configuration.
pub fn master_keys_from_env(
    getter: &dyn Fn(&str) -> Option<String>,
) -> std::result::Result<Vec<MasterKey>, String> {
    let encryption_key = getter("ENCRYPTION_KEY")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| "ENCRYPTION_KEY is not configured".to_string())?;
    let derived_key = crate::kdf::derive_key(
        encryption_key.as_bytes(),
        MASTER_SALT,
        MASTER_INFO,
        32,
    )
    .map_err(|e| e.to_string())?;
    let derived = MasterKey {
        id: DERIVED_MASTER_KEY_ID.to_string(),
        key: derived_key,
    };
    let mut configured: Vec<MasterKey> = Vec::new();
    if let Some(raw) = getter("ENCRYPTION_MASTER_KEYS") {
        for entry in raw.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            let Some(sep) = entry.find(':') else {
                return Err("ENCRYPTION_MASTER_KEYS entries must look like id:key".to_string());
            };
            let id = &entry[..sep];
            if sep < 1 || !valid_master_key_id(id) || id == DERIVED_MASTER_KEY_ID {
                return Err("ENCRYPTION_MASTER_KEYS entries must look like id:key".to_string());
            }
            configured.push(MasterKey {
                id: id.to_string(),
                key: parse_key_material(&entry[sep + 1..])?,
            });
        }
    }
    let has_duplicate_ids = {
        let mut seen = HashSet::new();
        configured.iter().any(|k| !seen.insert(k.id.clone()))
    };
    if has_duplicate_ids {
        return Err("ENCRYPTION_MASTER_KEYS ids must be unique".to_string());
    }
    configured.push(derived);
    Ok(configured)
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .expect("read from /dev/urandom");
    buf
}

fn wrap_aad(space_id: &str, version: i64) -> Vec<u8> {
    format!("{WRAP_AAD_PREFIX}\0{space_id}\0{version}").into_bytes()
}

/// AES-256-GCM wrap of a fresh space data key (TS `LocalKeyProvider.wrap`).
pub fn wrap_space_key(
    master: &MasterKey,
    space_id: &str,
    version: i64,
    data_key: &[u8],
) -> String {
    let cipher = Aes256Gcm::new_from_slice(&master.key).expect("32-byte master key");
    let iv = random_bytes(12);
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: data_key,
                aad: &wrap_aad(space_id, version),
            },
        )
        .expect("wrap encrypt");
    let mut body = Vec::with_capacity(iv.len() + ct.len());
    body.extend_from_slice(&iv);
    body.extend_from_slice(&ct);
    URL_SAFE_NO_PAD.encode(body)
}

/// Inverse of [`wrap_space_key`]; errors name the master key like TS.
pub fn unwrap_space_key(
    masters: &[MasterKey],
    master_key_id: &str,
    space_id: &str,
    version: i64,
    wrapped: &str,
) -> std::result::Result<Vec<u8>, String> {
    let master = masters
        .iter()
        .find(|m| m.id == master_key_id)
        .ok_or_else(|| format!("Master key {master_key_id} is not configured"))?;
    let body = URL_SAFE_NO_PAD
        .decode(wrapped)
        .map_err(|_| format!("Space key could not be unwrapped with master key {master_key_id}"))?;
    if body.len() < 12 + 16 {
        return Err(format!(
            "Space key could not be unwrapped with master key {master_key_id}"
        ));
    }
    let cipher = Aes256Gcm::new_from_slice(&master.key)
        .map_err(|_| format!("Space key could not be unwrapped with master key {master_key_id}"))?;
    cipher
        .decrypt(
            Nonce::from_slice(&body[..12]),
            Payload {
                msg: &body[12..],
                aad: &wrap_aad(space_id, version),
            },
        )
        .map_err(|_| format!("Space key could not be unwrapped with master key {master_key_id}"))
}

/// Resolved space data keys plus the master keys that unwrap them. The
/// caller owns persistence (PG `space_keys` rows, or nothing in memory);
/// this ring only unwraps, caches, and mints wrap material.
pub struct ContentKeyRing {
    masters: Vec<MasterKey>,
    by_id: Mutex<HashMap<String, DataKey>>,
    current: Mutex<HashMap<String, String>>,
}

impl ContentKeyRing {
    pub fn new(masters: Vec<MasterKey>) -> Self {
        Self {
            masters,
            by_id: Mutex::new(HashMap::new()),
            current: Mutex::new(HashMap::new()),
        }
    }

    /// `Some(ring)` only when `ENCRYPTION_KEY` is configured (plaintext mode
    /// otherwise, matching the TS dev shape without a shared dev key).
    pub fn from_env(getter: &dyn Fn(&str) -> Option<String>) -> Option<Self> {
        let masters = master_keys_from_env(getter).ok()?;
        Some(Self::new(masters))
    }

    pub fn from_process_env() -> Option<Self> {
        Self::from_env(&|name| std::env::var(name).ok())
    }

    pub fn active_master(&self) -> &MasterKey {
        &self.masters[0]
    }

    /// Unwrap one stored space-key record and cache it as current for its
    /// space when it is the highest version seen so far.
    pub fn register_record(
        &self,
        id: &str,
        space_id: &str,
        version: i64,
        master_key_id: &str,
        wrapped_key: &str,
    ) -> std::result::Result<DataKey, String> {
        let key_bytes = unwrap_space_key(&self.masters, master_key_id, space_id, version, wrapped_key)?;
        let data_key = DataKey {
            id: id.to_string(),
            space_id: space_id.to_string(),
            version,
            key: key_bytes,
        };
        let mut current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let replace = match current.get(space_id) {
            Some(existing_id) => {
                let existing_version = self
                    .by_id
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(existing_id)
                    .map(|k| k.version)
                    .unwrap_or(i64::MIN);
                version >= existing_version
            }
            None => true,
        };
        if replace {
            current.insert(space_id.to_string(), id.to_string());
        }
        self.by_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), data_key.clone());
        Ok(data_key)
    }

    pub fn key_by_id(&self, id: &str) -> Option<DataKey> {
        self.by_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub fn current_for_space(&self, space_id: &str) -> Option<DataKey> {
        let current = self.current.lock().unwrap_or_else(|e| e.into_inner());
        let id = current.get(space_id)?.clone();
        drop(current);
        self.key_by_id(&id)
    }

    /// Mint a fresh space key: returns the `DataKey` plus the
    /// `(masterKeyId, wrappedKey)` to persist in `space_keys`.
    pub fn mint_space_key(
        &self,
        id: &str,
        space_id: &str,
        version: i64,
    ) -> (DataKey, String, String) {
        let key_bytes = random_bytes(32);
        let master = self.active_master();
        let wrapped = wrap_space_key(master, space_id, version, &key_bytes);
        let data_key = DataKey {
            id: id.to_string(),
            space_id: space_id.to_string(),
            version,
            key: key_bytes,
        };
        self.by_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), data_key.clone());
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(space_id.to_string(), id.to_string());
        (data_key, master.id.clone(), wrapped)
    }
}

/// Scalars kept readable beside each sealed message block (TS
/// `MESSAGE_BLOCK_PLAIN_KEYS`).
pub const MESSAGE_BLOCK_PLAIN_KEYS: [&str; 6] = [
    "kind",
    "status",
    "channelId",
    "serverId",
    "artifactId",
    "peerInline",
];

/// Scalars kept readable beside each sealed event payload (TS
/// `EVENT_PAYLOAD_PLAIN_KEYS`).
pub const EVENT_PAYLOAD_PLAIN_KEYS: [&str; 5] = [
    "messageId",
    "notice",
    "state",
    "updatedAt",
    "streaming",
];

fn object_blocks(blocks: &serde_json::Value) -> Vec<&serde_json::Value> {
    match blocks.as_array() {
        Some(items) => items
            .iter()
            .filter(|b| b.is_object())
            .collect(),
        None => Vec::new(),
    }
}

fn tool_steps(block: &serde_json::Value) -> Vec<&serde_json::Value> {
    if block.get("kind").and_then(|v| v.as_str()) == Some("steps") {
        match block.get("steps").and_then(|v| v.as_array()) {
            Some(steps) => steps
                .iter()
                .filter(|s| s.get("label").and_then(|v| v.as_str()).is_some())
                .collect(),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    }
}

fn conversation_text(block: &serde_json::Value) -> Vec<String> {
    let kind = block.get("kind").and_then(|v| v.as_str()).unwrap_or_default();
    if kind == "subagent" {
        let mut out = Vec::new();
        if let Some(task) = block.get("task").and_then(|v| v.as_str())
            && !task.is_empty()
        {
            out.push(task.to_string());
        }
        if let Some(result) = block.get("result").and_then(|v| v.as_str())
            && !result.is_empty()
        {
            out.push(result.to_string());
        }
        return out;
    }
    if [
        "text",
        "channel_message",
        "bot_message_received",
        "bot_message_sent",
        "handoff",
    ]
    .contains(&kind)
        && let Some(text) = block.get("text").and_then(|v| v.as_str())
    {
        return vec![text.to_string()];
    }
    Vec::new()
}

/// TS `historyMessageText`: conversation text of a message's blocks.
pub fn history_message_text(blocks: &serde_json::Value) -> String {
    object_blocks(blocks)
        .iter()
        .flat_map(|b| conversation_text(b))
        .collect::<Vec<_>>()
        .join("\n")
}

fn strip_directional_controls(value: &str) -> String {
    value
        .chars()
        .filter(|c| {
            !matches!(
                *c,
                '\u{061c}'
                    | '\u{200e}'
                    | '\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        })
        .collect()
}

fn flat_product_text(value: Option<&str>) -> Option<String> {
    let value = value?;
    let collapsed: String = strip_directional_controls(value)
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

/// TS `productTextLines` with `links: false` for search (bounded manual
/// block validation instead of the zod `ProductsBlock` schema).
pub fn product_search_lines(block: &serde_json::Value) -> Vec<String> {
    if block.get("kind").and_then(|v| v.as_str()) != Some("products") {
        return Vec::new();
    }
    let Some(items) = block.get("items").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .flat_map(|item| {
            let title = flat_product_text(item.get("title").and_then(|v| v.as_str()))?;
            let variant = flat_product_text(item.get("variant").and_then(|v| v.as_str()));
            let details = [
                flat_product_text(item.get("price").and_then(|v| v.as_str())),
                (item.get("inStock").and_then(|v| v.as_bool()) == Some(false))
                    .then(|| "out of stock".to_string()),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            let store = flat_product_text(item.get("store").and_then(|v| v.as_str()));
            let mut line = title;
            if let Some(variant) = variant {
                line.push_str(&format!(" ({variant})"));
            }
            if !details.is_empty() {
                line.push_str(&format!(": {details}"));
            }
            if let Some(store) = store {
                line.push_str(&format!(" ({store})"));
            }
            Some(line)
        })
        .collect()
}

/// TS `historySearchText`: what history search matches.
pub fn history_search_text(blocks: &serde_json::Value) -> String {
    let objs = object_blocks(blocks);
    let steps: Vec<&serde_json::Value> = objs.iter().flat_map(|b| tool_steps(b)).collect();
    let mut parts: Vec<String> = Vec::new();
    let message_text = history_message_text(blocks);
    if !message_text.is_empty() {
        parts.push(message_text);
    }
    for block in &objs {
        let kind = block.get("kind").and_then(|v| v.as_str());
        if matches!(kind, Some("file") | Some("image"))
            && block.get("artifactId").and_then(|v| v.as_str()).is_some()
            && let Some(name) = block.get("name").and_then(|v| v.as_str())
        {
            parts.push(name.to_string());
        }
    }
    for step in &steps {
        if let Some(label) = step.get("label").and_then(|v| v.as_str()) {
            parts.push(label.to_string());
        }
    }
    for step in &steps {
        if let Some(note) = step.get("note").and_then(|v| v.as_str()) {
            parts.push(note.to_string());
        }
    }
    for block in &objs {
        parts.extend(product_search_lines(block));
    }
    parts.retain(|s| !s.is_empty());
    parts.join("\n")
}

/// TS `stringsIn`: every string value in a JSON value, depth-first.
pub fn strings_in(value: &serde_json::Value) -> Vec<String> {
    fn walk(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => {
                for item in items {
                    walk(item, out);
                }
            }
            serde_json::Value::Object(map) => {
                for item in map.values() {
                    walk(item, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(value, &mut out);
    out
}

/// Search tokens for one message write (TS Message spec, han-pairs):
/// words from `historySearchText` over blocks and reply quotes, strings
/// recursively from both.
pub fn message_search_tokens(
    key: &DataKey,
    blocks: &serde_json::Value,
    reply_quotes: Option<&serde_json::Value>,
) -> Vec<i32> {
    let mut words = vec![history_search_text(blocks)];
    let mut strings = strings_in(blocks);
    if let Some(quotes) = reply_quotes {
        words.push(history_search_text(quotes));
        strings.extend(strings_in(quotes));
    }
    search_tokens(key, &words.join("\n"), &strings, true)
}

fn plain_keys_set(keys: &[&str]) -> HashSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

/// Seal `messages.blocks` for storage (TS Message.blocks spec).
pub fn seal_message_blocks(
    key: &DataKey,
    location: &ContentLocation,
    blocks: &serde_json::Value,
) -> serde_json::Value {
    seal_json(blocks, &plain_keys_set(&MESSAGE_BLOCK_PLAIN_KEYS), &|pt| {
        seal_text(key, location, pt)
    })
}

/// Seal `messages.replyQuotes` (no plaintext keys beside the sealed copy).
pub fn seal_reply_quotes(
    key: &DataKey,
    location: &ContentLocation,
    quotes: &serde_json::Value,
) -> serde_json::Value {
    seal_json(quotes, &HashSet::new(), &|pt| seal_text(key, location, pt))
}

/// Seal `events.payload`.
pub fn seal_event_payload(
    key: &DataKey,
    location: &ContentLocation,
    payload: &serde_json::Value,
) -> serde_json::Value {
    seal_json(payload, &plain_keys_set(&EVENT_PAYLOAD_PLAIN_KEYS), &|pt| {
        seal_text(key, location, pt)
    })
}

/// Open a sealed JSON column located at `location`; plaintext (legacy)
/// values pass through. Sealed values naming another space's key fail.
pub fn open_json_located(
    ring: &ContentKeyRing,
    location: &ContentLocation,
    space_id: &str,
    value: &serde_json::Value,
) -> ContentResult<serde_json::Value> {
    // Collect key ids first so the decrypt closure can stay sync.
    let key_ids = crate::content_crypto::json_key_ids(value);
    let mut keys: HashMap<String, DataKey> = HashMap::new();
    for id in &key_ids {
        let key = ring
            .key_by_id(id)
            .ok_or_else(ContentDecryptionError::default)?;
        if key.space_id != space_id {
            return Err(ContentDecryptionError(
                "Encrypted content belongs to another space".to_string(),
            ));
        }
        keys.insert(id.clone(), key);
    }
    open_json(value, &|ct| {
        let key_id = ciphertext_key_id(ct)
            .ok_or_else(ContentDecryptionError::default)?
            .to_string();
        let key = keys
            .get(&key_id)
            .ok_or_else(ContentDecryptionError::default)?;
        open_text(key, location, ct)
    })
}

/// Open a sealed text column (`tasks.prompt`): legacy plaintext passes
/// through; sealed values must name a key of `space_id` (TS `decryptText`
/// under the encrypting client).
pub fn open_prompt_text(
    ring: &ContentKeyRing,
    location: &ContentLocation,
    space_id: &str,
    value: &str,
) -> ContentResult<String> {
    if !crate::content_crypto::is_ciphertext(value) {
        return Ok(value.to_owned());
    }
    let key_id = crate::content_crypto::ciphertext_key_id(value)
        .ok_or_else(ContentDecryptionError::default)?;
    let key = ring
        .key_by_id(key_id)
        .ok_or_else(ContentDecryptionError::default)?;
    if key.space_id != space_id {
        return Err(ContentDecryptionError(
            "Encrypted content belongs to another space".to_string(),
        ));
    }
    open_text(&key, location, value)
}

/// The worker's `rakazo_runs` mirror is Rust-private (no TS twin table):
/// its prompt seals under the space key's bytes with an empty AAD space
/// slot, because the worker loads runs without a space column. The
/// ciphertext still names the real key id, and `tasks.prompt` itself
/// always uses the TS scheme above with the real space.
fn mirror_key(key: &DataKey) -> DataKey {
    DataKey {
        space_id: String::new(),
        ..key.clone()
    }
}

/// Seal a mirror prompt for `rakazo_runs` (see [`mirror_key`]).
pub fn seal_mirror_prompt(key: &DataKey, location: &ContentLocation, plaintext: &str) -> String {
    seal_text(&mirror_key(key), location, plaintext)
}

/// Open a mirror prompt: legacy plaintext passes through; sealed values
/// resolve by the key id in the ciphertext header.
pub fn open_mirror_prompt(
    ring: &ContentKeyRing,
    location: &ContentLocation,
    value: &str,
) -> ContentResult<String> {
    if !crate::content_crypto::is_ciphertext(value) {
        return Ok(value.to_owned());
    }
    let key_id = crate::content_crypto::ciphertext_key_id(value)
        .ok_or_else(ContentDecryptionError::default)?;
    let key = ring
        .key_by_id(key_id)
        .ok_or_else(ContentDecryptionError::default)?;
    open_text(&mirror_key(&key), location, value)
}

/// Query terms for history search: lowercase alphanumeric words.
pub fn search_terms(query: &str) -> Vec<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// TS word-prefix match: every term starts the word-compacted text or a
/// word of it.
pub fn message_matches_search(text: &str, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let words = search_terms(text);
    let compact = words.concat();
    terms.iter().all(|term| {
        compact.starts_with(term.as_str())
            || words.iter().any(|w| w.starts_with(term.as_str()))
    })
}

/// Snippet: the first line containing a matched term, capped at 200 chars.
pub fn search_snippet(text: &str, terms: &[String]) -> String {
    let lower = text.to_lowercase();
    let line = text
        .lines()
        .find(|l| {
            let ll = l.to_lowercase();
            terms.iter().any(|t| ll.contains(t.as_str()))
        })
        .unwrap_or_else(|| text.lines().next().unwrap_or_default());
    let _ = lower;
    line.chars().take(200).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn getter(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> =
            pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn master_keys_from_env_derives_and_parses() {
        let hex = "ab".repeat(32);
        let masters = master_keys_from_env(&getter(&[("ENCRYPTION_KEY", &hex)])).unwrap();
        assert_eq!(masters.len(), 1);
        assert_eq!(masters[0].id, "env");
        assert_eq!(masters[0].key.len(), 32);

        let other = "cd".repeat(32);
        let configured = format!("main:{other}");
        let masters = master_keys_from_env(&getter(&[
            ("ENCRYPTION_KEY", &hex),
            ("ENCRYPTION_MASTER_KEYS", &configured),
        ]))
        .unwrap();
        assert_eq!(masters.len(), 2);
        assert_eq!(masters[0].id, "main");
        assert_eq!(masters[1].id, "env");

        assert!(master_keys_from_env(&getter(&[])).is_err());
        assert!(master_keys_from_env(&getter(&[
            ("ENCRYPTION_KEY", &hex),
            ("ENCRYPTION_MASTER_KEYS", "bad id!:x"),
        ]))
        .is_err());
    }

    #[test]
    fn wrap_unwrap_round_trip_and_wrong_space_fails() {
        let hex = "ab".repeat(32);
        let masters = master_keys_from_env(&getter(&[("ENCRYPTION_KEY", &hex)])).unwrap();
        let raw = vec![7u8; 32];
        let wrapped = wrap_space_key(&masters[0], "space-1", 1, &raw);
        let back = unwrap_space_key(&masters, "env", "space-1", 1, &wrapped).unwrap();
        assert_eq!(back, raw);
        assert!(unwrap_space_key(&masters, "env", "space-2", 1, &wrapped).is_err());
        assert!(unwrap_space_key(&masters, "nope", "space-1", 1, &wrapped).is_err());
    }

    #[test]
    fn ring_mints_registers_and_opens_sealed_blocks() {
        let hex = "ab".repeat(32);
        let ring = ContentKeyRing::from_env(&getter(&[("ENCRYPTION_KEY", &hex)])).unwrap();
        let (key, master_id, wrapped) = ring.mint_space_key("key-1", "space-1", 1);
        assert_eq!(key.space_id, "space-1");

        let ring2 = ContentKeyRing::from_env(&getter(&[("ENCRYPTION_KEY", &hex)])).unwrap();
        let registered = ring2
            .register_record("key-1", "space-1", 1, &master_id, &wrapped)
            .unwrap();
        assert_eq!(registered.key, key.key);
        assert_eq!(ring2.current_for_space("space-1").unwrap().id, "key-1");

        let blocks = serde_json::json!([
            {"kind": "text", "text": "hello world"},
            {"kind": "file", "artifactId": "art-1", "name": "report.pdf"}
        ]);
        let location = ContentLocation {
            table: "messages".to_string(),
            column: "blocks".to_string(),
            row_id: "msg-1".to_string(),
            owner: "thread-1".to_string(),
        };
        let sealed = seal_message_blocks(&key, &location, &blocks);
        // Plain keys survive beside $sealed; text does not.
        let first = &sealed[0];
        assert_eq!(first["kind"], "text");
        assert!(first.get("text").is_none());
        assert!(first.get("$sealed").and_then(|v| v.as_str()).is_some());

        let opened = open_json_located(&ring2, &location, "space-1", &sealed).unwrap();
        assert_eq!(opened, blocks);

        // Wrong owner (moved row) fails authentication.
        let moved = ContentLocation { owner: "thread-2".to_string(), ..location.clone() };
        assert!(open_json_located(&ring2, &moved, "space-1", &sealed).is_err());
        // Legacy plaintext passes through.
        let plain = open_json_located(&ring2, &location, "space-1", &blocks).unwrap();
        assert_eq!(plain, blocks);
    }

    #[test]
    fn history_search_text_and_tokens_cover_text_steps_files_products() {
        let blocks = serde_json::json!([
            {"kind": "text", "text": "Discuss\npricing"},
            {"kind": "file", "artifactId": "a1", "name": "roadmap.pdf"},
            {"kind": "steps", "steps": [
                {"label": "Searched web", "note": "found sources"},
                {"label": 3}
            ]},
            {"kind": "products", "items": [
                {"title": "Widget", "variant": "Large", "price": "$9", "inStock": false, "store": "Shop", "href": "https://x.example/p"}
            ]},
            {"kind": "subagent", "task": "Research rivals", "result": "done"}
        ]);
        let text = history_search_text(&blocks);
        assert!(text.contains("Discuss"), "{text}");
        assert!(text.contains("roadmap.pdf"), "{text}");
        assert!(text.contains("Searched web"), "{text}");
        assert!(text.contains("found sources"), "{text}");
        assert!(text.contains("Widget (Large): $9, out of stock (Shop)"), "{text}");
        assert!(!text.contains("x.example"), "{text}");

        let hex = "ab".repeat(32);
        let ring = ContentKeyRing::from_env(&getter(&[("ENCRYPTION_KEY", &hex)])).unwrap();
        let (key, _, _) = ring.mint_space_key("key-1", "space-1", 1);
        let tokens = message_search_tokens(&key, &blocks, None);
        let query = crate::content_crypto::query_search_tokens(
            &key,
            "pricing",
            crate::content_crypto::SearchTokenDomain::Word,
        );
        assert!(!query.is_empty());
        assert!(query.iter().all(|t| tokens.contains(t)));
    }
}

