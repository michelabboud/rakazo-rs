//! The bot's mailbox over Postgres (MSG-18): owner-scoped
//! bots with addresses, threads read through the same
//! paging the TS provider uses, thread state writes and
//! the sent-row record. TS source:
//! `bot-mail-provider.ts` (reading/sealing spec:
//! `content-encryption.ts` BotEmailMessage).

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::NaiveDateTime;
use rakazo_auth::content_crypto::{
    ContentLocation, SearchTokenDomain, query_search_tokens, seal_text, search_tokens,
};
use rakazo_auth::content_rows::{ContentKeyRing, open_prompt_text};
use rakazo_contracts::artifacts::{MailFolder, MailThreadSummary};
use rakazo_core::search_match::matches_search_query;
use serde_json::Value;
use sqlx::{PgPool, Row};

use crate::error::{DbError, Result};

/// How many candidate rows one search scans (TS
/// `MAX_THREAD_SCAN_MESSAGES`).
const MAX_THREAD_SCAN_MESSAGES: i64 = 500;
/// Default thread page size (TS `DEFAULT_THREAD_LIMIT`).
pub const DEFAULT_THREAD_LIMIT: i64 = 50;

fn iso(at: &NaiveDateTime) -> String {
    at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// A bot the actor owns, with its mail address name.
#[derive(Clone, Debug)]
pub struct OwnedBot {
    pub id: String,
    pub name: String,
    pub color: Option<String>,
    pub avatar_set: Option<String>,
    pub address_name: Option<String>,
}

/// One mailbox for the list (address resolved by the
/// caller, which knows the inbound domain).
#[derive(Clone, Debug)]
pub struct MailboxRow {
    pub bot: OwnedBot,
    pub unread_count: i64,
}

/// A raw `bot_email_messages` row (sealed fields still
/// sealed; [`BotMailRepository::open`] decrypts).
#[derive(Clone, Debug)]
pub struct MessageRow {
    pub id: String,
    pub bot_id: String,
    pub thread_id: Option<String>,
    pub message_id: Option<String>,
    pub references: Option<Vec<String>>,
    pub from_address: String,
    pub from_name: String,
    pub to: Option<Vec<String>>,
    pub cc: Option<Vec<String>>,
    pub subject: String,
    pub text: String,
    pub sent: bool,
    pub verified: bool,
    pub read_at: Option<NaiveDateTime>,
    pub archived_at: Option<NaiveDateTime>,
    pub received_at: NaiveDateTime,
    pub attachments: Value,
    pub label_ids: Vec<String>,
}

impl MessageRow {
    /// The thread this row belongs to (TS
    /// `effectiveThreadId`).
    pub fn effective_thread_id(&self) -> &str {
        self.thread_id.as_deref().unwrap_or(&self.id)
    }
}

fn col<T>(row: &sqlx::postgres::PgRow, name: &str) -> Option<T>
where
    T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres>,
{
    row.try_get(name).ok()
}

impl MessageRow {
    pub(crate) fn from_row(row: &sqlx::postgres::PgRow, label_ids: Vec<String>) -> Self {
        Self {
            id: col::<String>(row, "id").unwrap_or_default(),
            bot_id: col::<String>(row, "botId").unwrap_or_default(),
            thread_id: col::<String>(row, "threadId"),
            message_id: col::<String>(row, "messageId"),
            references: col::<Vec<String>>(row, "references"),
            from_address: col::<String>(row, "fromAddress").unwrap_or_default(),
            from_name: col::<String>(row, "fromName").unwrap_or_default(),
            to: col::<Vec<String>>(row, "to"),
            cc: col::<Vec<String>>(row, "cc"),
            subject: col::<String>(row, "subject").unwrap_or_default(),
            text: col::<String>(row, "text").unwrap_or_default(),
            sent: col::<bool>(row, "sent").unwrap_or(false),
            verified: col::<bool>(row, "verified").unwrap_or(false),
            read_at: col::<NaiveDateTime>(row, "readAt"),
            archived_at: col::<NaiveDateTime>(row, "archivedAt"),
            received_at: col::<NaiveDateTime>(row, "receivedAt").unwrap_or_default(),
            attachments: col::<Value>(row, "attachments").unwrap_or(Value::Null),
            label_ids,
        }
    }
}

/// The bot-mailbox repository (TS `BotMailProvider` over
/// the encrypting client).
pub struct BotMailRepository {
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
}

impl BotMailRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool, ring: None }
    }

    pub fn with_keyring(pool: PgPool, ring: Option<Arc<ContentKeyRing>>) -> Self {
        Self { pool, ring }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn location(&self, row_id: &str, bot_id: &str, column: &str) -> ContentLocation {
        ContentLocation {
            table: "bot_email_messages".to_owned(),
            column: column.to_owned(),
            row_id: row_id.to_owned(),
            owner: bot_id.to_owned(),
        }
    }

    /// Open one sealed field; plaintext passes through
    /// (legacy rows and dev mode without a ring).
    fn open_field(
        &self,
        row_id: &str,
        bot_id: &str,
        space_id: &str,
        column: &str,
        value: &str,
    ) -> Result<String> {
        let Some(ring) = &self.ring else {
            return Ok(value.to_owned());
        };
        open_prompt_text(
            ring,
            &self.location(row_id, bot_id, column),
            space_id,
            value,
        )
        .map_err(|error| DbError::KeyError(error.0))
    }

    /// Opens a row's sealed fields in place.
    pub fn open(&self, row: &mut MessageRow, space_id: &str) -> Result<()> {
        let id = row.id.clone();
        let bot_id = row.bot_id.clone();
        row.from_address = self.open_field(
            &id,
            &bot_id,
            space_id,
            "fromAddress",
            &row.from_address.clone(),
        )?;
        row.from_name =
            self.open_field(&id, &bot_id, space_id, "fromName", &row.from_name.clone())?;
        row.subject = self.open_field(&id, &bot_id, space_id, "subject", &row.subject.clone())?;
        row.text = self.open_field(&id, &bot_id, space_id, "text", &row.text.clone())?;
        Ok(())
    }

    /// Seals one field for storage under the space's
    /// current key; plaintext without a ring.
    fn seal_field(
        &self,
        key: &rakazo_auth::content_crypto::DataKey,
        row_id: &str,
        bot_id: &str,
        column: &str,
        value: &str,
    ) -> String {
        seal_text(key, &self.location(row_id, bot_id, column), value)
    }

    /// The actor's owned, unarchived bot, if it is
    /// theirs in this space (TS `requireOwnedBot`).
    pub async fn require_owned_bot(
        &self,
        space_id: &str,
        user_id: &str,
        bot_id: &str,
    ) -> Result<Option<OwnedBot>> {
        let row = sqlx::query(
            r#"SELECT b.id, b.name, b.color, b."avatarSet", a.name AS address_name
               FROM bots b
               LEFT JOIN bot_email_addresses a ON a."botId" = b.id
               WHERE b.id = $1 AND b."spaceId" = $2 AND b."userId" = $3
                 AND b."archivedAt" IS NULL"#,
        )
        .bind(bot_id)
        .bind(space_id)
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(row.map(|row| OwnedBot {
            id: row.try_get("id").unwrap_or_default(),
            name: row.try_get("name").unwrap_or_default(),
            color: row.try_get("color").ok().flatten(),
            avatar_set: row.try_get("avatarSet").ok().flatten(),
            address_name: row.try_get("address_name").ok().flatten(),
        }))
    }

    /// Every owned bot with a mail address, pinned
    /// first (TS `listMailboxes`' bot read), with unread
    /// counts of incoming unarchived unreads.
    pub async fn mailboxes(&self, space_id: &str, user_id: &str) -> Result<Vec<MailboxRow>> {
        let bots = sqlx::query(
            r#"SELECT b.id, b.name, b.color, b."avatarSet", a.name AS address_name
               FROM bots b
               JOIN bot_email_addresses a ON a."botId" = b.id
               WHERE b."spaceId" = $1 AND b."userId" = $2 AND b."archivedAt" IS NULL
                 AND a.name IS NOT NULL
               ORDER BY b.pinned DESC, b.name ASC"#,
        )
        .bind(space_id)
        .bind(user_id)
        .fetch_all(&self.pool)
        .await?;
        if bots.is_empty() {
            return Ok(Vec::new());
        }
        let bot_ids: Vec<String> = bots
            .iter()
            .filter_map(|row| row.try_get::<String, _>("id").ok())
            .collect();
        let counts = sqlx::query(
            r#"SELECT "botId", count(*) AS unread FROM bot_email_messages
               WHERE "spaceId" = $1 AND "botId" = ANY($2) AND NOT sent
                 AND "readAt" IS NULL AND "archivedAt" IS NULL
               GROUP BY "botId""#,
        )
        .bind(space_id)
        .bind(&bot_ids)
        .fetch_all(&self.pool)
        .await?;
        let mut unread: HashMap<String, i64> = HashMap::new();
        for row in &counts {
            if let (Ok(bot_id), Ok(count)) = (
                row.try_get::<String, _>("botId"),
                row.try_get::<i64, _>("unread"),
            ) {
                unread.insert(bot_id, count);
            }
        }
        Ok(bots
            .iter()
            .map(|row| {
                let bot = OwnedBot {
                    id: row.try_get("id").unwrap_or_default(),
                    name: row.try_get("name").unwrap_or_default(),
                    color: row.try_get("color").ok().flatten(),
                    avatar_set: row.try_get("avatarSet").ok().flatten(),
                    address_name: row.try_get("address_name").ok().flatten(),
                };
                let unread_count = unread.get(&bot.id).copied().unwrap_or(0);
                MailboxRow { bot, unread_count }
            })
            .collect())
    }

    /// Labels linked to these messages (TS `labels`
    /// select), grouped by message id.
    async fn labels_for(&self, message_ids: &[String]) -> Result<HashMap<String, Vec<String>>> {
        if message_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = sqlx::query(
            r#"SELECT "messageId", "labelId" FROM bot_email_message_labels
               WHERE "messageId" = ANY($1)"#,
        )
        .bind(message_ids)
        .fetch_all(&self.pool)
        .await?;
        let mut by_message: HashMap<String, Vec<String>> = HashMap::new();
        for row in &rows {
            if let (Ok(message), Ok(label)) = (
                row.try_get::<String, _>("messageId"),
                row.try_get::<String, _>("labelId"),
            ) {
                by_message.entry(message).or_default().push(label);
            }
        }
        Ok(by_message)
    }

    /// The thread's messages in order, opened (TS
    /// `threadMessages`): archived rows included.
    pub async fn thread_messages(
        &self,
        space_id: &str,
        bot_id: &str,
        thread_id: &str,
    ) -> Result<Vec<MessageRow>> {
        let rows = sqlx::query(
            r#"SELECT m.id, m."botId", m."threadId", m."messageId",
                      m."references", m."fromAddress", m."fromName", m."to", m.cc,
                      m.subject, m.text, m.sent, m.verified, m."readAt",
                      m."archivedAt", m."receivedAt", m.attachments
               FROM bot_email_messages m
               WHERE m."spaceId" = $1 AND m."botId" = $2
                 AND (m."threadId" = $3 OR (m.id = $3 AND m."threadId" IS NULL))
               ORDER BY m."receivedAt" ASC, m.id ASC"#,
        )
        .bind(space_id)
        .bind(bot_id)
        .bind(thread_id)
        .fetch_all(&self.pool)
        .await?;
        let ids: Vec<String> = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("id").ok())
            .collect();
        let labels = self.labels_for(&ids).await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = row.try_get::<String, _>("id").unwrap_or_default();
            let label_ids = labels.get(&id).cloned().unwrap_or_default();
            let mut message = MessageRow::from_row(row, label_ids);
            self.open(&mut message, space_id)?;
            out.push(message);
        }
        Ok(out)
    }
}

