//! MSG-14: team-chat recording and answering (TS
//! `apps/api/src/messaging/team-chat-bridge.ts` recording,
//! `packages/adapters/src/messaging/team-chat/team-chat.ts`
//! transcript/agent/engage/sweep, and `teamChatRunFromOwner`
//! in `packages/db/src/messaging/messaging.ts`). The
//! ambient decision itself is MSG-15; this module schedules
//! it and promotes nothing.

use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::json;
use sqlx::{PgPool, Transaction};

use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads::SendArtifactRef;

use crate::chat_blocks::new_id;
use crate::error::{DbError, Result as DbResult};
use crate::pg_row::column;
use crate::queue::Job;
use crate::system_tx::{Isolation, begin as begin_tx};

/// A received message's run starts at once; its backup job
/// takes over after this (TS `TEAM_CHAT_ENGAGE_BACKUP_MS`).
pub const ENGAGE_BACKUP_MS: i64 = 60_000;
/// How long routine routing owns a message (TS
/// `TEAM_CHAT_ROUTING_MS`).
pub const ROUTING_MS: i64 = 120_000;
/// Ambient messages wait for this much quiet (MSG-15 reads
/// the decision; scheduling uses it already).
pub const AMBIENT_DEBOUNCE_MS: i64 = 15_000;
/// Messages stuck this long in a waiting state have lost
/// the job that moves them on (TS `STALLED_MESSAGE_MS`).
pub const STALLED_MS: i64 = 300_000;
/// One sweep page per pass (TS `SWEEP_BATCH`).
pub const SWEEP_BATCH: i64 = 100;

/// The engage backup job (TS `teamChatEngageJob`).
pub fn team_chat_engage_job(external_message_id: &str, available_at: DateTime<Utc>) -> Job {
    Job {
        name: "team_chat.engage".to_owned(),
        payload: json!({ "externalMessageId": external_message_id }),
        queue_name: None,
        available_at: Some(available_at),
        max_attempts: None,
        replace_key: Some(format!("team_chat.engage:{external_message_id}")),
    }
}

/// One conversation's ambient decision (TS
/// `teamChatAmbientJob`): the queue keeps one conversation's
/// decisions from running at once.
pub fn team_chat_ambient_job(conversation_id: &str, available_at: DateTime<Utc>) -> Job {
    Job {
        name: "team_chat.ambient".to_owned(),
        payload: json!({ "conversationId": conversation_id }),
        queue_name: Some(format!("team_chat.ambient:{conversation_id}")),
        available_at: Some(available_at),
        max_attempts: None,
        replace_key: Some(format!("team_chat.ambient:{conversation_id}")),
    }
}

/// Failure of one team-chat operation (TS throws `Error`).
#[derive(Debug)]
pub enum TeamChatError {
    Db(DbError),
    Message(String),
}

impl std::fmt::Display for TeamChatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TeamChatError::Db(error) => write!(f, "{error}"),
            TeamChatError::Message(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for TeamChatError {}

impl From<DbError> for TeamChatError {
    fn from(error: DbError) -> Self {
        TeamChatError::Db(error)
    }
}

impl From<sqlx::Error> for TeamChatError {
    fn from(error: sqlx::Error) -> Self {
        TeamChatError::Db(DbError::from(error))
    }
}

/// One external conversation row with its chat thread.
#[derive(Clone, Debug)]
pub struct ConversationRow {
    pub id: String,
    pub provider: String,
    pub workspace_id: String,
    pub conversation_id: String,
    pub display_name: Option<String>,
    pub participant_names: Vec<String>,
    pub space_id: String,
    pub bot_id: String,
    pub user_id: String,
    pub thread_id: Option<String>,
}

/// One recorded external message.
#[derive(Clone, Debug)]
pub struct ExternalMessageRow {
    pub id: String,
    pub conversation_id: String,
    pub provider_event_id: String,
    pub kind: String,
    pub sender_id: String,
    pub sender_name: String,
    pub sender_is_bot: bool,
    pub content: String,
    pub reply_thread_id: Option<String>,
    pub status: String,
    pub batch_context: Option<String>,
    pub engagement_reason: Option<String>,
    pub thread_message_id: Option<String>,
    pub run_id: Option<String>,
    pub created_at: NaiveDateTime,
}

/// The fields a live message records with (TS
/// `TeamChatInboundMessage` as the bridge writes it).
#[derive(Clone, Debug)]
pub struct NewTeamMessage<'a> {
    pub event_id: &'a str,
    pub kind: &'a str,
    pub sender_id: &'a str,
    pub sender_name: &'a str,
    pub sender_is_bot: bool,
    pub content: &'a str,
    pub reply_thread_id: Option<&'a str>,
}

