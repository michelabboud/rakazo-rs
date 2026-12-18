//! The one path every tool call takes (TOOL-1 T1-4 to
//! T1-25): refuse → schema → prepare → key → record → gate →
//! claim → handler → store → taint → audit. Recording,
//! claiming and completing are three separate short
//! transactions under the lease check; no transaction is
//! open while a handler runs.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use rakazo_adapters::agent_runtime::ExecuteToolCallback;
use rakazo_adapters::tools_executor::humanize_tool_name;
use rakazo_adapters::types::BoxFuture;
use rakazo_contracts::account::{AuditActorType, AuditOutcome};
use rakazo_core::approvals::{
    outside_run_tool_requires_approval, tool_requires_approval, tool_requires_explicit_approval,
    tool_result_taints_run,
};
use rakazo_db::audit_events::{AuditActor, AuditEvent, AuditTarget};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_db::error::DbError;

pub use super::receipts::receipts_for_run;
use rakazo_db::external_effects::{
    EffectRow, EffectStatus, NewEffect, claim_in, complete_in, decide_in, find_by_id, find_by_key,
    is_unique_violation, record_in, settle_uncertain,
};

use std::collections::BTreeSet;

use super::context::{RunToolContext, RunToolScope, ToolDeps};
use super::registry::ToolRegistrar;
use super::occurrence::{Occurrences, effect_key};
use super::registry::{Registry, ToolAccess, ToolOrder, ToolSpec, not_offered_text};
use super::register_areas;
use super::reply::{Finish, PreparedCall, ToolCall, ToolError, ToolReply};

/// The gate's answer for one prepared call. Canonical
/// PG runs use the person gate (TOOL-5); `NoPersonGate`
/// remains for tests and ungated paths.
pub enum Decision {
    /// Run it; `reviewed` says a person or reviewer saw it.
    Run { reviewed: bool },
    /// Wait for the person (the row stays `intended`).
    Paused,
    Refuse { code: &'static str, message: String },
}

/// What the gate settles before any effect row exists
/// (TOOL-5 T5-14): proceed, or refuse with no row.
pub enum GatePlan {
    Proceed,
    Refuse { code: &'static str, message: String },
}

/// Decides whether a prepared call runs, waits, or is
/// refused. The executor owns recording and claiming; the
/// gate only decides.
pub trait CallGate: Send + Sync {
    fn decide<'a>(
        &'a self,
        ctx: Arc<RunToolContext>,
        prepared: &'a PreparedCall,
        row: Option<&'a EffectRow>,
        execution_id: &'a str,
    ) -> BoxFuture<'a, Decision>;

    /// The pre-record step (TOOL-5): derive facts,
    /// rewrite the normalized URL into the call, and
    /// settle refusals that must leave no row.
    fn plan<'a>(
        &'a self,
        _ctx: Arc<RunToolContext>,
        _spec: &'a ToolSpec,
        _prepared: &'a mut PreparedCall,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Result<GatePlan, ToolError>> {
        Box::pin(async { Ok(GatePlan::Proceed) })
    }

    /// Whether this call needs a person's decision at all
    /// (read-only tools without one write no effect row).
    fn needs_person(
        &self,
        ctx: &RunToolContext,
        prepared: &PreparedCall,
        spec: &ToolSpec,
        execution_id: &str,
    ) -> bool;
}

/// The TOOL-1 default gate: run the call when no approval
/// predicate fires; otherwise refuse `approval_unavailable`
/// (the row is then set `denied` with
/// `{"refused": "unavailable"}`).
pub struct NoPersonGate;

pub fn default_needs_person(ctx: &RunToolContext, prepared: &PreparedCall, spec: &ToolSpec) -> bool {
    let read_only = match spec.access {
        ToolAccess::ReadOnly => Some(true),
        ToolAccess::Effect => Some(false),
    };
    tool_requires_approval(&prepared.name, spec.route.is_some(), read_only)
        || tool_requires_explicit_approval(&prepared.name)
        || outside_run_tool_requires_approval(&ctx.run.trigger, &prepared.name)
        || prepared.held_for_approval
        || prepared.mandatory
}

