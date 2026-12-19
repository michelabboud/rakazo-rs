//! Slack webhook decoding (W3-W6, W10, W11, W15-W17,
//! W19): signature and freshness first, then the
//! workspace handshake, then the event. Verification
//! reuses `verify_slack_webhook`; team-room fields reuse
//! `enrich_slack_team_room`.

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value};

use super::links;
use super::{DecodeCtx, Decoded, Installation, PlatformConfig, Refused, int_field};
use crate::messaging_rest::{
    as_record, enrich_slack_team_room, string_field, verify_slack_webhook,
};
use crate::messaging_twa::{
    MessagingInboundAttachment, MessagingInboundEvent, MessagingInboundMessage, TeamChatMessageKind,
};

/// Slack timestamps older/newer than this are refused (W4).
const MAX_CLOCK_SKEW_SECS: i64 = 300;
/// Channel-name lookups answer within this (W17).
const CHANNEL_NAME_TIMEOUT_MS: u64 = 1_000;
/// User-name lookups answer within this (W19).
const USER_NAME_TIMEOUT_MS: u64 = 2_000;

fn timestamp_fresh(headers: &BTreeMap<String, String>, now_secs: i64) -> bool {
    let Some(timestamp) = headers.get("x-slack-request-timestamp") else {
        return false;
    };
    if timestamp.is_empty() || !timestamp.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Ok(sent) = timestamp.parse::<i64>() else {
        return false;
    };
    (now_secs - sent).abs() <= MAX_CLOCK_SKEW_SECS
}

pub(super) async fn decode(
    platform: &PlatformConfig,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_secs: i64,
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    let Some(secret) = &platform.signing_secret else {
        return Decoded::Refused(Refused::invalid_webhook());
    };
    // The signature covers the decoded text: the frame
    // reads the body as text before verifying (W3).
    let body_text = String::from_utf8_lossy(body).into_owned();
    if !timestamp_fresh(headers, now_secs) || !verify_slack_webhook(headers, &body_text, secret) {
        return Decoded::Refused(Refused::invalid_webhook());
    }
    let Ok(payload) = serde_json::from_str::<Value>(&body_text) else {
        return Decoded::Refused(Refused {
            status: 400,
            text: "Bad Request".into(),
        });
    };
    let Some(root) = as_record(&payload) else {
        return Decoded::Refused(Refused {
            status: 400,
            text: "Bad Request".into(),
        });
    };
    if string_field(root, "type") == Some("url_verification") {
        let challenge = match root.get("challenge") {
            Some(value) => serde_json::json!({ "challenge": value }),
            None => serde_json::json!({}),
        };
        return Decoded::Challenge(challenge);
    }

    let (installation, token) = if platform.workspace_mode {
        let Some(team_id) = string_field(root, "team_id") else {
            return Decoded::Refused(Refused {
                status: 400,
                text: "Missing workspace".into(),
            });
        };
        let event = root.get("event").and_then(as_record);
        // Slack reports uninstalls at the top level and,
        // inside event callbacks, as an event type.
        let uninstalled = string_field(root, "type") == Some("app_uninstalled")
            || event.and_then(|e| string_field(e, "type")) == Some("app_uninstalled");
        if uninstalled {
            return Decoded::Uninstalled {
                workspace_id: team_id.to_owned(),
            };
        }
        match ctx.installations.get(team_id).await {
            Ok(Some(installation)) => {
                let token = installation.credential.clone();
                (Some(installation), token)
            }
            Ok(None) => return Decoded::Ignore,
            Err(_) => return Decoded::Refused(Refused::failed()),
        }
    } else {
        (None, platform.bot_token.clone().unwrap_or_default())
    };

    decode_event(platform, &payload, installation.as_ref(), &token, ctx).await
}