/// One conversation upsert (TS bridge
/// `upsertConversation` arguments).
#[derive(Clone, Debug)]
pub struct UpsertConversation<'a> {
    pub provider: &'a str,
    pub workspace_id: &'a str,
    pub conversation_key: &'a str,
    pub conversation_id: &'a str,
    pub display_name: Option<&'a str>,
    pub participant_names: &'a [String],
    pub space_id: String,
    pub user_id: String,
    pub bot_id: String,
}

/// Files kept from a message plus the unavailable lines
/// (TS `TranscriptFiles`).
#[derive(Clone, Debug, Default)]
pub struct MirrorFiles {
    pub refs: Vec<SendArtifactRef>,
    pub unavailable: Vec<String>,
}

fn conversation_of(row: &sqlx::postgres::PgRow) -> Result<ConversationRow, sqlx::Error> {
    Ok(ConversationRow {
        id: column(row, "id")?,
        provider: column(row, "provider")?,
        workspace_id: column(row, "workspaceId")?,
        conversation_id: column(row, "conversationId")?,
        display_name: column(row, "displayName")?,
        participant_names: column(row, "participantNames")?,
        space_id: column(row, "spaceId")?,
        bot_id: column(row, "botId")?,
        user_id: column(row, "userId")?,
        thread_id: column(row, "thread_id")?,
    })
}

pub(crate) fn message_of(row: &sqlx::postgres::PgRow) -> Result<ExternalMessageRow, sqlx::Error> {
    Ok(ExternalMessageRow {
        id: column(row, "id")?,
        conversation_id: column(row, "externalConversationId")?,
        provider_event_id: column(row, "providerEventId")?,
        kind: column(row, "kind")?,
        sender_id: column(row, "senderId")?,
        sender_name: column(row, "senderName")?,
        sender_is_bot: column(row, "senderIsBot")?,
        content: column(row, "content")?,
        reply_thread_id: column(row, "replyThreadId")?,
        status: column(row, "status")?,
        batch_context: column(row, "batchContext")?,
        engagement_reason: column(row, "engagementReason")?,
        thread_message_id: column(row, "threadMessageId")?,
        run_id: column(row, "runId")?,
        created_at: column(row, "createdAt")?,
    })
}

/// The team-chat repository (TS `TeamChatBridge` +
/// `TeamChat` over one pool).
pub struct TeamChatRepository {
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
}

