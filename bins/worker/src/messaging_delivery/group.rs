//! MSG-7 R10-R16: a channel run's group post and its
//! fan-out to the other approved bots (TS
//! `recordChannelRun` / `fanOutToPeers`).

use serde_json::{Value, json};
use sqlx::{PgPool, Row};

use rakazo_adapters::messaging_rest::{PLATFORM_DESCRIPTORS, split_outbound_body};
use rakazo_db::messaging_accounts::{MessagingIdentity, shared_bot_messaging_identity};
use rakazo_db::messaging_outbound::{Lane, NewOutboundRow};
use rakazo_db::messaging_turns::{TurnError, TurnInput, append_turn};

use super::MessagingDelivery;
use super::asks::{ExtractOptions, extract_text, has_answered_ask};
use super::mirror::{linked_page_ids, random_outbound_id, web_origin};
use super::run_source::{RunContext, bot_message_hop_exhausted, next_bot_message_hop};

struct Channel {
    id: String,
    thread_id: String,
    name: Option<String>,
}

struct PeerMessage {
    message_id: String,
    text: String,
}

/// TS `attributedReply`: a reply under its sender's name; in
/// Markdown a reply opening with a block starts below it.
pub(super) fn attributed_reply(markdown: bool, sender: &str, text: &str) -> String {
    if markdown && opens_with_block(text) {
        format!("{sender}:\n\n{text}")
    } else {
        format!("{sender}: {text}")
    }
}

/// TS `opensWithBlock`: the first block of the head (first
/// two lines) is not a paragraph. Line-based reading of the
/// same openings: fence, heading, quote, list, table or
/// thematic break.
fn opens_with_block(text: &str) -> bool {
    let mut lines = text.lines();
    let first = lines.next().unwrap_or("");
    let second = lines.next().unwrap_or("");
    let trimmed = first.trim_start();
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        return true;
    }
    if trimmed.starts_with('#')
        && trimmed.chars().take_while(|c| *c == '#').count() <= 6
        && trimmed
            .chars()
            .nth(trimmed.chars().take_while(|c| *c == '#').count())
            == Some(' ')
    {
        return true;
    }
    if trimmed.starts_with('>') {
        return true;
    }
    for marker in ["- ", "* ", "+ ", "-[", "*["] {
        if trimmed.starts_with(marker) && !trimmed.starts_with("---") {
            return true;
        }
    }
    let digits: usize = trimmed.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0
        && matches!(trimmed.chars().nth(digits), Some('.' | ')'))
        && trimmed.chars().nth(digits + 1) == Some(' ')
    {
        return true;
    }
    if trimmed.starts_with("---") || trimmed.starts_with("***") || trimmed.starts_with("___") {
        return true;
    }
    // A table header needs its delimiter row beneath it.
    let is_delimiter = |line: &str| {
        let line = line.trim();
        !line.is_empty()
            && line.contains('-')
            && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
    };
    (first.contains('|') && is_delimiter(second))
        || (trimmed.starts_with('|') && second.contains('-'))
}