impl CallGate for NoPersonGate {
    fn decide<'a>(
        &'a self,
        ctx: Arc<RunToolContext>,
        prepared: &'a PreparedCall,
        _row: Option<&'a EffectRow>,
        _execution_id: &'a str,
    ) -> BoxFuture<'a, Decision> {
        Box::pin(async move {
            let name = &prepared.name;
            let needs = tool_requires_approval(
                name,
                prepared.via_connector,
                prepared.declared_read_only,
            ) || tool_requires_explicit_approval(name)
                || outside_run_tool_requires_approval(&ctx.run.trigger, name)
                || prepared.held_for_approval
                || prepared.mandatory;
            if needs {
                Decision::Refuse {
                    code: "approval_unavailable",
                    message: format!("{name} needs the owner's approval, which is not available yet."),
                }
            } else {
                Decision::Run { reviewed: false }
            }
        })
    }

    fn needs_person(
        &self,
        ctx: &RunToolContext,
        prepared: &PreparedCall,
        spec: &ToolSpec,
        _execution_id: &str,
    ) -> bool {
        default_needs_person(ctx, prepared, spec)
    }
}

/// What a finished call answers.
#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub value: Value,
    pub finish: Finish,
}

/// The text a model reads for an interrupted execution
/// (TS `uncertainEffectResult`, in core for TOOL-10 reuse).
pub fn uncertain_result(tool_name: &str, args: &Value) -> Value {
    rakazo_core::effect_uncertain::uncertain_effect_result(tool_name, Some(args))
}

/// The exact refusal text for a denied stored row (T1-15).
pub const DENIED_TEXT: &str =
    "The user denied this action. Do not retry or rephrase it; tell the user and ask what they want instead.";

/// Executes one run's calls through the registry.
pub struct RunToolExecutor {
    ctx: Arc<RunToolContext>,
    registry: Arc<Registry>,
    occurrences: Arc<Occurrences>,
    gate: Arc<dyn CallGate>,
    /// Last handler-requested finish (EndTurn/Pause), for
    /// the loop that drives the turn (TOOL-3).
    finish_slot: Arc<Mutex<Option<Finish>>>,
}

impl RunToolExecutor {
    /// The context this executor drives calls with.
    pub fn context(&self) -> &Arc<RunToolContext> {
        &self.ctx
    }

    /// The run's secret values, for redacting pause text.
    pub fn secret_values(&self) -> Vec<String> {
        self.ctx.secret_values()
    }

    /// The context's pool (the dispatch store's pool).
    pub fn pool(&self) -> &sqlx::PgPool {
        &self.ctx.deps.pool
    }

    /// TS `approvedReplays.assertDrained()` (TOOL-5
    /// step 6): the turn may not finish while an
    /// approved request was never replayed.
    pub fn assert_approved_drained(&self) -> Result<(), String> {
        self.ctx.assert_approved_drained()
    }

    /// Install the run facts (TOOL-39 step B); seeds
    /// the trigger-based initial taints.
    pub fn set_facts(&self, facts: super::facts::RunFacts) {
        self.ctx.set_facts(facts);
    }

    /// Seed saved-turn/history taints at wiring
    /// (TOOL-39 step B).
    pub fn seed_turn_taint(
        &self,
        saved_turn_present: bool,
        saved_turn_unreadable: bool,
        history_outside: bool,
    ) {
        self.ctx
            .seed_turn_taint(saved_turn_present, saved_turn_unreadable, history_outside);
    }

    /// The approval continuation text; see
    /// `replay::continuation_text`.
    pub fn approval_continuation_text(&self) -> Option<String> {
        super::replay::continuation_text(&self.ctx, &self.registry)
    }

    /// Take the pending approval card for one execution
    /// (TOOL-5): the dispatch pause posts it once.
    pub fn take_approval_card(
        &self,
        execution_id: &str,
    ) -> Option<super::gate::decide::CardPending> {
        self.ctx
            .areas
            .get_or_init::<super::gate::decide::PersonGateState>()
            .take_card(execution_id)
    }

    /// Saved-turn occurrence assignments for this run.
    pub fn occurrences_snapshot(&self, run_id: &str) -> Vec<Value> {
        self.occurrences.snapshot(run_id)
    }

    /// Restore saved-turn occurrence assignments.
    pub fn restore_occurrences(&self, run_id: &str, entries: &[Value]) {
        self.occurrences.restore(run_id, entries);
    }

    pub fn new(
        ctx: Arc<RunToolContext>,
        registry: Arc<Registry>,
        occurrences: Arc<Occurrences>,
        gate: Arc<dyn CallGate>,
    ) -> Self {
        Self {
            ctx,
            registry,
            occurrences,
            gate,
            finish_slot: Arc::new(Mutex::new(None)),
        }
    }

    pub fn finish_requested(&self) -> Option<Finish> {
        self.finish_slot.lock().ok().and_then(|slot| *slot)
    }

