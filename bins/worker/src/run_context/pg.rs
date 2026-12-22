//! Read the run, its thread and the bounded message window in one snapshot.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use rakazo_adapters::HistoryRole;
use rakazo_adapters::context::LEGACY_HISTORY_WINDOW_SIZE;
use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads::ReplyQuote;
use rakazo_db::content_read::{ContentSource, open_json, open_run_prompt, open_text};
use rakazo_db::pg_timestamp::PgTimestamp;
use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgPool};

use super::blocks::field;
use super::history::{
    HistoryReach, Message, PARTIAL_REPLY_PREFIX, ROUTINE_EARLIER_RESULTS, ROUTINE_RECENT_MESSAGES,
};
use super::instructions::Profile;
use super::model_settings;
use super::reply::{Reply, Target};
use super::{Cancellation, ContextError, RoutineTurn, Turn};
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
    cancellation: Option<String>,
    has_origin: bool,
    bot_archived: bool,
    requester: Option<String>,
    timezone: Option<String>,
    name: String,
    description: String,
    instructions: String,
    reply_mode: String,
    fleet_management: bool,
    conversation_mode: String,
    model_provider: Option<String>,
    model_id: Option<String>,
    bot_model_provider: Option<String>,
    bot_model_id: Option<String>,
    bot_model_connection: Option<String>,
    deployment_model: bool,
    trigger: String,
    canonical_run: bool,
    canonical_created_at: PgTimestamp,
    mirror_created_at: Option<DateTime<Utc>>,
    source_id: Option<String>,
    delegated_from_run_id: Option<String>,
    private_chat: bool,
    thread_owner_id: String,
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
    late_since: PgTimestamp,
    organization_id: String,
    disabled_builtin_tools: Vec<String>,
    task_id: Option<String>,
    group_id: Option<String>,
    member_user_id: Option<String>,
    client_nonce: Option<String>,
    lease_fence: Option<i32>,
    lease_owner: Option<String>,
}

impl Scope {
    fn created_at(&self) -> Result<Option<DateTime<Utc>>, ContextError> {
        if self.canonical_run {
            return self.canonical_created_at.0.map(Some).ok_or(ContextError::Row);
        }
        Ok(self.mirror_created_at)
    }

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
    origin_run_id: Option<String>,
    origin_trigger: Option<String>,
    origin_source_is_user: bool,
    computers: Option<&'a dyn rakazo_adapters::paired_computer::UserDeviceGateway>, cloud_seam_configured: bool,
}

