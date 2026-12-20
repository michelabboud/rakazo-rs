//! MSG-14: team-chat answering (TS `mirrorTranscript`,
//! `startAgentRun`, `routeToAgent`, `drop` and the
//! bridge's `handled` read over the recording).

use serde_json::{Value, json};

use rakazo_contracts::threads::{SendArtifactRef, attachment_block, prompt_text_for_attachments};
use rakazo_contracts::threads_attachments::ATTACHMENT_MAX_COUNT;

use crate::chat_blocks;
use crate::error::Result as DbResult;
use crate::inbound_routines::inbound_delivery_client_nonce;
use crate::messaging_turns::{TeamChatClaim, TurnError, TurnInput, append_turn};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin as begin_tx};

use super::team_chat::{
    ConversationRow, ExternalMessageRow, MirrorFiles, TeamChatError, TeamChatRepository,
    schedule_ambient_in,
};

/// The transcript text (TS `mirrorTranscript`): the
/// trimmed content then the unavailable lines, blank
/// parts dropped; a message with neither text nor kept
/// files reads as one unavailable file.
fn mirror_text(content: &str, refs: &[SendArtifactRef], unavailable: &[String]) -> String {
    let mut parts: Vec<&str> = vec![content.trim()];
    parts.extend(unavailable.iter().map(String::as_str));
    let text = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if text.is_empty() && refs.is_empty() {
        "[file (unavailable)]".to_owned()
    } else {
        text
    }
}

fn turn_team_error(error: TurnError) -> TeamChatError {
    match error {
        TurnError::Db(inner) => TeamChatError::Db(inner),
        TurnError::ClaimLost => TeamChatError::Message("team chat claim lost".to_owned()),
        TurnError::ChatMoved => TeamChatError::Message("owner chat moved".to_owned()),
        other => TeamChatError::Message(format!("sendUserMessage failed: {other:?}")),
    }
}

impl TeamChatRepository {
    /// Whether the message's answer has gone out, or
    /// nobody will answer it (B10, TS bridge `handled`):
    /// ignored and cancelled settle it; delivered settles
    /// it once no outbound reply row is still unsent.
    pub async fn handled(&self, external_message_id: &str) -> DbResult<bool> {
        let status: Option<String> =
            sqlx::query_scalar(r#"SELECT status FROM external_messages WHERE id = $1"#)
                .bind(external_message_id)
                .fetch_optional(self.pool())
                .await?;
        match status.as_deref() {
            Some("ignored") | Some("cancelled") => Ok(true),
            Some("delivered") => {
                let keys = [
                    format!("external-message:{external_message_id}"),
                    format!("external-message:{external_message_id}:failure"),
                ];
                Ok(!sqlx::query_scalar::<_, bool>(
                    r#"SELECT EXISTS (SELECT 1 FROM messaging_outbound
                       WHERE "idempotencyKey" = ANY($1)
                         AND (status <> 'sent' OR "providerHandle" IS NULL))"#,
                )
                .bind(&keys)
                .fetch_one(self.pool())
                .await?)
            }
            _ => Ok(false),
        }
    }

    /// Files kept for one message by nonce (B9): the bridge
    /// stored them under `teamchat-attachment:<id>:<i>`.
    async fn stored_files(
        &self,
        conversation: &ConversationRow,
        message: &ExternalMessageRow,
    ) -> DbResult<MirrorFiles> {
        let nonces: Vec<String> = (0..ATTACHMENT_MAX_COUNT)
            .map(|index| format!("teamchat-attachment:{}:{index}", message.id))
            .collect();
        let rows = sqlx::query(
            r#"SELECT id, name, "mimeType", size FROM artifacts
               WHERE "spaceId" = $1 AND "userId" = $2 AND "botId" = $3
                 AND "groupId" IS NULL AND "clientNonce" = ANY($4)
               ORDER BY "clientNonce" ASC"#,
        )
        .bind(&conversation.space_id)
        .bind(&conversation.user_id)
        .bind(&conversation.bot_id)
        .bind(&nonces)
        .fetch_all(self.pool())
        .await?;
        let refs = rows
            .iter()
            .map(|row| SendArtifactRef {
                id: column(row, "id").unwrap_or_default(),
                name: column(row, "name").unwrap_or_default(),
                mime_type: column(row, "mimeType").unwrap_or_default(),
                size: column(row, "size").unwrap_or_default(),
                transcript: None,
            })
            .collect();
        Ok(MirrorFiles {
            refs,
            unavailable: Vec::new(),
        })
    }

