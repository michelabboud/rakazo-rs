//! MSG-16: posting a team-chat run's answer, its
//! waiting questions and delegated answers
//! (TS `recordTeamChatReply` / `recordTeamChatAsks` /
//! `recordDelegatedReply` in `messaging-delivery.ts`,
//! `loadTeamChatReply` in `team-chat-delivery.ts`).

use std::collections::HashSet;

use rakazo_adapters::messaging_rest::{PLATFORM_DESCRIPTORS, split_outbound_body};
use rakazo_contracts::threads_external::external_conversation_asks_path;
use rakazo_core::messages::product_text::product_text_lines;
use rakazo_core::team_chat::resolve_messaging_thread_id;
use rakazo_db::messaging_outbound::{Lane, NewOutboundRow};
use serde_json::Value;
use sqlx::{PgPool, Row};

use super::MessagingDelivery;
use super::asks::{ExtractOptions, ask_blocks, extract_text};
use super::mirror::{
    linked_page_ids, page_links_as_titles, random_outbound_id, render_page_link, web_origin,
};
use super::run_source::RunContext;

/// One team-chat message with its conversation (A7/A8 rows).
struct TeamExternal {
    id: String,
    kind: String,
    reply_thread_id: Option<String>,
    run_id: Option<String>,
    conversation_db: String,
    provider: String,
    conversation_id: String,
}

/// A run's final reply led by earlier product cards,
/// with the run's pages (TS `loadTeamChatReply`).
struct TeamReply {
    id: String,
    blocks: Value,
    pages: Vec<Value>,
}

/// Text blocks and product lines as sections (TS
/// `teamChatResponseText`, A3).
fn team_chat_response_text(blocks: &Value, bot_name: &str, allow_silence: bool) -> String {
    let mut sections: Vec<String> = Vec::new();
    let mut reply = String::new();
    if let Some(items) = blocks.as_array() {
        for block in items {
            match block.get("kind").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        reply.push_str(text);
                    }
                }
                Some("products") => {
                    let lines = product_text_lines(block);
                    if lines.is_empty() {
                        continue;
                    }
                    if !reply.trim().is_empty() {
                        sections.push(reply.trim().to_owned());
                    }
                    sections.push(lines.join("\n"));
                    reply.clear();
                }
                _ => {}
            }
        }
    }
    if !reply.trim().is_empty() {
        sections.push(reply.trim().to_owned());
    }
    let text = sections.join("\n\n");
    if text.is_empty() && !allow_silence {
        format!("{bot_name} completed the request without a written reply.")
    } else {
        text
    }
}

/// Whether the text says nothing (TS `isSilentReply`:
/// empty, or only the silent sentinel repeated).
fn is_silent_reply(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return true;
    }
    let mut rest = trimmed;
    loop {
        rest = rest
            .strip_prefix("NO_RESPONSE")
            .unwrap_or(rest)
            .trim_start();
        if rest.is_empty() {
            return true;
        }
        if !rest.starts_with("NO_RESPONSE") {
            return false;
        }
    }
}

impl MessagingDelivery {
    /// The external message a record path answers for:
    /// the run's own, or its origin's for a helper run
    /// (TS carries the external message onto the run).
    async fn team_external_for_run(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
    ) -> Result<Option<TeamExternal>, String> {
        if let Some(external) = self.load_team_external(pool, &ctx.run_id).await? {
            return Ok(Some(external));
        }
        let Some(origin) = self.resolve_origin(pool, ctx).await? else {
            return Ok(None);
        };
        self.load_team_external(pool, &origin.run_id).await
    }

    async fn load_team_external(
        &self,
        pool: &PgPool,
        run_id: &str,
    ) -> Result<Option<TeamExternal>, String> {
        let row = sqlx::query(
            r#"SELECT m.id, m.kind, m."replyThreadId", m."runId",
                      c.id AS conv_db, c.provider, c."conversationId"
               FROM external_messages m
               JOIN external_conversations c ON c.id = m."externalConversationId"
               WHERE m."runId" = $1"#,
        )
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        row.as_ref()
            .map(|row| {
                Ok(TeamExternal {
                    id: row.try_get("id").map_err(|e| e.to_string())?,
                    kind: row.try_get("kind").map_err(|e| e.to_string())?,
                    reply_thread_id: row.try_get("replyThreadId").map_err(|e| e.to_string())?,
                    run_id: row.try_get("runId").map_err(|e| e.to_string())?,
                    conversation_db: row.try_get("conv_db").map_err(|e| e.to_string())?,
                    provider: row.try_get("provider").map_err(|e| e.to_string())?,
                    conversation_id: row.try_get("conversationId").map_err(|e| e.to_string())?,
                })
            })
            .transpose()
    }