    fn note_finish(&self, finish: Finish) {
        if let Ok(mut slot) = self.finish_slot.lock() {
            *slot = Some(finish);
        }
    }

    /// The runtime callback (`AgentRunRequest.execute_tool`)
    /// for this run.
    pub fn callback(self: &Arc<Self>) -> ExecuteToolCallback {
        let executor = Arc::clone(self);
        Arc::new(move |name, args, execution_id, _meta, observer| {
            let executor = Arc::clone(&executor);
            Box::pin(async move {
                let call = ToolCall {
                    name,
                    args,
                    execution_id,
                    effect_id: None,
                    effect_key: String::new(),
                    observer,
                    previously_started: false,
                };
                match executor.execute(call).await {
                    Ok(outcome) => Ok(outcome.value),
                    Err(ToolError::Refused { message, .. }) => Ok(json!({ "error": message })),
                    Err(ToolError::Failed(message)) => Ok(json!({ "error": message })),
                    Err(ToolError::Unknown) => Ok(json!({ "error": "outcome unknown" })),
                    Err(ToolError::RunLost) => Err("run lost".to_owned()),
                    Err(ToolError::Storage) => Err("storage failed".to_owned()),
                }
            })
        })
    }

    /// One model response's calls (T1-24): parallel calls run
    /// at the same time; a Sequential call waits for the
    /// calls before it and blocks the calls after it.
    /// Results keep call order.
    pub async fn execute_batch(
        &self,
        calls: Vec<ToolCall>,
    ) -> Vec<Result<ToolOutcome, ToolError>> {
        let mut results: Vec<Option<Result<ToolOutcome, ToolError>>> =
            (0..calls.len()).map(|_| None).collect();
        let mut pending: Vec<(
            usize,
            tokio::task::JoinHandle<Result<ToolOutcome, ToolError>>,
        )> = Vec::new();
        for (index, call) in calls.into_iter().enumerate() {
            let sequential = self
                .registry
                .spec(&call.name)
                .is_some_and(|spec| spec.order == ToolOrder::Sequential);
            if sequential {
                for (at, handle) in pending.drain(..) {
                    results[at] = Some(match handle.await {
                        Ok(result) => result,
                        Err(_) => Err(ToolError::Unknown),
                    });
                }
                let executor = Arc::new(self.clone_shallow());
                results[index] = Some(executor.execute(call).await);
            } else {
                let executor = Arc::new(self.clone_shallow());
                pending.push((index, tokio::spawn(async move { executor.execute(call).await })));
            }
        }
        for (at, handle) in pending {
            results[at] = Some(match handle.await {
                Ok(result) => result,
                Err(_) => Err(ToolError::Unknown),
            });
        }
        results
            .into_iter()
            .map(|result| result.unwrap_or(Err(ToolError::Unknown)))
            .collect()
    }

    fn clone_shallow(&self) -> RunToolExecutor {
        RunToolExecutor {
            ctx: Arc::clone(&self.ctx),
            registry: Arc::clone(&self.registry),
            occurrences: Arc::clone(&self.occurrences),
            gate: Arc::clone(&self.gate),
            finish_slot: Arc::clone(&self.finish_slot),
        }
    }
}

impl RunToolExecutor {
    fn refuse(&self, tool_name: &str, code: &'static str, message: String) -> ToolError {
        // T1-22: log tool, code and ids; never the message.
        tracing::warn!(
            tool = %tool_name,
            code,
            run_id = %self.ctx.run.run_id,
            space_id = %self.ctx.run.space_id,
            thread_id = %self.ctx.run.thread_id,
            bot_id = %self.ctx.run.bot_id,
            trigger = %self.ctx.run.trigger,
            "tool call refused"
        );
        ToolError::Refused { code, message }
    }

    fn taint_if(&self, tool_name: &str) {
        if tool_result_taints_run(tool_name) {
            self.ctx.state.taint();
            // ACC-24 (Y6): own-computer results taint the
            // run but not beyond the own computer; every
            // other outside result does both.
            if !rakazo_core::computers::host_screen::USER_COMPUTER_TOOLS
                .contains(&tool_name)
            {
                self.ctx.state.taint_beyond_own_computer();
            }
        }
    }

