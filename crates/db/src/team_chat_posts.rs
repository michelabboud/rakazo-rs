//! The bot's own team-chat posts (MSG-17 C13, C14, C16):
//! the run's conversation scope, paged sent rows with
//! their eligibility, who each post was written for, and
//! the broadcast record writes. TS `team-chat-tools.ts`
//! (`loadTeamChatScope`, `sentPage`, `writtenFor`).

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use rakazo_core::bot_messages::BOT_MESSAGE_MAX_HOPS;
use serde_json::Value;
use sqlx::{PgConnection, PgPool, Row};

use crate::error::DbError;

pub type DbResult<T> = Result<T, DbError>;

/// The message that woke the run (TS `WakingMessage`).
#[derive(Clone, Debug)]
pub struct WakingMessage {
    pub id: String,
    pub provider_event_id: String,
    pub reply_thread_id: Option<String>,
    pub kind: String,
    pub sender_id: String,
    pub sender_is_bot: bool,
    pub batch_context: Option<String>,
}

impl WakingMessage {
    /// TS `addressedToBot`: not overheard, not a bot's.
    pub fn addressed(&self) -> bool {
        self.kind != "ambient" && !self.sender_is_bot
    }
}

/// One team-chat conversation as a run's tools act in it
/// (TS `TeamChatScope` without the surface).
#[derive(Clone, Debug)]
pub struct TeamChatScope {
    /// The `external_conversations` row id.
    pub conversation_db_id: String,
    pub provider: String,
    /// The external conversation id (`slack:C1`).
    pub conversation_id: String,
    /// The bot's thread the conversation mirrors into.
    pub thread_id: Option<String>,
    pub waking: Option<WakingMessage>,
}

/// The channel part of an external conversation id:
/// `<platform>:<channel>`, the first two segments (TS
/// `channelWhere`).
pub fn channel_of(conversation_id: &str) -> Option<String> {
    let mut parts = conversation_id.split(':');
    let platform = parts.next()?;
    let channel = parts.next()?;
    if platform.is_empty() || channel.is_empty() {
        return None;
    }
    Some(format!("{platform}:{channel}"))
}

/// The key prefix a broadcast records under (TS
/// `teamChatBroadcastKeyPrefix`).
pub fn broadcast_key_prefix(conversation_db_id: &str) -> String {
    format!("team-chat-broadcast:{conversation_db_id}:")
}

/// What joins a reply's first key to each later part's
/// number (TS `partSeparator`): broadcasts use `#`
/// because their effect key may itself end in `:<n>`.
pub fn part_separator(key: &str) -> char {
    if key.starts_with("team-chat-broadcast:") {
        '#'
    } else {
        ':'
    }
}

/// The first part's key of a later part's key, or none
/// for a first part (TS `partStem`).
pub fn part_stem(key: &str) -> Option<String> {
    let separator = part_separator(key);
    let at = key.rfind(separator)?;
    let tail = &key[at + separator.len_utf8()..];
    if at > 0 && !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
        Some(key[..at].to_owned())
    } else {
        None
    }
}

/// The external message id a recorded reply key names
/// (`external-message:<id>`, TS `EXTERNAL_MESSAGE_KEY`).
pub fn external_message_key(key: &str) -> Option<String> {
    key.strip_prefix("external-message:")
        .map(|rest| rest.split(':').next().unwrap_or("").to_owned())
        .filter(|id| !id.is_empty())
}

/// The run a broadcast or delegated key names (TS
/// `RUN_REPLY_KEY`).
pub fn run_reply_key(key: &str) -> Option<String> {
    if let Some(rest) = key.strip_prefix("team-chat-broadcast:") {
        // `<conversation>:<run>:<effect key>`.
        let mut parts = rest.split(':');
        parts.next()?;
        let run = parts.next()?;
        if run.is_empty() {
            None
        } else {
            Some(run.to_owned())
        }
    } else if let Some(rest) = key.strip_prefix("team-chat-run:") {
        let run = rest.split(':').next().unwrap_or("");
        if run.is_empty() {
            None
        } else {
            Some(run.to_owned())
        }
    } else {
        None
    }
}