pub use crate::bot_mail_rows::{
    group_rows_into_summaries, stored_email_attachments, to_mail_message,
};

/// How a search is pushed down (TS
/// `buildBotEmailSearchQuery`): plaintext `ILIKE` only
/// with no post-check, or token sets (`hasEvery` per
/// set, OR the plaintext branch) with the post-decrypt
/// literal check. Empty sets read every row.
#[derive(Clone, Debug)]
pub enum SearchPlan {
    PlaintextOnly,
    TokenSets(Vec<Vec<i32>>),
    PostCheckOnly,
}

impl BotMailRepository {
    /// Builds the search plan for one space (TS
    /// `buildBotEmailSearchQuery`): with no ring, or no
    /// keys for the space, plaintext only; with keys,
    /// one prefix token set per key.
    pub async fn search_plan(&self, space_id: &str, query: &str) -> Result<SearchPlan> {
        let Some(ring) = &self.ring else {
            return Ok(SearchPlan::PlaintextOnly);
        };
        crate::space_keys::load_space_keys(&self.pool, ring, space_id).await?;
        let key_ids: Vec<String> = sqlx::query_scalar(
            r#"SELECT id FROM space_keys WHERE "spaceId" = $1 ORDER BY version ASC"#,
        )
        .bind(space_id)
        .fetch_all(&self.pool)
        .await?;
        if key_ids.is_empty() {
            return Ok(SearchPlan::PlaintextOnly);
        }
        let mut sets: Vec<Vec<i32>> = Vec::new();
        for id in &key_ids {
            if let Some(key) = ring.key_by_id(id) {
                sets.push(query_search_tokens(&key, query, SearchTokenDomain::Prefix));
            }
        }
        if sets.is_empty() {
            return Ok(SearchPlan::PlaintextOnly);
        }
        if sets.iter().all(Vec::is_empty) {
            return Ok(SearchPlan::PostCheckOnly);
        }
        Ok(SearchPlan::TokenSets(sets))
    }

