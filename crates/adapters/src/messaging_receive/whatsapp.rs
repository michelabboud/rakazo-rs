//! MSG-9 V1-V3: Meta WhatsApp Cloud API webhooks
//! (chat-adapter-whatsapp `handleWebhook` in the pinned
//! SDK pack). Signature over the raw body first; message
//! and status changes in one delivery decode together,
//! messages first (the frame then applies statuses in
//! order). Media sizes are asked of the media lookup
//! within 2 s and stay unknown on any failure.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value;

use crate::messaging_receive::{DecodeCtx, Decoded, PlatformConfig, Refused, json_body};
use crate::messaging_rest::verify_whatsapp_hub_signature;
use crate::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage,
    MessagingOutboundStatus, TeamChatMessageKind,
};

fn opt<'a>(platform: &'a PlatformConfig, name: &str) -> Option<&'a str> {
    platform.options.get(name).map(String::as_str)
}

fn refused(status: u16, text: &str) -> Decoded {
    Decoded::Refused(Refused {
        status,
        text: text.to_owned(),
    })
}

fn field<'a>(record: &'a Value, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

/// The TS `extractTextContent` table; `None` is an
/// unsupported type the SDK ignores.
fn extract_text(message: &Value) -> Option<String> {
    let kind = field(message, "type")?;
    let body = message.get(kind);
    match kind {
        "text" => body
            .and_then(|b| b.get("body"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        "image" => Some(
            body.and_then(|b| b.get("caption"))
                .and_then(Value::as_str)
                .unwrap_or("[Image]")
                .to_owned(),
        ),
        "document" => Some(
            body.and_then(|b| b.get("caption"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    let name = body
                        .and_then(|b| b.get("filename"))
                        .and_then(Value::as_str)
                        .unwrap_or("file");
                    format!("[Document: {name}]")
                }),
        ),
        "audio" => Some("[Audio message]".to_owned()),
        "voice" => Some("[Voice message]".to_owned()),
        "video" => Some("[Video]".to_owned()),
        "sticker" => Some("[Sticker]".to_owned()),
        "location" => {
            let loc = body?;
            let lat = loc.get("latitude").and_then(Value::as_f64)?;
            let lng = loc.get("longitude").and_then(Value::as_f64)?;
            let mut parts = vec![format!("[Location: {lat}, {lng}")];
            if let Some(name) = loc.get("name").and_then(Value::as_str) {
                parts[0] = format!("[Location: {name}");
            }
            if let Some(address) = loc.get("address").and_then(Value::as_str) {
                parts.push(address.to_owned());
            }
            Some(format!("{}]", parts.join(" - ")))
        }
        _ => None,
    }
}

/// One media object's attachment facts (TS
/// `buildAttachments`): kind word, payload mime, name.
fn media_attachment(message: &Value) -> Option<MessagingInboundAttachment> {
    for (kind, name) in [
        ("image", None),
        ("document", None),
        ("audio", None),
        ("video", None),
        ("voice", Some("voice")),
        ("sticker", Some("sticker")),
    ] {
        let Some(media) = message.get(kind) else {
            continue;
        };
        let id = field(media, "id")?.to_owned();
        let filename = field(media, "filename").map(str::to_owned);
        let attach_name = match (kind, filename) {
            (_, Some(name)) => name,
            ("voice", _) => "voice".to_owned(),
            ("sticker", _) => "sticker".to_owned(),
            _ => kind.to_owned(),
        };
        let _ = name;
        return Some(MessagingInboundAttachment {
            name: attach_name,
            mime_type: field(media, "mime_type").unwrap_or_default().to_owned(),
            size: None,
            reference: Some(id),
        });
    }
    if let Some(loc) = message.get("location") {
        let (Some(lat), Some(lng)) = (
            loc.get("latitude").and_then(Value::as_f64),
            loc.get("longitude").and_then(Value::as_f64),
        ) else {
            return None;
        };
        return Some(MessagingInboundAttachment {
            name: field(loc, "name").unwrap_or("Location").to_owned(),
            mime_type: "application/geo+json".to_owned(),
            size: None,
            reference: Some(format!("https://www.google.com/maps?q={lat},{lng}")),
        });
    }
    None
}

/// Asks the media lookup for the size (and mime when the
/// payload carried none) within 2 s; any failure leaves
/// the size unknown (V2).
async fn enrich_media(platform: &PlatformConfig, attachment: &mut MessagingInboundAttachment) {
    let Some(media_id) = attachment.reference.clone() else {
        return;
    };
    if media_id.starts_with("http") {
        return;
    }
    let Some(token) = opt(platform, "whatsappAccessToken").or(platform.bot_token.as_deref()) else {
        return;
    };
    let base = opt(platform, "whatsappApiUrl")
        .unwrap_or("https://graph.facebook.com/v21.0")
        .trim_end_matches('/');
    let url = format!("{base}/{media_id}");
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
    {
        Ok(client) => client,
        Err(_) => return,
    };
    let Ok(response) = client.get(&url).bearer_auth(token).send().await else {
        return;
    };
    if !response.status().is_success() {
        return;
    }
    let Ok(info) = response.json::<Value>().await else {
        return;
    };
    let size = info.get("file_size").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
    });
    if let Some(size) = size.filter(|size| *size >= 0) {
        attachment.size = Some(size);
    }
    if attachment.mime_type.is_empty()
        && let Some(mime) = field(&info, "mime_type")
    {
        attachment.mime_type = mime.to_owned();
    }
}

