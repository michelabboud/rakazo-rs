//! MSG-9 V6: Linq texting webhooks. Standard Webhooks
//! verification first; the wrapper's fail-closed pilot
//! scope (DM only, inbound only, configured line only,
//! strict E.164 sender) drops everything else silently;
//! files are dropped and only text reaches the life.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::Value;

use crate::messaging_receive::{Decoded, PlatformConfig, Refused, json_body};
use crate::messaging_rest::{
    linq_event_owner_phone, linq_event_sender_phone, linq_sent_at_ms, linq_transport,
    normalize_e164, parse_linq_statuses, verify_standard_webhooks,
};
use crate::messaging_twa::{
    MessagingInboundEvent, MessagingInboundMessage, MessagingOutboundStatus, TeamChatMessageKind,
};

fn field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn refused(status: u16, text: &str) -> Decoded {
    Decoded::Refused(Refused {
        status,
        text: text.to_owned(),
    })
}

/// TS SDK `parseMessage` text: text/link parts plus the
/// attachment summaries, newline-joined and trimmed.
fn message_text(data: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(list) = data.get("parts").and_then(Value::as_array) {
        for part in list {
            match field(part, "type") {
                Some("text") => {
                    if let Some(text) = field(part, "text") {
                        parts.push(text.to_owned());
                    }
                }
                Some("link") => {
                    if let Some(url) = field(part, "url") {
                        parts.push(url.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(list) = data.get("attachments").and_then(Value::as_array) {
        for attachment in list {
            let kind = field(attachment, "type").unwrap_or("file");
            let name = field(attachment, "filename")
                .or_else(|| field(attachment, "name"))
                .unwrap_or_default();
            let summary = match kind {
                "image" => format!("[image: {name}]"),
                "video" => format!("[video: {name}]"),
                "audio" => format!("[audio: {name}]"),
                _ => format!("[file: {name}]"),
            };
            parts.push(summary);
        }
    }
    parts.join("\n").trim().to_owned()
}

/// The SDK chats lookup for an unknown chat kind: the
/// chats endpoint under the connection's own base, the
/// API key as bearer; any failure leaves the kind unknown.
async fn resolve_chat_is_group(platform: &PlatformConfig, chat_id: &str) -> Option<bool> {
    let api_key = platform.options.get("linqApiKey")?;
    let base = platform
        .options
        .get("linqApiUrl")
        .map(String::as_str)
        .unwrap_or("https://api.linqapp.com/api/partner")
        .trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .ok()?;
    let response = client
        .get(format!("{base}/v3/chats/{chat_id}"))
        .bearer_auth(api_key)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let info: Value = response.json().await.ok()?;
    info.get("is_group").and_then(Value::as_bool)
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
) -> Decoded {
    let secret = platform
        .options
        .get("linqSigningSecret")
        .map(String::as_str)
        .unwrap_or_default();
    let body_text = String::from_utf8_lossy(body);
    if !verify_standard_webhooks(headers, &body_text, &[secret.to_owned()], now_secs * 1000) {
        return refused(401, "Invalid Linq webhook");
    }
    let payload = match json_body(body, "Invalid JSON") {
        Ok(payload) => payload,
        Err(decoded) => return decoded,
    };
    let event_type = field(&payload, "event_type").unwrap_or_default();
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let line = platform
        .options
        .get("linqPhoneNumber")
        .and_then(|value| normalize_e164(Some(value)));

    if matches!(
        event_type,
        "message.sent" | "message.delivered" | "message.read" | "message.failed"
    ) {
        let events: Vec<MessagingInboundEvent> = parse_linq_statuses(&payload, line.as_deref())
            .into_iter()
            .map(|status| {
                MessagingInboundEvent::Status(MessagingOutboundStatus {
                    status_type: "status".to_string(),
                    provider: "linq".to_string(),
                    handle: status.handle,
                    status: status.status,
                    transport: status.transport,
                    error_code: status.error_code,
                })
            })
            .collect();
        return if events.is_empty() {
            Decoded::Ignore
        } else {
            Decoded::Events(events)
        };
    }
    if event_type != "message.received" {
        return Decoded::Ignore;
    }
    // The SDK dispatch accepts only explicit inbound events.
    if field(&data, "direction") != Some("inbound") {
        return Decoded::Ignore;
    }

    let chat = data.get("chat");
    let is_group = chat.and_then(|c| c.get("is_group")) == Some(&Value::Bool(true))
        || data.get("is_group") == Some(&Value::Bool(true));
    // An unknown chat kind resolves through the chats API
    // before delivery; unresolved stays dropped (SDK).
    let kind_known =
        chat.and_then(|c| c.get("is_group")).is_some() || data.get("is_group").is_some();
    if !kind_known {
        let lookup_id = chat
            .and_then(|c| field(c, "id"))
            .or_else(|| field(&data, "chat_id"));
        let resolved = match lookup_id {
            Some(chat_id) => resolve_chat_is_group(platform, chat_id).await,
            None => None,
        };
        if resolved != Some(false) {
            return Decoded::Ignore;
        }
    }
    let is_outbound = field(&data, "direction") == Some("outbound")
        || data.get("is_from_me") == Some(&Value::Bool(true))
        || data.get("sender_handle").and_then(|h| h.get("is_me")) == Some(&Value::Bool(true));
    let sender = linq_event_sender_phone(&data);
    let owner = linq_event_owner_phone(&data);
    if is_group || is_outbound || sender.is_none() || owner.is_none() || owner != line {
        return Decoded::Ignore;
    }
    let sender = sender.expect("checked above");
    let Some(handle) = field(&data, "id") else {
        return Decoded::Ignore;
    };
    let chat_id = chat
        .and_then(|c| field(c, "id"))
        .or_else(|| field(&data, "chat_id"))
        .unwrap_or_default();
    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: "linq".to_string(),
            transport: linq_transport(&data).map(str::to_owned),
            handle: handle.to_owned(),
            sent_at_secs: linq_sent_at_ms(&data).map(|ms| ms.div_euclid(1000)),
            thread_id: format!("linq:{chat_id}"),
            is_direct: true,
            from_label: Some(sender.clone()),
            from: sender,
            channel_name: None,
            participants: Vec::new(),
            departures: None,
            content: message_text(&data),
            media_url: None,
            mentions_bot: None,
            kind: Some(TeamChatMessageKind::Direct),
            reply_thread_id: None,
            sender_is_bot: None,
            roster_at_secs: None,
            attachments: Vec::new(),
            ..Default::default()
        },
    )])
}
