//! MSG-14: team-chat wake, engage, sweep and ownership
//! helpers (TS `senderCanWake`, `engageJob`, `sweepStalled`,
//! `teamChatRunFromOwner`, `workspaceChannelBot`).

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use crate::error::Result as DbResult;
use crate::inbound_routines::DeliverError;
use crate::messaging_groups::{GroupTarget, MessagingGroupsRepository, RoutineWakeEvent};
use crate::messaging_turns::TeamChatClaim;
use crate::pg_row::column;
use crate::queue::{Job, PgJobQueue};

use super::team_chat::{SWEEP_BATCH, TeamChatError, TeamChatRepository};
use crate::error::DbError;

/// One stalled row the sweep recovers (B19).
#[derive(Clone, Debug)]
pub struct SweepRow {
    pub id: String,
    pub status: String,
    pub run_id: Option<String>,
    pub conversation_id: String,
    pub updated_at: NaiveDateTime,
}

impl TeamChatRepository {
    /// Whether the sender may wake routines from this
    /// message (B11, TS `senderCanWake`): a deactivated
    /// account never wakes; direct messages need a linked
    /// identity; channels need an approved member, else an
    /// identity.
    pub async fn sender_can_wake(
        &self,
        provider: &str,
        from: &str,
        is_direct: bool,
        thread_id: &str,
        sender_is_bot: bool,
    ) -> DbResult<bool> {
        if sender_is_bot {
            return Ok(false);
        }
        let identity: Option<(String, bool)> = sqlx::query(
            r#"SELECT "userId", EXISTS (SELECT 1 FROM "user" u
                  WHERE u.id = i."userId" AND u."deactivatedAt" IS NOT NULL) AS deactivated
               FROM messaging_identities i
               WHERE i.provider = $1 AND i.address = $2"#,
        )
        .bind(provider)
        .bind(from)
        .fetch_optional(self.pool())
        .await?
        .map(|row| {
            (
                column::<String>(&row, "userId").unwrap_or_default(),
                column::<bool>(&row, "deactivated").unwrap_or(false),
            )
        });
        let Some((user_id, deactivated)) = identity else {
            return Ok(false);
        };
        if deactivated {
            return Ok(false);
        }
        if is_direct {
            return Ok(true);
        }
        // A known channel decides by its member ledger;
        // a room without one falls back to the linked
        // identity (TS `teamChatSenderCanWakeMessageRoutines`).
        let channel_id: Option<String> =
            sqlx::query_scalar(r#"SELECT id FROM messaging_channels WHERE "threadId" = $1"#)
                .bind(thread_id)
                .fetch_optional(self.pool())
                .await?;
        let Some(channel_id) = channel_id else {
            return Ok(true);
        };
        let _ = user_id;
        Ok(sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM messaging_channel_members
               WHERE "channelId" = $1 AND address = $2 AND status = 'approved')"#,
        )
        .bind(&channel_id)
        .bind(from)
        .fetch_one(self.pool())
        .await?)
    }

    /// Routine wake for a team message (B11/B12): the
    /// shared candidates and delivery, claimed on the
    /// external row so the agent run cannot also take it.
    pub async fn wake_team_routines(
        &self,
        target: &GroupTarget,
        wake: &RoutineWakeEvent<'_>,
        external_message_id: &str,
        attachment_blocks: Vec<Value>,
    ) -> Result<bool, DeliverError> {
        let groups = match self.ring() {
            Some(ring) => MessagingGroupsRepository::with_keyring(self.pool().clone(), ring),
            None => MessagingGroupsRepository::new(self.pool().clone()),
        };
        groups
            .wake_routines_inner(
                target,
                wake,
                attachment_blocks,
                Some(target.user_id.as_str()),
                Some(TeamChatClaim::RoutineWake(external_message_id)),
            )
            .await
    }

    /// Whether the conversation's installation is still
    /// active (B18): static conversations always are.
    pub async fn available(&self, conversation_id: &str) -> DbResult<bool> {
        match installation_id_of(conversation_id) {
            None => Ok(true),
            Some(installation_id) => self.installation_active(&installation_id).await,
        }
    }

    /// The installation row exists and its bot and owner
    /// membership still do (TS `isActive`).
    pub async fn installation_active(&self, installation_id: &str) -> DbResult<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM messaging_installations i
               JOIN bots b ON b.id = i."botId" AND b."spaceId" = i."spaceId"
                    AND b."userId" = i."userId" AND b."archivedAt" IS NULL
               WHERE i.id = $1
                 AND EXISTS (SELECT 1 FROM space_members m
                             WHERE m."spaceId" = i."spaceId" AND m."userId" = i."userId"))"#,
        )
        .bind(installation_id)
        .fetch_one(self.pool())
        .await?)
    }

    /// The backup job's work (B18): drop when the target is
    /// gone, mirror, then answer by status.
    pub async fn engage_job(&self, external_message_id: &str) -> Result<(), TeamChatError> {
        let Some((message, conversation)) = self.load(external_message_id).await? else {
            return Ok(());
        };
        if !self.available(&conversation.conversation_id).await? {
            self.drop_message(external_message_id, &["received", "queueing", "deferred"])
                .await?;
            return Ok(());
        }
        self.mirror_transcript(&message, &conversation, None)
            .await?;
        match message.status.as_str() {
            // The previous release's queueing claim stays
            // answerable the same way (TS `engageJob`).
            "received" => {
                self.start_agent_run(external_message_id, &["received"])
                    .await
            }
            "queueing" => {
                self.start_agent_run(external_message_id, &["queueing"])
                    .await
            }
            "deferred" => {
                self.route_to_agent(external_message_id, &message.kind)
                    .await
            }
            _ => Ok(()),
        }
    }

    /// One sweep page of stalled messages (B19): waiting
    /// too long untouched, or running under a finished run.
    pub async fn sweep_page(
        &self,
        before: NaiveDateTime,
        cursor: Option<(NaiveDateTime, String)>,
    ) -> DbResult<Vec<SweepRow>> {
        let rows = sqlx::query(
            r#"SELECT m.id, m.status, m."runId", m."externalConversationId", m."updatedAt"
               FROM external_messages m
               WHERE m."updatedAt" < $1
                 AND (m.status IN ('received','deferred','queueing','observed')
                      OR (m.status = 'running' AND EXISTS (
                          SELECT 1 FROM runs r
                          WHERE r.id = m."runId"
                            AND r.status IN ('completed','failed','cancelled'))))
                 AND ($2::timestamp IS NULL
                      OR (m."updatedAt", m.id) > ($2, $3))
               ORDER BY m."updatedAt" ASC, m.id ASC
               LIMIT $4"#,
        )
        .bind(before)
        .bind(cursor.as_ref().map(|(at, _)| *at))
        .bind(cursor.as_ref().map(|(_, id)| id.clone()))
        .bind(SWEEP_BATCH)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                Ok(SweepRow {
                    id: column(row, "id")?,
                    status: column(row, "status")?,
                    run_id: column(row, "runId")?,
                    conversation_id: column(row, "externalConversationId")?,
                    updated_at: column(row, "updatedAt")?,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(DbError::from)
    }
}

/// The installation id in a scoped conversation id (TS
/// `/^[^~:]+~([^:]+):/`), when present.
pub fn installation_id_of(conversation_id: &str) -> Option<String> {
    let (head, rest) = conversation_id.split_once('~')?;
    if head.is_empty() || head.contains(':') {
        return None;
    }
    let (installation_id, _) = rest.split_once(':')?;
    if installation_id.is_empty() {
        return None;
    }
    Some(installation_id.to_owned())
}

/// Enqueues a sweep-recovered job (B19): a waiting job is
/// kept, one locked past `locked_before` is replaced.
pub async fn enqueue_recover(
    queue: &PgJobQueue,
    job: &Job,
    locked_before: DateTime<Utc>,
) -> DbResult<()> {
    sqlx::query(
        r#"INSERT INTO public.rakazo_jobs (task, payload, queue_name, run_at, max_attempts, key)
           VALUES ($1, $2, $3, COALESCE($4, now()), COALESCE($5, 25), $6)
           ON CONFLICT (key) DO UPDATE SET
             task = EXCLUDED.task, payload = EXCLUDED.payload,
             queue_name = EXCLUDED.queue_name, run_at = EXCLUDED.run_at,
             max_attempts = EXCLUDED.max_attempts, attempts = 0,
             locked_at = NULL, locked_by = NULL, updated_at = now()
           WHERE public.rakazo_jobs.key IS NOT NULL
             AND (public.rakazo_jobs.locked_by IS NULL
                  OR public.rakazo_jobs.locked_at < $7)"#,
    )
    .bind(&job.name)
    .bind(&job.payload)
    .bind(&job.queue_name)
    .bind(job.available_at)
    .bind(job.max_attempts)
    .bind(&job.replace_key)
    .bind(locked_before.naive_utc())
    .execute(queue.pool())
    .await?;
    Ok(())
}

/// Whether the thread's run answered through this
/// conversation (TS `teamChatRunFromOwner`): by the run's
/// source message nonce, or the row one the run is linked
/// under. MSG-16's recording reads it to decide delivery.
pub async fn team_chat_run_from_owner(
    pool: &PgPool,
    conversation_id: &str,
    source_nonce: &str,
) -> DbResult<bool> {
    Ok(sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
             SELECT 1 FROM external_conversations c
             JOIN threads t ON t."externalConversationId" = c.id
             JOIN messages source ON source."threadId" = t.id
                                  AND source."clientNonce" = $2
             JOIN runs r ON r."sourceMessageId" = source.id
             WHERE c.id = $1
           ) OR EXISTS (
             SELECT 1 FROM external_messages m
             WHERE m."externalConversationId" = $1 AND m."runId" IS NOT NULL
               AND EXISTS (SELECT 1 FROM runs r WHERE r.id = m."runId"
                           AND r."clientNonce" = $2))"#,
    )
    .bind(conversation_id)
    .bind(source_nonce)
    .fetch_one(pool)
    .await?)
}

