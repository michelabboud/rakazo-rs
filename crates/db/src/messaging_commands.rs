//! MSG-10: the owner's text commands (TS
//! `messaging-owner-commands.ts`, rules C2 and C4-C9):
//! STOP cancels the linked chat's runs behind its own
//! receipt row; YES/NO answer the newest prompt (a channel
//! invitation or an agent connection) inside one
//! transaction with the confirmation; LEAVE departs the
//! newest approved channel. Confirmations are outbound
//! rows recorded in the same transaction; the caller
//! sends them after the commit.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use rakazo_core::messaging_commands::{MessagingCommand, STOPPED_NOTE};

use crate::chat_blocks;
use crate::error::{DbError, Result};
use crate::messaging_accounts::{MessagingIdentity, shared_bot_messaging_identity};
use crate::messaging_outbound::{Lane, MessagingOutboundRepository, NewOutboundRow};
use crate::thread_stop::{StopScope, StopTarget, ThreadStop, cancel_thread_runs};

/// How long a channel invite or connection request can be
/// answered by text (TS `TEXT_ANSWER_WINDOW_MS`).
const TEXT_ANSWER_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// The newest message this line sent the person, as it
/// stood when their reply arrived (TS `latestPrompt`).
pub struct LatestPrompt {
    pub idempotency_key: String,
    pub created_at: DateTime<Utc>,
    pub status: String,
    pub provider_handle: Option<String>,
}

/// The one request a bare YES or NO answers (C5).
pub enum AnsweredRequest {
    /// A channel invitation: `command:approve|decline:<membership>`.
    Channel { membership_id: String },
    /// An agent connection: `command:approve|decline:<connection>`.
    Connection {
        connection_id: String,
        requester_bot_id: String,
    },
}

/// What one command application did: handled or not, and
/// the outbound rows to send after the commit.
pub struct CommandOutcome {
    pub handled: bool,
    pub outbound_ids: Vec<String>,
}

impl CommandOutcome {
    fn unhandled() -> Self {
        CommandOutcome {
            handled: false,
            outbound_ids: Vec::new(),
        }
    }
}

/// The owner-command writer (TS `deps` narrowed to the pool).
pub struct MessagingCommandsRepository {
    pool: PgPool,
    outbound: MessagingOutboundRepository,
}

impl MessagingCommandsRepository {
    pub fn new(pool: PgPool) -> Self {
        let outbound = MessagingOutboundRepository::new(pool.clone());
        Self { pool, outbound }
    }

    /// The newest `dm` row of this identity (C5's read).
    pub async fn latest_prompt(&self, identity_id: &str) -> Result<Option<LatestPrompt>> {
        let row = sqlx::query(
            r#"SELECT "idempotencyKey", "createdAt", status, "providerHandle"
               FROM messaging_outbound
               WHERE "identityId" = $1 AND kind = 'dm'
               ORDER BY "createdAt" DESC LIMIT 1"#,
        )
        .bind(identity_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(|row| {
                Ok(LatestPrompt {
                    idempotency_key: crate::pg_row::column(row, "idempotencyKey")?,
                    created_at: crate::pg_timestamp::utc_timestamp(row, "createdAt")?,
                    status: crate::pg_row::column(row, "status")?,
                    provider_handle: crate::pg_row::column(row, "providerHandle")?,
                })
            })
            .transpose()
    }

    /// The request a YES/NO answers (C5): the prompt must
    /// be sent, carry a provider handle, be at most 24 h
    /// old, and name a still-pending invitation or
    /// connection of this identity.
    pub async fn answered_request(
        &self,
        identity: &MessagingIdentity,
        prompt: Option<&LatestPrompt>,
        now: DateTime<Utc>,
    ) -> Result<Option<AnsweredRequest>> {
        let Some(prompt) = prompt else {
            return Ok(None);
        };
        if prompt.status != "sent"
            || prompt.provider_handle.is_none()
            || (now - prompt.created_at).num_milliseconds() > TEXT_ANSWER_WINDOW_MS
        {
            return Ok(None);
        }
        let mut parts = prompt.idempotency_key.splitn(3, ':');
        let (kind, first, second) = (
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
            parts.next().unwrap_or_default(),
        );
        if kind == "invite" && !first.is_empty() && second == identity.id {
            let membership: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM messaging_channel_members
                   WHERE "channelId" = $1 AND "identityId" = $2 AND status = 'invited'
                   LIMIT 1"#,
            )
            .bind(first)
            .bind(&identity.id)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(membership.map(|membership_id| AnsweredRequest::Channel { membership_id }));
        }
        if kind == "connect" && !first.is_empty() && second == identity.bot_id {
            let connection: Option<String> = sqlx::query_scalar(
                r#"SELECT id FROM agent_connections
                   WHERE "requesterBotId" = $1 AND "targetBotId" = $2 AND status = 'pending'
                   LIMIT 1"#,
            )
            .bind(first)
            .bind(&identity.bot_id)
            .fetch_optional(&self.pool)
            .await?;
            return Ok(connection.map(|connection_id| AnsweredRequest::Connection {
                connection_id,
                requester_bot_id: first.to_owned(),
            }));
        }
        Ok(None)
    }