    /// TS `loadTeamChatReply` (A2): the last bot message
    /// led by earlier product cards; pages once each
    /// with their newest card, in first-seen order.
    async fn load_team_reply(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        run_id: &str,
    ) -> Result<Option<TeamReply>, String> {
        let rows = self.load_bot_messages(pool, ctx, run_id).await?;
        let Some((reply_id, reply_blocks, _)) = rows.last() else {
            return Ok(None);
        };
        let mut blocks: Vec<Value> = Vec::new();
        for (index, (_, message_blocks, _)) in rows.iter().enumerate() {
            let is_reply = index == rows.len() - 1;
            if let Some(items) = message_blocks.as_array()
                && !is_reply
            {
                for block in items {
                    if block.get("kind").and_then(Value::as_str) == Some("products") {
                        blocks.push(block.clone());
                    }
                }
            }
        }
        let mut pages: Vec<(String, Value)> = Vec::new();
        for (_, message_blocks, _) in &rows {
            if let Some(items) = message_blocks.as_array() {
                for block in items {
                    if block.get("kind").and_then(Value::as_str) == Some("page")
                        && let Some(page_id) = block.get("pageId").and_then(Value::as_str)
                    {
                        pages.retain(|(id, _)| id != page_id);
                        pages.push((page_id.to_owned(), block.clone()));
                    }
                }
            }
        }
        if let Some(items) = reply_blocks.as_array() {
            blocks.extend(items.iter().cloned());
        }
        Ok(Some(TeamReply {
            id: reply_id.clone(),
            blocks: Value::Array(blocks),
            pages: pages.into_iter().map(|(_, block)| block).collect(),
        }))
    }