    /// Copies the message and its files into the owner's
    /// chat transcript (B14): once, by nonce; a pruned
    /// thread keeps the external row unlinked.
    pub async fn mirror_transcript(
        &self,
        message: &ExternalMessageRow,
        conversation: &ConversationRow,
        files: Option<MirrorFiles>,
    ) -> Result<(), TeamChatError> {
        if message.thread_message_id.is_some() {
            return Ok(());
        }
        let Some(thread_id) = conversation.thread_id.clone() else {
            return Err(TeamChatError::Message(
                "Team chat conversation has no thread".to_owned(),
            ));
        };
        let files = match files {
            Some(files) => files,
            None => self.stored_files(conversation, message).await?,
        };
        let text = mirror_text(&message.content, &files.refs, &files.unavailable);
        let mut blocks: Vec<Value> = Vec::new();
        if !text.is_empty() {
            blocks.push(json!({ "kind": "text", "text": text }));
        }
        for reference in &files.refs {
            blocks.push(serde_json::to_value(attachment_block(reference)).unwrap_or_default());
        }
        let prompt = prompt_text_for_attachments(Some(&text), &files.refs);
        let nonce = format!(
            "teamchat-transcript:{}:{}",
            conversation.provider, message.provider_event_id
        );
        let turn = append_turn(
            self.pool(),
            self.ring().as_ref(),
            TurnInput {
                space_id: &conversation.space_id,
                thread_id: &thread_id,
                bot_id: &conversation.bot_id,
                user_id: &conversation.user_id,
                blocks: Value::Array(blocks),
                prompt: &prompt,
                trigger: "messaging",
                client_nonce: Some(&nonce),
                create_run: false,
                allow_parallel_run: false,
                link_message_to_run: false,
                model_pin: None,
                from_group: false,
                channel_id: None,
                linked_chat_claim: false,
                cross_space_sender_bot_id: None,
                team_chat_claim: None,
            },
        )
        .await;
        match turn {
            Ok(turn) if turn.pruned => Ok(()),
            Ok(turn) => {
                let message_id = turn.message_id;
                sqlx::query(
                    r#"UPDATE external_messages SET "threadMessageId" = $1, "updatedAt" = now()
                       WHERE id = $2 AND "threadMessageId" IS NULL"#,
                )
                .bind(&message_id)
                .bind(&message.id)
                .execute(self.pool())
                .await?;
                Ok(())
            }
            Err(TurnError::SpaceDeleting) => Ok(()),
            Err(error) => Err(turn_team_error(error)),
        }
    }

