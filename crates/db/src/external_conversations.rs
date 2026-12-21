//! MSG-26: external conversation settings (TS
//! `packages/db/src/spaces/external-conversations.ts`):
//! the channel's own thread and title, whether its bot can
//! move, the movable bot choices, the compare-and-swap
//! policy update, the settings list with newest-message
//! previews and automated senders, and the waiting-input
//! ask messages of a channel thread.

use std::collections::HashMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::{ContentKeyRing, open_json_located};
use rakazo_contracts::threads::{MessageAuthor, ThreadMessage, message_reply_preview};
use rakazo_contracts::threads_external::ExternalConversationPolicy as TeamChatPolicy;
use rakazo_contracts::threads_message_blocks::{AskStatus, MessageBlock, MessageRole};
use rakazo_core::bot_export::call_id_from_client_nonce;
use rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER;

use crate::chat_blocks::{StoredMessage, row_to_message, stored_blocks};
use crate::error::{DbError, Result as DbResult};
use crate::pg_row::column;
use crate::system_tx::{Isolation, begin, is_conflict};

/// The channel's own thread and its display title (TS
/// `ownThread`: the channel's display name, else the
/// bot's name).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnThread {
    pub thread_id: String,
    pub title: String,
}

/// The owned conversation row, for the movable check.
struct ConversationRef {
    provider: String,
    workspace_id: Option<String>,
    external_key: String,
}

const CONVERSATION_REF_SQL: &str = r#"
    SELECT provider, "workspaceId", "externalKey"
    FROM external_conversations
    WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3
"#;

async fn conversation_ref_on(
    conn: &mut PgConnection,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<Option<ConversationRef>> {
    let row = sqlx::query(CONVERSATION_REF_SQL)
        .bind(conversation_id)
        .bind(space_id)
        .bind(user_id)
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(ConversationRef {
        provider: column(&row, "provider")?,
        workspace_id: column(&row, "workspaceId")?,
        external_key: column(&row, "externalKey")?,
    }))
}