    async fn audit(
        &self,
        tool_name: &str,
        outcome: AuditOutcome,
        effect_id: Option<&str>,
        auto_approved: bool,
        reason: Option<&str>,
    ) {
        let mut metadata = serde_json::Map::new();
        if let Some(effect_id) = effect_id {
            metadata.insert("effectId".into(), Value::String(effect_id.to_owned()));
        }
        metadata.insert("autoApproved".into(), Value::Bool(auto_approved));
        if let Some(reason) = reason {
            metadata.insert("reason".into(), Value::String(reason.to_owned()));
        }
        let event = AuditEvent {
            action: "tool.call".to_owned(),
            actor: AuditActor {
                actor_type: AuditActorType::Bot,
                actor_id: Some(self.ctx.run.bot_id.clone()),
                actor_label: Some(self.ctx.run.bot_name.clone()),
            },
            space_id: Some(self.ctx.run.space_id.clone()),
            user_id: None,
            organization_id: Some(self.ctx.run.organization_id.clone()),
            space_name: None,
            target: Some(AuditTarget {
                target_type: "tool".to_owned(),
                target_id: Some(tool_name.to_owned()),
                target_label: Some(humanize_tool_name(tool_name)),
            }),
            outcome,
            run_id: Some(self.ctx.run.run_id.clone()),
            thread_id: Some(self.ctx.run.thread_id.clone()),
            ip: None,
            user_agent: None,
            metadata,
        };
        // T1-21: an audit write never changes the result.
        rakazo_db::audit_events::record(&self.ctx.deps.pool, &event).await;
    }

    pub async fn execute(&self, call: ToolCall) -> Result<ToolOutcome, ToolError> {
        let ctx = Arc::clone(&self.ctx);
        if ctx.signal.is_aborted() {
            return Err(ToolError::RunLost);
        }
        if ctx.state.is_handed_off() {
            return Err(self.refuse(
                &call.name,
                "stage_handed_off",
                "This stage was handed off. End the turn without more tool calls.".to_owned(),
            ));
        }
        let Some(spec) = self.registry.spec(&call.name) else {
            return Err(self.refuse(&call.name, "tool_not_offered", not_offered_text(&self.registry, &call.name)));
        };
        if ctx.disabled_tools.contains(&call.name) {
            return Err(self.refuse(
                &call.name,
                "tool_disabled",
                "This tool is disabled for this bot.".to_owned(),
            ));
        }
        let deferred = spec.listing == super::registry::ToolListing::Deferred;
        if deferred || !self.registry.is_offered(&call.name) {
            return Err(self.refuse(&call.name, "tool_not_offered", not_offered_text(&self.registry, &call.name)));
        }

        if let Err(problem) = super::schema::validate(&spec.input_schema, &call.args) {
            return Err(ToolError::Failed(format!("Tool arguments are invalid: {problem}")));
        }

        let mut prepared = PreparedCall::from_call(&call);
        prepared.via_connector = spec.route.is_some();
        prepared.declared_read_only = match spec.access {
            ToolAccess::ReadOnly => Some(true),
            ToolAccess::Effect => Some(false),
        };
        if let Some(prepare) = &spec.prepare {
            prepared = prepare(Arc::clone(&ctx), prepared).await?;
        }
        // TOOL-5 plan step: facts and pre-record refusals
        // settle before any effect row exists (T5-14).
        match self
            .gate
            .plan(Arc::clone(&ctx), spec, &mut prepared, &call.execution_id)
            .await?
        {
            GatePlan::Proceed => {}
            GatePlan::Refuse { code, message } => {
                self.audit(&call.name, AuditOutcome::Denied, None, false, Some(code))
                    .await;
                return Ok(ToolOutcome {
                    value: json!({ "error": message }),
                    finish: Finish::Continue,
                });
            }
        }

        // Approved replay (TOOL-5 step 6): the head
        // approved row must be replayed first, with its
        // stored request, before any other call runs.
        if let Some(outcome) = self.apply_approved_replay(spec, &mut prepared) {
            return Ok(outcome);
        }

        // Read-only calls that need no decision write no row.
        if spec.access == ToolAccess::ReadOnly && !self.gate.needs_person(&ctx, &prepared, spec, &call.execution_id) {
            return self.run_handler_no_row(spec, call, prepared).await;
        }
        self.execute_with_row(spec, call, prepared).await
    }

    async fn run_handler(&self, spec: &ToolSpec, call: ToolCall) -> Result<ToolReply, ToolError> {
        let handler = Arc::clone(&spec.handler);
        let ctx = Arc::clone(&self.ctx);
        match tokio::spawn(async move { handler(ctx, call).await }).await {
            Ok(result) => result,
            Err(_) => Err(ToolError::Unknown),
        }
    }