fn waking_of(row: &sqlx::postgres::PgRow) -> WakingMessage {
    // Unwrap-free reads: a decode failure is a storage
    // error the caller maps; here the columns are known.
    WakingMessage {
        id: row.try_get("id").unwrap_or_default(),
        provider_event_id: row.try_get("providerEventId").unwrap_or_default(),
        reply_thread_id: row.try_get("replyThreadId").ok().flatten(),
        kind: row.try_get("kind").unwrap_or_default(),
        sender_id: row.try_get("senderId").unwrap_or_default(),
        sender_is_bot: row.try_get("senderIsBot").unwrap_or(false),
        batch_context: row.try_get("batchContext").ok().flatten(),
    }
}

/// The run row's delegation facts (thread, parent run,
/// source message) for scope and chain walks.
struct RunFacts {
    thread_id: String,
    delegated_from: Option<String>,
    source_message_id: Option<String>,
}

async fn run_facts(conn: &mut PgConnection, run_id: &str) -> DbResult<Option<RunFacts>> {
    let row = sqlx::query(
        r#"SELECT "threadId", "delegatedFromRunId", "sourceMessageId"
           FROM runs WHERE id = $1"#,
    )
    .bind(run_id)
    .fetch_optional(&mut *conn)
    .await?;
    row.map(|row| {
        Ok(RunFacts {
            thread_id: row.try_get("threadId")?,
            delegated_from: row.try_get("delegatedFromRunId").ok().flatten(),
            source_message_id: row.try_get("sourceMessageId").ok().flatten(),
        })
    })
    .transpose()
}

/// One candidate page of the bot's sent posts (TS
/// `SentMessage` plus the cursor time).
#[derive(Clone, Debug)]
pub struct SentRow {
    pub id: String,
    pub idempotency_key: String,
    pub thread_id: String,
    pub provider_handle: String,
    pub source_message_id: Option<String>,
    pub created_at: NaiveDateTime,
}

/// The paging filters of one sent lookup (TS `SentFilter`).
#[derive(Clone, Default)]
pub struct SentFilter<'a> {
    pub message_id: Option<&'a str>,
    pub thread_id: Option<&'a str>,
    pub key_stem: Option<&'a str>,
}

/// One page of candidates and where the next starts (TS
/// `sentPage`'s `{rows, next}`).
pub struct SentPage {
    pub rows: Vec<SentRow>,
    pub next: Option<(NaiveDateTime, String)>,
}

/// How many sent rows one lookup page reads (TS
/// `RECENT_SENT_LIMIT`).
pub const SENT_PAGE_LIMIT: i64 = 50;