/// The channel's own thread (TS `ownThread`), owned rows
/// only; no thread yet reads as absent.
pub async fn own_thread(
    pool: &PgPool,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<Option<OwnThread>> {
    let row = sqlx::query(
        r#"
        SELECT c."displayName" AS display_name, b.name AS bot_name,
               t.id AS thread_id
        FROM external_conversations c
        JOIN bots b ON b.id = c."botId"
        JOIN threads t ON t."externalConversationId" = c.id
        WHERE c.id = $1 AND c."spaceId" = $2 AND c."userId" = $3
        "#,
    )
    .bind(conversation_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let display_name: Option<String> = column(&row, "display_name")?;
    let bot_name: String = column(&row, "bot_name")?;
    Ok(Some(OwnThread {
        thread_id: column(&row, "thread_id")?,
        title: display_name.unwrap_or(bot_name),
    }))
}

async fn movable_on(
    conn: &mut PgConnection,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<bool> {
    let Some(conv) = conversation_ref_on(conn, conversation_id, space_id, user_id).await? else {
        return Ok(false);
    };
    let installation_id: Option<String> = sqlx::query_scalar(
        r#"
        SELECT id FROM messaging_installations
        WHERE provider = $1 AND "workspaceId" = $2
          AND "spaceId" = $3 AND "userId" = $4
        LIMIT 1
        "#,
    )
    .bind(&conv.provider)
    .bind(&conv.workspace_id)
    .bind(space_id)
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(installation_id) = installation_id else {
        return Ok(false);
    };
    Ok(conv
        .external_key
        .starts_with(&format!("{installation_id}:")))
}

/// Whether this channel's bot can move to another bot (TS
/// `movableChannel`): its key names an owned installation.
pub async fn movable_channel(
    pool: &PgPool,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<bool> {
    let mut conn = pool.acquire().await?;
    movable_on(&mut conn, conversation_id, space_id, user_id).await
}

async fn bot_choices_on(
    conn: &mut PgConnection,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<Vec<(String, String)>> {
    if !movable_on(conn, conversation_id, space_id, user_id).await? {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"
        SELECT id, name FROM bots
        WHERE "spaceId" = $1 AND "userId" = $2 AND "archivedAt" IS NULL
        ORDER BY name ASC, id ASC
        "#,
    )
    .bind(space_id)
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let mut choices = Vec::with_capacity(rows.len());
    for row in &rows {
        choices.push((column(row, "id")?, column(row, "name")?));
    }
    Ok(choices)
}

/// The bots this channel may move to (TS `botChoices`):
/// empty while the channel cannot move.
pub async fn bot_choices(
    pool: &PgPool,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
) -> DbResult<Vec<(String, String)>> {
    let mut conn = pool.acquire().await?;
    bot_choices_on(&mut conn, conversation_id, space_id, user_id).await
}

/// Why a policy update did not land (TS `IsolationError` /
/// `PolicyConflictError`).
#[derive(Debug)]
pub enum UpdatePolicyError {
    /// No such owned conversation (or no such bot choice).
    NotFound,
    /// The row moved since `previous` was read.
    Conflict,
    Db(DbError),
}

impl From<DbError> for UpdatePolicyError {
    fn from(error: DbError) -> Self {
        UpdatePolicyError::Db(error)
    }
}

impl From<sqlx::Error> for UpdatePolicyError {
    fn from(error: sqlx::Error) -> Self {
        UpdatePolicyError::Db(DbError::Sqlx(error))
    }
}

/// The compare-and-swap policy update (TS `updatePolicy`):
/// one serializable transaction, conflicts retried (the
/// transaction-retry form). With `previous`, the row must
/// still hold it; a supplied bot must be a current choice
/// and its row is locked shared for the transaction.
pub async fn update_policy(
    pool: &PgPool,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
    policy: &TeamChatPolicy,
    previous: Option<&TeamChatPolicy>,
    bot_id: Option<&str>,
) -> Result<TeamChatPolicy, UpdatePolicyError> {
    let mut attempt = 0;
    loop {
        attempt += 1;
        match update_once(
            pool,
            conversation_id,
            space_id,
            user_id,
            policy,
            previous,
            bot_id,
        )
        .await
        {
            Ok(updated) => return Ok(updated),
            Err(UpdatePolicyError::Db(DbError::Sqlx(ref error)))
                if is_conflict(error) && attempt < 3 =>
            {
                continue;
            }
            Err(error) => return Err(error),
        }
    }
}

fn policy_parts(policy: &TeamChatPolicy) -> DbResult<(Option<bool>, Option<String>, Value)> {
    let policies = serde_json::to_value(&policy.automated_sender_policies)
        .map_err(|error| DbError::Message(format!("automated sender policies: {error}")))?;
    Ok((
        policy.team_chat_ambient_enabled,
        policy.team_chat_rules.clone(),
        policies,
    ))
}

async fn update_once(
    pool: &PgPool,
    conversation_id: &str,
    space_id: &str,
    user_id: &str,
    policy: &TeamChatPolicy,
    previous: Option<&TeamChatPolicy>,
    bot_id: Option<&str>,
) -> Result<TeamChatPolicy, UpdatePolicyError> {
    let mut tx = begin(
        pool,
        "update external conversation policy",
        Isolation::Serializable,
    )
    .await?;
    if let Some(bot_id) = bot_id {
        let choices = bot_choices_on(&mut tx, conversation_id, space_id, user_id).await?;
        if !choices.iter().any(|(id, _)| id == bot_id) {
            return Err(UpdatePolicyError::NotFound);
        }
        sqlx::query("SELECT id FROM bots WHERE id = $1 FOR SHARE")
            .bind(bot_id)
            .execute(&mut *tx)
            .await?;
    }
    let (enabled, rules, policies) = policy_parts(policy)?;
    let (prev_enabled, prev_rules, prev_policies) = match previous {
        Some(previous) => {
            let (e, r, p) = policy_parts(previous)?;
            (e, r, Some(p))
        }
        None => (None, None, None),
    };
    let updated = sqlx::query(
        r#"
        UPDATE external_conversations
        SET "teamChatAmbientEnabled" = $3,
            "teamChatRules" = $4,
            "automatedSenderPolicies" = $5::jsonb,
            "botId" = COALESCE($6, "botId"),
            "updatedAt" = now()
        WHERE id = $1 AND "spaceId" = $2 AND "userId" = $7
          AND ($8::boolean IS FALSE OR (
                "teamChatAmbientEnabled" IS NOT DISTINCT FROM $9
                AND "teamChatRules" IS NOT DISTINCT FROM $10
                AND "automatedSenderPolicies" = $11::jsonb))
        "#,
    )
    .bind(conversation_id)
    .bind(space_id)
    .bind(enabled)
    .bind(&rules)
    .bind(&policies)
    .bind(bot_id)
    .bind(user_id)
    .bind(previous.is_some())
    .bind(prev_enabled)
    .bind(prev_rules.as_deref())
    .bind(&prev_policies)
    .execute(&mut *tx)
    .await?;
    if updated.rows_affected() == 1 {
        tx.commit().await?;
        return Ok(policy.clone());
    }
    if previous.is_some() {
        let exists: Option<String> = sqlx::query_scalar(
            r#"
            SELECT id FROM external_conversations
            WHERE id = $1 AND "spaceId" = $2 AND "userId" = $3
            "#,
        )
        .bind(conversation_id)
        .bind(space_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        if exists.is_some() {
            return Err(UpdatePolicyError::Conflict);
        }
    }
    Err(UpdatePolicyError::NotFound)
}

fn iso_of(value: DateTime<Utc>) -> String {
    value.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

const ASK_COLUMNS: &str = r#"
    id, seq, role, "botId", "runId", "authorUserId", blocks,
    "replyToMessageId", "replyQuote", "replyQuotes", "clientNonce", "createdAt"
"#;

struct AskRow {
    stored: StoredMessage,
    reply_to: Option<String>,
    reply_quote: Option<String>,
    reply_quotes: Option<Value>,
    client_nonce: Option<String>,
    created_at: NaiveDateTime,
}

fn ask_row(row: &sqlx::postgres::PgRow) -> DbResult<AskRow> {
    Ok(AskRow {
        stored: row_to_message(row)?,
        reply_to: column(row, "replyToMessageId")?,
        reply_quote: column(row, "replyQuote")?,
        reply_quotes: column(row, "replyQuotes")?,
        client_nonce: column(row, "clientNonce")?,
        created_at: column(row, "createdAt")?,
    })
}

/// Opened, reader-visible blocks of one stored message:
/// entries that do not parse as blocks drop out (TS
/// `storedMessageBlocks`).
fn typed_blocks(
    stored: &StoredMessage,
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    thread_id: &str,
) -> DbResult<Vec<MessageBlock>> {
    let opened = stored.opened_blocks(ring, space_id, thread_id)?;
    Ok(stored_blocks(&opened)
        .into_iter()
        .filter_map(|block| serde_json::from_value(block).ok())
        .collect())
}

fn role_of(text: &str) -> DbResult<MessageRole> {
    serde_json::from_value(Value::String(text.to_owned()))
        .map_err(|_| DbError::Message(format!("unknown message role {text}")))
}

async fn load_authors(pool: &PgPool, ids: &[String]) -> DbResult<HashMap<String, MessageAuthor>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows = sqlx::query("SELECT id, name FROM users WHERE id = ANY($1)")
        .bind(ids)
        .fetch_all(pool)
        .await?;
    let mut authors = HashMap::new();
    for row in &rows {
        let id: String = column(row, "id")?;
        authors.insert(
            id.clone(),
            MessageAuthor {
                id,
                name: column(row, "name")?,
            },
        );
    }
    Ok(authors)
}

fn open_reply_quotes(
    ring: Option<&ContentKeyRing>,
    space_id: &str,
    thread_id: &str,
    row: &AskRow,
) -> Option<Vec<rakazo_contracts::threads::ReplyQuote>> {
    let raw = row.reply_quotes.as_ref()?;
    if raw.is_null() {
        return None;
    }
    let opened = match ring {
        Some(ring) => {
            let location = ContentLocation {
                table: "messages".to_owned(),
                column: "replyQuotes".to_owned(),
                row_id: row.stored.id.clone(),
                owner: thread_id.to_owned(),
            };
            open_json_located(ring, &location, space_id, raw).ok()?
        }
        None => raw.clone(),
    };
    let quotes: Vec<rakazo_contracts::threads::ReplyQuote> = serde_json::from_value(opened).ok()?;
    (!quotes.is_empty()).then_some(quotes)
}

/// The messages carrying a still-unanswered ask for a
/// waiting-input run of this thread (TS
/// `waitingAskMessages`): the thread's own waiting runs
/// plus background helper runs started from its messages.
pub async fn waiting_ask_messages(
    pool: &PgPool,
    ring: Option<&ContentKeyRing>,
    thread_id: &str,
) -> DbResult<Vec<ThreadMessage>> {
    let space_id: Option<String> =
        sqlx::query_scalar(r#"SELECT "spaceId" FROM threads WHERE id = $1"#)
            .bind(thread_id)
            .fetch_optional(pool)
            .await?;
    let Some(space_id) = space_id else {
        return Ok(Vec::new());
    };
    let run_ids: Vec<String> = sqlx::query_scalar(
        r#"
        SELECT id FROM runs
        WHERE status = 'waiting_input'
          AND ("threadId" = $1 OR (trigger = $2 AND "sourceMessageId" IN (
              SELECT id FROM messages WHERE "threadId" = $1)))
        "#,
    )
    .bind(thread_id)
    .bind(BACKGROUND_HELPER_TRIGGER)
    .fetch_all(pool)
    .await?;
    if run_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {ASK_COLUMNS} FROM messages \
         WHERE \"threadId\" = $1 AND role = 'bot' AND \"runId\" = ANY($2) \
         ORDER BY seq ASC"
    )))
    .bind(thread_id)
    .bind(&run_ids)
    .fetch_all(pool)
    .await?;
    let mut kept: Vec<(AskRow, Vec<MessageBlock>)> = Vec::new();
    for row in &rows {
        let ask = ask_row(row)?;
        let blocks = typed_blocks(&ask.stored, ring, &space_id, thread_id)?;
        let has_open_ask = blocks.iter().any(|block| {
            matches!(block, MessageBlock::Ask { status, .. } if *status != Some(AskStatus::Answered))
        });
        if has_open_ask {
            kept.push((ask, blocks));
        }
    }
    if kept.is_empty() {
        return Ok(Vec::new());
    }
    // Reply parents: same-page rows first, off-page fetched.
    let in_set: std::collections::HashSet<&str> =
        kept.iter().map(|(row, _)| row.stored.id.as_str()).collect();
    let mut parent_ids: Vec<String> = Vec::new();
    for (row, _) in &kept {
        if let Some(parent) = &row.reply_to
            && !in_set.contains(parent.as_str())
            && !parent_ids.contains(parent)
        {
            parent_ids.push(parent.clone());
        }
    }
    let mut parents: HashMap<String, (AskRow, Vec<MessageBlock>)> = HashMap::new();
    if !parent_ids.is_empty() {
        let parent_rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ASK_COLUMNS} FROM messages WHERE id = ANY($1) AND \"threadId\" = $2"
        )))
        .bind(&parent_ids)
        .bind(thread_id)
        .fetch_all(pool)
        .await?;
        for row in &parent_rows {
            let parent = ask_row(row)?;
            let blocks = typed_blocks(&parent.stored, ring, &space_id, thread_id)?;
            parents.insert(parent.stored.id.clone(), (parent, blocks));
        }
    }
    let kept_blocks: HashMap<String, Vec<MessageBlock>> = kept
        .iter()
        .map(|(row, blocks)| (row.stored.id.clone(), blocks.clone()))
        .collect();
    let mut author_ids: Vec<String> = Vec::new();
    let mut push_author = |id: &Option<String>| {
        if let Some(id) = id
            && !author_ids.contains(id)
        {
            author_ids.push(id.clone());
        }
    };
    for (row, _) in &kept {
        push_author(&row.stored.author_user_id);
        if let Some(parent_id) = &row.reply_to
            && let Some((parent, _)) = parents.get(parent_id)
        {
            push_author(&parent.stored.author_user_id);
        }
    }
    let authors = load_authors(pool, &author_ids).await?;
    let mut messages = Vec::with_capacity(kept.len());
    for (row, blocks) in &kept {
        let parent_info = row.reply_to.as_ref().and_then(|parent_id| {
            if let Some((parent, parent_blocks)) = parents.get(parent_id) {
                Some((parent, parent_blocks.clone()))
            } else if let Some(own_blocks) = kept_blocks.get(parent_id) {
                kept.iter()
                    .find(|(candidate, _)| &candidate.stored.id == parent_id)
                    .map(|(parent, _)| (parent, own_blocks.clone()))
            } else {
                None
            }
        });
        let reply_preview = match &parent_info {
            Some((parent, parent_blocks)) => {
                let parent_author = parent
                    .stored
                    .author_user_id
                    .as_ref()
                    .and_then(|id| authors.get(id))
                    .cloned();
                Some(Some(message_reply_preview(
                    parent_blocks,
                    role_of(&parent.stored.role)?,
                    parent.stored.bot_id.clone(),
                    parent_author,
                )))
            }
            None if row.reply_to.is_some() || row.reply_quote.is_some() => Some(None),
            None => None,
        };
        let author = row
            .stored
            .author_user_id
            .as_ref()
            .and_then(|id| authors.get(id))
            .cloned();
        messages.push(ThreadMessage {
            id: row.stored.id.clone(),
            thread_id: thread_id.to_owned(),
            seq: i64::from(row.stored.seq),
            role: role_of(&row.stored.role)?,
            blocks: blocks.clone(),
            bot_id: row.stored.bot_id.clone(),
            author,
            reply_to_message_id: row.reply_to.clone(),
            reply_quote: row.reply_quote.clone(),
            reply_quotes: open_reply_quotes(ring, &space_id, thread_id, row),
            reply_preview,
            run_id: row.stored.run_id.clone(),
            call_id: call_id_from_client_nonce(row.client_nonce.as_deref())
                .map(|id| id.to_string()),
            created_at: iso_of(row.created_at.and_utc()),
        });
    }
    Ok(messages)
}