/// One resolved identity route (SDK `route` state entry).
#[derive(Clone, Default, PartialEq, Eq)]
struct WaRoute {
    bsuid: Option<String>,
    parent: Option<String>,
    phone: Option<String>,
}

/// Per-mount WhatsApp identity state (SDK alias and route
/// maps, keyed by phone number id then identifier): a
/// sender seen by phone, BSUID and parent id alike keeps
/// one canonical user and one thread.
#[derive(Default)]
pub struct WhatsAppState {
    aliases: Mutex<HashMap<(String, String), String>>,
    routes: Mutex<HashMap<(String, String), WaRoute>>,
}

impl WhatsAppState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The SDK `link`: the first identifier (in order) with
    /// a stored alias decides the canonical id, else the
    /// fallback; every identifier is then aliased to it and
    /// the merged route persisted under it.
    fn link(
        &self,
        phone_number_id: &str,
        identifiers: &[&str],
        fallback: &str,
        merge: impl Fn(&WaRoute) -> WaRoute,
    ) -> String {
        let (Ok(mut aliases), Ok(mut routes)) = (self.aliases.lock(), self.routes.lock()) else {
            return fallback.to_owned();
        };
        let canonical = identifiers
            .iter()
            .find_map(|id| aliases.get(&(phone_number_id.to_owned(), (*id).to_owned())))
            .cloned()
            .unwrap_or_else(|| fallback.to_owned());
        let key = (phone_number_id.to_owned(), canonical.clone());
        let route = routes.get(&key).cloned().unwrap_or_default();
        let updated = merge(&route);
        for id in identifiers {
            aliases.insert(
                (phone_number_id.to_owned(), (*id).to_owned()),
                canonical.clone(),
            );
        }
        if updated != route {
            routes.insert(key, updated);
        }
        canonical
    }
}

fn nonempty(value: Option<&str>) -> Option<String> {
    value.filter(|text| !text.is_empty()).map(str::to_owned)
}