#[derive(FromRow)]
struct MessageRow {
    id: String,
    seq: i32,
    role: String,
    bot_id: Option<String>,
    bot_name: Option<String>,
    author_name: Option<String>,
    #[sqlx(try_from = "PgTimestamp")]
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
    model_secret_key: Option<&str>,
    computers: Option<&dyn rakazo_adapters::paired_computer::UserDeviceGateway>, cloud_seam_configured: bool,
) -> Result<Turn, ContextError> {
    // A repeatable-read snapshot across the run's space; the system
    // context makes it readable as the runtime login (S5 audit, T5).
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    use sqlx::ConnectOptions as _;
    let connection_url = pool.connect_options().to_url_lossy().to_string();
    rakazo_db::system_tx::apply_system_context(&mut tx, &connection_url, "load a run turn")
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
        let (space, has_tenant, without_thread, torn_down, saved_thread): (Option<String>, bool, bool, bool, bool) = sqlx::query_as(
            r#"SELECT COALESCE(w.space_id, r."spaceId"),
                      (w.user_id IS NOT NULL AND w.space_id IS NOT NULL)
                       OR EXISTS (SELECT FROM runs WHERE id = w.run_id),
                      NOT EXISTS (SELECT FROM threads WHERE id = w.thread_id)
                       AND NOT EXISTS (SELECT FROM runs WHERE id = w.run_id)
                       AND EXISTS (
                           SELECT FROM space_members m
                           JOIN spaces s ON s.id = m."spaceId" AND s."deletingAt" IS NULL AND s."pausedAt" IS NULL
                           JOIN "user" u ON u.id = m."userId" AND u."deactivatedAt" IS NULL
                           JOIN bots b ON b.id = w.bot_id AND b."spaceId" = s.id AND b."archivedAt" IS NULL
                           WHERE m."spaceId" = w.space_id AND m."userId" = w.user_id),
                      w.space_id IS NOT NULL AND w.user_id IS NOT NULL
                       AND NOT EXISTS (SELECT FROM spaces s WHERE s.id = w.space_id AND s."deletingAt" IS NULL)
                       AND NOT EXISTS (SELECT FROM threads t WHERE t.id = w.thread_id)
                       AND NOT EXISTS (SELECT FROM bots b WHERE b.id = w.bot_id)
                       AND NOT EXISTS (SELECT FROM runs c WHERE c.id = w.run_id AND (
                           c."spaceId" <> w.space_id OR c."userId" <> w.user_id
                           OR c."botId" <> w.bot_id OR c."threadId" <> w.thread_id)),
                      EXISTS (SELECT FROM threads t JOIN bots b ON b."spaceId" = t."spaceId"
                              WHERE t.id = w.thread_id AND b.id = w.bot_id)
               FROM public.rakazo_runs w
               LEFT JOIN runs r ON r.id = w.run_id AND r."threadId" = w.thread_id AND r."botId" = w.bot_id
               WHERE w.run_id = $1"#,
        )
        .bind(&run.run_id)
        .fetch_one(&mut *tx)
        .await?;
        if torn_down {
            return Err(Cancellation::SpaceDeleted.into());
        }
        // Older task runs have no thread row. They finish while their owner may still use the bot.
        if has_tenant && !without_thread {
            return Err(ContextError::Scope);
        }
        let prompt = mirror_prompt(&mut tx, ring, run, space.as_deref()).await?;
        tx.commit().await?;
        tracing::warn!(run_id = %run.run_id, class = "canonical_thread_unresolved", "using the run prompt");
        // Runs without an owner still save their reply when the thread exists.
        return Ok(Turn { saved_thread, ..Turn::prompt_only(prompt) });
    };
    // The durable row and the claimed dispatcher record must name the same conversation.
    if (scope.thread_id.as_str(), scope.bot_id.as_str())
        != (run.thread_id.as_str(), run.bot_id.as_str())
    {
        return Err(ContextError::Scope);
    }
    if let Some(reason) = scope.cancellation.as_deref() {
        return Err(ContextError::Cancelled(Cancellation::from_class(reason)?));
    }
    if scope.bot_archived {
        return Err(ContextError::Scope);
    }
    // TOOL-39 step A: a delegated run is authorized
    // only through a proved origin (at most two steps);
    // anything else fails the run with the constant.
    let mut origin_run_id: Option<String> = None;
    let mut origin_trigger: Option<String> = None;
    let mut origin_source_is_user = false;
    if rakazo_core::run_origin::is_delegated_run(&scope.trigger)
        && let Some(delegated_from) = &scope.delegated_from_run_id
    {
        let steps = rakazo_db::run_start::load_origin_steps(
            &mut tx,
            ring,
            &rakazo_db::run_start::OriginRunRef {
                bot_id: &scope.bot_id,
                space_id: &scope.space_id,
                user_id: &scope.user_id,
                delegated_from,
            },
        )
        .await?;
        match rakazo_core::run_origin::resolve_origin(
            &scope.trigger,
            scope.delegated_from_run_id.as_deref(),
            &steps,
        ) {
            rakazo_core::run_origin::OriginDecision::Origin(index) => {
                origin_run_id = Some(steps[index].id.clone());
                origin_trigger = Some(steps[index].trigger.clone());
                origin_source_is_user = steps[index].source_is_user;
            }
            rakazo_core::run_origin::OriginDecision::Refused => {
                return Err(ContextError::OriginUnauthorized);
            }
            rakazo_core::run_origin::OriginDecision::None => {}
        }
    }
    let started = (
        scope.space_id.clone(),
        scope.thread_id.clone(),
        scope.bot_id.clone(),
        scope.user_id.clone(),
        scope.trigger.clone(),
        scope.routine_id.clone(),
        scope.routine_name.clone(),
        scope.lease_owner.clone(),
        scope.lease_fence,
    );
    let prompt = mirror_prompt(&mut tx, ring, run, Some(&scope.space_id)).await?;
    let loaded = Loader {
        conn: &mut tx,
        ring,
        scope,
        origin_run_id,
        origin_trigger,
        origin_source_is_user,
        computers, cloud_seam_configured,
    }
    .turn(run, prompt, model_secret_key)
    .await?;
    tx.commit().await?;
    if loaded.saved_thread {
        let (space_id, thread_id, bot_id, user_id, trigger, routine_id, routine_name, lease_owner, lease_fence) =
            &started;
        let mut payload = serde_json::json!({
            "trigger": trigger,
            "userId": user_id,
            "routineId": routine_id,
        });
        if let Some(name) = routine_name {
            payload["routineName"] = serde_json::json!(name);
        }
        let lease = lease_owner
            .as_ref()
            .zip(lease_fence.as_ref())
            .map(|(owner, fence)| (owner.as_str(), *fence));
        rakazo_db::run_start::append_run_started(
            pool,
            ring,
            &rakazo_db::run_history::RunWrite {
                run_id: &run.run_id,
                space_id,
                thread_id,
                bot_id,
                lease,
            },
            &payload,
        )
        .await
        .map_err(|_error| ContextError::Storage)?;
        // Seam (T39-19): open tool questions from an earlier
        // attempt expire here once TOOL-37 exists.
    }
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
    async fn turn(
        mut self,
        run: &RunRecord,
        prompt: String,
        model_secret_key: Option<&str>,
    ) -> Result<Turn, ContextError> {
        let created_at = self.scope.created_at()?;
        let reach = self.scope.reach();
        let mut inputs = if reach != HistoryReach::None {
            self.sources(&run.run_id).await?
        } else {
            Vec::new()
        };
        let first_input_seq = inputs.first().map(|row| row.seq);
        let mut source = inputs.pop();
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
        let rows = match (reach, created_at) {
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
            .chain(inputs.iter())
            .filter(|row| !row.waiting || row.steering)
            .collect::<Vec<_>>();
        let mut replies = self.read_replies(&reply_rows, channel, outside).await?;
        let (source_reply, prompt) = if inputs.is_empty() {
            match reply_source {
                Some(row) => replies.take_for(row).current_prompt(
                    &source_blocks,
                    history_role(&row.role)?,
                    prompt,
                ),
                None => (None, prompt),
            }
        } else {
            // Public API joins keep each sender's blocks on a separate row.
            let mut parts = Vec::with_capacity(inputs.len() + 1);
            for mut row in inputs {
                let blocks = self.open_blocks(&row.id, row.blocks.take().ok_or(ContextError::Row)?).await?;
                parts.push(replies.take_for(&row).render(&blocks, HistoryRole::User));
            }
            if let Some(row) = reply_source {
                parts.push(replies.take_for(row).render(&source_blocks, HistoryRole::User));
            }
            (None, parts.join("\n\n"))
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
                    lateness: self.scope.late_since.0.zip(self.scope.routine_zone.take()),
                }
            });
        let summary = match self.scope.summary.take() {
            Some(summary) if !outside && !routine => {
                let location = ContentLocation {
                    table: "threads".into(),
                    column: "historyCompactionSummary".into(),
                    row_id: self.scope.thread_id.clone(),
                    owner: self.scope.thread_owner_id.clone(),
                };
                Some(open_text(self.conn, self.ring, &self.scope.space_id, &location, &summary).await?)
            }
            _ => None,
        };
        let historical_summary = summary.zip(self.scope.cursor).filter(|(_, cursor)| {
            // A newer compaction can already include the current prompt.
            first_input_seq.is_some_and(|first| *cursor < first)
        });
        let stored_model = self.scope.model_provider.as_deref().zip(self.scope.model_id.as_deref());
        let run_model = run.model_provider.as_deref().zip(run.model_id.as_deref());
        let bot_model = self.scope.bot_model_provider.as_deref().zip(self.scope.bot_model_id.as_deref());
        // TOOL-39 step C (T39-21): the space owner's locked model wins
        // over the run's and bot's choices; a saved turn pinned to
        // another model fails before the model in dispatch.
        let model_lock = rakazo_db::space_policy::read(self.conn, &self.scope.space_id)
            .await
            .map_err(|_| ContextError::Storage)?
            .model
            .map(|model| (model.provider, model.model_id));
        let model_choice = model_lock
            .as_ref()
            .map(|(provider, id)| (provider.as_str(), id.as_str()))
            .or_else(|| run_model.or(stored_model));
        // Public API mirrors pin a deployment model, independent of the caller's saved connections.
        let model_limits = if !self.scope.deployment_model
            && let Some(model) = model_choice
        {
            let preferred = bot_model.filter(|pair| *pair == model)
                .and(self.scope.bot_model_connection.as_deref());
            model_settings::load(
                self.conn, model, &self.scope.user_id, &self.scope.space_id, preferred, model_secret_key,
            ).await?
        } else {
            model_settings::Limits::default()
        };
        let source_from_person = source.as_ref().is_some_and(|row| row.role == "user")
            && !source_blocks
                .iter()
                .any(|block| matches!(field(block, "kind"), "bot_message_received" | "handoff"));
        let non_owner_chat = outside
            || (matches!(
                self.scope.trigger.as_str(),
                rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER
                    | rakazo_core::runs::run_state::HELPER_RESULT_TRIGGER
            ) && !self.scope.has_origin);
        let disabled_tools = rakazo_contracts::bots_builtin::disabled_builtin_tool_set(Some(
            &self.scope.disabled_builtin_tools,
        ));
        // PAG-16 O1/O4: media tools offered only when a source
        // makes the kind within the allowance (existence at load).
        let (media_images_enabled, media_video_enabled) =
            crate::media::source::media_kinds_enabled_env(
                self.conn,
                &self.scope.user_id,
                &self.scope.space_id,
            )
            .await
            .map_err(|_| ContextError::Storage)?; let (cloud_agent_configured, cloud_agent_cleanup) = crate::run_tools::cloud_agents::offer_flags(self.conn, &self.scope.user_id, &self.scope.space_id).await.map_err(|_| ContextError::Storage)?; let cloud_agent_configured = cloud_agent_configured || self.cloud_seam_configured; let cloud_agent_cleanup = cloud_agent_cleanup && !cloud_agent_configured;
        let (has_groups, group_reply_optional) = facts::bot_offer_facts(&mut self, &run.run_id).await?;
        let computers = self.computers;
        let facts = facts::build_facts(
            &mut self,
            &prompt,
            source_from_person,
            non_owner_chat,
            &disabled_tools,
            source.as_ref().and_then(|row| row.nonce.clone()),
            outside,
            computers,
        )
        .await?; let (phone_read_enabled, phone_place_enabled) = crate::run_tools::phone_calls::offer_flags(self.conn, &crate::run_tools::phone_calls::OfferInput { user_id: &self.scope.user_id, space_id: &self.scope.space_id, bot_owner_id: &self.scope.owner_id, group_id: self.scope.group_id.as_deref(), outside, non_owner_chat, trigger: &self.scope.trigger, owner_started: facts.owner_started, voice_call: facts.voice_call() }).await.map_err(|_| ContextError::Storage)?; let agent_connections_enabled = crate::run_tools::agent_connections::offer_enabled(self.conn, &self.scope.user_id, &self.scope.bot_id, &self.scope.owner_id).await.map_err(|_| ContextError::Storage)?; let payment_wallet_connected = crate::run_tools::purchases::offer_connected(self.conn, &self.scope.user_id).await.map_err(|_| ContextError::Storage)?;
        let (team_chat_broadcast, team_chat_links, team_chat_delete) = crate::run_tools::team_chat::offer_flags(self.conn, &crate::run_tools::team_chat::OfferInput { thread_id: &self.scope.thread_id, space_id: &self.scope.space_id, bot_id: &self.scope.bot_id, run_id: &run.run_id }).await.map_err(|_| ContextError::Storage)?; let (email_inbox, email_send, email_claim) = crate::run_tools::email::offer_flags(self.conn, &crate::run_tools::email::OfferInput { bot_id: &self.scope.bot_id, user_id: &self.scope.user_id, bot_owner_id: &self.scope.owner_id, trigger: &self.scope.trigger, group_id: self.scope.group_id.as_deref(), outside, non_owner_chat, owner_started: facts.owner_started }).await.map_err(|_| ContextError::Storage)?; let tool_scope = {
            let scope = &self.scope;
            let lease = match (&scope.lease_owner, scope.lease_fence) {
                (Some(owner), Some(fence)) if scope.canonical_run => {
                    Some(crate::run_tools::context::RunLease {
                        owner: owner.clone(),
                        fence,
                        copy_fence: run.fence,
                    })
                }
                _ => None,
            };
            crate::run_tools::context::RunToolScope {
                run: crate::run_tools::context::RunScope {
                    run_id: run.run_id.clone(),
                    task_id: scope.task_id.clone(),
                    attempt_id: None,
                    space_id: scope.space_id.clone(),
                    organization_id: scope.organization_id.clone(),
                    bot_id: scope.bot_id.clone(),
                    bot_name: scope.name.clone(),
                    bot_owner_id: scope.owner_id.clone(),
                    user_id: scope.user_id.clone(),
                    thread_id: scope.thread_id.clone(),
                    group_id: scope.group_id.clone(),
                    private_member_id: scope.member_user_id.clone(),
                    trigger: scope.trigger.clone(),
                    routine_id: scope.routine_id.clone(),
                    source_message_id: scope.source_id.clone(),
                    client_nonce: scope.client_nonce.clone(),
                    timezone: scope.timezone.clone(),
                },
                source: crate::run_tools::context::RunSource::from_facts(&facts),
                lease,
                disabled_tools: disabled_tools.clone(),
                canonical: scope.canonical_run,
                user_computer_owner: facts.user_computer_owner.clone(),
                user_computer: facts.user_computer,
                user_computer_connected: facts.user_computer_connected,
                phone_app_usage: facts.phone_app_usage,
                owner_computer_routine: facts.owner_computer_routine,
                user_computer_shell: facts.user_computer_shell,
                user_computer_screen: facts.user_computer_screen,
                media_images_enabled,
                media_video_enabled,
                has_teammates: !facts.teammates.is_empty(), agent_connections_enabled, payment_wallet_connected, has_groups, group_reply_optional, cloud_agent_configured, cloud_agent_cleanup, phone_read_enabled, phone_place_enabled, computer_off: facts.computer_off, model_sees_images: false, graphical_tools_allowed: crate::run_tools::screen::lease::graphical_tools_allowed(self.conn, &scope.space_id, &scope.bot_id, facts.computer_off, false).await, in_computer_mode: false, page_browser_allowed: crate::run_tools::browser::page_browser_allowed(self.conn, &scope.space_id, &scope.bot_id, facts.computer_off).await, team_chat_broadcast, team_chat_links, team_chat_delete, email_inbox, email_send, email_claim,
            }
        };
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
            group_name,
            ..
        } = self.scope;
        let owner_turn = matches!(
            trigger.as_str(),
            "user" | "api" | "call_end" | "created" | "routine" | "messaging"
        ) || trigger == "follow_up" && source_from_person;
        let named_speakers = !outside && (group_name.is_some() || member_names.len() > 1);
        Ok(Turn {
            prompt,
            source_id,
            source_reply,
            source_is_user: source_from_person,
            saved_thread: true,
            profile: Some(Profile {
                name,
                description,
                instructions,
                reply_mode,
            }),
            model: model_lock.clone().or_else(|| model_provider.zip(model_id)),
            model_lock,
            model_limits,
            bot_id,
            origin_run_id: self.origin_run_id,
            facts: Some(facts),
            trigger,
            requester,
            timezone,
            from_owner: owner_turn && user_id == owner_id && !outside,
            non_owner_chat,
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
            tool_scope: Some(tool_scope),
        })
    }

    async fn sources(&mut self, run_id: &str) -> Result<Vec<MessageRow>, ContextError> {
        let mut rows = sqlx::query_as::<_, MessageRow>(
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
               ORDER BY seq DESC LIMIT CASE WHEN $5 = 'api' AND $2 IS NULL THEN NULL ELSE 1 END"#,
        )
        .bind(&self.scope.thread_id)
        .bind(&self.scope.source_id)
        .bind(run_id)
        .bind(&self.scope.user_id)
        .bind(&self.scope.trigger)
        .fetch_all(&mut *self.conn).await?;
        rows.reverse();
        Ok(rows)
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
                    if let Some(stored) = parse_reply_quotes(opened) {
                        quotes.insert(row.id.clone(), stored);
                    } else {
                        tracing::warn!(class = "invalid_reply_quotes", "omitting malformed reply quotes");
                    }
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

fn parse_reply_quotes(value: Value) -> Option<Vec<ReplyQuote>> {
    if value.as_array()?.iter().any(|item| item.get("comment").is_some_and(Value::is_null)) {
        return None;
    }
    let quotes: Vec<ReplyQuote> = serde_json::from_value(value).ok()?;
    quotes.iter().all(|quote| {
        !quote.message_id.is_empty() && !quote.message_id.contains('\0')
            && !quote.quote.is_empty() && quote.comment.as_ref().is_none_or(|text| !text.is_empty())
    }).then_some(quotes)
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

mod facts;

#[cfg(test)]
mod tests;
