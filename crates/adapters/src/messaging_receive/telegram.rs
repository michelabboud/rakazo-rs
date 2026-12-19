//! Telegram webhook decoding (W7, W10, W11, W12, W18,
//! W20, W21): secret-token verification, service-message
//! departures, commands dropped, albums combined. The
//! richer sibling of `TelegramSurface::normalize_inbound`
//! (which carries no files or entities): same thread and
//! label rules, extended here for the webhook path.

use serde_json::Value;

use super::albums::{AlbumKey, AlbumPart};
use super::links;
use super::{DecodeBudget, DecodeCtx, Decoded, PlatformConfig, Refused, int_field};
use crate::messaging_rest::{as_record, string_field, verify_telegram_webhook};
use crate::messaging_twa::{
    Departures, MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage,
    TeamChatMessageKind, telegram_media_file_id, telegram_thread_id,
};

struct Parsed {
    part: AlbumPart,
    chat_id: i64,
    topic: Option<i64>,
    media_group_id: Option<String>,
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &std::collections::BTreeMap<String, String>,
    body: &[u8],
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    // Both the token and the secret are required to mount
    // (W7); a post to a bot without a secret is refused.
    let Some(secret) = platform
        .webhook_secret
        .as_deref()
        .filter(|secret| !secret.trim().is_empty())
    else {
        return Decoded::Refused(Refused::invalid_webhook());
    };
    if !verify_telegram_webhook(headers, secret) {
        return Decoded::Refused(Refused::invalid_webhook());
    }
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return Decoded::Refused(Refused {
            status: 400,
            text: "Bad Request".into(),
        });
    };
    let Some(update) = as_record(&payload) else {
        return Decoded::Ignore;
    };
    let Some(message) = update.get("message").and_then(as_record) else {
        return Decoded::Ignore;
    };
    let Some(parsed) = parse_part(platform, message) else {
        return Decoded::Ignore;
    };
    match parsed.media_group_id {
        Some(media_group_id) => {
            let key = AlbumKey {
                adapter_name: platform.adapter_name.clone(),
                chat_id: parsed.chat_id,
                topic: parsed.topic,
                media_group_id,
            };
            let ticket = ctx.albums.submit(key, parsed.part);
            let parts = ctx.albums.finish(&ticket).await;
            Decoded::Events(vec![MessagingInboundEvent::Message(combine(
                platform,
                parts,
                &mut ctx.budget,
            ))])
        }
        None => Decoded::Events(vec![MessagingInboundEvent::Message(single(
            platform,
            parsed.part,
            &mut ctx.budget,
        ))]),
    }
}

