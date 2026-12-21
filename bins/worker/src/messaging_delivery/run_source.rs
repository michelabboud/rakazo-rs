//! MSG-7 step 1: load one run's delivery context (both run
//! rows, its thread, its source message) and decide where
//! its replies go (TS `deliverRun` dispatch and
//! `loadRunOrigin`). Pure decision; the recording paths
//! live in `mirror` (direct) and `group`.

use serde_json::Value;
use sqlx::{PgPool, Row};

use rakazo_core::run_origin::{
    OriginDecision, OriginStep, is_answered_question_block, is_delegated_run,
    is_typed_answer_block, resolve_origin,
};

use super::MessagingDelivery;

/// Where one run's replies go (TS `deliverRun` branches).
#[derive(Debug)]
pub enum Decision {
    /// R5-R9 direct chat recording.
    Direct {
        only_asks: bool,
        unsolicited: bool,
        /// Also record the delegated (team-chat) reply (MSG-16).
        also_delegated: bool,
    },
    /// R10-R16 group recording; the block came from the
    /// source message that started the run (or its origin).
    Group { channel_block: Value },
    /// The run belongs to a team-chat conversation (MSG-16).
    TeamChat,
    /// The delegated team-chat reply only (MSG-16).
    DelegatedReply,
    /// Nothing leaves the app.
    None,
}

/// One loaded run plus its thread (canonical `runs` row,
/// falling back to the worker's `rakazo_runs` row).
#[derive(Clone, Debug)]
pub struct RunContext {
    pub run_id: String,
    pub bot_id: String,
    pub space_id: String,
    pub thread_id: String,
    pub user_id: String,
    pub status: String,
    pub trigger: String,
    pub source_message_id: Option<String>,
    pub delegated_from_run_id: Option<String>,
    pub thread_user_id: String,
    pub member_user_id: Option<String>,
    pub thread_group_id: Option<String>,
    pub external_conversation_id: Option<String>,
    /// The external conversation's bot (team-chat check).
    pub external_bot_id: Option<String>,
    pub has_external_message: bool,
    pub bot_name: String,
    pub conversation_mode: String,
}

impl RunContext {
    pub fn terminal(&self) -> bool {
        matches!(self.status.as_str(), "completed" | "failed" | "cancelled")
    }
}

/// A loaded source message: the opened blocks, or `None`
/// blocks when the row could not be read completely (TS
/// `intact: false`; the Rust opener is all-or-nothing).
pub struct SourceMessage {
    pub blocks: Option<Value>,
    pub client_nonce: Option<String>,
    pub reply_to_message_id: Option<String>,
}

fn err(message: &str) -> String {
    message.to_owned()
}