async fn decode_event(
    platform: &PlatformConfig,
    payload: &Value,
    installation: Option<&Installation>,
    token: &str,
    ctx: &mut DecodeCtx<'_>,
) -> Decoded {
    let empty: Map<String, Value> = Map::new();
    let root = as_record(payload).unwrap_or(&empty);
    let event = root.get("event").and_then(as_record).unwrap_or(root);
    let event_type = string_field(event, "type").unwrap_or_default();
    let subtype = string_field(event, "subtype");
    // Edits, deletions, joins and topic changes are not
    // messages; file shares and thread broadcasts are.
    let is_message = event_type == "app_mention"
        || (event_type == "message"
            && matches!(
                subtype,
                None | Some("file_share" | "thread_broadcast" | "bot_message")
            ));
    if !is_message {
        return Decoded::Ignore;
    }
    let Some(channel) = string_field(event, "channel") else {
        return Decoded::Ignore;
    };
    let Some(ts) = string_field(event, "ts") else {
        return Decoded::Ignore;
    };
    let is_direct = string_field(event, "channel_type") == Some("im") || channel.starts_with('D');
    let bot_profile = event.get("bot_profile").and_then(as_record);
    let Some(from_raw) = string_field(event, "user")
        .or_else(|| string_field(event, "bot_id"))
        .or_else(|| bot_profile.and_then(|profile| string_field(profile, "id")))
    else {
        return Decoded::Ignore;
    };
    // Each installation's bot is its own Slack user.
    let bot_id = installation
        .and_then(|inst| inst.bot_user_id.as_deref())
        .or(platform.bot_id.as_deref());
    // The bot's own messages are dropped (W10).
    if bot_id == Some(from_raw) {
        return Decoded::Ignore;
    }

    let text_raw = string_field(event, "text").unwrap_or_default();
    let mentions_bot = !is_direct
        && (event_type == "app_mention"
            || bot_id.is_some_and(|bot_id| {
                text_raw.contains(&format!("<@{bot_id}>"))
                    || text_raw.contains(&format!("<@{bot_id}|"))
            }));
    let enrichment = enrich_slack_team_room(is_direct, mentions_bot, payload);

    // An event naming another workspace is an error (W15).
    if let Some(installation) = installation
        && enrichment.workspace_id.as_deref() != Some(installation.workspace_id.as_str())
    {
        return Decoded::Refused(Refused::failed());
    }

    // Names (W19): the sender's and every mentioned user's.
    let mut user_names: BTreeMap<String, String> = BTreeMap::new();
    if !token.is_empty() {
        let mut wanted: Vec<String> = vec![from_raw.to_owned()];
        for id in links::slack_mention_ids(text_raw) {
            if !wanted.contains(&id) {
                wanted.push(id);
            }
        }
        for id in wanted.iter().take(21) {
            let looked_up = tokio::time::timeout(
                Duration::from_millis(USER_NAME_TIMEOUT_MS),
                ctx.names.user_name(token, id),
            )
            .await
            .ok()
            .flatten();
            if let Some(name) = looked_up {
                user_names.insert(id.clone(), name);
            }
        }
    }
    let from_label = user_names
        .get(from_raw)
        .filter(|name| *name != from_raw)
        .cloned();

    // Group names come from the platform within 1 s (W17).
    let channel_name = if is_direct || token.is_empty() {
        None
    } else {
        tokio::time::timeout(
            Duration::from_millis(CHANNEL_NAME_TIMEOUT_MS),
            ctx.names.channel_name(token, channel),
        )
        .await
        .ok()
        .flatten()
    };

    let mut attachments: Vec<MessagingInboundAttachment> = Vec::new();
    let mut media_url: Option<String> = None;
    let mut public_urls: Vec<String> = Vec::new();
    if let Some(files) = event.get("files").and_then(Value::as_array) {
        for file in files {
            let Some(file) = as_record(file) else {
                continue;
            };
            let name = string_field(file, "name")
                .or_else(|| string_field(file, "title"))
                .or_else(|| string_field(file, "filetype"))
                .unwrap_or("file")
                .to_owned();
            let mime_type = string_field(file, "mimetype")
                .unwrap_or_default()
                .to_owned();
            let size = int_field(file, "size");
            if let Some(url_private) = string_field(file, "url_private") {
                attachments.push(MessagingInboundAttachment {
                    name,
                    mime_type,
                    size,
                    reference: Some(url_private.to_owned()),
                });
            } else if let Some(url) =
                string_field(file, "permalink").or_else(|| string_field(file, "url"))
            {
                if media_url.is_none() {
                    media_url = Some(url.to_owned());
                }
                public_urls.push(url.to_owned());
            }
        }
    }

    let rendered = links::render_slack_text(text_raw, &user_names, &mut ctx.budget);
    let mut content_parts: Vec<String> = Vec::new();
    if !rendered.is_empty() {
        content_parts.push(rendered);
    }
    content_parts.extend(public_urls);
    let content = content_parts.join("\n");

    let thread_ts = string_field(event, "thread_ts");
    let mut thread_id = format!("{}:{channel}", platform.provider);
    if let Some(thread_ts) = thread_ts
        && thread_ts != ts
    {
        thread_id.push(':');
        thread_id.push_str(thread_ts);
    }
    let (handle, from, thread_id, conversation_key) = match installation {
        Some(installation) => {
            let scoped_thread = format!(
                "{}~{}:{}",
                platform.provider,
                installation.id,
                &thread_id[platform.provider.len() + 1..]
            );
            (
                format!("{}:{ts}", installation.workspace_id),
                format!("{}:{from_raw}", installation.workspace_id),
                scoped_thread,
                Some(format!("{}:{channel}", installation.id)),
            )
        }
        None => (
            ts.to_owned(),
            from_raw.to_owned(),
            thread_id,
            enrichment.conversation_key.clone(),
        ),
    };

    Decoded::Events(vec![MessagingInboundEvent::Message(
        MessagingInboundMessage {
            message_type: "message".to_string(),
            provider: platform.provider.clone(),
            handle,
            thread_id,
            is_direct,
            from,
            from_label,
            channel_name,
            content,
            media_url,
            attachments,
            mentions_bot: mentions_bot.then_some(true),
            kind: enrichment.kind.map(|kind| match kind {
                "mention" => TeamChatMessageKind::Mention,
                "ambient" => TeamChatMessageKind::Ambient,
                _ => TeamChatMessageKind::Direct,
            }),
            reply_thread_id: enrichment.reply_thread_id,
            sender_is_bot: enrichment.sender_is_bot.then_some(true),
            workspace_id: enrichment.workspace_id.clone(),
            installation_id: installation.map(|inst| inst.id.clone()),
            conversation_key,
            installation_space_id: installation.map(|inst| inst.space_id.clone()),
            installation_bot_id: installation.map(|inst| inst.bot_id.clone()),
            ..Default::default()
        },
    )])
}