impl TeamChatRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool, ring: None }
    }

    pub fn with_keyring(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Self {
        Self { pool, ring }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(crate) fn ring(&self) -> Option<Arc<ContentKeyRing>> {
        self.ring.clone()
    }

    /// Whether the bot's space is paused, so its messages
    /// drop unrecorded (B1).
    pub async fn paused(&self, bot_id: &str) -> DbResult<bool> {
        Ok(sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM bots b JOIN spaces s ON s.id = b."spaceId"
               WHERE b.id = $1 AND s."pausedAt" IS NOT NULL)"#,
        )
        .bind(bot_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The bot, space and person a bridge answers as
    /// (B4): the bot must not be archived.
    pub async fn load_target(&self, bot_id: &str) -> DbResult<Option<(String, String)>> {
        let row = sqlx::query(
            r#"SELECT "spaceId", "userId" FROM bots
               WHERE id = $1 AND "archivedAt" IS NULL"#,
        )
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| {
            (
                column::<String>(&row, "spaceId").unwrap_or_default(),
                column::<String>(&row, "userId").unwrap_or_default(),
            )
        }))
    }

    /// Creates the conversation and its chat thread, or
    /// updates the conversation id (always) and the name and
    /// participants (only when given) (B4).
    pub async fn upsert_conversation(
        &self,
        input: &UpsertConversation<'_>,
    ) -> Result<ConversationRow, TeamChatError> {
        let provider = input.provider;
        let workspace_id = input.workspace_id;
        let conversation_key = input.conversation_key;
        let conversation_id = input.conversation_id;
        let display_name = input.display_name;
        let participant_names = input.participant_names;
        let (space_id, user_id, bot_id) = (&input.space_id, &input.user_id, &input.bot_id);
        let mut tx = begin_tx(
            &self.pool,
            "upsert team conversation",
            Isolation::ReadCommitted,
        )
        .await?;
        let conversation_pk = new_id("extconv");
        sqlx::query(
            r#"INSERT INTO external_conversations
                 (id, provider, "workspaceId", "externalKey", "conversationId",
                  "displayName", "participantNames", "spaceId", "botId", "userId",
                  "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now(),now())
               ON CONFLICT (provider, "workspaceId", "externalKey") DO UPDATE SET
                 "conversationId" = EXCLUDED."conversationId",
                 "displayName" = CASE WHEN EXCLUDED."displayName" IS NOT NULL
                                      THEN EXCLUDED."displayName"
                                      ELSE external_conversations."displayName" END,
                 "participantNames" = CASE WHEN cardinality(EXCLUDED."participantNames") > 0
                                           THEN EXCLUDED."participantNames"
                                           ELSE external_conversations."participantNames" END,
                 "updatedAt" = now()"#,
        )
        .bind(&conversation_pk)
        .bind(provider)
        .bind(workspace_id)
        .bind(conversation_key)
        .bind(conversation_id)
        .bind(display_name)
        .bind(participant_names)
        .bind(space_id)
        .bind(bot_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query(
            r#"SELECT c.id, c.provider, c."workspaceId", c."conversationId",
       c."displayName", c."participantNames", c."spaceId", c."botId", c."userId",
       t.id AS thread_id
  FROM external_conversations c
  LEFT JOIN threads t ON t."externalConversationId" = c.id
  WHERE c.provider = $1 AND c."workspaceId" = $2 AND c."externalKey" = $3"#,
        )
        .bind(provider)
        .bind(workspace_id)
        .bind(conversation_key)
        .fetch_one(&mut *tx)
        .await?;
        let mut conversation = conversation_of(&row)?;
        if conversation.thread_id.is_none() {
            sqlx::query(
                r#"INSERT INTO threads (id, "spaceId", "userId", "externalConversationId", "createdAt")
                   VALUES ($1,$2,$3,$4,now())
                   ON CONFLICT ("externalConversationId") DO NOTHING"#,
            )
            .bind(new_id("thread"))
            .bind(space_id)
            .bind(user_id)
            .bind(&conversation.id)
            .execute(&mut *tx)
            .await?;
            let thread_id: Option<String> =
                sqlx::query_scalar(r#"SELECT id FROM threads WHERE "externalConversationId" = $1"#)
                    .bind(&conversation.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            conversation.thread_id = thread_id;
        }
        if conversation.bot_id != *bot_id
            || conversation.space_id != *space_id
            || conversation.thread_id.is_none()
        {
            tx.rollback().await.ok();
            return Err(TeamChatError::Message(
                "Team chat conversation belongs to a different Rakazo target".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(conversation)
    }

    /// Records a live message and its backup job together
    /// (B7/B8). A redelivery keeps its row; thread history
    /// becomes live. Two at once: the second finds the first.
    pub async fn record(
        &self,
        conversation_id: &str,
        message: &NewTeamMessage<'_>,
        status: &str,
    ) -> DbResult<ExternalMessageRow> {
        for attempt in 0..2 {
            match self.record_once(conversation_id, message, status).await {
                Ok(row) => return Ok(row),
                Err(error) if attempt == 0 && is_unique_violation(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        unreachable!("the retry returns or errors")
    }

    async fn record_once(
        &self,
        conversation_id: &str,
        message: &NewTeamMessage<'_>,
        status: &str,
    ) -> DbResult<ExternalMessageRow> {
        let mut tx = begin_tx(&self.pool, "record team message", Isolation::ReadCommitted).await?;
        let existing = sqlx::query(
            r#"SELECT id, "externalConversationId", "providerEventId", kind,
       "senderId", "senderName", "senderIsBot", content, "replyThreadId", status,
       "batchContext", "engagementReason", "threadMessageId", "runId", "createdAt"
  FROM external_messages
  WHERE "externalConversationId" = $1 AND "providerEventId" = $2"#,
        )
        .bind(conversation_id)
        .bind(message.event_id)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(existing) = existing {
            let existing = message_of(&existing)?;
            if existing.engagement_reason.as_deref() != Some("thread_history") {
                tx.rollback().await.ok();
                return Ok(existing);
            }
            sqlx::query(
                r#"UPDATE external_messages
                      SET kind = $2, status = $3, "engagementReason" = NULL,
                          "judgedAt" = NULL, "updatedAt" = now()
                    WHERE id = $1"#,
            )
            .bind(&existing.id)
            .bind(message.kind)
            .bind(status)
            .execute(&mut *tx)
            .await?;
            schedule_in(&mut tx, &existing.id, conversation_id, status).await?;
            tx.commit().await?;
            return self
                .load_message_row(&existing.id)
                .await?
                .ok_or_else(|| DbError::from(sqlx::Error::RowNotFound));
        }
        let row_id = new_id("extmsg");
        sqlx::query(
            r#"INSERT INTO external_messages
                 (id, "externalConversationId", "providerEventId", kind, "senderId",
                  "senderName", "senderIsBot", content, "replyThreadId", status,
                  "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,now(),now())"#,
        )
        .bind(&row_id)
        .bind(conversation_id)
        .bind(message.event_id)
        .bind(message.kind)
        .bind(message.sender_id)
        .bind(message.sender_name)
        .bind(message.sender_is_bot)
        .bind(message.content)
        .bind(message.reply_thread_id)
        .bind(status)
        .execute(&mut *tx)
        .await?;
        schedule_in(&mut tx, &row_id, conversation_id, status).await?;
        tx.commit().await?;
        self.load_message_row(&row_id)
            .await?
            .ok_or_else(|| DbError::from(sqlx::Error::RowNotFound))
    }

    pub async fn load_message_row(&self, id: &str) -> DbResult<Option<ExternalMessageRow>> {
        let row = sqlx::query(
            r#"SELECT id, "externalConversationId", "providerEventId", kind,
       "senderId", "senderName", "senderIsBot", content, "replyThreadId", status,
       "batchContext", "engagementReason", "threadMessageId", "runId", "createdAt"
  FROM external_messages WHERE id = $1"#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(message_of)
            .transpose()
            .map_err(DbError::from)
    }

    /// Records one thread-history message (TS bridge
    /// `receiveHistory`): a new row is ignored history
    /// judged now; an existing row is left untouched.
    pub async fn record_history(
        &self,
        conversation_id: &str,
        message: &NewTeamMessage<'_>,
    ) -> DbResult<ExternalMessageRow> {
        let row_id = new_id("extmsg");
        sqlx::query(
            r#"INSERT INTO external_messages
                 (id, "externalConversationId", "providerEventId", kind, "senderId",
                  "senderName", "senderIsBot", content, "replyThreadId", status,
                  "engagementReason", "judgedAt", "createdAt", "updatedAt")
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'ignored','thread_history',now(),now(),now())
               ON CONFLICT ("externalConversationId", "providerEventId") DO NOTHING"#,
        )
        .bind(&row_id)
        .bind(conversation_id)
        .bind(message.event_id)
        .bind(message.kind)
        .bind(message.sender_id)
        .bind(message.sender_name)
        .bind(message.sender_is_bot)
        .bind(message.content)
        .bind(message.reply_thread_id)
        .execute(&self.pool)
        .await?;
        self.load_message_row_by_event(conversation_id, message.event_id)
            .await?
            .ok_or_else(|| DbError::from(sqlx::Error::RowNotFound))
    }

    async fn load_message_row_by_event(
        &self,
        conversation_id: &str,
        provider_event_id: &str,
    ) -> DbResult<Option<ExternalMessageRow>> {
        let row = sqlx::query(
            r#"SELECT id, "externalConversationId", "providerEventId", kind,
       "senderId", "senderName", "senderIsBot", content, "replyThreadId", status,
       "batchContext", "engagementReason", "threadMessageId", "runId", "createdAt"
  FROM external_messages
  WHERE "externalConversationId" = $1 AND "providerEventId" = $2"#,
        )
        .bind(conversation_id)
        .bind(provider_event_id)
        .fetch_optional(&self.pool)
        .await?;
        row.as_ref()
            .map(message_of)
            .transpose()
            .map_err(DbError::from)
    }

    /// Whether the reply thread is already known (TS
    /// bridge `knowsReplyThread`): the parent event named,
    /// or any recorded message of the thread.
    pub async fn knows_reply_thread(
        &self,
        provider: &str,
        workspace_id: &str,
        conversation_key: &str,
        reply_thread_id: &str,
        event_id: &str,
    ) -> DbResult<bool> {
        if reply_thread_id == event_id {
            return Ok(true);
        }
        Ok(sqlx::query_scalar::<_, bool>(
            r#"SELECT EXISTS (SELECT 1 FROM external_messages m
               JOIN external_conversations c
                 ON c.id = m."externalConversationId"
               WHERE (m."providerEventId" = $4 OR m."replyThreadId" = $4)
                 AND c.provider = $1 AND c."workspaceId" = $2
                 AND c."externalKey" = $3)"#,
        )
        .bind(provider)
        .bind(workspace_id)
        .bind(conversation_key)
        .bind(reply_thread_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// The message and its conversation (TS `load`).
    pub async fn load(&self, id: &str) -> DbResult<Option<(ExternalMessageRow, ConversationRow)>> {
        let row = sqlx::query(
            r#"SELECT id, "externalConversationId", "providerEventId", kind,
       "senderId", "senderName", "senderIsBot", content, "replyThreadId", status,
       "batchContext", "engagementReason", "threadMessageId", "runId", "createdAt"
  FROM external_messages WHERE id = $1"#,
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else { return Ok(None) };
        let message = message_of(&row)?;
        let conv_row = sqlx::query(
            r#"SELECT c.id, c.provider, c."workspaceId", c."conversationId",
       c."displayName", c."participantNames", c."spaceId", c."botId", c."userId",
       t.id AS thread_id
  FROM external_conversations c
  LEFT JOIN threads t ON t."externalConversationId" = c.id
  WHERE c.id = $1"#,
        )
        .bind(&message.conversation_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(Some((message, conversation_of(&conv_row)?)))
    }
}

fn is_unique_violation(error: &DbError) -> bool {
    error.to_string().contains("23505")
}

/// B8's scheduling inside the recording transaction.
async fn schedule_in(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    external_message_id: &str,
    conversation_id: &str,
    status: &str,
) -> DbResult<()> {
    if status == "observed" {
        schedule_ambient_in(tx, conversation_id).await?;
        return Ok(());
    }
    let due_ms = if status == "deferred" {
        ROUTING_MS
    } else {
        ENGAGE_BACKUP_MS
    };
    crate::PgJobQueue::enqueue_in(
        tx,
        &team_chat_engage_job(
            external_message_id,
            Utc::now() + chrono::Duration::milliseconds(due_ms),
        ),
    )
    .await?;
    Ok(())
}

/// Schedules the conversation's ambient decision (B8/MSG-15
/// seam): under the per-conversation advisory lock, due
/// after the debounce (TS `scheduleAmbientIn`).
pub async fn schedule_ambient_in(
    tx: &mut Transaction<'_, sqlx::Postgres>,
    conversation_id: &str,
) -> DbResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("team_chat.ambient:{conversation_id}"))
        .execute(&mut **tx)
        .await?;
    crate::PgJobQueue::enqueue_in(
        tx,
        &team_chat_ambient_job(
            conversation_id,
            Utc::now() + chrono::Duration::milliseconds(AMBIENT_DEBOUNCE_MS),
        ),
    )
    .await?;
    Ok(())
}