/// The SDK `fields` + `resolve`: identifiers from the
/// system object, the message, then the contact; the fresh
/// canonical id prefers phone, then BSUID, then parent.
fn resolve_identity(
    state: &WhatsAppState,
    message: &Value,
    contact: Option<&Value>,
    phone_number_id: &str,
) -> Option<String> {
    let system = message.get("system");
    let phone = nonempty(system.and_then(|s| field(s, "wa_id")))
        .or_else(|| nonempty(field(message, "from")))
        .or_else(|| nonempty(contact.and_then(|c| field(c, "wa_id"))));
    let bsuid = nonempty(system.and_then(|s| field(s, "user_id")))
        .or_else(|| nonempty(field(message, "from_user_id")))
        .or_else(|| nonempty(contact.and_then(|c| field(c, "user_id"))));
    let parent = nonempty(system.and_then(|s| field(s, "parent_user_id")))
        .or_else(|| nonempty(field(message, "from_parent_user_id")))
        .or_else(|| nonempty(contact.and_then(|c| field(c, "parent_user_id"))));
    let fresh = phone
        .clone()
        .or_else(|| bsuid.clone())
        .or_else(|| parent.clone())?;
    let changed = field(message, "type") == Some("system");
    let source = if changed {
        nonempty(field(message, "from"))
    } else {
        None
    };
    let fallback = source.clone().unwrap_or(fresh);
    let identifiers: Vec<String> = [source, bsuid.clone(), parent.clone(), phone.clone()]
        .into_iter()
        .flatten()
        .collect();
    let refs: Vec<&str> = identifiers.iter().map(String::as_str).collect();
    Some(
        state.link(phone_number_id, &refs, &fallback, |route| WaRoute {
            bsuid: bsuid.clone().or_else(|| route.bsuid.clone()),
            parent: parent.clone().or_else(|| route.parent.clone()),
            phone: if changed {
                phone.clone()
            } else {
                phone.clone().or_else(|| route.phone.clone())
            },
        }),
    )
}

