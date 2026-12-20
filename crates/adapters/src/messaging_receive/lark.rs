//! MSG-9 V12-V17: Lark webhooks. Signature (when an
//! encrypt key is configured) over timestamp+nonce+key+
//! body, a five-minute window, then AES-256-CBC decrypt
//! of an `encrypt` payload (V13), then the verification
//! token. Only direct
//! (`p2p`) messages from other people become events;
//! mentions resolve to `@name`, image keys are reported
//! as files (bytes are MSG-11's), and the sender-name
//! cache is process state the lookup fills once per
//! person (the lookup itself is not wired in the
//! receiver; the id stands in — recorded deviation).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::messaging_receive::{DecodeCtx, Decoded, PlatformConfig, Refused, constant_time_eq};
use aes::cipher::{BlockDecrypt, KeyInit};

use crate::messaging_rest::{base64_decode, base64url_encode};
use crate::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage, TeamChatMessageKind,
};

/// Sender-name and bot-id caches (TS adapter fields).
#[derive(Default)]
pub struct LarkState {
    users: Mutex<HashMap<String, String>>,
    bot_id: Mutex<Option<String>>,
}

impl LarkState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the bot's own open id once known (tests
    /// and the account-bot lookup feed it).
    pub fn set_bot_id(&self, bot_id: &str) {
        if let Ok(mut slot) = self.bot_id.lock() {
            *slot = Some(bot_id.to_owned());
        }
    }

    fn bot_id(&self) -> Option<String> {
        self.bot_id.lock().ok().and_then(|slot| slot.clone())
    }

    fn sender_label(&self, open_id: &str) -> String {
        let cached = self
            .users
            .lock()
            .ok()
            .and_then(|map| map.get(open_id).cloned());
        cached.unwrap_or_else(|| open_id.to_owned())
    }
}

fn field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn forbidden() -> Decoded {
    Decoded::Refused(Refused {
        status: 403,
        text: "Forbidden".to_owned(),
    })
}

fn opt<'a>(platform: &'a PlatformConfig, name: &str) -> Option<&'a str> {
    platform.options.get(name).map(String::as_str)
}

/// The signature window (TS `withinSignatureWindow`):
/// 1-12 digit seconds within five minutes of now.
fn within_window(timestamp: &str, now_secs: i64) -> bool {
    if timestamp.is_empty()
        || timestamp.len() > 12
        || !timestamp.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    let Ok(ts) = timestamp.parse::<i64>() else {
        return false;
    };
    (now_secs - ts).abs() <= 300
}

fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn header<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers.get(name).map(String::as_str)
}

/// Mentions resolve longest-key-first at a word boundary
/// (TS regex with `(?!\w)`), never inside code blocks.
fn replace_mentions(value: &str, mentions: &[(String, String)]) -> String {
    if mentions.is_empty() {
        return value.to_owned();
    }
    let mut keys: Vec<&(String, String)> = mentions.iter().collect();
    keys.sort_by_key(|(key, _)| std::cmp::Reverse(key.len()));
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let mut matched: Option<(&str, &str)> = None;
        for (key, name) in &keys {
            if value[i..].starts_with(key.as_str()) {
                let after = i + key.len();
                let boundary = bytes
                    .get(after)
                    .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'));
                if boundary {
                    matched = Some((key.as_str(), name.as_str()));
                    break;
                }
            }
        }
        match matched {
            Some((key, name)) => {
                out.push_str(name);
                i += key.len();
            }
            None => {
                let ch_len = utf8_len(bytes[i]);
                out.push_str(&value[i..i + ch_len]);
                i += ch_len;
            }
        }
    }
    out
}

fn utf8_len(first: u8) -> usize {
    if first < 0x80 {
        1
    } else if first >= 0xF0 {
        4
    } else if first >= 0xE0 {
        3
    } else {
        2
    }
}

fn rich_post(parsed: &Value) -> Option<&Value> {
    let posts = parsed.get("post").unwrap_or(parsed);
    if posts.get("content").is_some() {
        return Some(posts);
    }
    posts
        .get("zh_cn")
        .or_else(|| posts.get("en_us"))
        .or_else(|| posts.as_object().and_then(|map| map.values().next()))
}

fn item_text(item: &Value) -> String {
    match field(item, "tag") {
        Some("a") => format!(
            "[{}]({})",
            field(item, "text").unwrap_or_default(),
            field(item, "href").unwrap_or_default()
        ),
        Some("at") => match field(item, "user_name") {
            Some(name) => format!("@{name}"),
            None => field(item, "user_id")
                .map(|id| format!("@{id}"))
                .unwrap_or_else(|| "@unknown".to_owned()),
        },
        Some("text" | "code_block") => field(item, "text").unwrap_or_default().to_owned(),
        _ => String::new(),
    }
}

