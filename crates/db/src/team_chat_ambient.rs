//! MSG-15: the ambient decision's data (TS
//! `ambientJob` reads and writes in `team-chat.ts`):
//! the conversation and bot policy rows, the decidable
//! batch, digest waiting periods, ignoring, the
//! promotion claim, and the next pass's scheduling.

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::Transaction;

use rakazo_contracts::threads_external::AutomatedSenderPolicies;

use crate::error::{DbError, Result as DbResult};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin as begin_tx};

use super::team_chat::{
    AMBIENT_DEBOUNCE_MS, ExternalMessageRow, TeamChatRepository, message_of, team_chat_ambient_job,
    team_chat_engage_job,
};

/// One conversation's ambient settings (TS
/// `AMBIENT_CONVERSATION`).
#[derive(Clone, Debug)]
pub struct AmbientConversation {
    pub id: String,
    pub provider: String,
    pub conversation_id: String,
    pub display_name: Option<String>,
    pub team_chat_ambient_enabled: Option<bool>,
    pub team_chat_rules: Option<String>,
    pub automated_sender_policies: String,
    pub space_id: String,
    pub bot_id: String,
    pub user_id: String,
}

/// The bot whose rules may apply (TS `AmbientBot`).
#[derive(Clone, Debug)]
pub struct AmbientBot {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub name: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub model_credential_id: Option<String>,
    pub team_chat_ambient_enabled: bool,
    pub team_chat_rules: String,
}

/// Digest senders still waiting, and when the first of
/// them falls due (TS `WaitingDigests`).
#[derive(Clone, Debug, Default)]
pub struct WaitingDigests {
    pub senders: Vec<String>,
    pub next_due_at: Option<DateTime<Utc>>,
}

/// One decidable pass's scheduling state.
const AMBIENT_BATCH_SIZE: i64 = 100;