/// The bot answering in a workspace (TS
/// `workspaceChannelBot`): the conversation's bot, moved to
/// the workspace's current bot when that one is archived.
pub async fn workspace_channel_bot(
    pool: &PgPool,
    workspace_id: &str,
    installation_bot_id: &str,
    conversation_key: Option<&str>,
) -> DbResult<String> {
    for _ in 0..2 {
        let conversation = sqlx::query(
            r#"SELECT c."botId" AS chosen, c."spaceId" AS space_id, b."archivedAt" AS archived
               FROM external_conversations c
               JOIN bots b ON b.id = c."botId"
               WHERE c.provider = 'slack' AND c."workspaceId" = $1
                 AND ($2::text IS NULL OR c."externalKey" = $2)
               ORDER BY c."updatedAt" DESC
               LIMIT 1"#,
        )
        .bind(workspace_id)
        .bind(conversation_key)
        .fetch_optional(pool)
        .await?;
        let Some(row) = conversation else {
            return Ok(installation_bot_id.to_owned());
        };
        let chosen: String = column(&row, "chosen")?;
        let archived: Option<NaiveDateTime> = column(&row, "archived")?;
        if archived.is_none() {
            return Ok(chosen);
        }
        let space_id: String = column(&row, "space_id")?;
        sqlx::query(
            r#"UPDATE external_conversations c
                  SET "botId" = $3, "updatedAt" = now()
                FROM bots winner
                JOIN messaging_installations i
                  ON i."botId" = winner.id AND i."spaceId" = winner."spaceId"
                WHERE c.id IN (SELECT id FROM external_conversations
                               WHERE provider = 'slack' AND "workspaceId" = $1
                                 AND "botId" = $2)
                  AND winner."spaceId" = $4 AND winner.id <> $2
                  AND winner."archivedAt" IS NULL
                  AND i."workspaceId" = $1"#,
        )
        .bind(workspace_id)
        .bind(&chosen)
        .bind(installation_bot_id)
        .bind(&space_id)
        .execute(pool)
        .await?;
    }
    Ok(installation_bot_id.to_owned())
}
