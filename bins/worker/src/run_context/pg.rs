//! Read the run, its thread and the bounded message window in one snapshot.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rakazo_adapters::HistoryRole;
use rakazo_adapters::context::LEGACY_HISTORY_WINDOW_SIZE;
use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads::ReplyQuote;
use rakazo_db::content_read::{ContentSource, open_json, open_run_prompt};
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgPool};

use super::blocks::field;
use super::history::{
    HistoryReach, Message, PARTIAL_REPLY_PREFIX, ROUTINE_EARLIER_RESULTS, ROUTINE_RECENT_MESSAGES,
};
use super::instructions::Profile;
use super::reply::{Reply, Target};
use super::{ContextError, RoutineTurn, Turn};
use crate::run_store::RunRecord;

const SCOPE_SQL: &str = include_str!("scope.sql");
const HISTORY_SQL: &str = include_str!("history.sql");

#[derive(FromRow)]
struct Scope {
    thread_id: String,
    space_id: String,
    bot_id: String,
    user_id: String,
    owner_id: String,
    requester: Option<String>,
    timezone: Option<String>,
    name: String,
    description: String,
    instructions: String,
    reply_mode: String,
    model_provider: Option<String>,
    model_id: Option<String>,
    trigger: String,
    created_at: Option<DateTime<Utc>>,
    source_id: Option<String>,
    private_chat: bool,
    summary: Option<String>,
    cursor: Option<i32>,
    group_name: Option<String>,
    external_id: Option<String>,
    routine_id: Option<String>,
    routine_name: Option<String>,
    routine_in_chat: Option<bool>,
    isolated_routine: bool,
    routine_at_end: bool,
    routine_crons: Option<Vec<String>>,
    routine_watches: bool,
    routine_zone: Option<String>,
    late_since: Option<DateTime<Utc>>,
}

impl Scope {
    fn reach(&self) -> HistoryReach {
        match (self.trigger.as_str(), self.routine_in_chat) {
            ("created", _) | ("routine", None) => HistoryReach::None,
            ("routine", _) if self.isolated_routine => HistoryReach::None,
            ("routine", Some(false)) => HistoryReach::Recent,
            _ => HistoryReach::All,
        }
    }

    fn location(&self, column: &str, message_id: &str) -> ContentLocation {
        ContentLocation {
            table: "messages".into(),
            column: column.into(),
            row_id: message_id.into(),
            owner: self.thread_id.clone(),
        }
    }
}

struct Loader<'a> {
    conn: &'a mut PgConnection,
    ring: Option<&'a ContentKeyRing>,
    scope: Scope,
}

#[derive(FromRow)]
struct MessageRow {
    id: String,
    seq: i32,
    role: String,
    bot_id: Option<String>,
    bot_name: Option<String>,
    author_name: Option<String>,
    at: DateTime<Utc>,
    nonce: Option<String>,
    waiting: bool,
    steering: bool,
    earlier_result: bool,
    blocks: Option<Value>,
    reply_id: Option<String>,
    excerpt: Option<String>,
    quotes: Option<Value>,
}

#[derive(Clone, Copy)]
enum Channel<'a> {
    Thread,
    ExternalThread,
    Named(&'a str),
    SourceOnly,
}

