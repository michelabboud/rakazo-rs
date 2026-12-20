//! MSG-9 V4/V5: Sendblue webhooks (chat-adapter-sendblue
//! `handleWebhook`). The signing-secret header is
//! constant-time compared first; typing notices and
//! other services are acknowledged and dropped; an
//! outbound delivery is a status event; an inbound one
//! becomes the message life, group roster included.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::messaging_receive::{Decoded, PlatformConfig, Refused, json_body};
use crate::messaging_rest::{
    encode_sendblue_thread_id, parse_sendblue_statuses, sendblue_group_name, sendblue_participants,
    sendblue_roster_at_ms, sendblue_transport, verify_sendblue_webhook,
};
use crate::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage,
    MessagingOutboundStatus,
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

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
) -> Decoded {
    let secret = platform
        .options
        .get("sendblueSigningSecret")
        .map(String::as_str)
        .unwrap_or_default();
    if !verify_sendblue_webhook(headers, secret) {
        return refused(401, "Unauthorized");
    }
    let payload = match json_body(body, "Bad Request") {
        Ok(payload) => payload,
        Err(decoded) => return decoded,
    };
    if payload.get("is_typing").is_some_and(Value::is_boolean) {
        return Decoded::Ignore;
    }
    let service = field(&payload, "service").unwrap_or_default();
    if !["imessage", "sms", "rcs"].contains(&service.to_ascii_lowercase().as_str()) {
        return Decoded::Ignore;
    }
    let line = platform
        .options
        .get("sendbluePhoneNumber")
        .map(String::as_str)
        .unwrap_or_default();
    if payload.get("is_outbound").and_then(Value::as_bool) == Some(true) {
        let events: Vec<MessagingInboundEvent> = parse_sendblue_statuses(&payload)
            .into_iter()
            .map(|status| {
                MessagingInboundEvent::Status(MessagingOutboundStatus {
                    status_type: "status".to_string(),
                    provider: "sendblue".to_string(),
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
    let Some(handle) = field(&payload, "message_handle") else {
        return Decoded::Ignore;
    };
    let from_number = field(&payload, "from_number").unwrap_or_default();
    let to_number = field(&payload, "to_number").unwrap_or_default();
    let group_id = payload
        .get("group_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let is_direct = group_id.is_none();
    let base_number = if from_number.is_empty() {
        to_number
    } else {
        from_number
    };
    let thread_id = encode_sendblue_thread_id(
        base_number,
        (!to_number.is_empty()).then_some(to_number),
        group_id,
    );
    let participants = if is_direct {
        Vec::new()
    } else {
        sendblue_participants(&payload, line)
    };
    let attachments = match field(&payload, "media_url") {
        Some(url) if !url.is_empty() => vec![MessagingInboundAttachment {
            name: url
                .rsplit('/')
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or("file")
                .split(['?', '#'])
                .next()
                .unwrap_or("file")
                .to_owned(),
            mime_type: String::new(),
            size: None,
            reference: Some(url.to_owned()),
        }],
        _ => Vec::new(),
    };
    let content = field(&payload, "content").unwrap_or_default().to_owned();
    let roster_at_ms = sendblue_roster_at_ms(&payload);
    let sent_at_secs = roster_at_ms.map(|ms| ms.div_euclid(1000));
    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: "sendblue".to_string(),
            transport: sendblue_transport(&payload).map(str::to_owned),
            handle: handle.to_owned(),
            sent_at_secs,
            thread_id,
            is_direct,
            from_label: Some(from_number.to_owned()),
            from: from_number.to_owned(),
            channel_name: sendblue_group_name(&payload).map(str::to_owned),
            participants,
            departures: None,
            content,
            media_url: None,
            mentions_bot: None,
            kind: None,
            reply_thread_id: None,
            sender_is_bot: None,
            roster_at_secs: if is_direct { None } else { sent_at_secs },
            roster_at_ms: if is_direct { None } else { roster_at_ms },
            attachments,
            ..Default::default()
        },
    )])
}