impl MessagingDelivery {
    /// Load the run context; `None` when the run row itself
    /// is gone (TS `deliverRun` returns quietly).
    pub(super) async fn load_run_context(
        &self,
        pool: &PgPool,
        run_id: &str,
    ) -> Result<Option<RunContext>, String> {
        let canonical = sqlx::query(
            r#"SELECT "botId", "spaceId", "threadId", "userId", status, trigger,
                      "sourceMessageId", "delegatedFromRunId"
               FROM runs WHERE id = $1"#,
        )
        .bind(run_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let (bot_id, space_id, thread_id, user_id, status, trigger, source_id, delegated_from) =
            match canonical {
                Some(row) => (
                    row.try_get::<String, _>("botId")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<String, _>("spaceId")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<String, _>("threadId")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<String, _>("userId")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<String, _>("status")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<String, _>("trigger")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<Option<String>, _>("sourceMessageId")
                        .map_err(|e| e.to_string())?,
                    row.try_get::<Option<String>, _>("delegatedFromRunId")
                        .map_err(|e| e.to_string())?,
                ),
                None => {
                    let worker_row = sqlx::query(
                        "SELECT bot_id, thread_id, status, trigger, space_id, user_id \
                         FROM public.rakazo_runs WHERE run_id = $1",
                    )
                    .bind(run_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?;
                    let Some(row) = worker_row else {
                        return Ok(None);
                    };
                    (
                        row.try_get::<String, _>("bot_id")
                            .map_err(|e| e.to_string())?,
                        row.try_get::<Option<String>, _>("space_id")
                            .map_err(|e| e.to_string())?
                            .unwrap_or_default(),
                        row.try_get::<String, _>("thread_id")
                            .map_err(|e| e.to_string())?,
                        row.try_get::<Option<String>, _>("user_id")
                            .map_err(|e| e.to_string())?
                            .unwrap_or_default(),
                        row.try_get::<String, _>("status")
                            .map_err(|e| e.to_string())?,
                        // Runs only in the worker table with
                        // no recorded trigger keep the
                        // pre-MSG-7 materialization (R1's
                        // gate applies to canonical runs).
                        row.try_get::<Option<String>, _>("trigger")
                            .map_err(|e| e.to_string())?
                            .unwrap_or_else(|| "messaging".to_owned()),
                        None,
                        None,
                    )
                }
            };

        let thread = sqlx::query(
            r#"SELECT "spaceId", "userId", "memberUserId", "groupId",
                      "externalConversationId"
               FROM threads WHERE id = $1"#,
        )
        .bind(&thread_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(thread) = thread else {
            return Ok(None);
        };
        let thread_space: String = thread.try_get("spaceId").map_err(|e| e.to_string())?;
        if space_id.is_empty() {
            // Worker-row fallback: the thread carries the space.
            return self
                .load_with_thread(
                    pool,
                    run_id,
                    bot_id,
                    thread_space,
                    thread_id,
                    user_id,
                    status,
                    trigger,
                    source_id,
                    delegated_from,
                    thread,
                )
                .await
                .map(Some);
        }
        self.load_with_thread(
            pool,
            run_id,
            bot_id,
            space_id,
            thread_id,
            user_id,
            status,
            trigger,
            source_id,
            delegated_from,
            thread,
        )
        .await
        .map(Some)
    }

    #[allow(clippy::too_many_arguments)]
    async fn load_with_thread(
        &self,
        pool: &PgPool,
        run_id: &str,
        bot_id: String,
        space_id: String,
        thread_id: String,
        user_id: String,
        status: String,
        trigger: String,
        source_message_id: Option<String>,
        delegated_from_run_id: Option<String>,
        thread: sqlx::postgres::PgRow,
    ) -> Result<RunContext, String> {
        let thread_user_id: String = thread.try_get("userId").map_err(|e| e.to_string())?;
        // Worker-row fallback runs may carry no user id; the
        // thread's person is the run's person there.
        let user_id = if user_id.is_empty() {
            thread_user_id.clone()
        } else {
            user_id
        };
        let member_user_id: Option<String> =
            thread.try_get("memberUserId").map_err(|e| e.to_string())?;
        let thread_group_id: Option<String> =
            thread.try_get("groupId").map_err(|e| e.to_string())?;
        let external_conversation_id: Option<String> = thread
            .try_get("externalConversationId")
            .map_err(|e| e.to_string())?;
        let external_bot_id = match &external_conversation_id {
            Some(conv_id) => {
                sqlx::query_scalar(r#"SELECT "botId" FROM external_conversations WHERE id = $1"#)
                    .bind(conv_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?
            }
            None => None,
        };
        let has_external_message: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(SELECT 1 FROM external_messages WHERE "runId" = $1)"#,
        )
        .bind(run_id)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
        let bot = sqlx::query(r#"SELECT name, "conversationMode" FROM bots WHERE id = $1"#)
            .bind(&bot_id)
            .fetch_optional(pool)
            .await
            .map_err(|e| e.to_string())?;
        let (bot_name, conversation_mode) = match bot {
            Some(row) => (
                row.try_get::<String, _>("name")
                    .map_err(|e| e.to_string())?,
                row.try_get::<String, _>("conversationMode")
                    .map_err(|e| e.to_string())?,
            ),
            None => (String::new(), String::new()),
        };
        Ok(RunContext {
            run_id: run_id.to_owned(),
            bot_id,
            space_id,
            thread_id,
            user_id,
            status,
            trigger,
            source_message_id,
            delegated_from_run_id,
            thread_user_id,
            member_user_id,
            thread_group_id,
            external_conversation_id,
            external_bot_id,
            has_external_message,
            bot_name,
            conversation_mode,
        })
    }

    /// Load and open a message's blocks for delivery
    /// decisions. Open failure yields `blocks: None` (the
    /// row exists but cannot be read completely).
    pub(super) async fn load_source_message(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        message_id: &str,
    ) -> Result<Option<SourceMessage>, String> {
        let row = sqlx::query(
            r#"SELECT blocks, "clientNonce", "replyToMessageId"
               FROM messages WHERE id = $1"#,
        )
        .bind(message_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let stored: Value = row
            .try_get("blocks")
            .map_err(|_| err("source blocks lookup failed"))?;
        let blocks = self
            .open_blocks(pool, &ctx.space_id, &ctx.thread_id, message_id, stored)
            .await
            .ok();
        Ok(Some(SourceMessage {
            blocks,
            client_nonce: row.try_get("clientNonce").map_err(|e| e.to_string())?,
            reply_to_message_id: row.try_get("replyToMessageId").map_err(|e| e.to_string())?,
        }))
    }

    /// The bot messages of one run, opened (TS `message
    /// findMany role bot orderBy seq`). An unreadable
    /// message is an error: the caller decides whether
    /// that retries (direct) or stays in the app (group).
    pub(super) async fn load_bot_messages(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        run_id: &str,
    ) -> Result<Vec<(String, Value, Option<String>)>, String> {
        let rows = sqlx::query(
            r#"SELECT id, blocks, "clientNonce" FROM messages
               WHERE "runId" = $1 AND role = 'bot' ORDER BY seq ASC"#,
        )
        .bind(run_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut opened = Vec::with_capacity(rows.len());
        for row in &rows {
            let message_id: String = row.try_get("id").map_err(|e| e.to_string())?;
            let stored: Value = row
                .try_get("blocks")
                .map_err(|_| err("message blocks lookup failed"))?;
            let blocks = self
                .open_blocks(pool, &ctx.space_id, &ctx.thread_id, &message_id, stored)
                .await?;
            let nonce: Option<String> = row.try_get("clientNonce").map_err(|e| e.to_string())?;
            opened.push((message_id, blocks, nonce));
        }
        Ok(opened)
    }

    /// TS `loadRunOrigin`: follow the delegation chain at
    /// most two steps with the run's bot, space and person.
    /// Returns the origin run's context fields.
    pub(super) async fn resolve_origin(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
    ) -> Result<Option<RunContext>, String> {
        if !is_delegated_run(&ctx.trigger) {
            return Ok(None);
        }
        let mut steps: Vec<OriginStep> = Vec::new();
        let mut fetched: Vec<Option<RunContext>> = Vec::new();
        let mut next_id = ctx.delegated_from_run_id.clone();
        for _ in 0..2 {
            let Some(id) = next_id.clone() else { break };
            let origin = self.load_origin_step(pool, ctx, &id).await?;
            match &origin {
                Some(step_ctx) => {
                    steps.push(self.origin_step_flags(pool, step_ctx).await?);
                    next_id = step_ctx.delegated_from_run_id.clone();
                }
                None => steps.push(OriginStep::default()),
            }
            fetched.push(origin);
            if !matches!(steps.last().map(|s| s.trigger.as_str()), Some(t) if is_delegated_run(t)) {
                break;
            }
        }
        match resolve_origin(&ctx.trigger, ctx.delegated_from_run_id.as_deref(), &steps) {
            OriginDecision::Origin(index) => Ok(fetched.into_iter().nth(index).flatten()),
            _ => Ok(None),
        }
    }

    async fn load_origin_step(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        origin_id: &str,
    ) -> Result<Option<RunContext>, String> {
        let row = sqlx::query(
            r#"SELECT "botId", "spaceId", "threadId", "userId", status, trigger,
                      "sourceMessageId", "delegatedFromRunId"
               FROM runs WHERE id = $1 AND "botId" = $2 AND "spaceId" = $3 AND "userId" = $4"#,
        )
        .bind(origin_id)
        .bind(&ctx.bot_id)
        .bind(&ctx.space_id)
        .bind(&ctx.user_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let thread_id: String = row.try_get("threadId").map_err(|e| e.to_string())?;
        let thread = sqlx::query(
            r#"SELECT "spaceId", "userId", "memberUserId", "groupId",
                      "externalConversationId"
               FROM threads WHERE id = $1"#,
        )
        .bind(&thread_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(thread) = thread else {
            return Ok(None);
        };
        self.load_with_thread(
            pool,
            origin_id,
            row.try_get("botId").map_err(|e| e.to_string())?,
            row.try_get("spaceId").map_err(|e| e.to_string())?,
            thread_id,
            row.try_get("userId").map_err(|e| e.to_string())?,
            row.try_get("status").map_err(|e| e.to_string())?,
            row.try_get("trigger").map_err(|e| e.to_string())?,
            row.try_get("sourceMessageId").map_err(|e| e.to_string())?,
            row.try_get("delegatedFromRunId")
                .map_err(|e| e.to_string())?,
            thread,
        )
        .await
        .map(Some)
    }

    async fn origin_step_flags(
        &self,
        pool: &PgPool,
        step_ctx: &RunContext,
    ) -> Result<OriginStep, String> {
        let mut group_invalid = false;
        if let Some(group_id) = &step_ctx.thread_group_id {
            let archived: Option<Option<chrono::NaiveDateTime>> =
                sqlx::query_scalar(r#"SELECT "archivedAt" FROM chat_groups WHERE id = $1"#)
                    .bind(group_id)
                    .fetch_optional(pool)
                    .await
                    .map_err(|e| e.to_string())?;
            let member: bool = sqlx::query_scalar(
                r#"SELECT EXISTS(SELECT 1 FROM chat_group_members
                   WHERE "groupId" = $1 AND "botId" = $2)"#,
            )
            .bind(group_id)
            .bind(&step_ctx.bot_id)
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
            // TS: no group row, archived group, or no membership.
            group_invalid = match archived {
                None => true,
                Some(Some(_)) => true,
                Some(None) => !member,
            };
        }
        let cancelled = step_ctx.status == "cancelled";
        let (has_typed_answer, has_answered_question) =
            if cancelled || (step_ctx.source_message_id.is_none() && step_ctx.trigger == "user") {
                let replies = self
                    .load_bot_messages(pool, step_ctx, &step_ctx.run_id)
                    .await
                    .unwrap_or_default();
                let typed = replies
                    .iter()
                    .any(|(_, blocks, _)| has_block(blocks, is_typed_answer_block));
                let answered = replies
                    .iter()
                    .any(|(_, blocks, _)| has_block(blocks, is_answered_question_block));
                (typed, answered)
            } else {
                (false, false)
            };
        Ok(OriginStep {
            present: true,
            id: step_ctx.run_id.clone(),
            trigger: step_ctx.trigger.clone(),
            cancelled,
            has_typed_answer,
            has_answered_question,
            group_invalid,
            has_source_message: step_ctx.source_message_id.is_some(),
            source_is_user: true,
        })
    }

    /// TS `steeringAllowsExternalDelivery` for every claim
    /// event of this run: each must carry
    /// `externalSafe: true` (R3).
    async fn steering_allows_external(&self, pool: &PgPool, run_id: &str) -> Result<bool, String> {
        let payloads: Vec<Value> = sqlx::query_scalar(
            r#"SELECT payload FROM events
               WHERE "runId" = $1 AND type = 'run.steering.claimed'"#,
        )
        .bind(run_id)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(payloads
            .iter()
            .all(|payload| payload.get("externalSafe").and_then(Value::as_bool) == Some(true)))
    }

    /// TS `loadBotMessageContext(...).repliesToRequest`
    /// (R4): the source message's bot_message_received
    /// context answers this bot's own request.
    async fn bot_message_replies_to_request(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
    ) -> Result<bool, String> {
        let Some(source_id) = &ctx.source_message_id else {
            return Ok(false);
        };
        let row = sqlx::query(
            r#"SELECT "threadId", seq, "replyToMessageId" FROM messages WHERE id = $1"#,
        )
        .bind(source_id)
        .fetch_optional(pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(false);
        };
        let thread_id: String = row.try_get("threadId").map_err(|e| e.to_string())?;
        let seq: i32 = row.try_get("seq").map_err(|e| e.to_string())?;
        let reply_to: Option<String> =
            row.try_get("replyToMessageId").map_err(|e| e.to_string())?;
        let source = self
            .load_source_message(pool, ctx, source_id)
            .await?
            .ok_or_else(|| err("source message missing"))?;
        let Some(blocks) = &source.blocks else {
            return Err(err("stored message blocks could not be read"));
        };
        let Some(context) = find_block(blocks, "bot_message_received") else {
            return Ok(false);
        };
        let from_bot = text_of(context, "fromBotId").unwrap_or_default().to_owned();
        let intent = text_of(context, "intent").unwrap_or_default().to_owned();
        let replies_to_own = match &reply_to {
            Some(reply_id) => {
                let replied = self.load_source_message(pool, ctx, reply_id).await?;
                replied
                    .as_ref()
                    .and_then(|m| m.blocks.as_ref())
                    .map(|b| {
                        b.as_array().is_some_and(|items| {
                            items.iter().any(|block| {
                                text_of(block, "kind") == Some("bot_message_sent")
                                    && text_of(block, "toBotId") == Some(from_bot.as_str())
                                    && matches!(
                                        text_of(block, "intent"),
                                        None | Some("request" | "question")
                                    )
                            })
                        })
                    })
                    .unwrap_or(false)
            }
            None => false,
        };
        let report_update = matches!(intent.as_str(), "result" | "status")
            && (replies_to_own
                || self
                    .open_request_to_peer(pool, ctx, &thread_id, seq, &from_bot)
                    .await?);
        Ok(report_update || (intent == "fyi" && replies_to_own))
    }

    /// TS `findOpenRequestTo(...) !== "none"` for the
    /// no-request-id scan (R4 helper): whether an open
    /// request to the peer bot stands in the recent history.
    async fn open_request_to_peer(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        thread_id: &str,
        before_seq: i32,
        peer_bot_id: &str,
    ) -> Result<bool, String> {
        let rows = sqlx::query(
            r#"SELECT id, blocks, "replyToMessageId" FROM messages
               WHERE "threadId" = $1 AND seq < $2 ORDER BY seq DESC LIMIT 220"#,
        )
        .bind(thread_id)
        .bind(before_seq)
        .fetch_all(pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut recent: Vec<(String, Value, Option<String>)> = Vec::new();
        for row in &rows {
            let message_id: String = row.try_get("id").map_err(|e| e.to_string())?;
            let stored: Value = row
                .try_get("blocks")
                .map_err(|_| err("message blocks lookup failed"))?;
            let blocks = self
                .open_blocks(pool, &ctx.space_id, thread_id, &message_id, stored)
                .await
                .map_err(|_| err("stored message blocks could not be read"))?;
            let has_peer_block = blocks.as_array().is_some_and(|items| {
                items.iter().any(|b| {
                    matches!(
                        text_of(b, "kind"),
                        Some("bot_message_sent" | "bot_message_received")
                    )
                })
            });
            if has_peer_block {
                recent.push((
                    message_id,
                    blocks,
                    row.try_get("replyToMessageId").map_err(|e| e.to_string())?,
                ));
                if recent.len() > 100 {
                    break;
                }
            }
        }
        let oldest_unexamined = recent.len() > 100;
        let mut answered: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut unlinked_results = 0i32;
        for (message_id, blocks, reply_to) in recent.iter().take(100) {
            let Some(items) = blocks.as_array() else {
                continue;
            };
            for block in items {
                if text_of(block, "kind") == Some("bot_message_received")
                    && text_of(block, "fromBotId") == Some(peer_bot_id)
                    && text_of(block, "intent") == Some("result")
                {
                    match reply_to {
                        Some(target) => {
                            answered.insert(target.clone());
                        }
                        None => unlinked_results += 1,
                    }
                }
            }
            let is_request_to_peer = items.iter().any(|block| {
                text_of(block, "kind") == Some("bot_message_sent")
                    && text_of(block, "toBotId") == Some(peer_bot_id)
                    && matches!(
                        text_of(block, "intent"),
                        None | Some("request" | "question")
                    )
            });
            if is_request_to_peer {
                let explicitly_answered = answered.contains(message_id);
                let open = !explicitly_answered && unlinked_results == 0;
                if open {
                    return Ok(true);
                }
                if !explicitly_answered && unlinked_results > 0 {
                    unlinked_results -= 1;
                }
            }
        }
        // TS: with no open request found, an unexamined tail
        // beyond the lookback is "unknown" (not "none").
        Ok(oldest_unexamined)
    }

    /// The `deliverRun` dispatch (R1-R4): decide where this
    /// run's replies go. `progress` is the `messaging.progress`
    /// variant (R9 lives in the direct path).
    pub(super) async fn resolve_decision(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        progress: bool,
    ) -> Result<Decision, String> {
        if ctx.trigger == rakazo_core::runs::run_state::HELPER_RESULT_TRIGGER {
            return self.helper_result_decision(pool, ctx, progress).await;
        }
        if ctx.has_external_message {
            return Ok(if progress {
                Decision::None
            } else {
                Decision::TeamChat
            });
        }
        if ctx.trigger == "messaging" {
            let source = match &ctx.source_message_id {
                Some(id) => self.load_source_message(pool, ctx, id).await?,
                None => None,
            };
            let (blocks, intact) = match &source {
                Some(s) => (s.blocks.clone(), s.blocks.is_some()),
                None => (None, true),
            };
            if let Some(channel) = blocks
                .as_ref()
                .and_then(|b| find_block(b, "channel_message").cloned())
            {
                return Ok(if progress {
                    Decision::None
                } else {
                    Decision::Group {
                        channel_block: channel,
                    }
                });
            }
            if !intact {
                return Ok(Decision::None);
            }
            return Ok(Decision::Direct {
                only_asks: false,
                unsolicited: false,
                also_delegated: false,
            });
        }
        if ctx.trigger == rakazo_core::runs::run_state::BACKGROUND_HELPER_TRIGGER {
            if ctx.terminal() || progress {
                return Ok(Decision::None);
            }
            let origin = self.resolve_origin(pool, ctx).await?;
            return Ok(match origin {
                Some(origin) if origin.external_conversation_id.is_some() => Decision::TeamChat,
                _ => Decision::None,
            });
        }
        if ctx.trigger == "bot_message" {
            if progress {
                return Ok(Decision::None);
            }
            let in_team_chat = ctx.external_bot_id.as_deref() == Some(ctx.bot_id.as_str());
            let news = !in_team_chat
                && (ctx.status == "failed"
                    || self.bot_message_replies_to_request(pool, ctx).await?);
            let also_delegated =
                in_team_chat && matches!(ctx.status.as_str(), "completed" | "failed");
            return Ok(Decision::Direct {
                only_asks: !news,
                unsolicited: true,
                also_delegated,
            });
        }
        Ok(Decision::None)
    }

    async fn helper_result_decision(
        &self,
        pool: &PgPool,
        ctx: &RunContext,
        progress: bool,
    ) -> Result<Decision, String> {
        let Some(origin) = self.resolve_origin(pool, ctx).await? else {
            return Ok(Decision::None);
        };
        if progress || !self.steering_allows_external(pool, &ctx.run_id).await? {
            return Ok(Decision::None);
        }
        if origin.external_conversation_id.is_some() {
            return Ok(if ctx.terminal() {
                Decision::DelegatedReply
            } else {
                Decision::None
            });
        }
        if origin.trigger != "messaging" {
            return Ok(Decision::None);
        }
        let source = match &origin.source_message_id {
            Some(id) => self.load_source_message(pool, &origin, id).await?,
            None => None,
        };
        let (blocks, intact) = match &source {
            Some(s) => (s.blocks.clone(), s.blocks.is_some()),
            None => (None, true),
        };
        if !intact {
            return Ok(Decision::None);
        }
        if let Some(channel) = blocks
            .as_ref()
            .and_then(|b| find_block(b, "channel_message").cloned())
        {
            // R3: a private answer in either run keeps the
            // result out of the group.
            let mut run_ids = vec![origin.run_id.clone()];
            if let Some(parent) = &ctx.delegated_from_run_id {
                run_ids.push(parent.clone());
            }
            for run_id in &run_ids {
                match self.load_bot_messages(pool, &origin, run_id).await {
                    Ok(messages) => {
                        if messages
                            .iter()
                            .any(|(_, b, _)| super::asks::has_answered_ask(b))
                        {
                            return Ok(Decision::None);
                        }
                    }
                    Err(_) => return Ok(Decision::None),
                }
            }
            return Ok(Decision::Group {
                channel_block: channel,
            });
        }
        Ok(Decision::Direct {
            only_asks: false,
            unsolicited: false,
            also_delegated: false,
        })
    }
}

fn text_of<'a>(block: &'a Value, field: &str) -> Option<&'a str> {
    block.get(field).and_then(Value::as_str)
}

fn find_block<'a>(blocks: &'a Value, kind: &str) -> Option<&'a Value> {
    blocks
        .as_array()?
        .iter()
        .find(|b| text_of(b, "kind") == Some(kind))
}

pub(super) fn has_block(blocks: &Value, predicate: fn(&Value) -> bool) -> bool {
    blocks
        .as_array()
        .is_some_and(|items| items.iter().any(predicate))
}

/// TS `nextBotMessageHop`.
pub(super) fn next_bot_message_hop(source_hop: Option<i64>) -> i64 {
    match source_hop {
        Some(hop) if hop > 0 => hop + 1,
        _ => 1,
    }
}

/// TS `botMessageHopExhausted` (budget 100).
pub(super) fn bot_message_hop_exhausted(hop: i64) -> bool {
    hop > 100
}