/// The external conversation a thread belongs to, if any.
async fn thread_conversation(conn: &mut PgConnection, thread_id: &str) -> DbResult<Option<String>> {
    let row = sqlx::query(r#"SELECT "externalConversationId" FROM threads WHERE id = $1"#)
        .bind(thread_id)
        .fetch_optional(&mut *conn)
        .await?;
    match row {
        Some(row) => Ok(row.try_get("externalConversationId").ok().flatten()),
        None => Ok(None),
    }
}

/// The conversation id of the run's chat (TS
/// `conversationThreadId`): its own thread, else the
/// delegation chain's — parent run's thread, or the run
/// its source message answers.
async fn conversation_for_run(
    conn: &mut PgConnection,
    thread_id: &str,
    run_id: &str,
) -> DbResult<Option<String>> {
    if let Some(found) = thread_conversation(conn, thread_id).await? {
        return Ok(Some(found));
    }
    let mut seen: HashSet<String> = HashSet::from([run_id.to_owned()]);
    let mut current = run_id.to_owned();
    for _ in 0..=BOT_MESSAGE_MAX_HOPS {
        let Some(facts) = run_facts(conn, &current).await? else {
            return Ok(None);
        };
        let parent = match (&facts.delegated_from, &facts.source_message_id) {
            (Some(parent), _) => Some(parent.clone()),
            (None, Some(source)) => {
                let row = sqlx::query(
                    r#"SELECT m."runId" FROM messages src
                       JOIN messages m ON m.id = src."replyToMessageId"
                       WHERE src.id = $1"#,
                )
                .bind(source)
                .fetch_optional(&mut *conn)
                .await?;
                match row {
                    Some(row) => row.try_get("runId").ok().flatten(),
                    None => None,
                }
            }
            (None, None) => None,
        };
        let Some(parent) = parent else {
            return Ok(None);
        };
        if !seen.insert(parent.clone()) {
            return Ok(None);
        }
        let Some(parent_facts) = run_facts(conn, &parent).await? else {
            return Ok(None);
        };
        if let Some(found) = thread_conversation(conn, &parent_facts.thread_id).await? {
            return Ok(Some(found));
        }
        current = parent;
    }
    Ok(None)
}

/// The team-chat conversation a run answers in, read
/// only through its own Space and bot (TS
/// `loadTeamChatScope` + `runScope`): the run's chat
/// thread, then the conversation row, then the waking
/// message of this run or the run it was delegated from.
pub async fn load_scope(
    conn: &mut PgConnection,
    thread_id: &str,
    space_id: &str,
    bot_id: &str,
    run_id: &str,
) -> DbResult<Option<TeamChatScope>> {
    let Some(conversation_db) = conversation_for_run(conn, thread_id, run_id).await? else {
        return Ok(None);
    };
    let row = sqlx::query(
        r#"SELECT c.id, c.provider, c."conversationId", t.id AS thread_id
           FROM external_conversations c
           LEFT JOIN threads t ON t."externalConversationId" = c.id
           WHERE c.id = $1 AND c."spaceId" = $2 AND c."botId" = $3"#,
    )
    .bind(&conversation_db)
    .bind(space_id)
    .bind(bot_id)
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let conversation_db_id: String = row.try_get("id")?;
    let provider: String = row.try_get("provider")?;
    let conversation_id: String = row.try_get("conversationId")?;
    let scope_thread: Option<String> = row.try_get("thread_id").ok().flatten();

    let delegated = run_facts(conn, run_id)
        .await?
        .and_then(|facts| facts.delegated_from);
    let mut run_ids = vec![run_id.to_owned()];
    if let Some(parent) = &delegated {
        run_ids.push(parent.clone());
    }
    let waking_rows = sqlx::query(
        r#"SELECT id, "providerEventId", "replyThreadId", kind,
                  "senderId", "senderIsBot", "batchContext", "runId"
           FROM external_messages
           WHERE "externalConversationId" = $1 AND "runId" = ANY($2)"#,
    )
    .bind(&conversation_db_id)
    .bind(&run_ids)
    .fetch_all(&mut *conn)
    .await?;
    // This run's own message wins over its parent's.
    let waking = waking_rows
        .iter()
        .find(|row| {
            let id: Option<String> = row.try_get("runId").ok().flatten();
            id.as_deref() == Some(run_id)
        })
        .or_else(|| waking_rows.first())
        .map(waking_of);
    Ok(Some(TeamChatScope {
        conversation_db_id,
        provider,
        conversation_id,
        thread_id: scope_thread,
        waking,
    }))
}

/// One page of the bot's sent messages in this
/// conversation, newest first (TS `sentPage`): rows in
/// its channel recorded for a reply in its own thread, a
/// reply to one of its messages, or a broadcast in it. A
/// deleted one stays sent with an empty handle, so
/// nothing resends it and it is never offered again.
pub async fn sent_page(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    filter: &SentFilter<'_>,
    before: Option<&(NaiveDateTime, String)>,
) -> DbResult<SentPage> {
    let Some(channel) = channel_of(&scope.conversation_id) else {
        return Ok(SentPage {
            rows: Vec::new(),
            next: None,
        });
    };
    let channel_prefix = format!("{channel}:");
    let mut sql = String::from(
        r#"SELECT id, "idempotencyKey", "threadId", "providerHandle", "sourceMessageId", "createdAt"
           FROM messaging_outbound
           WHERE kind = 'team' AND status = 'sent'
             AND "providerHandle" IS NOT NULL AND "providerHandle" <> ''
             AND ("threadId" = $1 OR starts_with("threadId", $2))"#,
    );
    let mut next_param = 3usize;
    if filter.thread_id.is_some() {
        sql.push_str(&format!(r#" AND "threadId" = ${next_param}"#));
        next_param += 1;
    }
    if filter.message_id.is_some() {
        sql.push_str(&format!(
            r#" AND (id = ${next_param} OR "sourceMessageId" = ${next_param})"#
        ));
        next_param += 1;
    }
    if filter.key_stem.is_some() {
        sql.push_str(&format!(
            r#" AND ("idempotencyKey" = ${next_param} OR starts_with("idempotencyKey", ${}))"#,
            next_param + 1
        ));
        next_param += 2;
    }
    if before.is_some() {
        sql.push_str(&format!(
            r#" AND ("createdAt" < ${next_param} OR ("createdAt" = ${next_param} AND id < ${}))"#,
            next_param + 1
        ));
        next_param += 2;
    }
    sql.push_str(&format!(
        " ORDER BY \"createdAt\" DESC, id DESC LIMIT ${next_param}"
    ));
    let stem_prefix = filter
        .key_stem
        .map(|stem| format!("{stem}{}", part_separator(stem)));
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql.as_str()))
        .bind(&channel)
        .bind(&channel_prefix);
    if let Some(thread_id) = filter.thread_id {
        query = query.bind(thread_id);
    }
    if let Some(message_id) = filter.message_id {
        query = query.bind(message_id);
    }
    if filter.key_stem.is_some() {
        query = query.bind(filter.key_stem).bind(stem_prefix);
    }
    if let Some((at, id)) = before {
        query = query.bind(*at).bind(id.clone());
    }
    let candidates = query.bind(SENT_PAGE_LIMIT).fetch_all(&mut *conn).await?;
    let mapped: Vec<SentRow> = candidates
        .iter()
        .filter_map(|row| {
            Some(SentRow {
                id: row.try_get("id").ok()?,
                idempotency_key: row.try_get("idempotencyKey").ok()?,
                thread_id: row.try_get("threadId").ok()?,
                provider_handle: row.try_get("providerHandle").ok()?,
                source_message_id: row.try_get("sourceMessageId").ok().flatten(),
                created_at: row.try_get("createdAt").ok()?,
            })
        })
        .collect();
    let next = if mapped.len() as i64 == SENT_PAGE_LIMIT {
        mapped.last().map(|row| (row.created_at, row.id.clone()))
    } else {
        None
    };
    let source_ids: Vec<String> = mapped
        .iter()
        .filter_map(|row| row.source_message_id.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let external_ids: Vec<String> = mapped
        .iter()
        .filter_map(|row| external_message_key(&row.idempotency_key))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let thread_messages: HashSet<String> = match (&scope.thread_id, source_ids.is_empty()) {
        (Some(thread), false) => {
            sqlx::query(r#"SELECT id FROM messages WHERE id = ANY($1) AND "threadId" = $2"#)
                .bind(&source_ids)
                .bind(thread)
                .fetch_all(&mut *conn)
                .await?
                .iter()
                .filter_map(|row| row.try_get::<String, _>("id").ok())
                .collect()
        }
        _ => HashSet::new(),
    };
    let conversation_messages: HashSet<String> = if external_ids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query(
            r#"SELECT id FROM external_messages
               WHERE id = ANY($1) AND "externalConversationId" = $2"#,
        )
        .bind(&external_ids)
        .bind(&scope.conversation_db_id)
        .fetch_all(&mut *conn)
        .await?
        .iter()
        .filter_map(|row| row.try_get::<String, _>("id").ok())
        .collect()
    };
    let broadcast = broadcast_key_prefix(&scope.conversation_db_id);
    let rows = mapped
        .into_iter()
        .filter(|row| {
            (row.source_message_id.is_some()
                && thread_messages.contains(row.source_message_id.as_deref().unwrap_or("")))
                || conversation_messages.contains(
                    external_message_key(&row.idempotency_key)
                        .as_deref()
                        .unwrap_or(""),
                )
                || row.idempotency_key.starts_with(&broadcast)
        })
        .collect();
    Ok(SentPage { rows, next })
}

/// Every eligible sent row of the first page (TS
/// `ownSentMessages`).
pub async fn own_sent_messages(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    filter: &SentFilter<'_>,
) -> DbResult<Vec<SentRow>> {
    Ok(sent_page(conn, scope, filter, None).await?.rows)
}

/// Who a sent message answered (TS `Origin`): the sender
/// facts of the external message that woke the run.
#[derive(Clone, Debug)]
struct Origin {
    sender_id: String,
    kind: String,
    sender_is_bot: bool,
    batch_context: Option<String>,
}

fn origin_of(row: &sqlx::postgres::PgRow) -> Origin {
    Origin {
        sender_id: row.try_get("senderId").unwrap_or_default(),
        kind: row.try_get("kind").unwrap_or_default(),
        sender_is_bot: row.try_get("senderIsBot").unwrap_or(false),
        batch_context: row.try_get("batchContext").ok().flatten(),
    }
}

/// A post made from overheard talk, a bot's message or a
/// batch was written for no one (TS `writer`).
fn writer(origin: &Origin) -> Option<String> {
    if origin.kind != "ambient" && !origin.sender_is_bot && origin.batch_context.is_none() {
        Some(origin.sender_id.clone())
    } else {
        None
    }
}

/// Who each sent message was written for: the sender of
/// the team-chat message it answered, through the run
/// that answered it (TS `writtenFor`). Returns row id to
/// sender id for rows whose writer is a person.
pub async fn written_for(
    conn: &mut PgConnection,
    scope: &TeamChatScope,
    rows: &[SentRow],
) -> DbResult<HashMap<String, String>> {
    let mut external_ids: HashSet<String> = HashSet::new();
    let mut start_runs: HashSet<String> = HashSet::new();
    for row in rows {
        if let Some(id) = external_message_key(&row.idempotency_key) {
            external_ids.insert(id);
        } else if let Some(run) = run_reply_key(&row.idempotency_key) {
            start_runs.insert(run);
        }
    }
    let mut by_external: HashMap<String, Origin> = HashMap::new();
    if !external_ids.is_empty() {
        let ids: Vec<String> = external_ids.into_iter().collect();
        let found = sqlx::query(
            r#"SELECT id, "senderId", kind, "senderIsBot", "batchContext"
               FROM external_messages
               WHERE "externalConversationId" = $1 AND id = ANY($2)"#,
        )
        .bind(&scope.conversation_db_id)
        .bind(&ids)
        .fetch_all(&mut *conn)
        .await?;
        for row in &found {
            if let Ok(id) = row.try_get::<String, _>("id") {
                by_external.insert(id, origin_of(row));
            }
        }
    }
    // A delegated run answers through the runs that
    // asked it, back to the one a message woke.
    let mut by_run: HashMap<String, Option<Origin>> = HashMap::new();
    let mut chains: HashMap<String, (String, HashSet<String>)> = start_runs
        .iter()
        .map(|run| (run.clone(), (run.clone(), HashSet::from([run.clone()]))))
        .collect();
    for _hop in 0..=BOT_MESSAGE_MAX_HOPS {
        if chains.is_empty() {
            break;
        }
        let at: Vec<String> = chains
            .values()
            .map(|(at, _)| at.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut origins: HashMap<String, Origin> = HashMap::new();
        let found = sqlx::query(
            r#"SELECT "runId", "senderId", kind, "senderIsBot", "batchContext"
               FROM external_messages
               WHERE "externalConversationId" = $1 AND "runId" = ANY($2)"#,
        )
        .bind(&scope.conversation_db_id)
        .bind(&at)
        .fetch_all(&mut *conn)
        .await?;
        for row in &found {
            if let Ok(Some(run)) = row.try_get::<Option<String>, _>("runId") {
                origins.entry(run).or_insert_with(|| origin_of(row));
            }
        }
        let open: Vec<String> = at
            .iter()
            .filter(|run| !origins.contains_key(*run))
            .cloned()
            .collect();
        let mut parents: HashMap<String, String> = HashMap::new();
        if !open.is_empty() {
            let found = sqlx::query(
                r#"SELECT r.id, r."delegatedFromRunId", m."runId" AS "replyRunId"
                   FROM runs r
                   LEFT JOIN messages src ON src.id = r."sourceMessageId"
                   LEFT JOIN messages m ON m.id = src."replyToMessageId"
                   WHERE r.id = ANY($1)"#,
            )
            .bind(&open)
            .fetch_all(&mut *conn)
            .await?;
            for row in &found {
                if let Ok(id) = row.try_get::<String, _>("id") {
                    let parent: Option<String> = row
                        .try_get("delegatedFromRunId")
                        .ok()
                        .flatten()
                        .or_else(|| row.try_get("replyRunId").ok().flatten());
                    if let Some(parent) = parent {
                        parents.insert(id, parent);
                    }
                }
            }
        }
        let starts: Vec<String> = chains.keys().cloned().collect();
        for start in starts {
            let Some((at, seen)) = chains.get_mut(&start) else {
                continue;
            };
            if let Some(origin) = origins.get(at.as_str()) {
                by_run.insert(start.clone(), Some(origin.clone()));
                chains.remove(&start);
            } else if let Some(parent) = parents.get(at.as_str()) {
                if seen.contains(parent) {
                    by_run.insert(start.clone(), None);
                    chains.remove(&start);
                } else {
                    seen.insert(parent.clone());
                    *at = parent.clone();
                }
            } else {
                by_run.insert(start.clone(), None);
                chains.remove(&start);
            }
        }
    }
    let mut senders: HashMap<String, String> = HashMap::new();
    for row in rows {
        let sender = if let Some(id) = external_message_key(&row.idempotency_key) {
            by_external.get(&id).and_then(writer)
        } else if let Some(run) = run_reply_key(&row.idempotency_key) {
            by_run.get(&run).cloned().flatten().and_then(|o| writer(&o))
        } else {
            None
        };
        if let Some(sender) = sender {
            senders.insert(row.id.clone(), sender);
        }
    }
    Ok(senders)
}

/// A received external message a link can open (TS
/// `ReceivedMessage` select).
#[derive(Clone, Debug)]
pub struct ReceivedRef {
    pub provider_event_id: String,
    pub reply_thread_id: Option<String>,
}

fn received_of(row: &sqlx::postgres::PgRow) -> ReceivedRef {
    ReceivedRef {
        provider_event_id: row.try_get("providerEventId").unwrap_or_default(),
        reply_thread_id: row.try_get("replyThreadId").ok().flatten(),
    }
}

/// A received message by its id or its mirror's id (TS
/// `linkTarget`'s external lookup).
pub async fn external_by_id_or_copy(
    conn: &mut PgConnection,
    conversation_db_id: &str,
    message_id: &str,
) -> DbResult<Option<ReceivedRef>> {
    let row = sqlx::query(
        r#"SELECT "providerEventId", "replyThreadId" FROM external_messages
           WHERE "externalConversationId" = $1 AND (id = $2 OR "threadMessageId" = $2)"#,
    )
    .bind(conversation_db_id)
    .bind(message_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(received_of))
}

/// The newest received message of the conversation (TS
/// `linkTarget`'s no-id fallback).
pub async fn newest_external(
    conn: &mut PgConnection,
    conversation_db_id: &str,
) -> DbResult<Option<ReceivedRef>> {
    let row = sqlx::query(
        r#"SELECT "providerEventId", "replyThreadId" FROM external_messages
           WHERE "externalConversationId" = $1
           ORDER BY "createdAt" DESC, id DESC LIMIT 1"#,
    )
    .bind(conversation_db_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.as_ref().map(received_of))
}

/// One recorded broadcast part (TS `SentPart`).
#[derive(Clone, Debug)]
pub struct SentPart {
    pub id: Option<String>,
    pub idempotency_key: String,
    pub provider_handle: Option<String>,
}

/// Parts already sent under their keys (TS broadcast's
/// `sent` map): status sent with a platform handle.
pub async fn sent_parts_by_keys(pool: &PgPool, keys: &[String]) -> DbResult<Vec<SentPart>> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let rows = sqlx::query(
        r#"SELECT id, "idempotencyKey", "providerHandle" FROM messaging_outbound
           WHERE "idempotencyKey" = ANY($1) AND status = 'sent'
             AND "providerHandle" IS NOT NULL"#,
    )
    .bind(keys)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .iter()
        .map(|row| SentPart {
            id: row.try_get("id").ok(),
            idempotency_key: row.try_get("idempotencyKey").unwrap_or_default(),
            provider_handle: row.try_get("providerHandle").ok().flatten(),
        })
        .collect())
}

/// Records one broadcast part as sent (TS `C6` upsert):
/// insert the full row, or mark the existing key sent
/// with the platform handle.
pub async fn record_broadcast_part(
    pool: &PgPool,
    key: &str,
    thread_id: &str,
    body: &str,
    handle: &str,
    source_message_id: &str,
) -> DbResult<SentPart> {
    let row = sqlx::query(
        r#"INSERT INTO messaging_outbound
             (id, "idempotencyKey", kind, "threadId", body, status,
              "providerHandle", "sourceMessageId", "createdAt", "updatedAt")
           VALUES ('msg_' || gen_random_uuid()::text, $1, 'team', $2, $3, 'sent', $4, $5, now(), now())
           ON CONFLICT ("idempotencyKey") DO UPDATE
             SET status = 'sent', "providerHandle" = EXCLUDED."providerHandle",
                 "updatedAt" = now()
           RETURNING id, "idempotencyKey", "providerHandle""#,
    )
    .bind(key)
    .bind(thread_id)
    .bind(body)
    .bind(handle)
    .bind(source_message_id)
    .fetch_one(pool)
    .await?;
    Ok(SentPart {
        id: row.try_get("id").ok(),
        idempotency_key: row.try_get("idempotencyKey").unwrap_or_default(),
        provider_handle: row.try_get("providerHandle").ok().flatten(),
    })
}

/// Hands a claimed effect back (TS `C9` release): only
/// from `executing`, to the status it held before.
pub async fn release_effect(pool: &PgPool, effect_id: &str, to: &str) -> DbResult<bool> {
    let done = sqlx::query(
        r#"UPDATE external_effects SET status = $2, "updatedAt" = now()
           WHERE id = $1 AND status = 'executing'"#,
    )
    .bind(effect_id)
    .bind(to)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Empties a deleted post's handle so nothing resends it
/// (TS `C17`): status stays sent.
pub async fn clear_provider_handle(pool: &PgPool, id: &str, handle: &str) -> DbResult<()> {
    sqlx::query(
        r#"UPDATE messaging_outbound SET "providerHandle" = '', "updatedAt" = now()
           WHERE id = $1 AND "providerHandle" = $2"#,
    )
    .bind(id)
    .bind(handle)
    .execute(pool)
    .await?;
    Ok(())
}

/// The run's source message blocks, for the channel-run
/// marker read. `None` when there is no source message;
/// an unreadable value reads as empty blocks tagged by
/// the caller.
pub async fn source_blocks(pool: &PgPool, message_id: &str) -> DbResult<Option<Value>> {
    let row = sqlx::query(r#"SELECT blocks FROM messages WHERE id = $1"#)
        .bind(message_id)
        .fetch_optional(pool)
        .await?;
    match row {
        Some(row) => Ok(Some(row.try_get("blocks").unwrap_or(Value::Null))),
        None => Ok(None),
    }
}

/// The member's role in the space, if a member (TS
/// `deletesAnyPost`'s owner read).
pub async fn space_member_role(
    pool: &PgPool,
    space_id: &str,
    user_id: &str,
) -> DbResult<Option<String>> {
    let row =
        sqlx::query(r#"SELECT role FROM space_members WHERE "spaceId" = $1 AND "userId" = $2"#)
            .bind(space_id)
            .bind(user_id)
            .fetch_optional(pool)
            .await?;
    Ok(row.and_then(|row| row.try_get("role").ok()))
}
