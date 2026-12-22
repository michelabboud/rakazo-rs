//! MSG-30 V4-V7: Photon (Spectrum) iMessage receiving
//! by signed webhook (`@photon-ai/chat-adapter-imessage`
//! `handleWebhook` + `verifySpectrumSignature`): HMAC-
//! SHA256 over `v0:{timestamp}:{rawBody}` with the
//! per-project webhook secret, a five-minute timestamp
//! window, non-`messages` events answered 204. Without
//! a webhook secret the vendor adapter refuses (the
//! gRPC stream form is not built, V8). Thread ids are
//! `imessage:<chat guid>` plus `~<line>` when bound
//! (V6); a chat whose guid contains `;-;` is direct,
//! and non-direct chats drop at the surface (V5).
//! Webhook files carry names only, so (as in TS) they
//! never become inbound attachments.

use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

use super::{Decoded, PlatformConfig, Refused, constant_time_eq, json_body};
use crate::messaging_format::tree::parse_markdown;
use crate::messaging_receive::teams_text::plain_text_with_links_added;
use crate::messaging_twa::{MessagingInboundEvent, MessagingInboundMessage};

type HmacSha256 = Hmac<Sha256>;

const SIGNATURE_HEADER: &str = "x-spectrum-signature";
const TIMESTAMP_HEADER: &str = "x-spectrum-timestamp";
const EVENT_HEADER: &str = "x-spectrum-event";
const TIMESTAMP_TOLERANCE_SECS: i64 = 5 * 60;
const THREAD_PREFIX: &str = "imessage:";

const EVENT_CONTENT_TYPES: [&str; 6] = [
    "addMember",
    "removeMember",
    "leaveSpace",
    "rename",
    "avatar",
    "typing",
];

/// `encodePhotonThreadId` (adapter-native form).
pub fn encode_photon_thread_id(chat_guid: &str, phone: Option<&str>) -> String {
    match phone {
        Some(phone) if !phone.is_empty() => format!("{THREAD_PREFIX}{chat_guid}~{phone}"),
        _ => format!("{THREAD_PREFIX}{chat_guid}"),
    }
}

/// `decodePhotonThreadId`: native form back, both
/// parts checked.
pub fn decode_photon_thread_id(thread_id: &str) -> Option<(String, Option<String>)> {
    let rest = thread_id.strip_prefix(THREAD_PREFIX)?;
    let (guid, phone) = match rest.split_once('~') {
        Some((guid, phone)) => (guid, Some(phone.to_owned())),
        None => (rest, None),
    };
    if guid.is_empty() {
        return None;
    }
    Some((guid.to_owned(), phone))
}

/// `isDM` for Photon: the guid carries `;-;`.
pub fn photon_is_dm(chat_guid: &str) -> bool {
    chat_guid.contains(";-;")
}

fn refused(status: u16, text: &str) -> Decoded {
    Decoded::Refused(Refused {
        status,
        text: text.to_owned(),
    })
}