    /// Answer one command (C4-C9). LEAVE needs no prompt;
    /// YES/NO resolve through `answered_request`. Confirmations
    /// are recorded in the claiming transaction (two chats in
    /// identity-id order, C9); the caller sends the returned
    /// rows after the commit.
    pub async fn apply_command(
        &self,
        identity: &MessagingIdentity,
        command: MessagingCommand,
        prompt: Option<&LatestPrompt>,
        now: DateTime<Utc>,
    ) -> Result<CommandOutcome> {
        if command == MessagingCommand::Leave {
            return self.apply_leave(identity).await;
        }
        let approved = command == MessagingCommand::Approve;
        let Some(target) = self.answered_request(identity, prompt, now).await? else {
            return Ok(CommandOutcome::unhandled());
        };
        match target {
            AnsweredRequest::Channel { membership_id } => {
                self.answer_channel(identity, &membership_id, approved)
                    .await
            }
            AnsweredRequest::Connection {
                connection_id,
                requester_bot_id,
            } => {
                self.answer_connection(identity, &connection_id, &requester_bot_id, approved)
                    .await
            }
        }
    }

    async fn apply_leave(&self, identity: &MessagingIdentity) -> Result<CommandOutcome> {
        let membership: Option<String> = sqlx::query_scalar(
            r#"SELECT id FROM messaging_channel_members
               WHERE "identityId" = $1 AND status = 'approved'
               ORDER BY "updatedAt" DESC LIMIT 1"#,
        )
        .bind(&identity.id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(membership_id) = membership else {
            return Ok(CommandOutcome::unhandled());
        };
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "messaging leave command",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let claimed = sqlx::query(
            r#"UPDATE messaging_channel_members SET status = 'left', "updatedAt" = now()
               WHERE id = $1 AND status = 'approved'"#,
        )
        .bind(&membership_id)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(CommandOutcome::unhandled());
        }
        let ids = write_confirmation(
            &self.outbound,
            &mut tx,
            &identity.id,
            &format!("command:leave:{membership_id}"),
            "You've left the channel. Your agent will no longer post there. The group chat itself is unchanged.",
        )
        .await?;
        tx.commit().await?;
        Ok(CommandOutcome {
            handled: true,
            outbound_ids: ids,
        })
    }