    async fn run_handler_no_row(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
    ) -> Result<ToolOutcome, ToolError> {
        let args = prepared.args.clone();
        let mut call = call;
        call.args = prepared.args;
        match self.run_handler(spec, call).await {
            Ok(reply) => {
                self.taint_if(&prepared.name);
                self.note_finish(reply.finish);
                Ok(ToolOutcome { value: reply.value, finish: reply.finish })
            }
            Err(ToolError::Failed(message)) => {
                self.taint_if(&prepared.name);
                Ok(ToolOutcome { value: json!({ "error": message }), finish: Finish::Continue })
            }
            Err(ToolError::Refused { message, .. }) => {
                Ok(ToolOutcome { value: json!({ "error": message }), finish: Finish::Continue })
            }
            Err(ToolError::Unknown) | Err(ToolError::Storage) => {
                self.taint_if(&prepared.name);
                Ok(ToolOutcome {
                    value: uncertain_result(&prepared.name, &args),
                    finish: Finish::Continue,
                })
            }
            Err(error) => Err(error),
        }
    }

    async fn append_reconciled(&self, key: &str, kind: &str) {
        let result = async {
            let mut tx = self.ctx.begin_write().await?;
            sqlx::query(
                r#"WITH numbered AS (
                       UPDATE threads t
                       SET "nextEventSeq" = GREATEST(t."nextEventSeq",
                           COALESCE((SELECT MAX(e.seq) + 1 FROM events e WHERE e."threadId" = t.id), 0)) + 1
                       WHERE t.id = $1
                       RETURNING t."spaceId", t."nextEventSeq" - 1 AS seq
                   )
                   INSERT INTO events (id, "spaceId", "threadId", "botId", seq, type, payload, "runId")
                   SELECT 'evt_' || gen_random_uuid(), "spaceId", $1, $2, seq, 'effect.reconciled', $3, $4
                   FROM numbered"#,
            )
            .bind(&self.ctx.run.thread_id)
            .bind(&self.ctx.run.bot_id)
            .bind(json!({ "executionId": key, "kind": kind }))
            .bind(&self.ctx.run.run_id)
            .execute(&mut *tx)
            .await
            .map_err(|_| ToolError::Storage)?;
            tx.commit().await.map_err(|_| ToolError::Storage)?;
            Ok::<(), ToolError>(())
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(error = %error, key, "effect.reconciled event could not be appended");
        }
    }

    /// The stored answer for a finished row (completed,
    /// denied, uncertain): taint applies to replayed results.
    fn replay(&self, row: &EffectRow) -> ToolOutcome {
        match row.status() {
            Some(EffectStatus::Completed) => {
                self.taint_if(&row.kind.clone());
                ToolOutcome {
                    value: row.result.clone().unwrap_or_else(|| json!({ "duplicate": true })),
                    finish: Finish::Continue,
                }
            }
            Some(EffectStatus::Denied) => {
                let expired = row
                    .result
                    .as_ref()
                    .and_then(|result| result.get("expired"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                ToolOutcome {
                    value: if expired {
                        row.result.clone().unwrap_or_else(|| json!({ "error": DENIED_TEXT }))
                    } else {
                        json!({ "error": DENIED_TEXT })
                    },
                    finish: Finish::Continue,
                }
            }
            _ => {
                self.taint_if(&row.kind.clone());
                ToolOutcome {
                    value: row.result.clone().unwrap_or_else(|| uncertain_result(&row.kind, &row.request)),
                    finish: Finish::Continue,
                }
            }
        }
    }

    /// TOOL-5 step 6 replay enforcement; see
    /// `replay::apply_approved_replay`.
    fn apply_approved_replay(
        &self,
        spec: &ToolSpec,
        prepared: &mut PreparedCall,
    ) -> Option<ToolOutcome> {
        super::replay::apply_approved_replay(&self.ctx, spec, prepared)
    }

    async fn execute_with_row(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
    ) -> Result<ToolOutcome, ToolError> {
        let ctx = Arc::clone(&self.ctx);
        let Some((digest, base_key)) = effect_key(&ctx.run.run_id, &prepared.name, &prepared.args)
        else {
            return Err(ToolError::Failed(
                "Tool arguments are invalid: input: not a JSON value".to_owned(),
            ));
        };
        let occurrence = self.occurrences.next(&ctx.run.run_id, &prepared.name, &digest);
        let key = Occurrences::key_for(&base_key, occurrence);

        // Record: reuse an existing row of this run, else
        // insert `intended` under the lease check. The loser
        // of an insert race re-reads and takes the reuse path.
        // An approved replay claims its stored row by
        // the queue's key (TOOL-5 step 6).
        let lookup = |lookup_key: &str| {
            let pool = ctx.deps.pool.clone();
            let lookup_key = lookup_key.to_owned();
            async move {
                find_by_key(&pool, &lookup_key).await.map_err(|error| {
                    tracing::warn!(error = %error, "effect lookup failed");
                    ToolError::Storage
                })
            }
        };
        let mut row = match &prepared.approved_key {
            Some(approved_key) => lookup(approved_key).await?,
            None => None,
        };
        if row.is_none() {
            row = lookup(&key).await?;
        }
        let reused = row.is_some();
        if row.is_none() {
            let effect_id = format!(
                "effect_{}",
                rakazo_auth::generate_session_token().unwrap_or_default()
            );
            let mut tx = ctx.begin_write().await?;
            match record_in(
                &mut tx,
                &NewEffect {
                    id: &effect_id,
                    space_id: &ctx.run.space_id,
                    run_id: &ctx.run.run_id,
                    kind: &prepared.name,
                    idempotency_key: &key,
                    request: &prepared.effect_request,
                    batch_actions: None,
                },
            )
            .await
            {
                Ok(recorded) => {
                    tx.commit().await.map_err(|_| ToolError::Storage)?;
                    row = Some(recorded);
                }
                Err(error) => {
                    let _ = tx.rollback().await;
                    if matches!(&error, DbError::Sqlx(inner) if is_unique_violation(inner)) {
                        row = find_by_key(&ctx.deps.pool, &key).await.map_err(|error| {
                            tracing::warn!(error = %error, "effect re-read failed");
                            ToolError::Storage
                        })?;
                    } else {
                        tracing::warn!(error = %error, "effect record failed");
                        return Err(ToolError::Storage);
                    }
                }
            }
        }
        let row = row.ok_or(ToolError::Storage)?;
        if row.is_checkpoint() {
            return Err(ToolError::Failed("Unsupported tool effect kind".to_owned()));
        }
        if row.run_id != ctx.run.run_id || row.space_id != ctx.run.space_id {
            return Err(ToolError::Failed(
                "Stored tool execution does not belong to this run.".to_owned(),
            ));
        }
        let status = row.status().ok_or_else(|| {
            ToolError::Failed(format!("Stored tool execution has an unknown status: {}", row.status))
        })?;
        if reused {
            ctx.state.mark_effect_consumed(&row.id);
            self.append_reconciled(&key, &prepared.name).await;
        }

        match status {
            EffectStatus::Completed | EffectStatus::Denied | EffectStatus::Uncertain => {
                Ok(self.replay(&row))
            }
            EffectStatus::Executing => self.recover_or_settle(spec, call, prepared, &row).await,
            EffectStatus::Approved => {
                self.claim_approved(spec, call, prepared, &row).await
            }
            EffectStatus::Intended => self.decide_then_run(spec, call, prepared, &row).await,
        }
    }

    async fn decide_then_run(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
    ) -> Result<ToolOutcome, ToolError> {
        let reviewed = match self
            .gate
            .decide(Arc::clone(&self.ctx), &prepared, Some(row), &call.execution_id)
            .await
        {
            Decision::Run { reviewed } => reviewed,
            Decision::Paused => {
                self.note_finish(Finish::Pause);
                let value = rakazo_adapters::tools_executor::approval_paused_result(
                    &prepared.name,
                    &call.execution_id,
                    &row.idempotency_key,
                );
                return Ok(ToolOutcome { value, finish: Finish::Pause });
            }
            Decision::Refuse { code, message } => {
                let refused = if code == "approval_unavailable" {
                    json!({ "refused": "unavailable" })
                } else if code == "action_denied_repeat" {
                    json!({ "refused": "repeat" })
                } else {
                    json!({ "refused": code })
                };
                let mut tx = self.ctx.begin_write().await?;
                let _ = decide_in(&mut tx, &row.id, EffectStatus::Denied, Some(&refused)).await;
                let _ = tx.commit().await;
                self.audit(&prepared.name, AuditOutcome::Denied, Some(&row.id), false, Some(code)).await;
                return Ok(ToolOutcome { value: json!({ "error": message }), finish: Finish::Continue });
            }
        };
        self.claim(spec, call, prepared, row, EffectStatus::Intended, reviewed).await
    }

    async fn claim_approved(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
    ) -> Result<ToolOutcome, ToolError> {
        self.claim_reviewed(spec, call, prepared, row, EffectStatus::Approved, false).await
    }

    async fn claim(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
        from: EffectStatus,
        reviewed: bool,
    ) -> Result<ToolOutcome, ToolError> {
        self.claim_reviewed(spec, call, prepared, row, from, reviewed).await
    }

    async fn claim_reviewed(
        &self,
        spec: &ToolSpec,
        mut call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
        from: EffectStatus,
        reviewed: bool,
    ) -> Result<ToolOutcome, ToolError> {
        let mut tx = self.ctx.begin_write().await?;
        let claimed = claim_in(&mut tx, &row.id, from, EffectStatus::Executing)
            .await
            .map_err(|error| {
                tracing::warn!(error = %error, "effect claim failed");
                ToolError::Storage
            })?;
        if !claimed {
            let _ = tx.rollback().await;
            // Lost the race: read the winner's row once.
            let fresh = find_by_key(&self.ctx.deps.pool, &row.idempotency_key)
                .await
                .map_err(|_| ToolError::Storage)?;
            return match fresh {
                Some(fresh) if matches!(fresh.status(), Some(EffectStatus::Completed | EffectStatus::Denied | EffectStatus::Uncertain)) => {
                    Ok(self.replay(&fresh))
                }
                _ => Err(ToolError::Failed(
                    "The stored tool execution changed; try again.".to_owned(),
                )),
            };
        }
        tx.commit().await.map_err(|_| ToolError::Storage)?;
        call.effect_id = Some(row.id.clone());
        call.effect_key = row.idempotency_key.clone();
        call.previously_started = from == EffectStatus::Approved;
        self.run_claimed(spec, call, prepared, row, reviewed).await
    }

    async fn recover_or_settle(
        &self,
        spec: &ToolSpec,
        call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
    ) -> Result<ToolOutcome, ToolError> {
        if let Some(recover) = &spec.recover {
            let mut call = call;
            call.effect_id = Some(row.id.clone());
            call.effect_key = row.idempotency_key.clone();
            call.previously_started = true;
            if let Ok(Some(reply)) = recover(Arc::clone(&self.ctx), call).await {
                let stored = reply.stored.clone().unwrap_or_else(|| reply.value.clone());
                let mut tx = self.ctx.begin_write().await?;
                let settled = complete_in(&mut tx, &row.id, EffectStatus::Executing, &stored)
                    .await
                    .unwrap_or(false);
                let _ = tx.commit().await;
                if settled {
                    self.taint_if(&prepared.name);
                    self.audit(&prepared.name, AuditOutcome::Success, Some(&row.id), false, None).await;
                    self.note_finish(reply.finish);
                    return Ok(ToolOutcome { value: reply.value, finish: reply.finish });
                }
            }
        }
        // No recovery: settle as uncertain, never replay.
        let result = uncertain_result(&prepared.name, &prepared.args);
        let mut tx = self.ctx.begin_write().await?;
        let _ = settle_uncertain(&mut tx, &row.id, &result).await;
        let _ = tx.commit().await;
        self.taint_if(&prepared.name);
        self.audit(&prepared.name, AuditOutcome::Failure, Some(&row.id), false, Some("uncertain")).await;
        Ok(ToolOutcome { value: result, finish: Finish::Continue })
    }

    async fn run_claimed(
        &self,
        spec: &ToolSpec,
        mut call: ToolCall,
        prepared: PreparedCall,
        row: &EffectRow,
        reviewed: bool,
    ) -> Result<ToolOutcome, ToolError> {
        call.args = prepared.args.clone();
        let auto_approved = !reviewed;
        match self.run_handler(spec, call).await {
            Ok(reply) => {
                self.taint_if(&prepared.name);
                self.note_finish(reply.finish);
                if !reply.store_effect {
                    self.audit(&prepared.name, AuditOutcome::Success, Some(&row.id), auto_approved, None).await;
                    return Ok(ToolOutcome { value: reply.value, finish: reply.finish });
                }
                let stored = reply.stored.clone().unwrap_or_else(|| reply.value.clone());
                if self.store_completed(&row.id, &stored).await {
                    self.audit(&prepared.name, AuditOutcome::Success, Some(&row.id), auto_approved, None).await;
                    Ok(ToolOutcome { value: reply.value, finish: reply.finish })
                } else {
                    Ok(ToolOutcome {
                        value: uncertain_result(&prepared.name, &prepared.args),
                        finish: Finish::Continue,
                    })
                }
            }
            Err(ToolError::Failed(message)) => {
                self.taint_if(&prepared.name);
                let stored = json!({ "error": message });
                let _ = self.store_completed(&row.id, &stored).await;
                self.audit(&prepared.name, AuditOutcome::Failure, Some(&row.id), auto_approved, None).await;
                Ok(ToolOutcome { value: stored, finish: Finish::Continue })
            }
            Err(ToolError::Refused { message, code }) => {
                // A handler refusal after the claim ran far
                // enough to be stored as a failed call.
                self.taint_if(&prepared.name);
                let stored = json!({ "error": message });
                let _ = self.store_completed(&row.id, &stored).await;
                self.audit(&prepared.name, AuditOutcome::Failure, Some(&row.id), auto_approved, Some(code)).await;
                Ok(ToolOutcome { value: stored, finish: Finish::Continue })
            }
            Err(ToolError::Unknown) | Err(ToolError::Storage) => {
                let result = uncertain_result(&prepared.name, &prepared.args);
                let mut tx = self.ctx.begin_write().await?;
                let _ = settle_uncertain(&mut tx, &row.id, &result).await;
                let _ = tx.commit().await;
                self.taint_if(&prepared.name);
                self.audit(&prepared.name, AuditOutcome::Failure, Some(&row.id), auto_approved, Some("uncertain")).await;
                Ok(ToolOutcome { value: result, finish: Finish::Continue })
            }
            Err(error) => Err(error),
        }
    }

    /// Store `completed` from `executing`; if a handler
    /// already completed its own row in its transaction,
    /// that completion stands.
    async fn store_completed(&self, effect_id: &str, value: &Value) -> bool {
        let mut tx = match self.ctx.begin_write().await {
            Ok(tx) => tx,
            Err(_) => return false,
        };
        let stored = complete_in(&mut tx, effect_id, EffectStatus::Executing, value)
            .await
            .unwrap_or(false);
        let _ = tx.commit().await;
        if stored {
            return true;
        }
        match find_by_id(&self.ctx.deps.pool, effect_id).await {
            Ok(Some(row)) => row.status() == Some(EffectStatus::Completed),
            _ => false,
        }
    }
}



impl RunToolExecutor {
    pub fn catalog(&self) -> Vec<rakazo_adapters::agent_runtime::ConnectorTool> {
        self.registry.catalog()
    }

    pub fn unavailable_reasons(&self) -> std::collections::HashMap<String, String> {
        self.registry.unavailable_reasons.clone()
    }
}

/// Build the per-run executor for a canonical Postgres run
/// (TOOL-1 dispatch wiring): registry first, then the
/// context's offered set from it.
pub async fn build_pg_executor(
    pool: sqlx::PgPool,
    scope: &RunToolScope,
    ring: Option<Arc<ContentKeyRing>>,
    signal: rakazo_adapters::types::AbortSignal,
    computers: Option<Arc<dyn rakazo_adapters::paired_computer::UserDeviceGateway>>,
    user_cloud_agents: Option<Arc<dyn rakazo_adapters::cloud_agents::UserCloudAgents>>, phone_calls: Option<Arc<rakazo_db::phone_call_service::PhoneCallService>>,
) -> Result<Arc<RunToolExecutor>, String> {
    let deps = ToolDeps::from_pool(pool, ring).with_computers(computers).with_user_cloud_agents(user_cloud_agents).with_phone_calls(phone_calls);
    let mut registrar = ToolRegistrar::default();
    register_areas(&mut registrar, &deps);
    let ctx = Arc::new(RunToolContext::new(deps, scope.clone(), signal, BTreeSet::new()));
    let registry = Registry::build(registrar, Arc::clone(&ctx)).await?;
    ctx.set_offered(registry.offered.clone());
    let approved = rakazo_db::external_effects::approved_for_run(
        &ctx.deps.pool,
        &scope.run.run_id,
    )
    .await
    .map_err(|error| format!("approved effects load failed: {error}"))?;
    ctx.set_approved_replays(super::replay::ApprovedReplays::new(
        approved
            .into_iter()
            .map(|effect| super::replay::ApprovedReplay {
                kind: effect.kind,
                request: effect.request,
                idempotency_key: effect.idempotency_key,
            })
            .collect(),
    ));
    Ok(Arc::new(RunToolExecutor::new(
        ctx,
        Arc::new(registry),
        Arc::new(Occurrences::new()),
        // TOOL-5 step 8: the person gate is installed
        // for canonical PG runs. No reviewer yet
        // (TOOL-7): Judge asks, as in TS without one.
        Arc::new(super::gate::decide::PersonGate::new(None)),
    )))
}