fn header_value(headers: &BTreeMap<String, String>, name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

/// `verifySpectrumSignature`: missing headers and a
/// stale timestamp are 400s, a bad signature a 401.
fn verify_signature(
    secret: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
) -> Result<(), Decoded> {
    let (Some(signature), Some(timestamp)) = (
        header_value(headers, SIGNATURE_HEADER),
        header_value(headers, TIMESTAMP_HEADER),
    ) else {
        return Err(refused(400, "missing signature headers"));
    };
    let Ok(stamp) = timestamp.trim().parse::<f64>() else {
        return Err(refused(400, "stale or invalid timestamp"));
    };
    let age = (now_secs as f64 - stamp).abs();
    if !age.is_finite() || age > TIMESTAMP_TOLERANCE_SECS as f64 {
        return Err(refused(400, "stale or invalid timestamp"));
    }
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(format!("v0:{timestamp}:").as_bytes());
    mac.update(body);
    let expected = format!("v0={}", hex_lower(&mac.finalize().into_bytes()));
    if !constant_time_eq(&expected, &signature) {
        return Err(refused(401, "bad signature"));
    }
    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// `extractText` over a webhook content object.
fn extract_text(content: &Value) -> String {
    match content.get("type").and_then(Value::as_str) {
        Some("text") => content
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("richlink") => content
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("poll") => content
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        Some("reply") => content.get("content").map(extract_text).unwrap_or_default(),
        Some("group") => content
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("content"))
                    .map(extract_text)
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default(),
        _ => String::new(),
    }
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
) -> Decoded {
    // No verifier configured: the vendor adapter
    // refuses before reading the body (V8).
    let Some(secret) = platform
        .options
        .get("photonWebhookSecret")
        .filter(|secret| !secret.trim().is_empty())
    else {
        return refused(
            500,
            "Webhook verification not configured (set IMESSAGE_WEBHOOK_SECRET or supply webhookVerifier)",
        );
    };
    if let Err(decoded) = verify_signature(secret, headers, body, now_secs) {
        return decoded;
    }
    if let Some(event) = header_value(headers, EVENT_HEADER)
        && event != "messages"
    {
        return Decoded::NoContent;
    }
    let payload = match json_body(body, "Invalid JSON body") {
        Ok(value) => value,
        Err(decoded) => return decoded,
    };
    let (Some(message), Some(space)) = (
        payload.get("message").filter(|value| !value.is_null()),
        payload.get("space").filter(|value| !value.is_null()),
    ) else {
        return Decoded::NoContent;
    };
    if payload.get("event").and_then(Value::as_str) != Some("messages") {
        return Decoded::NoContent;
    }
    if message.get("direction").and_then(Value::as_str) == Some("outbound") {
        return Decoded::Ignore;
    }
    let content = message.get("content").cloned().unwrap_or(Value::Null);
    let content_type = content.get("type").and_then(Value::as_str);
    // Reactions and membership/typing notices are
    // events the surface does not take as messages.
    if content_type == Some("reaction")
        || content_type.is_some_and(|kind| EVENT_CONTENT_TYPES.contains(&kind))
    {
        return Decoded::Ignore;
    }
    let chat_guid = space.get("id").and_then(Value::as_str).unwrap_or_default();
    if !photon_is_dm(chat_guid) {
        return Decoded::Ignore;
    }
    let phone = space
        .get("phone")
        .and_then(Value::as_str)
        .filter(|phone| !phone.is_empty())
        .or_else(|| {
            message
                .get("space")
                .and_then(|inner| inner.get("phone"))
                .and_then(Value::as_str)
                .filter(|phone| !phone.is_empty())
        });
    let native_thread_id = encode_photon_thread_id(chat_guid, phone);
    let thread_id = to_provider_thread_id(platform, &native_thread_id);
    let text = extract_text(&content);
    // `plainTextWithLinks` keeps the message text
    // unless a link target was added.
    let delivered = match parse_markdown(&text) {
        Ok(tree) => plain_text_with_links_added(&tree).unwrap_or_else(|| text.clone()),
        Err(_) => text.clone(),
    };
    let sender_id = message
        .get("sender")
        .and_then(|sender| sender.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let handle = message
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: platform.provider.clone(),
            handle,
            thread_id,
            is_direct: true,
            from: sender_id.to_owned(),
            from_label: None,
            content: delivered,
            media_url: None,
            attachments: Vec::new(),
            ..Default::default()
        },
    )])
}

/// Adapter-native thread id to the provider's
/// (`imessage:` becomes `photon:` or `photon-<name>:`).
fn to_provider_thread_id(platform: &PlatformConfig, native: &str) -> String {
    if platform.adapter_name == platform.provider {
        return native.to_owned();
    }
    format!(
        "{}:{}",
        platform.provider,
        native
            .strip_prefix(&format!("{}:", platform.adapter_name))
            .unwrap_or(native)
    )
}
