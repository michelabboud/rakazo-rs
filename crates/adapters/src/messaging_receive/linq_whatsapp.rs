//! MSG-9 V7-V11: Linq WhatsApp (Beta API) webhooks.
//! Standard Webhooks verification over one or more
//! rotation secrets; statuses peek like the frame does;
//! a received message is resolved through its chat
//! (payload first, the chats lookup only when the
//! payload cannot decide), market/recipient gated, and
//! carried by the canonical phone digits. A failed chat
//! lookup refuses 503 so Meta retries rather than drops.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde_json::Value;

use crate::messaging_receive::{Decoded, PlatformConfig, Refused, json_body};
use crate::messaging_rest::{
    is_whatsapp_recipient_eligible, linq_whatsapp_sent_at_ms, normalize_whatsapp_e164,
    normalize_whatsapp_phone_digits, parse_linq_whatsapp_statuses, parse_whatsapp_allowed_markets,
    parse_whatsapp_allowed_recipients, verify_standard_webhooks,
};
use crate::messaging_twa::{
    MessagingInboundEvent, MessagingInboundMessage, MessagingOutboundStatus, TeamChatMessageKind,
};

const DEFAULT_BASE_URL: &str = "https://whatsapp.messages.api.linqapp.com/v1";

fn field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn refused(status: u16, text: &str) -> Decoded {
    Decoded::Refused(Refused {
        status,
        text: text.to_owned(),
    })
}

fn opt<'a>(platform: &'a PlatformConfig, name: &str) -> Option<&'a str> {
    platform.options.get(name).map(String::as_str)
}

struct ChatInfo {
    customer: Option<String>,
    customer_kind: Option<String>,
    from: Option<String>,
}