    async fn answer_channel(
        &self,
        identity: &MessagingIdentity,
        membership_id: &str,
        approved: bool,
    ) -> Result<CommandOutcome> {
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "messaging invite answer",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let claimed = sqlx::query(
            r#"UPDATE messaging_channel_members SET status = $1, "updatedAt" = now()
               WHERE id = $2 AND status = 'invited'"#,
        )
        .bind(if approved { "approved" } else { "declined" })
        .bind(membership_id)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(CommandOutcome::unhandled());
        }
        let ids = write_confirmation(
            &self.outbound,
            &mut tx,
            &identity.id,
            &format!(
                "command:{}:{membership_id}",
                if approved { "approve" } else { "decline" }
            ),
            if approved {
                "You're in. Your agent will now see and reply to that group."
            } else {
                "No problem, your agent will stay out of that group."
            },
        )
        .await?;
        tx.commit().await?;
        Ok(CommandOutcome {
            handled: true,
            outbound_ids: ids,
        })
    }

    async fn answer_connection(
        &self,
        identity: &MessagingIdentity,
        connection_id: &str,
        requester_bot_id: &str,
        approved: bool,
    ) -> Result<CommandOutcome> {
        // C8: the asking bot's owner hears about an approval
        // when their bot is shared and has an identity.
        let requester_identity = if approved {
            shared_bot_messaging_identity(&self.pool, requester_bot_id).await?
        } else {
            None
        };
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "messaging connection answer",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        // C7: a YES between spaces needs both bots' consent.
        if approved
            && !cross_space_communication_allowed(&mut tx, requester_bot_id, &identity.bot_id)
                .await?
        {
            tx.rollback().await?;
            return Ok(CommandOutcome::unhandled());
        }
        let claimed = sqlx::query(
            r#"UPDATE agent_connections SET status = $1, "updatedAt" = now()
               WHERE id = $2 AND status = 'pending'"#,
        )
        .bind(if approved { "approved" } else { "declined" })
        .bind(connection_id)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            tx.rollback().await?;
            return Ok(CommandOutcome::unhandled());
        }
        let mut confirmations: Vec<(String, String, &str)> = vec![(
            identity.id.clone(),
            format!(
                "command:{}:{connection_id}",
                if approved { "approve" } else { "decline" }
            ),
            if approved {
                "Connection approved. Your agents can now message each other."
            } else {
                "Connection declined."
            },
        )];
        if let Some(requester) = &requester_identity {
            confirmations.push((
                requester.id.clone(),
                format!("command:connected:{connection_id}"),
                "Your connection request was accepted. Your agents can now message each other.",
            ));
        }
        // C9: one order every writer agrees on.
        confirmations.sort_by(|a, b| a.0.cmp(&b.0));
        let mut ids = Vec::new();
        for (identity_id, key, body) in &confirmations {
            ids.extend(write_confirmation(&self.outbound, &mut tx, identity_id, key, body).await?);
        }
        tx.commit().await?;
        Ok(CommandOutcome {
            handled: true,
            outbound_ids: ids,
        })
    }

    /// The owner's STOP (C2): the receipt row first (a
    /// redelivery finds it and changes nothing), then the
    /// linked chat's runs cancelled in the same transaction;
    /// the body becomes the stopped note when anything ran.
    /// Returns the stop and the receipt row id to send.
    pub async fn stop_owner_work(
        &self,
        identity: &MessagingIdentity,
        thread_id: &str,
        handle: &str,
    ) -> Result<Option<(ThreadStop, String)>> {
        let key = format!("command:stop:{}:{handle}", identity.id);
        let mut tx = crate::system_tx::begin(
            &self.pool,
            "messaging owner stop",
            crate::system_tx::Isolation::ReadCommitted,
        )
        .await?;
        let receipt_id = chat_blocks::new_id("out");
        let created = self
            .outbound
            .record_in(
                &mut tx,
                &Lane::Dm(identity.id.clone()),
                &[NewOutboundRow {
                    id: receipt_id.clone(),
                    idempotency_key: key.clone(),
                    kind: "dm".to_owned(),
                    identity_id: Some(identity.id.clone()),
                    thread_id: None,
                    body: "Nothing is running.".to_owned(),
                    source_message_id: None,
                }],
                false,
            )
            .await?;
        if created.is_empty() {
            tx.rollback().await?;
            return Ok(None);
        }
        let bot_ids = [identity.bot_id.clone()];
        let target = StopTarget {
            space_id: &identity.space_id,
            thread_id,
            bot_ids: &bot_ids,
        };
        let stop = cancel_thread_runs(
            &mut tx,
            &target,
            StopScope::All,
            Some(&identity.bot_id),
            None,
        )
        .await?;
        if !stop.work.run_ids.is_empty() {
            sqlx::query(
                r#"UPDATE messaging_outbound SET body = $1, "updatedAt" = now()
                   WHERE "idempotencyKey" = $2"#,
            )
            .bind(STOPPED_NOTE)
            .bind(&key)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(Some((stop, receipt_id)))
    }
}

/// Records (replacing) one confirmation DM in the caller's
/// transaction (TS `writeConfirmation`, C9).
async fn write_confirmation(
    outbound: &MessagingOutboundRepository,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    identity_id: &str,
    key: &str,
    body: &str,
) -> Result<Vec<String>> {
    outbound
        .record_in(
            tx,
            &Lane::Dm(identity_id.to_owned()),
            &[NewOutboundRow {
                id: chat_blocks::new_id("out"),
                idempotency_key: key.to_owned(),
                kind: "dm".to_owned(),
                identity_id: Some(identity_id.to_owned()),
                thread_id: None,
                body: body.to_owned(),
                source_message_id: None,
            }],
            true,
        )
        .await
        .map_err(DbError::from)
}

/// Whether two bots may talk across spaces (MSG-3 A21):
/// same space, or both opted in; a missing or archived bot
/// never may. Both rows lock `FOR NO KEY UPDATE` in id
/// order (TS `crossSpaceCommunicationAllowed`).
pub async fn cross_space_communication_allowed(
    tx: &mut sqlx::PgConnection,
    sender_bot_id: &str,
    target_bot_id: &str,
) -> Result<bool> {
    let rows = sqlx::query(
        r#"SELECT id, "spaceId", "crossSpaceCommunication", "archivedAt"
           FROM bots WHERE id = $1 OR id = $2
           ORDER BY id FOR NO KEY UPDATE"#,
    )
    .bind(sender_bot_id)
    .bind(target_bot_id)
    .fetch_all(&mut *tx)
    .await?;
    if rows.len() != 2 {
        return Ok(false);
    }
    let mut spaces: Vec<String> = Vec::new();
    let mut all_allowed = true;
    for row in &rows {
        if crate::pg_timestamp::optional_utc_timestamp(row, "archivedAt")?.is_some() {
            return Ok(false);
        }
        spaces.push(crate::pg_row::column(row, "spaceId")?);
        all_allowed &= crate::pg_row::column::<bool>(row, "crossSpaceCommunication")?;
    }
    Ok(spaces[0] == spaces[1] || all_allowed)
}