impl MessagingDelivery {
    /// TS `recordChannelRun` (R10-R13): post the run's text
    /// to the group under the bot's shared identity, then
    /// fan the post out to peer bots.
    pub(super) async fn record_channel_run(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        channel_block: &Value,
    ) -> Result<Option<Lane>, String> {
        let Some(identity) = shared_bot_messaging_identity(pool, &ctx.bot_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if self
            .repo
            .account_deactivated(&identity.user_id)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(None);
        }
        let channel_id = channel_block
            .get("channelId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let channel_row =
            sqlx::query(r#"SELECT id, "threadId", name FROM messaging_channels WHERE id = $1"#)
                .bind(&channel_id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        let Some(channel_row) = channel_row else {
            return Ok(None);
        };
        let channel = Channel {
            id: channel_row.try_get("id").map_err(|e| e.to_string())?,
            thread_id: channel_row.try_get("threadId").map_err(|e| e.to_string())?,
            name: channel_row.try_get("name").map_err(|e| e.to_string())?,
        };
        let owner_name: Option<String> =
            sqlx::query_scalar(r#"SELECT name FROM "user" WHERE id = $1"#)
                .bind(&identity.user_id)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?;
        let first_name = owner_name
            .as_deref()
            .map(|name| name.split_whitespace().next().unwrap_or_default())
            .filter(|word| !word.is_empty())
            .unwrap_or("Owner");
        let from_label = format!("{first_name}'s agent");

        // An answered question, or a message that cannot be
        // read completely, keeps the whole reply in the app.
        let opened = match self.load_bot_messages(pool, ctx, &ctx.run_id).await {
            Ok(messages) => messages,
            Err(_) => return Ok(None),
        };
        if opened.iter().any(|(_, blocks, _)| has_answered_ask(blocks)) {
            return Ok(None);
        }
        let linked = linked_page_ids(&opened);
        let descriptor = PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == identity.provider.as_str());
        let outbound_spec = descriptor.and_then(|d| d.outbound);
        let markdown = outbound_spec.map(|s| s.markdown).unwrap_or(false);
        let origin = web_origin();
        let page_link = |title: &str, page_id: &str| -> String {
            super::mirror::render_page_link(
                title,
                page_id,
                &ctx.space_id,
                markdown,
                origin.as_deref(),
            )
        };
        let messages: Vec<PeerMessage> = opened
            .iter()
            .filter_map(|(message_id, blocks, _)| {
                let text = extract_text(
                    blocks,
                    &linked,
                    &ExtractOptions {
                        asks: false,
                        app_cards: false,
                        app_url: None,
                        page_link: Some(&page_link),
                    },
                );
                (!text.is_empty()).then(|| PeerMessage {
                    message_id: message_id.clone(),
                    text,
                })
            })
            .collect();
        if messages.is_empty() {
            return Ok(None);
        }
        let lane = Lane::Thread(channel.thread_id.clone());
        let replies: Vec<(Vec<NewOutboundRow>, Vec<NewOutboundRow>)> = messages
            .iter()
            .map(|message| {
                let body = attributed_reply(markdown, &from_label, &message.text);
                let parts = split_outbound_body(outbound_spec.as_ref(), &body)
                    .into_iter()
                    .enumerate()
                    .map(|(index, part)| NewOutboundRow {
                        id: random_outbound_id(),
                        idempotency_key: if index == 0 {
                            format!("msg:{}", message.message_id)
                        } else {
                            format!("msg:{}:{}", message.message_id, index + 1)
                        },
                        kind: "group".to_owned(),
                        identity_id: None,
                        thread_id: Some(channel.thread_id.clone()),
                        body: part,
                        source_message_id: Some(message.message_id.clone()),
                    })
                    .collect();
                (parts, Vec::new())
            })
            .collect();
        self.record_replies(pool, &lane, &replies).await?;

        let hop = next_bot_message_hop(channel_block.get("hop").and_then(Value::as_i64).or_else(
            || {
                channel_block
                    .get("hop")
                    .and_then(Value::as_u64)
                    .map(|n| n as i64)
            },
        ));
        let peer_identity_ids: Vec<Option<String>> = sqlx::query_scalar(
            r#"SELECT "identityId" FROM messaging_channel_members
               WHERE "channelId" = $1 AND status = 'approved'
                 AND "identityId" IS NOT NULL AND "identityId" <> $2"#,
        )
        .bind(&channel.id)
        .bind(&identity.id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        self.fan_out_to_peers(
            pool,
            &identity,
            &channel,
            channel_block,
            &from_label,
            hop,
            &peer_identity_ids,
            &messages,
        )
        .await?;
        Ok(Some(lane))
    }

    /// TS `fanOutToPeers` (R13-R16): each peer bot gets the
    /// post in its linked chat — a waking run on @-mention,
    /// context only otherwise.
    #[allow(clippy::too_many_arguments)]
    async fn fan_out_to_peers(
        &self,
        pool: &PgPool,
        identity: &MessagingIdentity,
        channel: &Channel,
        channel_block: &Value,
        from_label: &str,
        hop: i64,
        peer_identity_ids: &[Option<String>],
        messages: &[PeerMessage],
    ) -> Result<(), String> {
        for message in messages {
            for peer_identity_id in peer_identity_ids.iter().flatten() {
                self.deliver_to_peer(
                    pool,
                    identity,
                    channel,
                    channel_block,
                    from_label,
                    hop,
                    message,
                    peer_identity_id,
                )
                .await?;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn deliver_to_peer(
        &self,
        pool: &PgPool,
        identity: &MessagingIdentity,
        channel: &Channel,
        channel_block: &Value,
        from_label: &str,
        hop: i64,
        message: &PeerMessage,
        peer_identity_id: &str,
    ) -> Result<(), String> {
        let Some(peer_identity) = self
            .repo
            .load_identity(peer_identity_id)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(());
        };
        let peer_bot_id: String =
            sqlx::query_scalar(r#"SELECT "botId" FROM messaging_identities WHERE id = $1"#)
                .bind(&peer_identity.id)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;
        if self
            .repo
            .account_deactivated(&peer_identity.user_id)
            .await
            .map_err(|e| e.to_string())?
        {
            return Ok(());
        }
        let peer_bot = sqlx::query(r#"SELECT name, "userId" FROM bots WHERE id = $1"#)
            .bind(&peer_bot_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
        let Some(peer_bot) = peer_bot else {
            return Ok(());
        };
        let peer_name: String = peer_bot.try_get("name").map_err(|e| e.to_string())?;
        let peer_bot_user: String = peer_bot.try_get("userId").map_err(|e| e.to_string())?;
        if peer_bot_user != peer_identity.user_id {
            return Ok(());
        }
        {
            let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
            let allowed = rakazo_db::messaging_commands::cross_space_communication_allowed(
                &mut conn,
                &identity.bot_id,
                &peer_bot_id,
            )
            .await
            .map_err(|e| e.to_string())?;
            if !allowed {
                return Ok(());
            }
        }
        let first_thread = rakazo_db::messaging_accounts::linked_chat_thread(
            pool,
            &peer_identity.space_id,
            &peer_identity.user_id,
            &peer_bot_id,
        )
        .await
        .map_err(|e| e.to_string())?;
        let Some(mut thread_id) = first_thread else {
            return Ok(());
        };

        let mut block = json!({
            "kind": "channel_message",
            "provider": identity.provider,
            "channelId": channel.id,
            "fromAddress": identity.address,
            "fromLabel": from_label,
            "text": message.text,
            "hop": hop,
        });
        if let Some(transport) = channel_block.get("transport") {
            block["transport"] = transport.clone();
        }
        let client_nonce = format!("messaging-peer:{}:{}", message.message_id, peer_bot_id);
        let mentioned = mentions_bot(&message.text, &peer_name);
        let prompt = format!(
            "[Group \"{}\" — {}]: {}",
            channel.name.as_deref().unwrap_or("group"),
            from_label,
            message.text
        );

        for attempt in 0..2 {
            let member_user: Option<String> =
                sqlx::query_scalar(r#"SELECT "memberUserId" FROM threads WHERE id = $1"#)
                    .bind(&thread_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?
                    .flatten();
            let wake = mentioned && member_user.is_none() && !bot_message_hop_exhausted(hop);
            let turn = append_turn(
                pool,
                self.ring.as_ref(),
                TurnInput {
                    space_id: &peer_identity.space_id,
                    thread_id: &thread_id,
                    bot_id: &peer_bot_id,
                    user_id: &peer_identity.user_id,
                    blocks: json!([block.clone()]),
                    prompt: if wake { &prompt } else { "" },
                    trigger: "messaging",
                    client_nonce: Some(&client_nonce),
                    create_run: wake,
                    allow_parallel_run: false,
                    link_message_to_run: false,
                    model_pin: None,
                    from_group: false,
                    channel_id: None,
                    linked_chat_claim: true,
                    cross_space_sender_bot_id: Some(&identity.bot_id),
                    team_chat_claim: None,
                },
            )
            .await;
            match turn {
                Ok(turn) => {
                    if let Some(seq) = turn.event_seq {
                        rakazo_db::chat_blocks::notify_thread(pool, &thread_id, seq).await;
                    }
                    if wake && let Some(run_id) = &turn.run_id {
                        rakazo_db::chat_blocks::wake_run(pool, run_id).await;
                    }
                    return Ok(());
                }
                Err(TurnError::CrossSpaceBlocked | TurnError::SpaceDeleting) => {
                    return Ok(());
                }
                Err(TurnError::ChatMoved) if attempt == 0 => {
                    // The linked chat moved under the read:
                    // look it up once more and retry once (R16).
                    match rakazo_db::messaging_accounts::linked_chat_thread(
                        pool,
                        &peer_identity.space_id,
                        &peer_identity.user_id,
                        &peer_bot_id,
                    )
                    .await
                    .map_err(|e| e.to_string())?
                    {
                        Some(moved) => {
                            thread_id = moved;
                            continue;
                        }
                        None => return Ok(()),
                    }
                }
                Err(error) => return Err(format!("{error:?}")),
            }
        }
        Ok(())
    }
}

/// TS peer mention: `@<name>` at a word boundary,
/// case-insensitive, compared literally.
fn mentions_bot(text: &str, bot_name: &str) -> bool {
    if bot_name.is_empty() {
        return false;
    }
    let haystack: Vec<char> = text.chars().collect();
    let needle: Vec<char> = bot_name.chars().collect();
    let mut i = 0;
    while i + 1 + needle.len() <= haystack.len() {
        if haystack[i] == '@'
            && haystack[i + 1..i + 1 + needle.len()]
                .iter()
                .zip(&needle)
                .all(|(a, b)| a.eq_ignore_ascii_case(b))
        {
            let after = haystack.get(i + 1 + needle.len());
            let boundary = after.is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == '_'));
            if boundary {
                return true;
            }
        }
        i += 1;
    }
    false
}
