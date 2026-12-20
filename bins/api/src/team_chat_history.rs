//! MSG-14: thread history for the team-chat bridge
//! (TS surface `fetchThreadHistory` over Slack's
//! `conversations.replies`, `createMessagingTeamChatHistory`).

use std::collections::BTreeMap;
use std::time::Duration;

use rakazo_adapters::messaging_receive::{DecodeBudget, links};
use rakazo_adapters::messaging_twa::{MessagingInboundAttachment, MessagingInboundMessage};

use crate::team_chat::{
    TEAM_CHAT_THREAD_HISTORY_LIMIT, TeamChatBridge, TeamChatInbound, to_team_chat_inbound,
};

const HISTORY_TIMEOUT: Duration = Duration::from_secs(1);

/// Percent-encodes one Slack API query value.
fn query_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// The channel segment of a Slack thread id, scoped or
/// plain (`slack~<installation>:<channel>[:<ts>]`).
fn channel_of(thread_id: &str) -> Option<String> {
    let rest = thread_id.split_once(':')?.1;
    let channel = rest.split(':').next().unwrap_or("");
    (!channel.is_empty()).then(|| channel.to_owned())
}

impl TeamChatBridge {
    /// Fetches the thread messages before the live one
    /// (TS surface `fetchThreadHistory` over Slack's
    /// `conversations.replies`): the parent named last,
    /// at most the history limit, each mapped and forced
    /// to ambient history of the live conversation.
    pub(crate) async fn fetch_slack_history(
        &self,
        live: &TeamChatInbound,
    ) -> Result<Vec<TeamChatInbound>, String> {
        let parent = live
            .reply_thread_id
            .clone()
            .ok_or_else(|| "no reply thread".to_owned())?;
        let channel = channel_of(&live.conversation_id).ok_or_else(|| "no channel".to_owned())?;
        let before = live
            .event_id
            .rsplit(':')
            .next()
            .unwrap_or(&live.event_id)
            .to_owned();
        let token = self
            .direct
            .tokens
            .token("slack", self.installation_id.as_deref())
            .await
            .ok_or_else(|| "slack bot token unavailable".to_owned())?;
        let base = self.slack_api_base.clone();
        let installation_id = self.installation_id.clone();
        let history = async move {
            let client = reqwest::Client::new();
            let url = format!(
                "{base}/conversations.replies?channel={}&ts={}&limit=1000",
                query_encode(&channel),
                query_encode(&parent)
            );
            let value: serde_json::Value = client
                .get(&url)
                .bearer_auth(&token)
                .send()
                .await
                .map_err(|error| error.to_string())?
                .error_for_status()
                .map_err(|error| error.to_string())?
                .json()
                .await
                .map_err(|error| error.to_string())?;
            if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
                return Err(value
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("slack history failed")
                    .to_owned());
            }
            let messages = value
                .get("messages")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_default();
            let end = messages
                .iter()
                .position(|item| {
                    item.get("ts").and_then(serde_json::Value::as_str) == Some(before.as_str())
                })
                .ok_or_else(|| "before message absent".to_owned())?;
            let slice: Vec<serde_json::Value> = messages[..end]
                .iter()
                .rev()
                .take(TEAM_CHAT_THREAD_HISTORY_LIMIT)
                .rev()
                .cloned()
                .collect();
            let names = slack_user_names(&client, &base, &token, &slice).await;
            Ok::<Vec<TeamChatInbound>, String>(map_history(
                &slice,
                live,
                installation_id.as_deref(),
                &channel,
                &parent,
                &names,
            ))
        };
        match tokio::time::timeout(HISTORY_TIMEOUT, history).await {
            Ok(outcome) => outcome,
            Err(_) => Err("team chat thread history timed out".to_owned()),
        }
    }
}