/// The TS `inboundText` port: plain text, posts with
/// title and rows, code-aware mention handling.
fn inbound_text(content: &str, msg_type: &str, mentions: &[(String, String)]) -> String {
    let plain = |value: &str| replace_mentions(value, mentions);
    if msg_type != "text" && msg_type != "post" {
        return plain("");
    }
    let parsed: Value = match serde_json::from_str(content) {
        Ok(parsed) => parsed,
        Err(_) => return plain(content),
    };
    if let Some(text) = field(&parsed, "text") {
        return plain(text);
    }
    let Some(post) = rich_post(&parsed) else {
        return plain("");
    };
    let rows = post
        .get("content")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_code = rows.iter().any(|row| {
        row.as_array().is_some_and(|items| {
            items
                .iter()
                .any(|item| field(item, "tag") == Some("code_block"))
        })
    });
    if has_code {
        #[derive(Clone)]
        struct Part {
            text: String,
            literal: bool,
        }
        let mut groups: Vec<Vec<Part>> = Vec::new();
        if let Some(title) = field(post, "title") {
            groups.push(vec![Part {
                text: format!("# {title}"),
                literal: false,
            }]);
        }
        for row in rows.iter().filter_map(Value::as_array) {
            let parts: Vec<Part> = row
                .iter()
                .map(|item| Part {
                    text: item_text(item),
                    literal: field(item, "tag") == Some("code_block"),
                })
                .collect();
            if parts.iter().any(|part| !part.text.is_empty()) {
                groups.push(parts);
            }
        }
        let mut parts: Vec<Part> = Vec::new();
        for (index, row) in groups.iter().enumerate() {
            if index > 0 {
                let separator = Part {
                    text: "\n".to_owned(),
                    literal: false,
                };
                match parts.last_mut() {
                    Some(last) if !last.literal => last.text.push_str(&separator.text),
                    _ => parts.push(separator),
                }
            }
            for part in row {
                if part.text.is_empty() {
                    continue;
                }
                match parts.last_mut() {
                    Some(last) if !last.literal && !part.literal => last.text.push_str(&part.text),
                    _ => parts.push(part.clone()),
                }
            }
        }
        for part in parts.iter_mut().filter(|part| !part.literal) {
            part.text = replace_mentions(&part.text, mentions);
        }
        return parts.iter().map(|part| part.text.as_str()).collect();
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(title) = field(post, "title") {
        lines.push(format!("# {title}"));
    }
    for row in rows.iter().filter_map(Value::as_array) {
        lines.push(row.iter().map(item_text).collect());
    }
    plain(
        &lines
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

fn valid_image_key(key: &str) -> bool {
    !key.is_empty()
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn inbound_image_keys(content: &str, msg_type: &str) -> Vec<String> {
    let parsed: Value = match serde_json::from_str(content) {
        Ok(parsed) => parsed,
        Err(_) => return Vec::new(),
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut keys: Vec<String> = Vec::new();
    let mut push = |key: Option<&str>| {
        if let Some(key) = key
            && valid_image_key(key)
            && seen.insert(key.to_owned())
        {
            keys.push(key.to_owned());
        }
    };
    match msg_type {
        "image" => push(field(&parsed, "image_key")),
        "post" => {
            if let Some(post) = rich_post(&parsed)
                && let Some(items) = post.get("content").and_then(Value::as_array).map(|rows| {
                    rows.iter()
                        .flat_map(|r| r.as_array().cloned().unwrap_or_default())
                        .collect::<Vec<_>>()
                })
            {
                for item in items
                    .iter()
                    .filter(|item| field(item, "tag") == Some("img"))
                {
                    push(field(item, "image_key"));
                }
            }
        }
        _ => {}
    }
    keys
}

/// V13 decryption: base64, AES-256-CBC under
/// SHA-256(encrypt key), the first 16 bytes are the IV,
/// PKCS#7 padding; any failure is None (403 upstream).
fn decrypt_payload(encrypt_key: &str, encoded: &str) -> Option<Value> {
    let data = base64_decode(encoded)?;
    if data.len() <= 16 || (data.len() - 16) % 16 != 0 {
        return None;
    }
    let key = Sha256::digest(encrypt_key.as_bytes());
    let Ok(cipher) = aes::Aes256::new_from_slice(&key) else {
        return None;
    };
    let (iv, ciphertext) = data.split_at(16);
    let mut previous: [u8; 16] = iv.try_into().ok()?;
    let mut plain: Vec<u8> = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.as_chunks::<16>().0 {
        let saved = previous;
        let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for (index, byte) in block.iter().enumerate() {
            plain.push(byte ^ saved[index]);
        }
        previous = *chunk;
    }
    let pad = *plain.last()? as usize;
    if pad == 0 || pad > 16 || pad > plain.len() {
        return None;
    }
    if plain[plain.len() - pad..]
        .iter()
        .any(|byte| *byte as usize != pad)
    {
        return None;
    }
    plain.truncate(plain.len() - pad);
    serde_json::from_slice(&plain).ok()
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    let payload: Value = match serde_json::from_slice(body) {
        Ok(payload) => payload,
        Err(_) => {
            return Decoded::Refused(Refused {
                status: 400,
                text: "Invalid JSON".to_owned(),
            });
        }
    };
    if !payload.is_object() {
        return Decoded::Refused(Refused {
            status: 400,
            text: "Invalid JSON".to_owned(),
        });
    }
    let encrypt_key = opt(platform, "larkEncryptKey").unwrap_or_default();
    if !encrypt_key.is_empty() {
        let timestamp = header(headers, "x-lark-request-timestamp").unwrap_or_default();
        let nonce = header(headers, "x-lark-request-nonce").unwrap_or_default();
        let signature = header(headers, "x-lark-signature").unwrap_or_default();
        let expected = sha256_hex(&[
            timestamp.as_bytes(),
            nonce.as_bytes(),
            encrypt_key.as_bytes(),
            body,
        ]);
        if timestamp.is_empty()
            || nonce.is_empty()
            || !constant_time_eq(signature, &expected)
            || !within_window(timestamp, now_secs)
        {
            return forbidden();
        }
    }
    // V13: an encrypted payload decrypts under the
    // configured key before any token check; a missing
    // key or any decryption failure answers 403.
    let payload = if payload.get("encrypt").is_some() {
        let decrypted = if encrypt_key.is_empty() {
            None
        } else {
            payload
                .get("encrypt")
                .and_then(Value::as_str)
                .and_then(|encoded| decrypt_payload(encrypt_key, encoded))
        };
        match decrypted {
            Some(decrypted) => decrypted,
            None => return forbidden(),
        }
    } else {
        payload
    };
    if !payload.is_object() {
        return forbidden();
    }
    let token = payload
        .get("header")
        .and_then(|h| h.get("token"))
        .or_else(|| payload.get("token"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let verification_token = opt(platform, "larkVerificationToken").unwrap_or_default();
    if !constant_time_eq(token, verification_token) {
        return forbidden();
    }
    if field(&payload, "type") == Some("url_verification") {
        let challenge = payload.get("challenge").cloned().unwrap_or(Value::Null);
        return Decoded::Challenge(serde_json::json!({ "challenge": challenge }));
    }
    let event_type = payload
        .get("header")
        .and_then(|h| h.get("event_type"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if event_type != "im.message.receive_v1" {
        return Decoded::Ignore;
    }
    let Some(event) = payload.get("event") else {
        return Decoded::Ignore;
    };
    let (Some(message), Some(sender)) = (event.get("message"), event.get("sender")) else {
        return Decoded::Ignore;
    };
    let bot_id = ctx.lark.bot_id();
    let sender_open_id = sender
        .get("sender_id")
        .and_then(|id| id.get("open_id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    if field(message, "chat_type") != Some("p2p") || bot_id.as_deref() == Some(sender_open_id) {
        return Decoded::Ignore;
    }
    let message_id = field(message, "message_id").unwrap_or_default().to_owned();
    let chat_id = field(message, "chat_id").unwrap_or_default();
    let msg_type = field(message, "message_type").unwrap_or_default();
    let content = field(message, "content").unwrap_or_default();
    let mentions: Vec<(String, String)> = message
        .get("mentions")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|mention| {
                    let key = field(mention, "key")?;
                    Some((
                        key.to_owned(),
                        format!("@{}", field(mention, "name").unwrap_or_default()),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    let text = inbound_text(content, msg_type, &mentions);
    let mentions_bot = bot_id.as_ref().is_some_and(|bot| {
        message
            .get("mentions")
            .and_then(Value::as_array)
            .is_some_and(|list| {
                list.iter().any(|mention| {
                    mention.get("id").and_then(|id| field(id, "open_id")) == Some(bot.as_str())
                })
            })
    });
    let attachments: Vec<MessagingInboundAttachment> = inbound_image_keys(content, msg_type)
        .into_iter()
        .take(rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT)
        .enumerate()
        .map(|(index, key)| MessagingInboundAttachment {
            name: format!("image-{}", index + 1),
            mime_type: String::new(),
            size: None,
            reference: Some(key),
        })
        .collect();
    let from = if sender_open_id.is_empty() {
        "unknown".to_owned()
    } else {
        sender_open_id.to_owned()
    };
    let thread_id = match field(message, "thread_id") {
        Some(thread) => format!(
            "lark:{}:{}",
            base64url_encode(chat_id.as_bytes()),
            base64url_encode(thread.as_bytes())
        ),
        None => format!("lark:{}", base64url_encode(chat_id.as_bytes())),
    };
    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: "lark".to_string(),
            transport: None,
            handle: message_id,
            sent_at_secs: field(message, "create_time")
                .and_then(|t| t.parse::<i64>().ok().map(|ms| ms.div_euclid(1000))),
            thread_id,
            is_direct: true,
            from_label: Some(ctx.lark.sender_label(&from)),
            from,
            channel_name: None,
            participants: Vec::new(),
            departures: None,
            content: text,
            media_url: None,
            mentions_bot: mentions_bot.then_some(true),
            kind: Some(TeamChatMessageKind::Direct),
            reply_thread_id: None,
            sender_is_bot: None,
            roster_at_secs: None,
            attachments,
            ..Default::default()
        },
    )])
}