/// The chats lookup (TS `fetchChat`): 404 is a miss the
/// caller reads as "no chat"; any other failure is the
/// refusal, never an accepted gap.
async fn fetch_chat(platform: &PlatformConfig, chat_id: &str) -> Result<Option<ChatInfo>, Decoded> {
    let base = opt(platform, "linqWhatsappApiUrl")
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/');
    let api_key = opt(platform, "linqWhatsappApiKey").unwrap_or_default();
    let url = format!("{base}/chats/{}", percent_encode(chat_id));
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|_| refused(503, "Unable to resolve WhatsApp chat"))?;
    let response = client
        .get(&url)
        .bearer_auth(api_key)
        .send()
        .await
        .map_err(|_| refused(503, "Unable to resolve WhatsApp chat"))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(refused(503, "Unable to resolve WhatsApp chat"));
    }
    let Ok(record) = response.json::<Value>().await else {
        return Ok(None);
    };
    Ok(Some(ChatInfo {
        customer: field(&record, "customer").map(str::to_owned),
        customer_kind: field(&record, "customer_kind").map(str::to_owned),
        from: normalize_whatsapp_e164(field(&record, "from")),
    }))
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn inbound_text(parts: Option<&Value>) -> String {
    let Some(list) = parts.and_then(Value::as_array) else {
        return String::new();
    };
    list.iter()
        .filter(|part| field(part, "type") == Some("text"))
        .filter_map(|part| field(part, "body").filter(|body| !body.is_empty()))
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
) -> Decoded {
    let secrets: Vec<String> = opt(platform, "linqWhatsappSigningSecret")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect();
    let body_text = String::from_utf8_lossy(body);
    if !verify_standard_webhooks(headers, &body_text, &secrets, now_secs * 1000) {
        return refused(401, "Invalid Linq WhatsApp webhook signature");
    }
    let payload = match json_body(body, "Invalid JSON") {
        Ok(payload) => payload,
        Err(decoded) => return decoded,
    };
    let data = payload.get("data").cloned().unwrap_or(Value::Null);
    let message = data.get("message").cloned().unwrap_or(Value::Null);
    let configured_line = opt(platform, "linqWhatsappPhoneNumber")
        .and_then(|value| normalize_whatsapp_e164(Some(value)));

    // Statuses peek for every signed event type (V8).
    let mut events: Vec<MessagingInboundEvent> =
        parse_linq_whatsapp_statuses(&payload, configured_line.as_deref())
            .into_iter()
            .map(|status| {
                MessagingInboundEvent::Status(MessagingOutboundStatus {
                    status_type: "status".to_string(),
                    provider: "linq-whatsapp".to_string(),
                    handle: status.handle,
                    status: status.status,
                    transport: status.transport,
                    error_code: status.error_code,
                })
            })
            .collect();

    if field(&payload, "type") != Some("message.received") {
        return if events.is_empty() {
            Decoded::Ignore
        } else {
            Decoded::Events(events)
        };
    }
    if field(&message, "direction") != Some("inbound") {
        return Decoded::Ignore;
    }
    let Some(message_id) = field(&message, "id") else {
        return Decoded::Ignore;
    };
    let chat_id = field(&message, "chat_id")
        .or_else(|| field(&data, "chat_id"))
        .map(str::to_owned);
    // The chat resolves the sender when the payload cannot
    // decide (V9): payload fields first, lookup second.
    let payload_from = normalize_whatsapp_e164(field(&message, "from"))
        .or_else(|| normalize_whatsapp_e164(field(&data, "from")));
    let payload_customer = field(&message, "customer").map(str::to_owned);
    let payload_kind = field(&message, "customer_kind").map(str::to_owned);
    // The lookup fills only the missing fields; a present
    // customer kind (even an unknown one) is never replaced.
    let needs_lookup =
        payload_from.is_none() || payload_customer.is_none() || payload_kind.is_none();
    let (mut customer, mut customer_kind, mut from) =
        (payload_customer, payload_kind, payload_from);
    if needs_lookup {
        let Some(chat_id) = &chat_id else {
            return Decoded::Ignore;
        };
        match fetch_chat(platform, chat_id).await {
            Ok(Some(info)) => {
                if customer.is_none() {
                    customer = info.customer;
                }
                if customer_kind.is_none() {
                    customer_kind = info.customer_kind;
                }
                if from.is_none() {
                    from = info.from;
                }
            }
            Ok(None) => return Decoded::Ignore,
            Err(decoded) => return decoded,
        }
    }
    let Some(line_from) = from else {
        return Decoded::Ignore;
    };
    if Some(&line_from) != configured_line.as_ref() {
        return Decoded::Ignore;
    }
    let Some(customer) = customer else {
        return Decoded::Ignore;
    };
    let Some(canonical) = normalize_whatsapp_phone_digits(Some(&customer)) else {
        return Decoded::Ignore;
    };
    let markets: BTreeSet<String> = parse_whatsapp_allowed_markets(
        &opt(platform, "linqWhatsappAllowedMarkets")
            .map(|v| vec![v.to_owned()])
            .unwrap_or_default(),
    )
    .unwrap_or_default()
    .into_iter()
    .collect();
    let recipients = opt(platform, "linqWhatsappAllowedRecipients").map(|v| {
        parse_whatsapp_allowed_recipients(&[v.to_owned()])
            .unwrap_or_default()
            .into_iter()
            .collect::<BTreeSet<String>>()
    });
    if !is_whatsapp_recipient_eligible(
        &customer,
        customer_kind.as_deref(),
        &markets,
        recipients.as_ref(),
    ) {
        return Decoded::Ignore;
    }
    let text = inbound_text(message.get("parts"));
    if text.is_empty() && message.get("parts").is_none() {
        return Decoded::Ignore;
    }
    let chat_id = chat_id.unwrap_or_default();
    events.push(MessagingInboundEvent::Message(MessagingInboundMessage {
        message_type: "message".to_string(),
        provider: "linq-whatsapp".to_string(),
        transport: None,
        handle: message_id.to_owned(),
        sent_at_secs: linq_whatsapp_sent_at_ms(&payload).map(|ms| ms.div_euclid(1000)),
        thread_id: format!("linq-whatsapp:{chat_id}"),
        is_direct: true,
        from_label: Some(canonical.clone()),
        from: canonical,
        channel_name: None,
        participants: Vec::new(),
        departures: None,
        content: text,
        media_url: None,
        mentions_bot: None,
        kind: Some(TeamChatMessageKind::Direct),
        reply_thread_id: None,
        sender_is_bot: None,
        roster_at_secs: None,
        attachments: Vec::new(),
        ..Default::default()
    }));
    Decoded::Events(events)
}