/// The SDK `handleUserIdUpdate`: a rotated BSUID aliases
/// its previous and current identifiers to one canonical
/// user and re-keys the route's phone (V3 companion).
fn apply_user_id_update(state: &WhatsAppState, value: &Value) {
    let phone_number_id = value
        .get("metadata")
        .and_then(|m| field(m, "phone_number_id"))
        .unwrap_or_default();
    let Some(updates) = value.get("user_id_update").and_then(Value::as_array) else {
        return;
    };
    for update in updates {
        let current_bsuid = update
            .get("user_id")
            .and_then(|u| field(u, "current"))
            .map(str::to_owned);
        let current_parent = update
            .get("parent_user_id")
            .and_then(|u| field(u, "current"))
            .map(str::to_owned);
        let wa_id = nonempty(field(update, "wa_id"));
        let identifiers: Vec<String> = [
            update
                .get("user_id")
                .and_then(|u| nonempty(field(u, "previous"))),
            update
                .get("parent_user_id")
                .and_then(|u| nonempty(field(u, "previous"))),
            current_bsuid.clone(),
            current_parent.clone(),
            wa_id.clone(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let Some(fallback) = identifiers.first().cloned() else {
            continue;
        };
        let refs: Vec<&str> = identifiers.iter().map(String::as_str).collect();
        state.link(phone_number_id, &refs, &fallback, |route| WaRoute {
            bsuid: current_bsuid.clone().or_else(|| route.bsuid.clone()),
            parent: current_parent.clone().or_else(|| route.parent.clone()),
            phone: wa_id.clone(),
        });
    }
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    let secret = opt(platform, "whatsappAppSecret").unwrap_or_default();
    let body_text = String::from_utf8_lossy(body);
    if !verify_whatsapp_hub_signature(headers, &body_text, secret) {
        return refused(401, "Invalid signature");
    }
    let payload = match json_body(body, "Invalid JSON") {
        Ok(payload) => payload,
        Err(decoded) => return decoded,
    };
    let mut events: Vec<MessagingInboundEvent> = Vec::new();
    let Some(entries) = payload.get("entry").and_then(Value::as_array) else {
        return Decoded::Events(events);
    };
    for entry in entries {
        let Some(changes) = entry.get("changes").and_then(Value::as_array) else {
            continue;
        };
        for change in changes {
            let Some(value) = change.get("value") else {
                continue;
            };
            // `user_id_update` rotations re-key identities
            // without emitting messages (SDK handleWebhook).
            if field(change, "field") == Some("user_id_update") {
                apply_user_id_update(ctx.whatsapp, value);
                continue;
            }
            if field(change, "field") != Some("messages") {
                continue;
            }
            let phone_number_id = value
                .get("metadata")
                .and_then(|m| field(m, "phone_number_id"))
                .or_else(|| opt(platform, "whatsappPhoneNumberId"))
                .unwrap_or_default()
                .to_owned();
            if let Some(messages) = value.get("messages").and_then(Value::as_array) {
                for message in messages {
                    let contacts = value.get("contacts").and_then(Value::as_array);
                    let contact = contacts.and_then(|list| {
                        list.iter()
                            .find(|c| {
                                (field(message, "from_user_id").is_some()
                                    && field(c, "user_id") == field(message, "from_user_id"))
                                    || (field(message, "from").is_some()
                                        && field(c, "wa_id") == field(message, "from"))
                            })
                            .or_else(|| list.first())
                    });
                    let Some(canonical) =
                        resolve_identity(ctx.whatsapp, message, contact, &phone_number_id)
                    else {
                        continue;
                    };
                    if field(message, "type") == Some("system") {
                        continue;
                    }
                    let Some(handle) = field(message, "id") else {
                        continue;
                    };
                    let Some(content) = extract_text(message) else {
                        continue;
                    };
                    let contact_name = contact
                        .and_then(|c| c.get("profile"))
                        .and_then(|p| {
                            p.get("name")
                                .and_then(Value::as_str)
                                .or_else(|| p.get("username").and_then(Value::as_str))
                        })
                        .map(str::to_owned);
                    let mut attachments = Vec::new();
                    if let Some(mut attachment) = media_attachment(message) {
                        enrich_media(platform, &mut attachment).await;
                        attachments.push(attachment);
                    }
                    events.push(MessagingInboundEvent::Message(MessagingInboundMessage {
                        message_type: "message".to_string(),
                        provider: "whatsapp".to_string(),
                        transport: None,
                        handle: handle.to_owned(),
                        sent_at_secs: field(message, "timestamp")
                            .and_then(|t| t.trim().parse().ok()),
                        thread_id: format!("whatsapp:{phone_number_id}:{canonical}"),
                        is_direct: true,
                        from_label: contact_name,
                        from: canonical,
                        channel_name: None,
                        participants: Vec::new(),
                        departures: None,
                        content,
                        media_url: None,
                        mentions_bot: None,
                        kind: Some(TeamChatMessageKind::Direct),
                        reply_thread_id: None,
                        sender_is_bot: None,
                        roster_at_secs: None,
                        attachments,
                        ..Default::default()
                    }));
                }
            }
            // Statuses of this change, in payload order,
            // after its messages (V3/V18).
            if let Some(statuses) = value.get("statuses").and_then(Value::as_array) {
                for item in statuses {
                    let (Some(handle), Some(raw_status)) = (
                        field(item, "id").filter(|s| !s.is_empty()),
                        field(item, "status").filter(|s| !s.is_empty()),
                    ) else {
                        continue;
                    };
                    events.push(MessagingInboundEvent::Status(MessagingOutboundStatus {
                        status_type: "status".to_string(),
                        provider: "whatsapp".to_string(),
                        handle: handle.to_owned(),
                        status: raw_status.to_uppercase(),
                        transport: None,
                        error_code: item
                            .get("errors")
                            .and_then(Value::as_array)
                            .and_then(|e| e.first())
                            .and_then(|e| e.get("code"))
                            .and_then(Value::as_i64)
                            .map(|c| c.to_string()),
                    }));
                }
            }
        }
    }
    Decoded::Events(events)
}