pub(super) async fn load(
    pool: &PgPool,
    run: &RunRecord,
    ring: Option<&ContentKeyRing>,
) -> Result<Turn, ContextError> {
    let mut tx = pool.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .execute(&mut *tx)
        .await?;
    let have_canonical_schema: bool =
        sqlx::query_scalar("SELECT to_regclass('threads') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
    if !have_canonical_schema {
        let space: Option<String> =
            sqlx::query_scalar("SELECT space_id FROM public.rakazo_runs WHERE run_id = $1")
                .bind(&run.run_id)
                .fetch_one(&mut *tx)
                .await?;
        let prompt = mirror_prompt(&mut tx, ring, run, space.as_deref()).await?;
        tx.commit().await?;
        tracing::warn!(run_id = %run.run_id, class = "canonical_thread_schema_unavailable", "using the run prompt");
        return Ok(Turn::prompt_only(prompt));
    }
    let scope = sqlx::query_as::<_, Scope>(SCOPE_SQL)
        .bind(&run.run_id)
        .fetch_optional(&mut *tx)
        .await?;
    let Some(scope) = scope else {
        let (space, has_thread, has_tenant): (Option<String>, bool, bool) = sqlx::query_as(
            r#"SELECT COALESCE(w.space_id, r."spaceId"), EXISTS (SELECT FROM threads WHERE id = w.thread_id),
                      (w.user_id IS NOT NULL AND w.space_id IS NOT NULL)
                       OR EXISTS (SELECT FROM runs WHERE id = w.run_id)
               FROM public.rakazo_runs w
               LEFT JOIN runs r ON r.id = w.run_id AND r."threadId" = w.thread_id AND r."botId" = w.bot_id
               WHERE w.run_id = $1"#,
        )
        .bind(&run.run_id)
        .fetch_one(&mut *tx)
        .await?;
        if has_thread && has_tenant {
            return Err(ContextError::Scope);
        }
        let prompt = mirror_prompt(&mut tx, ring, run, space.as_deref()).await?;
        tx.commit().await?;
        tracing::warn!(run_id = %run.run_id, class = "canonical_thread_unresolved", "using the run prompt");
        return Ok(Turn::prompt_only(prompt));
    };
    // The durable row and the claimed dispatcher record must name the same conversation.
    if (scope.thread_id.as_str(), scope.bot_id.as_str())
        != (run.thread_id.as_str(), run.bot_id.as_str())
    {
        return Err(ContextError::Scope);
    }
    let prompt = mirror_prompt(&mut tx, ring, run, Some(&scope.space_id)).await?;
    let loaded = Loader {
        conn: &mut tx,
        ring,
        scope,
    }
    .turn(run, prompt)
    .await?;
    tx.commit().await?;
    Ok(loaded)
}

async fn mirror_prompt(
    conn: &mut PgConnection,
    ring: Option<&ContentKeyRing>,
    run: &RunRecord,
    space: Option<&str>,
) -> Result<String, ContextError> {
    let location = ContentLocation {
        table: "rakazo_runs".into(),
        column: "prompt".into(),
        row_id: run.run_id.clone(),
        owner: run.thread_id.clone(),
    };
    Ok(open_run_prompt(conn, ring, space, &location, &run.prompt).await?)
}

impl Loader<'_> {
    async fn turn(mut self, run: &RunRecord, prompt: String) -> Result<Turn, ContextError> {
        let reach = self.scope.reach();
        let mut source = if reach != HistoryReach::None {
            self.source(&run.run_id).await?
        } else {
            None
        };
        let source_raw = source.as_mut().and_then(|row| row.blocks.take());
        let expected_blocks = source_raw.as_ref().and_then(Value::as_array).map(Vec::len);
        let source_blocks = match (&source, source_raw) {
            (Some(row), Some(blocks)) => self.open_blocks(&row.id, blocks).await?,
            (None, _) => Vec::new(),
            _ => return Err(ContextError::Row),
        };
        let source_id = source
            .as_ref()
            .map(|row| row.id.clone())
            .or_else(|| self.scope.source_id.clone());
        let channel_id = source_blocks
            .iter()
            .find_map(|value| {
                (field(value, "kind") == "channel_message").then(|| field(value, "channelId"))
            })
            .filter(|channel| !channel.is_empty());
        let source_intact = expected_blocks == Some(source_blocks.len());
        let channel = match (
            self.scope.trigger.as_str(),
            channel_id,
            self.scope.external_id.is_some(),
        ) {
            ("messaging", Some(id), _) => Channel::Named(id),
            ("messaging", None, _) if !source_intact => Channel::SourceOnly,
            ("messaging", None, true) => Channel::ExternalThread,
            _ => Channel::Thread,
        };
        if !matches!(channel, Channel::SourceOnly) {
            check_channel(&source_blocks, channel)?;
        }
        let outside = self.scope.external_id.is_some() || !matches!(channel, Channel::Thread);
        let routine = self.scope.trigger == "routine";
        let rows = match (reach, self.scope.created_at) {
            (HistoryReach::None, _) => Vec::new(),
            (_, None) => {
                tracing::warn!(run_id = %run.run_id, class = "canonical_run_time_unresolved", "skipping conversation history");
                Vec::new()
            }
            (_, Some(created_at)) => {
                self.history_rows(
                    run,
                    reach,
                    created_at,
                    source_id.as_deref(),
                    source.as_ref().map(|row| row.seq),
                    channel,
                )
                .await?
            }
        };
        let reply_source = (!routine).then_some(source.as_ref()).flatten();
        let reply_rows = rows
            .iter()
            .chain(reply_source)
            .filter(|row| !row.waiting || row.steering)
            .collect::<Vec<_>>();
        let mut replies = self.read_replies(&reply_rows, channel, outside).await?;
        let (source_reply, prompt) = match reply_source {
            Some(row) => replies.take_for(row).current_prompt(
                &source_blocks,
                history_role(&row.role)?,
                prompt,
            ),
            None => (None, prompt),
        };
        let mut messages = Vec::with_capacity(rows.len());
        let mut steering = Vec::new();
        for row in rows {
            let attached = row.steering;
            let reply = replies.take_for(&row);
            let message = self.open_message(row, reply, channel).await?;
            if attached {
                let text = message.reply.render(&message.blocks, message.role);
                if !text.trim().is_empty() {
                    steering.push(text);
                }
            }
            messages.push(message);
        }

        let member_names = if outside || self.scope.isolated_routine {
            Vec::new()
        } else {
            sqlx::query_scalar::<_, String>(
                r#"SELECT COALESCE(u.name, 'User')
                   FROM space_members m LEFT JOIN "user" u ON u.id = m."userId"
                   WHERE m."spaceId" = $1 ORDER BY m."createdAt", m.id"#,
            )
            .bind(&self.scope.space_id)
            .fetch_all(&mut *self.conn)
            .await?
        };
        if member_names.len() < 2 {
            for message in &mut messages {
                message.author_name = None;
            }
        }
        let routine_turn = (self.scope.trigger == "routine" && self.scope.routine_id.is_some())
            .then(|| {
                let crons: Vec<_> = self
                    .scope
                    .routine_crons
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(String::as_str)
                    .collect();
                let repeats = self.scope.routine_watches
                    || (!crons.is_empty()
                        && !rakazo_core::routines::is_one_shot_routine_crons(&crons));
                RoutineTurn {
                    name: if self.scope.isolated_routine {
                        None
                    } else {
                        self.scope.routine_name.take()
                    },
                    last: self.scope.routine_at_end && repeats,
                    lateness: self.scope.late_since.zip(self.scope.routine_zone.take()),
                }
            });
        let Scope {
            bot_id,
            user_id,
            owner_id,
            requester,
            timezone,
            name,
            description,
            instructions,
            reply_mode,
            model_provider,
            model_id,
            trigger,
            private_chat,
            summary,
            cursor,
            group_name,
            ..
        } = self.scope;
        let source_from_person = source.as_ref().is_some_and(|row| row.role == "user")
            && !source_blocks
                .iter()
                .any(|block| matches!(field(block, "kind"), "bot_message_received" | "handoff"));
        let owner_turn = matches!(
            trigger.as_str(),
            "user" | "api" | "call_end" | "created" | "routine" | "messaging"
        ) || trigger == "follow_up" && source_from_person;
        let historical_summary = if outside || routine {
            None
        } else {
            summary.zip(cursor).filter(|(_, cursor)| {
                // A newer compaction can already include the current prompt.
                source.as_ref().is_some_and(|row| *cursor < row.seq)
            })
        };
        let named_speakers = !outside && (group_name.is_some() || member_names.len() > 1);
        Ok(Turn {
            prompt,
            source_id,
            source_reply,
            source_is_user: source_from_person,
            profile: Some(Profile {
                name,
                description,
                instructions,
                reply_mode,
            }),
            model: model_provider.zip(model_id),
            bot_id,
            trigger,
            requester,
            timezone,
            from_owner: owner_turn && user_id == owner_id && !outside,
            private_chat,
            outside,
            named_speakers,
            group_name,
            members: member_names,
            reach,
            routine: routine_turn,
            historical_summary,
            messages,
            steering,
        })
    }

    async fn source(&mut self, run_id: &str) -> Result<Option<MessageRow>, ContextError> {
        Ok(sqlx::query_as::<_, MessageRow>(
            r#"SELECT id, seq, role, "botId" AS bot_id, NULL::text AS bot_name,
                      NULL::text AS author_name, "createdAt" AS at, "clientNonce" AS nonce,
                      false AS waiting, false AS steering, false AS earlier_result, blocks,
                      "replyToMessageId" AS reply_id, "replyQuote" AS excerpt, "replyQuotes" AS quotes
               FROM messages
               WHERE "threadId" = $1 AND (
                   id = $2
                   OR ($2::text IS NULL AND "runId" = $3 AND role = 'user'
                       AND ("authorUserId" = $4 OR ($5 = 'messaging' AND "authorUserId" IS NULL)))
               )
               ORDER BY seq DESC LIMIT 1"#,
        )
        .bind(&self.scope.thread_id)
        .bind(&self.scope.source_id)
        .bind(run_id)
        .bind(&self.scope.user_id)
        .bind(&self.scope.trigger)
        .fetch_optional(&mut *self.conn).await?)
    }

    #[allow(clippy::too_many_arguments)]
    async fn history_rows(
        &mut self,
        run: &RunRecord,
        reach: HistoryReach,
        created_at: DateTime<Utc>,
        source_id: Option<&str>,
        source_seq: Option<i32>,
        channel: Channel<'_>,
    ) -> Result<Vec<MessageRow>, ContextError> {
        let (limit, owner_limit, result_limit) = if reach == HistoryReach::Recent {
            (
                ROUTINE_RECENT_MESSAGES,
                ROUTINE_RECENT_MESSAGES,
                ROUTINE_EARLIER_RESULTS,
            )
        } else {
            (LEGACY_HISTORY_WINDOW_SIZE, 0, 0)
        };
        let channel_id = match channel {
            Channel::Named(id) => Some(id),
            _ => None,
        };
        Ok(sqlx::query_as::<_, MessageRow>(HISTORY_SQL)
            .bind(&self.scope.thread_id)
            .bind(&self.scope.space_id)
            .bind(&self.scope.bot_id)
            .bind(&self.scope.user_id)
            .bind(&run.run_id)
            .bind(source_id)
            .bind(source_seq)
            .bind(created_at)
            .bind(channel_id)
            .bind(matches!(channel, Channel::SourceOnly))
            .bind(self.scope.trigger == "routine")
            .bind(&self.scope.routine_id)
            .bind(self.scope.cursor)
            .bind(limit)
            .bind(owner_limit)
            .bind(result_limit)
            .bind(&self.scope.external_id)
            .fetch_all(&mut *self.conn)
            .await?)
    }

    async fn open_message(
        &mut self,
        row: MessageRow,
        reply: Reply,
        channel: Channel<'_>,
    ) -> Result<Message, ContextError> {
        let blocks = match row.blocks {
            Some(blocks) => self.open_blocks(&row.id, blocks).await?,
            None if row.waiting => Vec::new(),
            None => return Err(ContextError::Row),
        };
        if !row.waiting || row.steering {
            check_channel(&blocks, channel)?;
        }
        Ok(Message {
            id: row.id,
            seq: row.seq,
            role: history_role(&row.role)?,
            at: row.at,
            bot_id: row.bot_id,
            bot_name: row.bot_name,
            author_name: row.author_name,
            blocks,
            reply,
            waiting: row.waiting,
            earlier_result: row.earlier_result,
            partial: row
                .nonce
                .as_deref()
                .is_some_and(|nonce| nonce.starts_with(PARTIAL_REPLY_PREFIX)),
        })
    }

    async fn open_blocks(&mut self, id: &str, value: Value) -> Result<Vec<Value>, ContextError> {
        let location = self.scope.location("blocks", id);
        let value = open_json(
            ContentSource::Transaction(self.conn),
            self.ring,
            &self.scope.space_id,
            &location,
            value,
        )
        .await?;
        let Value::Array(mut blocks) = value else {
            tracing::warn!(
                class = "invalid_message_blocks",
                "omitting a row without a block list"
            );
            return Ok(Vec::new());
        };
        let count = blocks.len();
        blocks.retain(|block| block["kind"].is_string());
        if blocks.len() < count {
            tracing::warn!(
                class = "invalid_message_block",
                "omitting blocks missing their kind"
            );
        }
        Ok(blocks)
    }

    async fn read_replies(
        &mut self,
        rows: &[&MessageRow],
        channel: Channel<'_>,
        outside: bool,
    ) -> Result<Replies, ContextError> {
        if matches!(channel, Channel::SourceOnly) {
            return Ok(Replies::default());
        }
        let targets: Vec<_> = rows
            .iter()
            .filter_map(|row| row.reply_id.as_deref())
            .collect();
        let targets = self.read_targets(&targets, channel).await?;
        let mut quotes = HashMap::new();
        if !outside {
            for row in rows {
                if let Some(value) = row.quotes.as_ref().filter(|value| !value.is_null()) {
                    let location = self.scope.location("replyQuotes", &row.id);
                    let opened = open_json(
                        ContentSource::Transaction(self.conn),
                        self.ring,
                        &self.scope.space_id,
                        &location,
                        value.clone(),
                    )
                    .await?;
                    let stored = serde_json::from_value::<Vec<ReplyQuote>>(opened)
                        .map_err(|_| ContextError::Row)?;
                    quotes.insert(row.id.clone(), stored);
                }
            }
            self.retain_visible_quotes(&mut quotes).await?;
        }
        Ok(Replies {
            targets,
            quotes,
            outside,
        })
    }

    async fn read_targets(
        &mut self,
        ids: &[&str],
        channel: Channel<'_>,
    ) -> Result<HashMap<String, Arc<Target>>, ContextError> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let channel_id = match channel {
            Channel::Named(id) => Some(id),
            _ => None,
        };
        let loaded: Vec<(String, String, Option<String>, Value)> = sqlx::query_as(
            r#"SELECT m.id, m.role, m."botId", m.blocks FROM messages m
               WHERE m.id = ANY($1) AND m."threadId" = $2 AND CASE WHEN $3::text IS NULL
                   THEN NOT $4::bool OR NOT (m.blocks @> '[{"kind":"channel_message"}]'::jsonb)
                   ELSE m.role = 'user' AND m.blocks @> jsonb_build_array(
                       jsonb_build_object('kind', 'channel_message', 'channelId', $3::text)) END"#,
        )
        .bind(ids)
        .bind(&self.scope.thread_id)
        .bind(channel_id)
        .bind(matches!(channel, Channel::ExternalThread))
        .fetch_all(&mut *self.conn)
        .await?;
        let mut targets = HashMap::with_capacity(loaded.len());
        for (id, role, bot_id, blocks) in loaded {
            let blocks = self.open_blocks(&id, blocks).await?;
            check_channel(&blocks, channel)?;
            targets.insert(
                id.clone(),
                Arc::new(Target {
                    id,
                    role,
                    bot_id,
                    blocks,
                }),
            );
        }
        Ok(targets)
    }

    async fn retain_visible_quotes(
        &mut self,
        quotes: &mut HashMap<String, Vec<ReplyQuote>>,
    ) -> Result<(), ContextError> {
        let ids: Vec<_> = quotes
            .values()
            .flatten()
            .map(|quote| quote.message_id.as_str())
            .collect();
        if !ids.is_empty() {
            // Deleted sources leave their excerpts. Existing targets must
            // pass the same thread and channel checks as whole-message replies.
            let denied: HashSet<String> = sqlx::query_scalar(
                r#"SELECT id FROM messages WHERE id = ANY($1)
                   AND "threadId" <> $2"#,
            )
            .bind(&ids)
            .bind(&self.scope.thread_id)
            .fetch_all(&mut *self.conn)
            .await?
            .into_iter()
            .collect();
            for entries in quotes.values_mut() {
                entries.retain(|quote| !denied.contains(&quote.message_id));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Replies {
    targets: HashMap<String, Arc<Target>>,
    quotes: HashMap<String, Vec<ReplyQuote>>,
    outside: bool,
}

impl Replies {
    fn take_for(&mut self, row: &MessageRow) -> Reply {
        let target = row
            .reply_id
            .as_ref()
            .and_then(|id| self.targets.get(id))
            .cloned();
        let excerpt = if self.outside || target.is_none() {
            None
        } else {
            row.excerpt.clone()
        };
        Reply {
            has_target: row.reply_id.is_some(),
            target,
            excerpt,
            quotes: self.quotes.remove(&row.id).unwrap_or_default(),
        }
    }
}

fn check_channel(blocks: &[Value], channel: Channel<'_>) -> Result<(), ContextError> {
    let mut markers = blocks
        .iter()
        .filter(|block| field(block, "kind") == "channel_message");
    let allowed = match channel {
        Channel::Thread => true,
        Channel::ExternalThread => markers.next().is_none(),
        Channel::Named(id) => {
            markers
                .next()
                .is_some_and(|block| field(block, "channelId") == id)
                && markers.all(|block| field(block, "channelId") == id)
        }
        Channel::SourceOnly => false,
    };
    allowed.then_some(()).ok_or(ContextError::Scope)
}

fn history_role(role: &str) -> Result<HistoryRole, ContextError> {
    match role {
        "user" => Ok(HistoryRole::User),
        "bot" => Ok(HistoryRole::Assistant),
        "system" => Ok(HistoryRole::System),
        _ => Err(ContextError::Row),
    }
}

#[cfg(test)]
mod tests;