    /// A team-chat reply's full text (TS
    /// `teamChatReplyText`, A3/A4): the response text
    /// with page links titled, then the page cards the
    /// text does not link.
    fn team_reply_text(
        &self,
        ctx: &RunContext,
        reply: Option<&TeamReply>,
        provider: &str,
        allow_silence: bool,
    ) -> String {
        let empty = Value::Array(Vec::new());
        let blocks = reply.map(|reply| &reply.blocks).unwrap_or(&empty);
        let descriptor = PLATFORM_DESCRIPTORS.iter().find(|d| d.id == provider);
        let markdown = descriptor
            .and_then(|d| d.outbound)
            .map(|spec| spec.markdown)
            .unwrap_or(false);
        let origin = web_origin();
        let page_link = |title: &str, page_id: &str| -> String {
            render_page_link(title, page_id, &ctx.space_id, markdown, origin.as_deref())
        };
        let cards = match reply {
            Some(reply) if !reply.pages.is_empty() => {
                let linked = linked_page_ids(&[(reply.id.clone(), blocks.clone(), None)]);
                extract_text(
                    &Value::Array(reply.pages.clone()),
                    &linked,
                    &ExtractOptions {
                        asks: false,
                        app_cards: false,
                        app_url: None,
                        page_link: Some(&page_link),
                    },
                )
            }
            _ => String::new(),
        };
        let text =
            team_chat_response_text(blocks, &ctx.bot_name, allow_silence || !cards.is_empty());
        [page_links_as_titles(&text, Some(&page_link)), cards]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn team_outbound_spec(provider: &str) -> Option<rakazo_adapters::messaging_rest::OutboundSpec> {
        PLATFORM_DESCRIPTORS
            .iter()
            .find(|d| d.id == provider)
            .and_then(|d| d.outbound)
    }

    /// TS `recordTeamChatReply` / `recordTeamChatAsks`
    /// dispatch (A5-A8): the run's own external message,
    /// or its origin's for a helper run.
    pub(super) async fn record_team_chat_run(
        &self,
        ctx: &RunContext,
    ) -> Result<Option<Lane>, String> {
        let pool = self.repo.pool().clone();
        let Some(external) = self.team_external_for_run(&pool, ctx).await? else {
            return Ok(None);
        };
        if ctx.terminal() {
            self.record_team_reply(&pool, ctx, &external).await
        } else {
            self.record_team_asks(&pool, ctx, &external).await
        }
    }

    /// TS `recordTeamChatReply` (A5-A7).
    async fn record_team_reply(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        message: &TeamExternal,
    ) -> Result<Option<Lane>, String> {
        let thread_id = resolve_messaging_thread_id(
            &message.conversation_id,
            message.reply_thread_id.as_deref(),
        );
        let lane = Lane::Thread(thread_id.clone());
        let reply = if ctx.status == "completed" {
            self.load_team_reply(pool, ctx, &ctx.run_id).await?
        } else {
            None
        };
        let ambient = message.kind == "ambient";
        let answered_by_broadcast = ctx.status == "completed"
            && !ambient
            && is_silent_reply(&self.team_reply_text(ctx, reply.as_ref(), &message.provider, true))
            && self
                .broadcast_sent(pool, &message.conversation_db, &ctx.run_id)
                .await?;
        let body = if ctx.status == "completed" {
            if answered_by_broadcast {
                String::new()
            } else {
                self.team_reply_text(ctx, reply.as_ref(), &message.provider, ambient)
            }
        } else if ambient {
            String::new()
        } else {
            format!(
                "{} could not complete that request. Open Rakazo for details.",
                ctx.bot_name
            )
        };
        let mut tx = rakazo_db::system_tx::begin(
            pool,
            "record team chat reply",
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(|e| e.to_string())?;
        let claimed = sqlx::query(
            r#"UPDATE external_messages SET status = 'delivered', "updatedAt" = now()
               WHERE id = $1 AND status = 'running'"#,
        )
        .bind(&message.id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        if claimed.rows_affected() != 1 || body.is_empty() {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(None);
        }
        let base_key = if ctx.status == "completed" {
            format!("external-message:{}", message.id)
        } else {
            format!("external-message:{}:failure", message.id)
        };
        let source_message_id = reply
            .as_ref()
            .map(|reply| reply.id.clone())
            .or_else(|| ctx.source_message_id.clone());
        let rows: Vec<NewOutboundRow> =
            split_outbound_body(Self::team_outbound_spec(&message.provider).as_ref(), &body)
                .into_iter()
                .enumerate()
                .map(|(index, part)| NewOutboundRow {
                    id: random_outbound_id(),
                    idempotency_key: if index == 0 {
                        base_key.clone()
                    } else {
                        format!("{base_key}:{}", index + 1)
                    },
                    kind: "team".to_owned(),
                    identity_id: None,
                    thread_id: Some(thread_id.clone()),
                    body: part,
                    source_message_id: source_message_id.clone(),
                })
                .collect();
        self.repo
            .record_in(&mut tx, &lane, &rows, false)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Some(lane))
    }

    async fn broadcast_sent(
        &self,
        pool: &PgPool,
        conversation_db: &str,
        run_id: &str,
    ) -> Result<bool, String> {
        let prefix = format!("team-chat-broadcast:{conversation_db}:{run_id}:");
        sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM messaging_outbound
               WHERE LEFT("idempotencyKey", $1::int) = $2
                 AND status = 'sent' AND "providerHandle" IS NOT NULL LIMIT 1)"#,
        )
        .bind(prefix.len() as i64)
        .bind(&prefix)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())
    }

    /// TS `recordTeamChatAsks` (A8).
    async fn record_team_asks(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        message: &TeamExternal,
    ) -> Result<Option<Lane>, String> {
        let thread_id = resolve_messaging_thread_id(
            &message.conversation_id,
            message.reply_thread_id.as_deref(),
        );
        let lane = Lane::Thread(thread_id.clone());
        let origin = web_origin();
        let app_url = origin.as_ref().map(|origin| {
            format!(
                "{origin}{}",
                external_conversation_asks_path(&message.conversation_db, &ctx.space_id)
            )
        });
        let waiting = self.load_bot_messages(pool, ctx, &ctx.run_id).await?;
        let spec = Self::team_outbound_spec(&message.provider);
        let mut rows: Vec<NewOutboundRow> = Vec::new();
        for (message_id, blocks, _) in &waiting {
            let ask_value = Value::Array(ask_blocks(blocks));
            let body = extract_text(
                &ask_value,
                &HashSet::new(),
                &ExtractOptions {
                    asks: true,
                    app_cards: false,
                    app_url: app_url.as_deref(),
                    page_link: None,
                },
            );
            if body.is_empty() {
                continue;
            }
            let base_key = format!("external-message:{}:ask:{message_id}", message.id);
            for (index, part) in split_outbound_body(spec.as_ref(), &body)
                .into_iter()
                .enumerate()
            {
                rows.push(NewOutboundRow {
                    id: random_outbound_id(),
                    idempotency_key: if index == 0 {
                        base_key.clone()
                    } else {
                        format!("{base_key}:{}", index + 1)
                    },
                    kind: "team".to_owned(),
                    identity_id: None,
                    thread_id: Some(thread_id.clone()),
                    body: part,
                    source_message_id: Some(message_id.clone()),
                });
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let mut tx = rakazo_db::system_tx::begin(
            pool,
            "record team chat asks",
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(|e| e.to_string())?;
        if message.run_id.as_deref() == Some(ctx.run_id.as_str()) {
            let open = sqlx::query(
                r#"UPDATE external_messages SET status = 'running', "updatedAt" = now()
                   WHERE id = $1 AND status = 'running'"#,
            )
            .bind(&message.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if open.rows_affected() != 1 {
                tx.rollback().await.ok();
                return Ok(None);
            }
        }
        self.repo
            .record_in(&mut tx, &lane, &rows, false)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Some(lane))
    }

    /// The team-chat origin of a delegated run (A9):
    /// walk source messages to the run a team-chat
    /// message started, at most 100 steps, no revisits.
    async fn find_external_origin(
        &self,
        pool: &PgPool,
        source_message_id: Option<&str>,
    ) -> Result<Option<TeamExternal>, String> {
        let mut current: Option<String> = source_message_id.map(str::to_owned);
        let mut visited: HashSet<String> = HashSet::new();
        for _ in 0..=100 {
            let Some(current_id) = current.clone() else {
                break;
            };
            let parent_run: Option<String> = sqlx::query_scalar(
                r#"SELECT p."runId" FROM messages m
                   JOIN messages p ON p.id = m."replyToMessageId"
                   WHERE m.id = $1"#,
            )
            .bind(&current_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?
            .flatten();
            let Some(parent_run) = parent_run else {
                return Ok(None);
            };
            if !visited.insert(parent_run.clone()) {
                return Ok(None);
            }
            if let Some(external) = self.load_team_external(pool, &parent_run).await? {
                return Ok(Some(external));
            }
            current = sqlx::query_scalar(r#"SELECT "sourceMessageId" FROM runs WHERE id = $1"#)
                .bind(&parent_run)
                .fetch_optional(pool)
                .await
                .map_err(|e| e.to_string())?
                .flatten();
        }
        Ok(None)
    }

    /// TS `recordDelegatedReply` (A9/A10).
    pub(super) async fn record_delegated_reply_run(
        &self,
        ctx: &RunContext,
    ) -> Result<Option<Lane>, String> {
        let pool = self.repo.pool().clone();
        let Some(origin) = self
            .find_external_origin(&pool, ctx.source_message_id.as_deref())
            .await?
        else {
            return Ok(None);
        };
        let reply = if ctx.status == "completed" {
            self.load_team_reply(&pool, ctx, &ctx.run_id).await?
        } else {
            None
        };
        let body = if ctx.status == "failed" {
            format!(
                "{} could not complete the delegated request. Open Rakazo for details.",
                ctx.bot_name
            )
        } else {
            self.team_reply_text(ctx, reply.as_ref(), &origin.provider, true)
        };
        if body.is_empty() {
            return Ok(None);
        }
        let thread_id =
            resolve_messaging_thread_id(&origin.conversation_id, origin.reply_thread_id.as_deref());
        let lane = Lane::Thread(thread_id.clone());
        let mut tx = rakazo_db::system_tx::begin(
            &pool,
            "record delegated team chat reply",
            rakazo_db::system_tx::Isolation::ReadCommitted,
        )
        .await
        .map_err(|e| e.to_string())?;
        if !claim_previous_release_relay(&mut tx, &ctx.run_id)
            .await
            .map_err(|e| e.to_string())?
        {
            tx.rollback().await.ok();
            return Ok(None);
        }
        let base_key = format!("team-chat-run:{}", ctx.run_id);
        let source_message_id = reply
            .as_ref()
            .map(|reply| reply.id.clone())
            .or_else(|| ctx.source_message_id.clone());
        let rows: Vec<NewOutboundRow> =
            split_outbound_body(Self::team_outbound_spec(&origin.provider).as_ref(), &body)
                .into_iter()
                .enumerate()
                .map(|(index, part)| NewOutboundRow {
                    id: random_outbound_id(),
                    idempotency_key: if index == 0 {
                        base_key.clone()
                    } else {
                        format!("{base_key}:{}", index + 1)
                    },
                    kind: "team".to_owned(),
                    identity_id: None,
                    thread_id: Some(thread_id.clone()),
                    body: part,
                    source_message_id: source_message_id.clone(),
                })
                .collect();
        self.repo
            .record_in(&mut tx, &lane, &rows, false)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(Some(lane))
    }
}

/// TS `claimPreviousReleaseRelay` (A10): the run row
/// lock keeps the previous release's marker until
/// commit; a database without the column proceeds.
async fn claim_previous_release_relay(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: &str,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query(
        r#"SELECT to_jsonb(r) ? 'teamChatMirroredAt' AS tracked,
                  (to_jsonb(r) ->> 'teamChatMirroredAt') IS NOT NULL AS relayed
           FROM runs AS r WHERE r.id = $1 FOR UPDATE"#,
    )
    .bind(run_id)
    .fetch_optional(&mut **tx)
    .await?;
    let Some(row) = row else {
        return Ok(true);
    };
    if !row.try_get::<bool, _>("tracked")? {
        return Ok(true);
    }
    if row.try_get::<bool, _>("relayed")? {
        return Ok(false);
    }
    sqlx::query(
        r#"UPDATE runs SET "teamChatMirroredAt" = now() AT TIME ZONE 'UTC'
           WHERE id = $1"#,
    )
    .bind(run_id)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}