/// Display names for the replies' senders (Slack
/// `users.info`), best effort per sender.
async fn slack_user_names(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    messages: &[serde_json::Value],
) -> BTreeMap<String, String> {
    let mut ids: Vec<String> = Vec::new();
    for message in messages {
        if let Some(user) = message.get("user").and_then(serde_json::Value::as_str)
            && !ids.iter().any(|seen| seen == user)
        {
            ids.push(user.to_owned());
        }
    }
    let mut names = BTreeMap::new();
    for id in ids {
        let url = format!("{base}/users.info?user={}", query_encode(&id));
        let response = client.get(&url).bearer_auth(token).send().await;
        let value = match response {
            Ok(response) => match response.error_for_status() {
                Ok(response) => match response.json::<serde_json::Value>().await {
                    Ok(value) => value,
                    Err(_) => continue,
                },
                Err(_) => continue,
            },
            Err(_) => continue,
        };
        let profile = value.get("user").and_then(|user| user.get("profile"));
        let label = ["display_name", "real_name", "name"]
            .iter()
            .find_map(|field| {
                profile
                    .and_then(|profile| profile.get(*field))
                    .and_then(serde_json::Value::as_str)
                    .filter(|label| !label.is_empty())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| id.clone());
        names.insert(id, label);
    }
    names
}

/// Maps Slack replies to ambient history messages of
/// the live conversation (TS
/// `createMessagingTeamChatHistory`): each reply goes
/// through the live mapping, then conversation fields
/// are forced to the live message's.
fn map_history(
    slice: &[serde_json::Value],
    live: &TeamChatInbound,
    installation_id: Option<&str>,
    channel: &str,
    parent: &str,
    names: &BTreeMap<String, String>,
) -> Vec<TeamChatInbound> {
    let mut budget = DecodeBudget::default();
    let mut mapped_all = Vec::new();
    for item in slice {
        let Some(ts) = item.get("ts").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if item.get("subtype").and_then(serde_json::Value::as_str) == Some("message_deleted") {
            continue;
        }
        let user_raw = item
            .get("user")
            .and_then(serde_json::Value::as_str)
            .or_else(|| item.get("bot_id").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .to_owned();
        if user_raw.is_empty() {
            continue;
        }
        let is_bot = item.get("bot_id").is_some() && item.get("user").is_none();
        let thread_ts = item.get("thread_ts").and_then(serde_json::Value::as_str);
        let (handle, from, thread_id) = match installation_id {
            Some(installation) => {
                let mut scoped = format!("slack~{installation}:{channel}");
                if ts != parent {
                    scoped.push(':');
                    scoped.push_str(parent);
                }
                (
                    format!("{}:{ts}", live.workspace_id),
                    format!("{}:{user_raw}", live.workspace_id),
                    scoped,
                )
            }
            None => {
                let mut plain = format!("slack:{channel}");
                if ts != parent {
                    plain.push(':');
                    plain.push_str(parent);
                }
                (ts.to_owned(), user_raw.clone(), plain)
            }
        };
        let text = item
            .get("text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let rendered = links::render_slack_text(text, names, &mut budget);
        let mut attachments = Vec::new();
        let mut media_url: Option<String> = None;
        let mut public_urls: Vec<String> = Vec::new();
        if let Some(files) = item.get("files").and_then(serde_json::Value::as_array) {
            for file in files {
                let name = ["name", "title", "filetype"]
                    .iter()
                    .find_map(|field| file.get(*field).and_then(serde_json::Value::as_str))
                    .unwrap_or("file")
                    .to_owned();
                let mime_type = file
                    .get("mimetype")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let size = file.get("size").and_then(serde_json::Value::as_i64);
                if let Some(url_private) =
                    file.get("url_private").and_then(serde_json::Value::as_str)
                {
                    attachments.push(MessagingInboundAttachment {
                        name,
                        mime_type,
                        size,
                        reference: Some(url_private.to_owned()),
                    });
                } else if let Some(url) = file
                    .get("permalink")
                    .and_then(serde_json::Value::as_str)
                    .or_else(|| file.get("url").and_then(serde_json::Value::as_str))
                {
                    if media_url.is_none() {
                        media_url = Some(url.to_owned());
                    }
                    public_urls.push(url.to_owned());
                }
            }
        }
        let mut parts: Vec<String> = Vec::new();
        if !rendered.is_empty() {
            parts.push(rendered);
        }
        parts.extend(public_urls);
        let event = MessagingInboundMessage {
            provider: "slack".to_owned(),
            handle,
            thread_id,
            is_direct: false,
            from,
            from_label: names.get(&user_raw).cloned(),
            channel_name: live.conversation_name.clone(),
            content: parts.join("\n"),
            media_url,
            attachments,
            kind: None,
            reply_thread_id: Some(
                (thread_ts == Some(parent) && ts != parent).then(|| parent.to_owned()),
            ),
            sender_is_bot: is_bot.then_some(true),
            workspace_id: Some(live.workspace_id.clone()),
            installation_id: installation_id.map(str::to_owned),
            conversation_key: Some(live.conversation_key.clone()),
            ..Default::default()
        };
        let Some(mut mapped) = to_team_chat_inbound(&event) else {
            continue;
        };
        mapped.kind = "ambient";
        mapped.workspace_id = live.workspace_id.clone();
        mapped.conversation_key = live.conversation_key.clone();
        mapped.conversation_id = live.conversation_id.clone();
        mapped.conversation_name = live.conversation_name.clone();
        mapped.reply_thread_id = live.reply_thread_id.clone();
        mapped_all.push(mapped);
    }
    mapped_all
}