    /// Threads for the folder/label/search (TS
    /// `listThreads`): matched pairs first (token or
    /// plaintext candidates scanned newest-first, then
    /// the literal check for encrypted plans), their
    /// rows loaded, summaries grouped.
    pub async fn list_threads(
        &self,
        space_id: &str,
        bot_ids: &[String],
        folder: MailFolder,
        label_id: Option<&str>,
        search: Option<&str>,
        limit: i64,
    ) -> Result<Vec<MailThreadSummary>> {
        if bot_ids.is_empty() {
            return Ok(Vec::new());
        }
        let pairs: Vec<(String, String)> = match search.map(str::trim).filter(|s| !s.is_empty()) {
            Some(query) => {
                let plan = self.search_plan(space_id, query).await?;
                let candidates = self
                    .search_candidates(space_id, bot_ids, &plan, query)
                    .await?;
                let mut seen: HashSet<String> = HashSet::new();
                let mut pairs = Vec::new();
                for row in candidates {
                    let key = format!("{}:{}", row.bot_id, row.effective_thread_id());
                    if seen.insert(key) {
                        pairs.push((row.bot_id.clone(), row.effective_thread_id().to_owned()));
                    }
                }
                pairs
            }
            None => {
                self.folder_pairs(space_id, bot_ids, folder, label_id, limit)
                    .await?
            }
        };
        if pairs.is_empty() {
            return Ok(Vec::new());
        }
        let mut clause =
            String::from(r#"("spaceId" = $1 AND ("botId", COALESCE("threadId", id)) IN ("#);
        let mut binds: Vec<String> = vec![space_id.to_owned()];
        for (index, (bot_id, thread_id)) in pairs.iter().enumerate() {
            if index > 0 {
                clause.push_str(", ");
            }
            clause.push_str(&format!("(${}, ${})", binds.len() + 1, binds.len() + 2));
            binds.push(bot_id.clone());
            binds.push(thread_id.clone());
        }
        clause.push_str("))");
        let mut query = sqlx::query(sqlx::AssertSqlSafe(
            format!(
                r#"SELECT id, "botId", "threadId", "messageId", "references",
                          "fromAddress", "fromName", "to", cc, subject, text, sent,
                          verified, "readAt", "archivedAt", "receivedAt", attachments
                   FROM bot_email_messages WHERE {clause}
                   ORDER BY "receivedAt" ASC, id ASC"#
            )
            .as_str(),
        ));
        for bind in &binds {
            query = query.bind(bind);
        }
        let rows = query.fetch_all(&self.pool).await?;
        let ids: Vec<String> = rows
            .iter()
            .filter_map(|row| row.try_get::<String, _>("id").ok())
            .collect();
        let labels = self.labels_for(&ids).await?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in &rows {
            let id = row.try_get::<String, _>("id").unwrap_or_default();
            let label_ids = labels.get(&id).cloned().unwrap_or_default();
            let mut message = MessageRow::from_row(row, label_ids);
            self.open(&mut message, space_id)?;
            messages.push(message);
        }
        Ok(group_rows_into_summaries(
            &messages, folder, label_id, limit,
        ))
    }

    /// Candidate rows for a search (TS `listThreads`'
    /// scan): newest first, capped; encrypted plans
    /// then pass the literal check.
    async fn search_candidates(
        &self,
        space_id: &str,
        bot_ids: &[String],
        plan: &SearchPlan,
        query: &str,
    ) -> Result<Vec<MessageRow>> {
        let like = format!(
            "%{}%",
            rakazo_core::search_match::escape_search_wildcards(query)
        );
        let (where_sql, limit_param): (String, usize) = match plan {
            SearchPlan::PlaintextOnly => (
                r#""fromAddress" ILIKE $3 ESCAPE '\' OR "fromName" ILIKE $3 ESCAPE '\'
                   OR subject ILIKE $3 ESCAPE '\' OR text ILIKE $3 ESCAPE '\'"#
                    .to_owned(),
                4,
            ),
            SearchPlan::PostCheckOnly => ("TRUE".to_owned(), 3),
            SearchPlan::TokenSets(sets) => {
                let mut clause = String::new();
                for index in 0..sets.len() {
                    if index > 0 {
                        clause.push_str(" OR ");
                    }
                    clause.push_str(&format!(r#""searchTokens" @> ${}"#, index + 4));
                }
                (
                    format!(
                        r#"({clause})
                   OR "fromAddress" ILIKE $3 ESCAPE '\' OR "fromName" ILIKE $3 ESCAPE '\'
                   OR subject ILIKE $3 ESCAPE '\' OR text ILIKE $3 ESCAPE '\'"#
                    ),
                    4 + sets.len(),
                )
            }
        };
        let sql = format!(
            r#"SELECT id, "botId", "threadId", "messageId", "references",
                      "fromAddress", "fromName", "to", cc, subject, text, sent,
                      verified, "readAt", "archivedAt", "receivedAt", attachments
               FROM bot_email_messages
               WHERE "spaceId" = $1 AND "botId" = ANY($2) AND ({where_sql})
               ORDER BY "receivedAt" DESC LIMIT ${limit_param}"#
        );
        let mut select = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(bot_ids);
        if !matches!(plan, SearchPlan::PostCheckOnly) {
            select = select.bind(&like);
        }
        if let SearchPlan::TokenSets(sets) = plan {
            for set in sets {
                select = select.bind(set);
            }
        }
        let rows = select
            .bind(MAX_THREAD_SCAN_MESSAGES)
            .fetch_all(&self.pool)
            .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in &rows {
            let mut message = MessageRow::from_row(row, Vec::new());
            if matches!(plan, SearchPlan::PlaintextOnly) {
                out.push(message);
                continue;
            }
            self.open(&mut message, space_id)?;
            if matches_search_query(
                query,
                &[
                    &message.from_address,
                    &message.from_name,
                    &message.subject,
                    &message.text,
                ],
            ) {
                out.push(message);
            }
        }
        Ok(out)
    }

    /// Folder/label matched pairs (TS `listThreads`'
    /// GROUP BY read before the rows load).
    async fn folder_pairs(
        &self,
        space_id: &str,
        bot_ids: &[String],
        folder: MailFolder,
        label_id: Option<&str>,
        limit: i64,
    ) -> Result<Vec<(String, String)>> {
        let having = if label_id.is_some() {
            r#"BOOL_OR(EXISTS (SELECT 1 FROM bot_email_message_labels ml
                WHERE ml."messageId" = m.id AND ml."labelId" = $4))"#
                .to_owned()
        } else {
            match folder {
                MailFolder::Sent => "BOOL_OR(m.sent)".to_owned(),
                MailFolder::Archived => "BOOL_AND(m.\"archivedAt\" IS NOT NULL)".to_owned(),
                MailFolder::Unread => {
                    "BOOL_OR(NOT m.sent AND m.\"readAt\" IS NULL AND m.\"archivedAt\" IS NULL)"
                        .to_owned()
                }
                MailFolder::Inbox => "BOOL_OR(NOT m.sent AND m.\"archivedAt\" IS NULL)".to_owned(),
            }
        };
        let sql = format!(
            r#"SELECT m."botId" AS "botId", COALESCE(m."threadId", m.id) AS "threadId"
               FROM bot_email_messages m
               WHERE m."spaceId" = $1 AND m."botId" = ANY($2)
               GROUP BY m."botId", COALESCE(m."threadId", m.id)
               HAVING {having}
               ORDER BY MAX(m."receivedAt") DESC
               LIMIT $3"#
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
            .bind(space_id)
            .bind(bot_ids)
            .bind(limit);
        if let Some(label) = label_id {
            query = query.bind(label);
        }
        let rows = query.fetch_all(&self.pool).await?;
        Ok(rows
            .iter()
            .filter_map(|row| {
                Some((
                    row.try_get::<String, _>("botId").ok()?,
                    row.try_get::<String, _>("threadId").ok()?,
                ))
            })
            .collect())
    }

    /// Marks a thread read/archived (TS
    /// `setThreadState`): returns the update count
    /// (read adds, archive takes the max) and whether a
    /// `through` boundary message was in the thread.
    pub async fn set_thread_state(
        &self,
        space_id: &str,
        bot_id: &str,
        thread_id: &str,
        read: Option<bool>,
        archived: Option<bool>,
        through_message_id: Option<&str>,
    ) -> Result<(i64, bool)> {
        let mut through = (None::<NaiveDateTime>, None::<String>);
        if let Some(message_id) = through_message_id {
            let boundary = sqlx::query(
                r#"SELECT "receivedAt" FROM bot_email_messages
                   WHERE "spaceId" = $1 AND "botId" = $2 AND id = $3
                     AND ("threadId" = $4 OR (id = $4 AND "threadId" IS NULL))"#,
            )
            .bind(space_id)
            .bind(bot_id)
            .bind(message_id)
            .bind(thread_id)
            .fetch_optional(&self.pool)
            .await?;
            let Some(boundary) = boundary else {
                return Ok((0, false));
            };
            through = (
                boundary.try_get("receivedAt").ok(),
                Some(message_id.to_owned()),
            );
        }
        let through_sql = if through.1.is_some() {
            r#" AND ("receivedAt" < $5 OR ("receivedAt" = $5 AND id <= $6))"#
        } else {
            ""
        };
        let mut updated: i64 = 0;
        if let Some(read) = read {
            let sql = format!(
                r#"UPDATE bot_email_messages SET "readAt" = CASE WHEN $4 THEN now() ELSE NULL END
                   WHERE "spaceId" = $1 AND "botId" = $2
                     AND ("threadId" = $3 OR (id = $3 AND "threadId" IS NULL))
                     AND ($4 OR NOT sent AND "readAt" IS NULL){through_sql}"#
            );
            let done = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(space_id)
                .bind(bot_id)
                .bind(thread_id)
                .bind(read)
                .bind(through.0)
                .bind(through.1.clone())
                .execute(&self.pool)
                .await?;
            updated += done.rows_affected() as i64;
        }
        if let Some(archived) = archived {
            let sql = format!(
                r#"UPDATE bot_email_messages SET "archivedAt" = CASE WHEN $4 THEN now() ELSE NULL END
                   WHERE "spaceId" = $1 AND "botId" = $2
                     AND ("threadId" = $3 OR (id = $3 AND "threadId" IS NULL)){through_sql}"#
            );
            let done = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
                .bind(space_id)
                .bind(bot_id)
                .bind(thread_id)
                .bind(archived)
                .bind(through.0)
                .bind(through.1.clone())
                .execute(&self.pool)
                .await?;
            updated = updated.max(done.rows_affected() as i64);
        }
        Ok((updated, true))
    }

    /// Records a sent message (TS `recordSent`): the
    /// row is sealed and indexed in one transaction,
    /// `readAt` set at once; a fresh reply starts its
    /// own thread. Returns the row id.
    #[allow(clippy::too_many_arguments)]
    pub async fn record_sent(
        &self,
        row_id: &str,
        space_id: &str,
        bot_id: &str,
        from_address: &str,
        from_name: &str,
        to: &[String],
        cc: &[String],
        subject: &str,
        text: &str,
        thread_id: Option<&str>,
        message_id: &str,
        references: &[String],
        key: &str,
    ) -> Result<String> {
        let row_id = row_id.to_owned();
        let effective_thread = thread_id.unwrap_or(&row_id).to_owned();
        let data_key = match &self.ring {
            Some(ring) => crate::space_keys::ensure_current_key(&self.pool, ring, space_id).await?,
            None => None,
        };
        let mut tx = self.pool.begin().await?;
        let sealed = |column: &str, value: &str| -> String {
            match &data_key {
                Some(data_key) => self.seal_field(data_key, &row_id, bot_id, column, value),
                None => value.to_owned(),
            }
        };
        let tokens: Option<Vec<i32>> = data_key.as_ref().map(|data_key| {
            // TS indexes every sealed field as both
            // words and strings.
            let fields = [
                from_address.to_owned(),
                from_name.to_owned(),
                subject.to_owned(),
                text.to_owned(),
            ];
            search_tokens(data_key, &fields.join("\n"), &fields, false)
        });
        sqlx::query(
            r#"INSERT INTO bot_email_messages
                 (id, "spaceId", "botId", key, "messageId", "threadId", "references",
                  "fromAddress", "fromName", verified, sent, "readAt", "to", cc,
                  subject, text, "searchTokens", "receivedAt")
               VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,TRUE,TRUE,now(),$10,$11,$12,$13,$14,now())"#,
        )
        .bind(&row_id)
        .bind(space_id)
        .bind(bot_id)
        .bind(key)
        .bind(message_id)
        .bind(&effective_thread)
        .bind(references)
        .bind(sealed("fromAddress", from_address))
        .bind(sealed("fromName", from_name))
        .bind(to)
        .bind(cc)
        .bind(sealed("subject", subject))
        .bind(sealed("text", text))
        .bind(tokens)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(row_id)
    }
}

pub(crate) fn random_hex(bytes: usize) -> String {
    use std::io::Read as _;
    let mut buffer = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut buffer))
        .expect("read from /dev/urandom");
    buffer.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The incoming message a reply answers, opened (TS
/// `sendBotEmailCore`'s original read).
#[derive(Clone, Debug)]
pub struct ReplyOriginal {
    pub id: String,
    pub thread_id: Option<String>,
    pub subject: String,
    pub message_id: Option<String>,
    pub references: Option<Vec<String>>,
    pub from_address: String,
    pub verified: bool,
    pub sent: bool,
    pub received_at: NaiveDateTime,
}

impl BotMailRepository {
    /// One message of a bot's by id, opened.
    pub async fn message_for_reply(
        &self,
        space_id: &str,
        bot_id: &str,
        message_id: &str,
    ) -> Result<Option<ReplyOriginal>> {
        let row = sqlx::query(
            r#"SELECT id, "threadId", subject, "messageId", "references",
                      "fromAddress", verified, sent, "receivedAt"
               FROM bot_email_messages
               WHERE id = $1 AND "botId" = $2"#,
        )
        .bind(message_id)
        .bind(bot_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let id: String = row.try_get("id").unwrap_or_default();
        let subject = self.open_field(
            &id,
            bot_id,
            space_id,
            "subject",
            &row.try_get::<String, _>("subject").unwrap_or_default(),
        )?;
        let from_address = self.open_field(
            &id,
            bot_id,
            space_id,
            "fromAddress",
            &row.try_get::<String, _>("fromAddress").unwrap_or_default(),
        )?;
        Ok(Some(ReplyOriginal {
            id,
            thread_id: row.try_get("threadId").ok().flatten(),
            subject,
            message_id: row.try_get("messageId").ok().flatten(),
            references: row.try_get("references").ok().flatten(),
            from_address,
            verified: row.try_get("verified").unwrap_or(false),
            sent: row.try_get("sent").unwrap_or(false),
            received_at: row.try_get("receivedAt").unwrap_or_default(),
        }))
    }
}

/// A fresh sent-row id (TS `createRowId` shape).
pub fn new_row_id() -> String {
    format!("msg_{}", random_hex(16))
}

/// Label rows by id within the space, name order (TS
/// `getThread`'s label map read).
pub async fn thread_labels(
    pool: &PgPool,
    space_id: &str,
    label_ids: &[String],
) -> Result<Vec<rakazo_contracts::artifacts::MailLabel>> {
    use rakazo_contracts::artifacts::MailLabel;
    use rakazo_contracts::ids::Id;
    if label_ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, "botId", name, color, "createdAt" FROM email_labels
           WHERE "spaceId" = $1 AND id = ANY($2) ORDER BY name ASC"#,
    )
    .bind(space_id)
    .bind(label_ids)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let id = |value: String| Id::new(value).unwrap_or_else(|_| Id::new("x").unwrap());
            MailLabel {
                id: id(row.try_get::<String, _>("id").unwrap_or_default()),
                mailbox_id: id(row.try_get::<String, _>("botId").unwrap_or_default()),
                name: row.try_get::<String, _>("name").unwrap_or_default(),
                color: row.try_get::<Option<String>, _>("color").ok().flatten(),
                created_at: row
                    .try_get::<NaiveDateTime, _>("createdAt")
                    .map(|at| iso(&at))
                    .unwrap_or_default(),
            }
        })
        .collect())
}

/// The mailbox address for a bot (TS `listMailboxes`):
/// `<name>@<domain>` once a domain is configured.
pub fn mailbox_address(address_name: &str, domain: Option<&str>) -> String {
    match domain {
        Some(domain) => format!("{address_name}@{domain}"),
        None => address_name.to_owned(),
    }
}