fn parse_part(
    platform: &PlatformConfig,
    message: &serde_json::Map<String, Value>,
) -> Option<Parsed> {
    let chat = message.get("chat").and_then(as_record)?;
    let chat_type = string_field(chat, "type").unwrap_or_default();
    // Broadcast channels are not group conversations (W10).
    if chat_type == "channel" {
        return None;
    }
    let is_direct = chat_type == "private";
    if !is_direct && !platform.groups_enabled {
        return None;
    }
    let chat_id = int_field(chat, "id")?;
    let message_id = int_field(message, "message_id")?;
    let from = message.get("from").and_then(as_record);
    let from_id = from.and_then(|record| int_field(record, "id"))?;
    let sender_is_bot = from
        .and_then(|record| record.get("is_bot"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let from_label = from.and_then(|record| {
        string_field(record, "username")
            .map(|username| format!("@{username}"))
            .or_else(|| {
                let first = string_field(record, "first_name").unwrap_or_default();
                let last = string_field(record, "last_name").unwrap_or_default();
                let label = format!("{first} {last}").trim().to_string();
                (!label.is_empty()).then_some(label)
            })
    });
    let text = string_field(message, "text")
        .or_else(|| string_field(message, "caption"))
        .unwrap_or_default()
        .to_owned();
    let entities: Vec<Value> = message
        .get("entities")
        .or_else(|| message.get("caption_entities"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Commands are accepted and dropped, except a deep
    // link's `/start <code>`, an ordinary message (W21).
    if let Some(first) = entities.first().and_then(as_record)
        && string_field(first, "type") == Some("bot_command")
        && first.get("offset").and_then(Value::as_u64) == Some(0)
        && let Some(length) = first
            .get("length")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
        && let Some(word) = links::utf16_slice(&text, 0, length)
    {
        let base = word.split('@').next().unwrap_or(word);
        let total_units = text.encode_utf16().count();
        let rest = links::utf16_slice(&text, length, total_units - length)
            .unwrap_or_default()
            .trim();
        if !(base == "/start" && !rest.is_empty()) {
            return None;
        }
    }

    let mentions_bot = !is_direct
        && platform.bot_username.as_ref().is_some_and(|username| {
            let needle = format!("@{username}");
            text.contains(&needle)
                || entities.iter().any(|entity| {
                    let Some(record) = as_record(entity) else {
                        return false;
                    };
                    if string_field(record, "type") != Some("mention") {
                        return false;
                    }
                    let (Some(offset), Some(length)) = (
                        record.get("offset").and_then(Value::as_u64),
                        record.get("length").and_then(Value::as_u64),
                    ) else {
                        return false;
                    };
                    links::utf16_slice(&text, offset as usize, length as usize)
                        .is_some_and(|span| span.eq_ignore_ascii_case(&needle))
                })
        });

    let native_thread = telegram_thread_id(chat_id, message);
    let thread_id = to_provider_thread(platform, &native_thread);
    let topic = (message.get("is_topic_message") == Some(&Value::Bool(true)))
        .then(|| int_field(message, "message_thread_id"))
        .flatten();
    let departures = message.get("left_chat_member").and_then(|member| {
        let member = as_record(member)?;
        let id = int_field(member, "id")?;
        let address = id.to_string();
        if platform.bot_user_id.as_deref() == Some(address.as_str()) {
            Some(Departures {
                addresses: Vec::new(),
                bot_left: true,
            })
        } else {
            Some(Departures {
                addresses: vec![address],
                bot_left: false,
            })
        }
    });

    let (files, media_url) = collect_files(message);
    Some(Parsed {
        chat_id,
        topic,
        media_group_id: string_field(message, "media_group_id").map(str::to_owned),
        part: AlbumPart {
            message_id,
            thread_id,
            is_direct,
            from: from_id.to_string(),
            from_label,
            sent_at_secs: int_field(message, "date").filter(|date| *date > 0),
            text,
            entities,
            files,
            media_url,
            mentions_bot,
            channel_name: if is_direct {
                None
            } else {
                string_field(chat, "title").map(str::to_owned)
            },
            departures,
            sender_is_bot: sender_is_bot.then_some(true),
        },
    })
}

fn to_provider_thread(platform: &PlatformConfig, native: &str) -> String {
    if platform.adapter_name == platform.provider {
        return native.to_owned();
    }
    let prefix = format!("{}:", platform.adapter_name);
    match native.strip_prefix(&prefix) {
        Some(rest) => format!("{}:{rest}", platform.provider),
        None => native.to_owned(),
    }
}

/// Telegram files are served only to the bot's token, so
/// every file is a credential attachment; the media url
/// keeps the existing file-id convention.
fn collect_files(
    message: &serde_json::Map<String, Value>,
) -> (Vec<MessagingInboundAttachment>, Option<String>) {
    let mut files = Vec::new();
    if let Some(photos) = message.get("photo").and_then(Value::as_array)
        && let Some(last) = photos.last().and_then(as_record)
    {
        files.push(MessagingInboundAttachment {
            name: "photo".into(),
            mime_type: "image/jpeg".into(),
            size: int_field(last, "file_size"),
            reference: string_field(last, "file_id").map(str::to_owned),
        });
    }
    for (key, fallback_name) in [
        ("document", "file"),
        ("video", "video"),
        ("animation", "animation"),
        ("audio", "audio"),
        ("voice", "voice"),
        ("video_note", "video_note"),
        ("sticker", "sticker"),
    ] {
        let Some(record) = message.get(key).and_then(as_record) else {
            continue;
        };
        let name = string_field(record, "file_name")
            .or_else(|| string_field(record, "title"))
            .unwrap_or(fallback_name)
            .to_owned();
        let mime_type = string_field(record, "mime_type")
            .map(str::to_owned)
            .unwrap_or_else(|| match key {
                "voice" => "audio/ogg".into(),
                "video_note" => "video/mp4".into(),
                "sticker" => "image/webp".into(),
                _ => String::new(),
            });
        files.push(MessagingInboundAttachment {
            name,
            mime_type,
            size: int_field(record, "file_size"),
            reference: string_field(record, "file_id").map(str::to_owned),
        });
    }
    (files, telegram_media_file_id(message))
}

fn kind_of(part: &AlbumPart) -> TeamChatMessageKind {
    if part.is_direct {
        TeamChatMessageKind::Direct
    } else if part.mentions_bot {
        TeamChatMessageKind::Mention
    } else {
        TeamChatMessageKind::Ambient
    }
}

fn single(
    platform: &PlatformConfig,
    part: AlbumPart,
    budget: &mut DecodeBudget,
) -> MessagingInboundMessage {
    single_with_content(platform, part, budget, None)
}

fn single_with_content(
    platform: &PlatformConfig,
    part: AlbumPart,
    budget: &mut DecodeBudget,
    content_override: Option<String>,
) -> MessagingInboundMessage {
    let kind = kind_of(&part);
    let mentions_bot = part.mentions_bot.then_some(true);
    let content = match content_override {
        Some(content) => content,
        None => links::render_telegram_text(&part.text, &part.entities, budget),
    };
    MessagingInboundMessage {
        message_type: "message".to_string(),
        provider: platform.provider.clone(),
        handle: part.message_id.to_string(),
        sent_at_secs: part.sent_at_secs,
        thread_id: part.thread_id,
        is_direct: part.is_direct,
        from: part.from,
        from_label: part.from_label,
        channel_name: part.channel_name,
        departures: if part.is_direct {
            None
        } else {
            part.departures
        },
        content,
        media_url: part.media_url,
        mentions_bot,
        kind: Some(kind),
        sender_is_bot: part.sender_is_bot,
        attachments: part.files,
        ..Default::default()
    }
}

/// W20 combining: id, sender and time of the highest-id
/// message; text and links of the first that has text;
/// files of all in id order; a mention if any mentions.
fn combine(
    platform: &PlatformConfig,
    parts: Vec<AlbumPart>,
    budget: &mut DecodeBudget,
) -> MessagingInboundMessage {
    let highest = parts.last().expect("album has a part").clone();
    let text_part = parts
        .iter()
        .find(|part| !part.text.is_empty())
        .unwrap_or(&highest)
        .clone();
    let content = links::render_telegram_text(&text_part.text, &text_part.entities, budget);
    let mut files = Vec::new();
    for part in &parts {
        files.extend(part.files.iter().cloned());
    }
    let mentions_bot = parts.iter().any(|part| part.mentions_bot);
    let media_url = highest
        .media_url
        .clone()
        .or_else(|| parts.iter().find_map(|part| part.media_url.clone()));
    single_with_content(
        platform,
        AlbumPart {
            mentions_bot,
            files,
            media_url,
            ..highest
        },
        budget,
        Some(content),
    )
}