    /// Moves a message to a status from the given ones,
    /// removing its backup job (TS `settle`).
    pub async fn settle_message(
        &self,
        id: &str,
        from: &[&str],
        status: &str,
        reason: Option<&str>,
        only_unlinked: bool,
    ) -> DbResult<u64> {
        let mut tx = begin_tx(self.pool(), "settle team message", Isolation::ReadCommitted).await?;
        let applied = sqlx::query(
            r#"UPDATE external_messages
                  SET status = $2, "engagementReason" = $3, "updatedAt" = now()
                WHERE id = $1 AND status = ANY($4) AND ($5 = false OR "runId" IS NULL)"#,
        )
        .bind(id)
        .bind(status)
        .bind(reason)
        .bind(from)
        .bind(only_unlinked)
        .execute(&mut *tx)
        .await?;
        if applied.rows_affected() == 1 {
            sqlx::query(crate::queue::CANCEL_JOB_SQL)
                .bind(format!("team_chat.engage:{id}"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(applied.rows_affected())
    }

    /// Drops a waiting message (TS `drop`): ignored, the
    /// engagement reason untouched, the backup job cut.
    pub async fn drop_message(&self, id: &str, from: &[&str]) -> DbResult<u64> {
        let mut tx = begin_tx(self.pool(), "drop team message", Isolation::ReadCommitted).await?;
        let applied = sqlx::query(
            r#"UPDATE external_messages SET status = 'ignored', "updatedAt" = now()
                WHERE id = $1 AND status = ANY($2)"#,
        )
        .bind(id)
        .bind(from)
        .execute(&mut *tx)
        .await?;
        if applied.rows_affected() == 1 {
            sqlx::query(crate::queue::CANCEL_JOB_SQL)
                .bind(format!("team_chat.engage:{id}"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(applied.rows_affected())
    }

    /// Whether a routine already ran on this message (B17).
    pub async fn routine_woken(
        &self,
        conversation: &ConversationRow,
        provider_event_id: &str,
    ) -> DbResult<bool> {
        let Some(thread_id) = &conversation.thread_id else {
            return Ok(false);
        };
        let key = format!("{}:{}", conversation.provider, provider_event_id);
        let nonce = inbound_delivery_client_nonce("messaging", &conversation.bot_id, &key);
        Ok(sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM messages
               WHERE "threadId" = $1 AND "clientNonce" = $2)"#,
        )
        .bind(thread_id)
        .bind(&nonce)
        .fetch_one(self.pool())
        .await?)
    }

    /// The batch context (TS `readBatchContext`): a JSON
    /// batch rides along; anything else is a plain prompt.
    fn read_batch_context(value: Option<&str>) -> Option<(String, Vec<String>)> {
        let value = value?;
        if let Ok(parsed) = serde_json::from_str::<Value>(value)
            && let Some(object) = parsed.as_object()
            && let Some(prompt) = object.get("prompt").and_then(Value::as_str)
            && let Some(ids) = object.get("messageIds").and_then(Value::as_array)
            && ids.iter().all(Value::is_string)
        {
            return Some((
                prompt.to_owned(),
                ids.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
            ));
        }
        Some((value.to_owned(), Vec::new()))
    }

    /// Starts the agent run for one message (B14–B17):
    /// mirror first, then the batch (or this message) as
    /// one claimed turn. A routine that already ran wins.
    pub async fn start_agent_run(&self, id: &str, from: &[&str]) -> Result<(), TeamChatError> {
        let Some((message, conversation)) = self.load(id).await? else {
            return Ok(());
        };
        if !from.contains(&message.status.as_str()) {
            return Ok(());
        }
        if self
            .routine_woken(&conversation, &message.provider_event_id)
            .await?
        {
            self.settle_message(id, from, "ignored", Some("message_routine_wake"), false)
                .await?;
            return Ok(());
        }
        self.mirror_transcript(&message, &conversation, None)
            .await?;
        let Some(thread_id) = conversation.thread_id.clone() else {
            return Ok(());
        };
        let batch = Self::read_batch_context(message.batch_context.as_deref());
        let prompt = match &batch {
            Some((batch_prompt, _)) => batch_prompt.clone(),
            None => rakazo_core::team_chat::team_chat_prompt(
                &conversation.provider,
                &message.sender_name,
                &message.content,
            ),
        };
        let transcript_ids: Vec<String> = match &batch {
            Some((_, ids)) if !ids.is_empty() => ids.clone(),
            _ => vec![id.to_owned()],
        };
        let rows = sqlx::query(
            r#"SELECT m.id, m.blocks FROM messages m
               JOIN external_messages e ON e."threadMessageId" = m.id
               WHERE m."threadId" = $1 AND e.id = ANY($2)
               ORDER BY m.seq ASC"#,
        )
        .bind(&thread_id)
        .bind(&transcript_ids)
        .fetch_all(self.pool())
        .await?;
        let mut file_blocks: Vec<Value> = Vec::new();
        for row in &rows {
            let message_id: String = column(row, "id")?;
            let stored: Value = column(row, "blocks")?;
            let opened = chat_blocks::open_blocks(
                self.ring().as_deref(),
                &conversation.space_id,
                &thread_id,
                &message_id,
                &stored,
            )?;
            if let Some(blocks) = opened.as_array() {
                for block in blocks {
                    let kind = block.get("kind").and_then(Value::as_str);
                    if matches!(kind, Some("file") | Some("image")) {
                        file_blocks.push(block.clone());
                    }
                }
            }
        }
        let skip = file_blocks.len().saturating_sub(ATTACHMENT_MAX_COUNT);
        let mut blocks: Vec<Value> = vec![json!({ "kind": "text", "text": prompt.clone() })];
        blocks.extend(file_blocks.into_iter().skip(skip));
        let nonce = format!(
            "teamchat:{}:{}",
            conversation.provider, message.provider_event_id
        );
        let claim = TeamChatClaim::AgentRun {
            external_message_id: id,
            from,
        };
        let turn = append_turn(
            self.pool(),
            self.ring().as_ref(),
            TurnInput {
                space_id: &conversation.space_id,
                thread_id: &thread_id,
                bot_id: &conversation.bot_id,
                user_id: &conversation.user_id,
                blocks: Value::Array(blocks),
                prompt: &prompt,
                trigger: "messaging",
                client_nonce: Some(&nonce),
                create_run: true,
                allow_parallel_run: true,
                link_message_to_run: true,
                model_pin: None,
                from_group: false,
                channel_id: None,
                linked_chat_claim: false,
                cross_space_sender_bot_id: None,
                team_chat_claim: Some(claim),
            },
        )
        .await;
        match turn {
            Ok(turn) => {
                if turn.pruned {
                    self.settle_message(id, from, "ignored", Some("history_pruned"), false)
                        .await?;
                    return Ok(());
                }
                let Some(run_id) = turn.run_id else {
                    return Err(TeamChatError::Message(
                        "Team chat message did not create an agent run".to_owned(),
                    ));
                };
                // A repeated turn whose row is unlinked
                // links now (B16).
                self.settle_message(id, from, "running", None, true).await?;
                sqlx::query(
                    r#"UPDATE external_messages SET "runId" = $1
                       WHERE id = $2 AND "runId" IS NULL"#,
                )
                .bind(&run_id)
                .bind(id)
                .execute(self.pool())
                .await?;
                chat_blocks::wake_run(self.pool(), &run_id).await;
                Ok(())
            }
            Err(TurnError::SpaceDeleting) => {
                self.settle_message(id, from, "ignored", None, true).await?;
                Ok(())
            }
            Err(TurnError::ClaimLost) => Ok(()),
            Err(error) => Err(turn_team_error(error)),
        }
    }

    /// Answers a message now, or parks it for judging
    /// (B15): non-ambient starts at once; ambient becomes
    /// `observed` with a fresh decision scheduled.
    pub async fn route_to_agent(&self, id: &str, kind: &str) -> Result<(), TeamChatError> {
        if kind != "ambient" {
            return self.start_agent_run(id, &["deferred"]).await;
        }
        let mut tx = begin_tx(
            self.pool(),
            "route team message to ambient",
            Isolation::ReadCommitted,
        )
        .await?;
        let applied = sqlx::query(
            r#"UPDATE external_messages SET status = 'observed', "updatedAt" = now()
               WHERE id = $1 AND status = 'deferred'"#,
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        if applied.rows_affected() == 1 {
            let conversation_id: String = sqlx::query_scalar(
                r#"SELECT "externalConversationId" FROM external_messages WHERE id = $1"#,
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            schedule_ambient_in(&mut tx, &conversation_id).await?;
            sqlx::query(crate::queue::CANCEL_JOB_SQL)
                .bind(format!("team_chat.engage:{id}"))
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}