impl TeamChatRepository {
    /// The conversation row for one ambient pass.
    pub async fn load_ambient_conversation(
        &self,
        conversation_id: &str,
    ) -> DbResult<Option<AmbientConversation>> {
        let row = sqlx::query(
            r#"SELECT id, provider, "conversationId", "displayName",
                      "teamChatAmbientEnabled", "teamChatRules",
                      "automatedSenderPolicies", "spaceId", "botId", "userId"
               FROM external_conversations WHERE id = $1"#,
        )
        .bind(conversation_id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(|row| -> Result<AmbientConversation, sqlx::Error> {
                let policies: Value = column(row, "automatedSenderPolicies")?;
                Ok(AmbientConversation {
                    id: column(row, "id")?,
                    provider: column(row, "provider")?,
                    conversation_id: column(row, "conversationId")?,
                    display_name: column(row, "displayName")?,
                    team_chat_ambient_enabled: column(row, "teamChatAmbientEnabled")?,
                    team_chat_rules: column(row, "teamChatRules")?,
                    automated_sender_policies: policies.to_string(),
                    space_id: column(row, "spaceId")?,
                    bot_id: column(row, "botId")?,
                    user_id: column(row, "userId")?,
                })
            })
            .transpose()
            .map_err(DbError::from)
    }

    /// The unarchived bot behind a conversation.
    pub async fn load_policy_bot(&self, bot_id: &str) -> DbResult<Option<AmbientBot>> {
        let row = sqlx::query(
            r#"SELECT id, "spaceId", "userId", name, "modelProvider", "modelId",
                      "modelCredentialId", "teamChatAmbientEnabled", "teamChatRules"
               FROM bots WHERE id = $1 AND "archivedAt" IS NULL"#,
        )
        .bind(bot_id)
        .fetch_optional(self.pool())
        .await?;
        row.as_ref()
            .map(|row| -> Result<AmbientBot, sqlx::Error> {
                Ok(AmbientBot {
                    id: column(row, "id")?,
                    space_id: column(row, "spaceId")?,
                    user_id: column(row, "userId")?,
                    name: column(row, "name")?,
                    model_provider: column(row, "modelProvider")?,
                    model_id: column(row, "modelId")?,
                    model_credential_id: column(row, "modelCredentialId")?,
                    team_chat_ambient_enabled: column::<Option<bool>>(
                        row,
                        "teamChatAmbientEnabled",
                    )?
                    .unwrap_or(false),
                    team_chat_rules: column::<Option<String>>(row, "teamChatRules")?
                        .unwrap_or_default(),
                })
            })
            .transpose()
            .map_err(DbError::from)
    }

    /// Digest senders with waiting messages whose period
    /// has not passed (J4): a sender's period runs from
    /// its last decision here; never decided means due.
    pub async fn waiting_digests(
        &self,
        conversation_id: &str,
        policies: &AutomatedSenderPolicies,
        now: DateTime<Utc>,
    ) -> DbResult<WaitingDigests> {
        use rakazo_contracts::threads_external::AutomatedSenderPolicyMode;
        let digest_senders: Vec<String> = policies
            .iter()
            .filter(|(_, policy)| policy.mode == AutomatedSenderPolicyMode::Rollup)
            .map(|(sender_id, _)| sender_id.clone())
            .collect();
        if digest_senders.is_empty() {
            return Ok(WaitingDigests::default());
        }
        let pending: Vec<String> = sqlx::query_scalar(
            r#"SELECT DISTINCT "senderId" FROM external_messages
               WHERE "externalConversationId" = $1 AND status = 'observed'
                 AND "senderIsBot" AND "senderId" = ANY($2)"#,
        )
        .bind(conversation_id)
        .bind(&digest_senders)
        .fetch_all(self.pool())
        .await?;
        if pending.is_empty() {
            return Ok(WaitingDigests::default());
        }
        // Each sender's latest decision, one index lookup.
        let decided: Vec<(String, Option<NaiveDateTime>)> = sqlx::query(
            r#"SELECT s."senderId", last."judgedAt"
               FROM unnest($2::text[]) AS s("senderId")
               LEFT JOIN LATERAL (
                 SELECT "judgedAt" FROM external_messages
                 WHERE "externalConversationId" = $1 AND "senderId" = s."senderId"
                   AND "senderIsBot" AND "judgedAt" IS NOT NULL
                 ORDER BY "judgedAt" DESC LIMIT 1
               ) AS last ON true"#,
        )
        .bind(conversation_id)
        .bind(&pending)
        .fetch_all(self.pool())
        .await?
        .iter()
        .map(|row| {
            (
                column::<String>(row, "senderId").unwrap_or_default(),
                column::<Option<NaiveDateTime>>(row, "judgedAt")
                    .ok()
                    .flatten(),
            )
        })
        .collect();
        let mut waiting = WaitingDigests::default();
        for sender_id in &pending {
            let hours = policies
                .get(sender_id)
                .and_then(|policy| policy.rollup_hours)
                .unwrap_or(0);
            let last = decided
                .iter()
                .find(|(id, _)| id == sender_id)
                .and_then(|(_, judged_at)| *judged_at);
            let Some(last) = last else {
                continue; // never decided: due now
            };
            let due = last.and_utc() + chrono::Duration::milliseconds(hours * 60 * 60 * 1000);
            if due <= now {
                continue;
            }
            waiting.senders.push(sender_id.clone());
            waiting.next_due_at = Some(waiting.next_due_at.map_or(due, |current| current.min(due)));
        }
        Ok(waiting)
    }

    /// The decidable batch (J3): observed, oldest first,
    /// without the digests still waiting.
    pub async fn observed_batch(
        &self,
        conversation_id: &str,
        waiting_senders: &[String],
    ) -> DbResult<Vec<ExternalMessageRow>> {
        let rows = sqlx::query(
            r#"SELECT id, "externalConversationId", "providerEventId", kind,
       "senderId", "senderName", "senderIsBot", content, "replyThreadId", status,
       "batchContext", "engagementReason", "threadMessageId", "runId", "createdAt"
  FROM external_messages
  WHERE "externalConversationId" = $1 AND status = 'observed'
    AND NOT ("senderIsBot" AND "senderId" = ANY($2::text[]))
  ORDER BY "createdAt" ASC LIMIT $3"#,
        )
        .bind(conversation_id)
        .bind(waiting_senders)
        .bind(AMBIENT_BATCH_SIZE)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(message_of)
            .collect::<Result<Vec<_>, sqlx::Error>>()
            .map_err(DbError::from)
    }

    /// Marks waiting messages ignored with the decision
    /// time (J7), leaving settled rows alone.
    pub async fn mark_ignored(&self, ids: &[String], judged_at: NaiveDateTime) -> DbResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        sqlx::query(
            r#"UPDATE external_messages
                  SET status = 'ignored', "judgedAt" = $2, "updatedAt" = now()
                WHERE id = ANY($1::text[]) AND status = 'observed'"#,
        )
        .bind(ids)
        .bind(judged_at)
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Promotes the trigger (J8): observed → received
    /// with its batch context and engage backup job, the
    /// other evaluated messages ignored. One transaction;
    /// a trigger somebody else claimed promotes nothing.
    pub async fn promote_trigger(
        &self,
        trigger_id: &str,
        reason: Option<&str>,
        batch_context: &str,
        other_ids: &[String],
        judged_at: NaiveDateTime,
        now: DateTime<Utc>,
    ) -> DbResult<bool> {
        let mut tx = begin_tx(
            self.pool(),
            "promote ambient trigger",
            Isolation::ReadCommitted,
        )
        .await?;
        let claimed = sqlx::query(
            r#"UPDATE external_messages
                  SET status = 'received', "judgedAt" = $2, "engagementReason" = $3,
                      "batchContext" = $4, "updatedAt" = now()
                WHERE id = $1 AND status = 'observed'"#,
        )
        .bind(trigger_id)
        .bind(judged_at)
        .bind(reason)
        .bind(batch_context)
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() != 1 {
            tx.rollback().await.ok();
            return Ok(false);
        }
        crate::PgJobQueue::enqueue_in(
            &mut tx,
            &team_chat_engage_job(
                trigger_id,
                now + chrono::Duration::milliseconds(crate::team_chat::ENGAGE_BACKUP_MS),
            ),
        )
        .await?;
        if !other_ids.is_empty() {
            sqlx::query(
                r#"UPDATE external_messages
                      SET status = 'ignored', "judgedAt" = $2, "updatedAt" = now()
                    WHERE id = ANY($1::text[]) AND status = 'observed'"#,
            )
            .bind(other_ids)
            .bind(judged_at)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// Queues the next ambient pass (J9): under the
    /// scheduling lock, at the earlier of the newest
    /// decidable message's quiet time and the first
    /// digest due; nothing decidable and no digest due
    /// means no job.
    pub async fn schedule_next_ambient(
        &self,
        conversation_id: &str,
        waiting: &WaitingDigests,
        now: DateTime<Utc>,
    ) -> DbResult<()> {
        let mut tx = begin_tx(
            self.pool(),
            "schedule next ambient",
            Isolation::ReadCommitted,
        )
        .await?;
        schedule_next_ambient_in(&mut tx, conversation_id, waiting, now).await?;
        tx.commit().await.map_err(DbError::from)
    }
}

/// J9 inside the caller's transaction (the lock included).
pub async fn schedule_next_ambient_in(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    conversation_id: &str,
    waiting: &WaitingDigests,
    now: DateTime<Utc>,
) -> DbResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("team_chat.ambient:{conversation_id}"))
        .execute(&mut **tx)
        .await?;
    let newest: Option<NaiveDateTime> = sqlx::query_scalar(
        r#"SELECT max("createdAt") FROM external_messages
           WHERE "externalConversationId" = $1 AND status = 'observed'
             AND NOT ("senderIsBot" AND "senderId" = ANY($2::text[]))"#,
    )
    .bind(conversation_id)
    .bind(&waiting.senders)
    .fetch_one(&mut **tx)
    .await?;
    let quiet_at = newest.map(|created| {
        let due = created.and_utc() + chrono::Duration::milliseconds(AMBIENT_DEBOUNCE_MS);
        due.max(now)
    });
    let next_at = [quiet_at, waiting.next_due_at].into_iter().flatten().min();
    let Some(next_at) = next_at else {
        return Ok(());
    };
    crate::PgJobQueue::enqueue_in(tx, &team_chat_ambient_job(conversation_id, next_at)).await
}
