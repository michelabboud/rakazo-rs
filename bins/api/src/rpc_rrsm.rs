//! Wave 7 RRSM procedures: runs, routines, skills (+ agentSkills catalog)
//! and models catalog/credentials.
//! TS sources: apps/api/src/routes/content.ts (`runs.list` over
//! `listSpaceRuns` in threads/runs.ts), routes/routines.ts (routines CRUD,
//! history via routines/routine-runs.ts, stopRun/testRun), routes/memory.ts
//! (`skills.*` taught skills, `agentSkills.*` catalog) and routes/models.ts
//! (`models.list`/`forRole` catalog, `models.credentials`), all against the
//! oRPC contracts in packages/contracts/src/{runs,routines,skills,models}.
//!
//! Wire shapes are the `rakazo-contracts` structs serialized to JSON; this
//! module never hand-builds procedure payloads (the oRPC `{json}` envelope
//! and the typed `{code,message,status}` error envelope mirror rpc.rs).
//!
//! TS surface notes: the contracts define only `runs.list`; `runs.get`,
//! `runs.history` and `runs.cancel` here are Wave-7 additions over the
//! contracts `Run` / `RoutineHistory` shapes so clients can complete the
//! get/list/history/cancel loop offline. Routines pause/resume are the TS
//! `routines.update(active)` toggles exposed as named procedures.
//!
//! Store: module-scoped in-memory [`RrsmStore`] seeded with the rpc.rs
//! fixtures (TODO(wave-8+): swap for the Postgres-backed stores + actor
//! resolution; scheduling, watch checks and model-probe side effects are
//! worker/adapters concerns and stay out of these handlers).
//!
//! Wiring: [`router`] registers one static `/rpc/<domain>/<procedure>`
//! route per procedure; matchit prefers those static segments over the
//! generic `/rpc/{domain}/{procedure}` route in rpc.rs, which keeps
//! serving `bots.list`, unknown-procedure 404s and sibling domains.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Extension, Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{MethodRouter, post},
};
use rakazo_contracts::{
    ids::{Actor, Id, IsoDate, RunStatus},
    models::{ForRoleInput, ModelCatalogEntry, ModelCredential},
    routines::{
        RoutineEmailSenders, CreateRoutineInput, ListForMentionsInput, ListForMentionsOutput, OkOutput,
        ROUTINE_MENTION_BATCH_MAX, ROUTINE_TRIGGER_REQUIRED, Routine, RoutineHistory,
        RoutineHistoryInput, RoutineRun, RoutineRunCursor, RoutineWatch, RoutineWatchKind,
        RoutinesListInput, StopRunInput, TestRunInput, TestRunOutput, UpdateRoutineInput,
    },
    runs::{
        ROUTINE_HISTORY_PAGE_SIZE, Run, RunActivityRow, RunTrigger, RunsListFilter, RunsListInput,
        RunsListOutput,
    },
    skills::{
        AgentSkill, AgentSkillCatalogEntry, AgentSkillSource, BotIdInput, GetAgentSkillInput,
        SkillIdInput, SkillPlaybook, SpaceAvailability, TaughtSkill, TaughtSkillStatus,
        TeachRecording,
    },
};
use rakazo_core::routines::watch::watch_paths_refusal;
use rakazo_core::routines::{is_one_shot_routine_cron, next_cron_date_with_offset};
use rakazo_db::{
    RoutinePatch, RoutineRecord, RoutineRepository, next_run_at_ms, test_run_nonce, zone_offset_ms,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::rpc::{ClientErrorKind, RpcError, client_error_status};
use crate::{
    auth_guard::ActorContext,
    conversation_scope::{lock_membership, space_member_sql, thread_history_sql},
    routine_conversations::{self, INBOUND_ROUTINE_CREATOR_REQUIRED, routine_visible_sql},
    store::InMemoryStore,
    store_pg::{PgStore, PgStoreError},
};

mod memory_scope;
use memory_scope::{Audience, MemoryRoutine, Viewer};

const SEED_TIME: &str = "2026-12-11T00:00:00.000Z";

fn now_string() -> String {
    chrono::Utc::now()
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn id(value: &str) -> Id {
    Id::new(value.to_owned()).expect("seed id is non-empty without NUL")
}

fn iso(value: &str) -> IsoDate {
    IsoDate::new(value.to_owned()).expect("seed timestamp is RFC3339 with offset")
}

/// One stored run: the contracts `Run` (get/cancel surface) plus its
/// activity row (list surface), kept in sync on status transitions.
#[derive(Clone)]
struct RunRecord {
    run: Run,
    activity: RunActivityRow,
    late_since: Option<String>,
    message_id: Option<String>,
    audience: Audience,
}

impl RunRecord {
    fn visible(&self, viewer: Viewer<'_>) -> bool {
        self.audience.visible(viewer, &id(&self.run.bot_id))
    }
}

#[derive(Default)]
struct Inner {
    runs: Vec<RunRecord>,
    routines: Vec<MemoryRoutine>,
    agent_skills: Vec<AgentSkill>,
    taught_skills: Vec<TaughtSkill>,
    model_catalog: Vec<ModelCatalogEntry>,
    model_credentials: Vec<ModelCredential>,
    test_run_nonces: HashMap<(Id, Option<String>, String), String>,
    next_routine: u64,
    next_run: u64,
}

/// RRSM store: in-memory fixtures, plus (H7 slice 1) an optional Postgres
/// routine repository. When `pg` is set, the `routines.*` procedures run
/// against it under the signed-in actor; runs/skills/models stay in memory.
pub struct RrsmStore {
    inner: Mutex<Inner>,
    pg: Option<(RoutineRepository, Arc<PgStore>)>,
    memory: Arc<InMemoryStore>,
}

impl Default for RrsmStore {
    fn default() -> Self {
        Self::new_seeded()
    }
}

impl RrsmStore {
    pub fn new_seeded() -> Self {
        let inner = Inner {
            runs: seed_runs(),
            routines: seed_routines()
                .into_iter()
                .map(|data| MemoryRoutine {
                    data,
                    audience: Audience::Fixture,
                })
                .collect(),
            agent_skills: seed_agent_skills(),
            taught_skills: seed_taught_skills(),
            model_catalog: seed_model_catalog(),
            model_credentials: seed_model_credentials(),
            ..Default::default()
        };
        Self {
            inner: Mutex::new(inner),
            pg: None,
            memory: Arc::new(InMemoryStore::new()),
        }
    }

    /// Attach the durable routine and conversation stores.
    pub fn with_pg(mut self, repo: RoutineRepository, chats: Arc<PgStore>) -> Self {
        self.pg = Some((repo, chats));
        self
    }

    pub(crate) fn with_memory(mut self, memory: Arc<InMemoryStore>) -> Self {
        self.memory = memory;
        self
    }

    pub fn has_pg(&self) -> bool {
        self.pg.is_some()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Dispatch one procedure. Returns `Err` with the typed RPC codes the
    /// TS handlers raise: BAD_REQUEST (400) for contract/validation
    /// failures, NOT_FOUND (404) for unknown procedures and entities,
    /// CONFLICT (409) for impossible run transitions.
    pub fn dispatch(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        self.dispatch_as(domain, procedure, input, None)
    }

    fn dispatch_as(
        &self,
        domain: &str,
        procedure: &str,
        input: &Value,
        actor: Option<&Actor>,
    ) -> Result<Value, RpcError> {
        let viewer = match actor {
            Some(actor) if !self.has_pg() => Viewer::Member(&self.memory, actor),
            _ => Viewer::Fixture,
        };
        match (domain, procedure) {
            ("runs", "list") => self.runs_list(viewer, input),
            ("runs", "get") => self.runs_get(viewer, input),
            ("runs", "history") => self.routine_history(viewer, input),
            ("runs", "cancel") => self.runs_cancel(viewer, input),
            ("routines", "list") => self.routines_list(viewer, input),
            ("routines", "listForMentions") => self.routines_list_for_mentions(viewer, input),
            ("routines", "create") => self.routines_create(viewer, input),
            ("routines", "update") => self.routines_update(viewer, input),
            ("routines", "remove") => self.routines_remove(viewer, input),
            ("routines", "pause") => self.routines_set_active(viewer, input, false),
            ("routines", "resume") => self.routines_set_active(viewer, input, true),
            ("routines", "history") => self.routine_history(viewer, input),
            ("routines", "stopRun") => self.routines_stop_run(viewer, input),
            ("routines", "testRun") => self.routines_test_run(viewer, input),
            ("skills", "list") => self.skills_list(input),
            ("skills", "get") => self.skills_get(input),
            ("agentSkills", "list") => self.agent_skills_list(),
            ("agentSkills", "get") => self.agent_skills_get(input),
            ("models", "list") => self.models_list(),
            ("models", "forRole") => self.models_for_role(input),
            ("models", "credentials") => self.models_credentials(),
            _ => Err(RpcError::not_found(&format!("{domain}/{procedure}"))),
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RunIdInput {
    run_id: Id,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RoutineIdInput {
    routine_id: Id,
}

fn parse<T>(input: &Value) -> Result<T, RpcError>
where
    T: serde::de::DeserializeOwned,
{
    serde_json::from_value(input.clone())
        .map_err(|_| RpcError::bad_request(crate::rpc::VALIDATION_FAILED_MESSAGE))
}

fn entity_not_found(procedure: &str, kind: &str, entity_id: &str) -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: format!("{procedure}: {kind} {entity_id} not found"),
        status: client_error_status(ClientErrorKind::NotFound),
    }
}

fn conflict(message: impl Into<String>) -> RpcError {
    RpcError {
        code: "CONFLICT",
        message: message.into(),
        status: client_error_status(ClientErrorKind::Conflict),
    }
}

fn to_value<T: serde::Serialize>(value: &T) -> Value {
    serde_json::to_value(value).expect("contracts types serialize")
}

fn is_terminal(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Completed | RunStatus::Failed | RunStatus::Cancelled
    )
}

fn is_active(status: RunStatus) -> bool {
    matches!(
        status,
        RunStatus::Queued
            | RunStatus::Leased
            | RunStatus::Running
            | RunStatus::WaitingInput
            | RunStatus::WaitingTakeover
    )
}

fn bot_name(bot_id: &str) -> String {
    match bot_id {
        "bot_fixture_chief" => "Chief".to_owned(),
        "bot_fixture_helper" => "Helper".to_owned(),
        other => other.to_owned(),
    }
}

impl RrsmStore {
    fn runs_list(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RunsListInput = parse(input)?;
        // TS `listSpaceRuns`: "active" shows ACTIVE_RUN_STATUSES, "recent"
        // shows terminal runs; a status outside the section reads empty.
        let in_section = |status: RunStatus| match parsed.filter {
            RunsListFilter::Active => is_active(status),
            RunsListFilter::Recent => is_terminal(status),
        };
        if let Some(status) = parsed.status
            && !in_section(status)
        {
            return Ok(to_value(&RunsListOutput { runs: Vec::new() }));
        }
        let inner = self.lock();
        let mut runs: Vec<RunActivityRow> = inner
            .runs
            .iter()
            .filter(|record| record.visible(viewer))
            .map(|record| record.activity.clone())
            .filter(|run| in_section(run.status))
            .filter(|run| parsed.status.is_none_or(|status| status == run.status))
            .filter(|run| match &parsed.chats {
                None => true,
                Some(chats) => match &run.group_id {
                    Some(group_id) => chats.groups.iter().any(|g| g == group_id),
                    None => chats.bots.iter().any(|b| b == &run.bot_id),
                },
            })
            .collect();
        runs.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| b.run_id.cmp(&a.run_id))
        });
        Ok(to_value(&RunsListOutput { runs }))
    }

    fn runs_get(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RunIdInput = parse(input)?;
        let inner = self.lock();
        let record = inner
            .runs
            .iter()
            .find(|record| record.run.id == parsed.run_id.as_str() && record.visible(viewer))
            .ok_or_else(|| entity_not_found("runs.get", "run", parsed.run_id.as_str()))?;
        Ok(to_value(&record.run))
    }

    fn runs_cancel(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RunIdInput = parse(input)?;
        let mut inner = self.lock();
        let record = inner
            .runs
            .iter_mut()
            .find(|record| record.run.id == parsed.run_id.as_str())
            .ok_or_else(|| entity_not_found("runs.cancel", "run", parsed.run_id.as_str()))?;
        let bot_id = id(&record.run.bot_id);
        record
            .audience
            .with_visible_bot(viewer, &bot_id, false, |_| match record.run.status {
                RunStatus::Cancelled => Ok(to_value(&OkOutput { ok: true })),
                RunStatus::Completed | RunStatus::Failed => Err(conflict(format!(
                    "runs.cancel: run {} already finished with status {:?}",
                    parsed.run_id, record.run.status
                ))),
                _ => {
                    let now = now_string();
                    record.run.status = RunStatus::Cancelled;
                    record.run.completed_at = Some(now.clone());
                    record.activity.status = RunStatus::Cancelled;
                    record.activity.updated_at = now;
                    Ok(to_value(&OkOutput { ok: true }))
                }
            })
    }
}

const ROUTINE_OWNER_REQUIRED: &str = "Only the routine's owner can change it.";

fn changes_routine_configuration(input: &UpdateRoutineInput) -> bool {
    // Match all fields so new edit options must choose an authorization rule.
    !matches!(
        input,
        UpdateRoutineInput {
            routine_id: _,
            active: _,
            name: None,
            prompt: None,
            crons: None,
            timezone: None,
            notify: None,
            in_chat: None,
            remember_items: None,
            use_computer: None,
            webhook_enabled: None,
            github_enabled: None,
            message_provider: None,
            email_senders: None,
            event_filters: None,
            model_provider: None,
            model_id: None,
            thinking_level: None,
            run_at: None,
            watch: None,
            ends_at: None,
        }
    )
}

fn adds_inbound_trigger(input: &UpdateRoutineInput, current: &Routine) -> bool {
    (input.webhook_enabled == Some(true) && !current.webhook_enabled)
        || (input.github_enabled == Some(true) && !current.github_enabled)
        || input
            .email_senders
            .flatten()
            .is_some_and(|value| Some(value) != current.email_senders)
}

fn has_any_trigger(
    crons: &[String],
    webhook_enabled: bool,
    github_enabled: bool,
    message_provider: Option<&str>,
    email_senders: Option<rakazo_contracts::routines::RoutineEmailSenders>,
    watch: &Option<rakazo_contracts::routines::RoutineWatch>,
) -> bool {
    !crons.is_empty()
        || webhook_enabled
        || github_enabled
        || message_provider.is_some()
        || email_senders.is_some()
        || watch.is_some()
}

fn apply_nullable<T>(current: &mut Option<T>, update: &Option<Option<T>>)
where
    T: Clone,
{
    if let Some(value) = update {
        *current = value.clone();
    }
}

fn merged_nullable<T: Clone>(current: &Option<T>, update: &Option<Option<T>>) -> Option<T> {
    match update {
        Some(value) => value.clone(),
        None => current.clone(),
    }
}

impl RrsmStore {
    fn with_active_runs(&self, viewer: Viewer<'_>, inner: &Inner, routine: &Routine) -> Routine {
        let mut view = routine.clone();
        view.active_run_id = inner
            .runs
            .iter()
            .filter(|record| {
                record.run.routine_id.as_deref() == Some(routine.id.as_str())
                    && is_active(record.run.status)
                    && record.visible(viewer)
            })
            .max_by(|a, b| {
                a.run
                    .created_at
                    .cmp(&b.run.created_at)
                    .then_with(|| a.run.id.cmp(&b.run.id))
            })
            .map(|record| id(&record.run.id));
        view
    }

    fn routines_list(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RoutinesListInput = parse(input)?;
        let inner = self.lock();
        let routines: Vec<Routine> = inner
            .routines
            .iter()
            .filter(|routine| routine.data.bot_id == parsed.bot_id && routine.visible(viewer))
            .map(|routine| &routine.data)
            .map(|routine| {
                if parsed.include_active_runs == Some(true) {
                    self.with_active_runs(viewer, &inner, routine)
                } else {
                    routine.clone()
                }
            })
            .collect();
        Ok(to_value(&routines))
    }

    fn routines_list_for_mentions(
        &self,
        viewer: Viewer<'_>,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: ListForMentionsInput = parse(input)?;
        if parsed.bot_ids.is_empty() || parsed.bot_ids.len() > ROUTINE_MENTION_BATCH_MAX {
            return Err(RpcError::bad_request(format!(
                "routines.listForMentions: botIds must hold 1..={ROUTINE_MENTION_BATCH_MAX} ids"
            )));
        }
        let inner = self.lock();
        let out: Vec<ListForMentionsOutput> = parsed
            .bot_ids
            .iter()
            .map(|bot_id| ListForMentionsOutput {
                bot_id: bot_id.clone(),
                routines: inner
                    .routines
                    .iter()
                    .filter(|routine| &routine.data.bot_id == bot_id && routine.visible(viewer))
                    .map(|routine| routine.data.clone())
                    .collect(),
            })
            .collect();
        Ok(to_value(&out))
    }

    fn routines_create(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: CreateRoutineInput = parse(input)?;
        if parsed.name.trim().is_empty() {
            return Err(RpcError::bad_request(
                "routines.create: name must not be empty",
            ));
        }
        if parsed.prompt.trim().is_empty() {
            return Err(RpcError::bad_request(
                "routines.create: prompt must not be empty",
            ));
        }
        if !has_any_trigger(
            &parsed.crons,
            parsed.webhook_enabled,
            parsed.github_enabled,
            parsed.message_provider.as_deref(),
            parsed.email_senders,
            &parsed.watch,
        ) {
            return Err(RpcError::bad_request(ROUTINE_TRIGGER_REQUIRED));
        }
        if parsed.model_provider.is_some() != parsed.model_id.is_some() {
            return Err(RpcError::bad_request(
                "routines.create: Model provider and model id must both be set or both cleared",
            ));
        }
        if parsed.thinking_level.is_some() && parsed.model_id.is_none() {
            return Err(RpcError::bad_request(
                "routines.create: Pick a model for this routine first",
            ));
        }
        let mut inner = self.lock();
        let bot_id = parsed.bot_id.clone();
        viewer.with_bot(&bot_id, false, |bot| {
            if (parsed.webhook_enabled || parsed.github_enabled || parsed.email_senders.is_some())
                && bot.is_some_and(|bot| bot.owner_id.as_deref() != viewer.user_id())
            {
                return Err(RpcError::forbidden(INBOUND_ROUTINE_CREATOR_REQUIRED));
            }
            let audience = Audience::for_new_routine(viewer, bot);
            inner.next_routine += 1;
            let routine = Routine {
                id: id(&format!("routine_rrsm_{}", inner.next_routine)),
                bot_id: parsed.bot_id.clone(),
                name: parsed.name,
                prompt: parsed.prompt,
                crons: parsed.crons,
                timezone: parsed.timezone,
                active: parsed.active,
                active_run_id: None,
                notify: parsed.notify,
                in_chat: parsed.in_chat,
                remember_items: parsed.remember_items,
                webhook_enabled: parsed.webhook_enabled,
                github_enabled: parsed.github_enabled,
                message_provider: parsed.message_provider,
                email_senders: parsed.email_senders,
                event_filters: parsed.event_filters,
                model_provider: parsed.model_provider,
                model_id: parsed.model_id,
                thinking_level: parsed.thinking_level,
                watch: parsed.watch,
                watch_state: None,
                last_run_at: None,
                // TODO(wave-8+): next-run computation lives in the worker engine.
                next_run_at: None,
                ends_at: parsed.ends_at.map(|date| date.as_str().to_owned()),
                schedule_delayed: None,
                created_at: now_string(),
                editable: None,
                can_use_inbound_triggers: None,
                runs_as: None,
                use_computer: None,
            };
            inner.routines.push(MemoryRoutine {
                data: routine.clone(),
                audience,
            });
            Ok(to_value(&routine))
        })
    }

    fn routines_update(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: UpdateRoutineInput = parse(input)?;
        let mut inner = self.lock();
        let stored = inner
            .routines
            .iter_mut()
            .find(|stored| stored.data.id == parsed.routine_id)
            .ok_or_else(routine_not_found)?;
        let bot_id = stored.data.bot_id.clone();
        stored.audience.with_visible_bot(viewer, &bot_id, false, |bot| {
            if changes_routine_configuration(&parsed) && !stored.audience.owned_by(viewer) {
                return Err(RpcError::forbidden(ROUTINE_OWNER_REQUIRED));
            }
            if adds_inbound_trigger(&parsed, &stored.data)
                && bot.is_some_and(|bot| bot.owner_id.as_deref() != viewer.user_id())
            {
                return Err(RpcError::forbidden(INBOUND_ROUTINE_CREATOR_REQUIRED));
            }
            if parsed
                .name
                .as_deref()
                .is_some_and(|name| name.trim().is_empty())
            {
                return Err(RpcError::bad_request(
                    "routines.update: name must not be empty",
                ));
            }
            if parsed
                .prompt
                .as_deref()
                .is_some_and(|p| p.trim().is_empty())
            {
                return Err(RpcError::bad_request(
                    "routines.update: prompt must not be empty",
                ));
            }
            // Validate the merged view before mutating, so a refused update
            // leaves the stored routine untouched.
            let current = &stored.data;
            let eff_provider = merged_nullable(&current.model_provider, &parsed.model_provider);
            let eff_model = merged_nullable(&current.model_id, &parsed.model_id);
            if eff_provider.is_some() != eff_model.is_some() {
                return Err(RpcError::bad_request(
                    "routines.update: Model provider and model id must both be set or both cleared",
                ));
            }
            // A thinking level belongs to a model (TS update handler).
            let model_touched = parsed.model_provider.is_some()
                || parsed.model_id.is_some()
                || parsed.thinking_level.is_some();
            if parsed.thinking_level.is_some() && eff_model.is_none() {
                return Err(RpcError::bad_request(
                    "routines.update: Pick a model for this routine first",
                ));
            }
            let eff_crons = parsed
                .crons
                .clone()
                .unwrap_or_else(|| current.crons.clone());
            let eff_watch = merged_nullable(&current.watch, &parsed.watch);
            if !has_any_trigger(
                &eff_crons,
                parsed.webhook_enabled.unwrap_or(current.webhook_enabled),
                parsed.github_enabled.unwrap_or(current.github_enabled),
                merged_nullable(&current.message_provider, &parsed.message_provider)
                    .as_deref()
                    .map(str::to_owned)
                    .as_deref(),
                merged_nullable(&current.email_senders, &parsed.email_senders),
                &eff_watch,
            ) {
                return Err(RpcError::bad_request(ROUTINE_TRIGGER_REQUIRED));
            }
            if eff_watch.is_some() && !eff_crons.is_empty() {
                return Err(RpcError::bad_request(
                    "routines.update: A change trigger checks on its own interval; remove the schedule",
                ));
            }
            let routine = &mut stored.data;
            if let Some(name) = &parsed.name {
                routine.name = name.clone();
            }
            if let Some(prompt) = &parsed.prompt {
                routine.prompt = prompt.clone();
            }
            if let Some(crons) = &parsed.crons {
                routine.crons = crons.clone();
            }
            if let Some(timezone) = &parsed.timezone {
                routine.timezone = timezone.clone();
            }
            if let Some(active) = parsed.active {
                routine.active = active;
            }
            if let Some(notify) = parsed.notify {
                routine.notify = notify;
            }
            if let Some(in_chat) = parsed.in_chat {
                routine.in_chat = in_chat;
            }
            if parsed.remember_items.is_some() {
                routine.remember_items = parsed.remember_items;
            }
            if let Some(use_computer) = parsed.use_computer {
                routine.use_computer = Some(use_computer);
            }
            if let Some(webhook_enabled) = parsed.webhook_enabled {
                routine.webhook_enabled = webhook_enabled;
            }
            if let Some(github_enabled) = parsed.github_enabled {
                routine.github_enabled = github_enabled;
            }
            apply_nullable(&mut routine.message_provider, &parsed.message_provider);
            apply_nullable(&mut routine.email_senders, &parsed.email_senders);
            if let Some(event_filters) = &parsed.event_filters {
                routine.event_filters = event_filters.clone();
            }
            apply_nullable(&mut routine.model_provider, &parsed.model_provider);
            apply_nullable(&mut routine.model_id, &parsed.model_id);
            if parsed.thinking_level.is_some() {
                apply_nullable(&mut routine.thinking_level, &parsed.thinking_level);
            } else if model_touched {
                routine.thinking_level = None;
            }
            let watch_touched = parsed.watch.is_some();
            if watch_touched {
                apply_nullable(&mut routine.watch, &parsed.watch);
                routine.watch_state = None;
            }
            apply_nullable(
                &mut routine.ends_at,
                &parsed
                    .ends_at
                    .as_ref()
                    .map(|ends| ends.as_ref().map(|date| date.as_str().to_owned())),
            );
            if let Some(run_at) = &parsed.run_at {
                routine.next_run_at = Some(run_at.as_str().to_owned());
            }
            Ok(to_value(routine))
        })
    }

    fn routines_remove(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RoutineIdInput = parse(input)?;
        let mut inner = self.lock();
        let position = inner
            .routines
            .iter()
            .position(|routine| routine.data.id == parsed.routine_id)
            .ok_or_else(routine_not_found)?;
        let audience = inner.routines[position].audience.clone();
        let bot_id = inner.routines[position].data.bot_id.clone();
        audience.with_visible_bot(viewer, &bot_id, true, |_| {
            inner.routines.remove(position);
            Ok(to_value(&OkOutput { ok: true }))
        })
    }

    fn routines_set_active(
        &self,
        viewer: Viewer<'_>,
        input: &Value,
        active: bool,
    ) -> Result<Value, RpcError> {
        let parsed: RoutineIdInput = parse(input)?;
        let mut inner = self.lock();
        let stored = inner
            .routines
            .iter_mut()
            .find(|stored| stored.data.id == parsed.routine_id)
            .ok_or_else(routine_not_found)?;
        let bot_id = stored.data.bot_id.clone();
        stored
            .audience
            .with_visible_bot(viewer, &bot_id, false, |_| {
                stored.data.active = active;
                if !active {
                    stored.data.next_run_at = None;
                }
                Ok(to_value(&stored.data))
            })
    }

    fn routine_history(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: RoutineHistoryInput = parse(input)?;
        let limit = parsed.limit.unwrap_or(ROUTINE_HISTORY_PAGE_SIZE as i64);
        if !(1..=ROUTINE_HISTORY_PAGE_SIZE as i64).contains(&limit) {
            return Err(RpcError::bad_request(format!(
                "routines.history: limit must be between 1 and {ROUTINE_HISTORY_PAGE_SIZE}"
            )));
        }
        let inner = self.lock();
        if !inner
            .routines
            .iter()
            .any(|routine| routine.data.id == parsed.routine_id && routine.visible(viewer))
        {
            return Err(entity_not_found(
                "routines.history",
                "routine",
                parsed.routine_id.as_str(),
            ));
        }
        // TS `listRoutineRuns`: createdAt desc, id desc; cursor is exclusive.
        let mut rows: Vec<&RunRecord> = inner
            .runs
            .iter()
            .filter(|record| {
                record.run.routine_id.as_deref() == Some(parsed.routine_id.as_str())
                    && record.visible(viewer)
            })
            .filter(|record| match &parsed.before {
                None => true,
                Some(before) => {
                    record.run.created_at.as_str() < before.created_at.as_str()
                        || (record.run.created_at.as_str() == before.created_at.as_str()
                            && record.run.id.as_str() < before.id.as_str())
                }
            })
            .collect();
        rows.sort_by(|a, b| {
            b.run
                .created_at
                .cmp(&a.run.created_at)
                .then_with(|| b.run.id.cmp(&a.run.id))
        });
        let has_more = rows.len() > limit as usize;
        let page: Vec<RoutineRun> =
            rows.iter()
                .take(limit as usize)
                .map(|record| RoutineRun {
                    id: id(&record.run.id),
                    bot_id: id(&record.run.bot_id),
                    group_id: record
                        .activity
                        .group_id
                        .as_deref()
                        .map(|group| Id::new(group.to_owned()).expect("seed group id is valid")),
                    status: record.run.status,
                    error: record.run.error.clone(),
                    created_at: iso(&record.run.created_at),
                    started_at: record.run.started_at.as_deref().map(iso),
                    late_since: record.late_since.as_deref().map(iso),
                    completed_at: record.run.completed_at.as_deref().map(iso),
                    message_id: record.message_id.as_deref().map(|message| {
                        Id::new(message.to_owned()).expect("seed message id is valid")
                    }),
                })
                .collect();
        let next_cursor = if has_more {
            page.last().map(|run| RoutineRunCursor {
                id: run.id.clone(),
                created_at: run.created_at.clone(),
            })
        } else {
            None
        };
        Ok(to_value(&RoutineHistory {
            runs: page,
            next_cursor,
        }))
    }

    fn routines_stop_run(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: StopRunInput = parse(input)?;
        let mut inner = self.lock();
        if !inner
            .routines
            .iter()
            .any(|routine| routine.data.id == parsed.routine_id && routine.visible(viewer))
        {
            return Err(entity_not_found(
                "routines.stopRun",
                "routine",
                parsed.routine_id.as_str(),
            ));
        }
        // A missing run and one outside this routine's scope have the same response.
        if let Some(record) = inner.runs.iter_mut().find(|record| {
            record.run.id == parsed.run_id.as_str()
                && record.run.routine_id.as_deref() == Some(parsed.routine_id.as_str())
                && record.run.bot_id == parsed.bot_id.as_str()
        }) && is_active(record.run.status)
        {
            let _ = record
                .audience
                .with_visible_bot(viewer, &parsed.bot_id, false, |_| {
                    let now = now_string();
                    record.run.status = RunStatus::Cancelled;
                    record.run.completed_at = Some(now.clone());
                    record.activity.status = RunStatus::Cancelled;
                    record.activity.updated_at = now;
                    Ok(())
                });
        }
        Ok(to_value(&OkOutput { ok: true }))
    }

    fn routines_test_run(&self, viewer: Viewer<'_>, input: &Value) -> Result<Value, RpcError> {
        let parsed: TestRunInput = parse(input)?;
        if let Some(nonce) = &parsed.client_nonce
            && (nonce.trim().is_empty() || nonce.chars().count() > 200)
        {
            return Err(RpcError::bad_request(
                "routines.testRun: clientNonce must hold 1..=200 characters",
            ));
        }
        let mut inner = self.lock();
        let stored = inner
            .routines
            .iter()
            .find(|routine| routine.data.id == parsed.routine_id)
            .ok_or_else(routine_not_found)?;
        let routine = stored.data.clone();
        let audience = stored.audience.clone();
        audience.with_visible_bot(viewer, &routine.bot_id, false, |bot| {
            // Idempotent retry: the same client nonce returns the same run (TS
            // `routineTestRunNonce` lookup).
            let nonce_key = parsed.client_nonce.map(|nonce| {
                (
                    routine.id.clone(),
                    viewer.user_id().map(str::to_owned),
                    nonce,
                )
            });
            if let Some(key) = &nonce_key
                && let Some(run_id) = inner.test_run_nonces.get(key)
            {
                return Ok(to_value(&TestRunOutput {
                    run_id: id(run_id),
                    group_id: None,
                }));
            }
            inner.next_run += 1;
            let run_id = format!("run_rrsm_test_{}", inner.next_run);
            let now = now_string();
            let snippet: String = routine.prompt.chars().take(120).collect();
            let record = RunRecord {
                run: Run {
                    id: run_id.clone(),
                    user_id: None,
                    bot_id: routine.bot_id.as_str().to_owned(),
                    thread_id: format!("thread_{}", routine.bot_id.as_str()),
                    task_id: format!("task_{run_id}"),
                    status: RunStatus::Queued,
                    trigger: RunTrigger::Routine,
                    routine_id: Some(routine.id.as_str().to_owned()),
                    routine_name: None,
                    model_provider: routine.model_provider.clone(),
                    model_id: routine.model_id.clone(),
                    error: None,
                    retryable: None,
                    started_at: None,
                    completed_at: None,
                    created_at: now.clone(),
                },
                activity: RunActivityRow {
                    run_id: run_id.clone(),
                    bot_id: routine.bot_id.as_str().to_owned(),
                    bot_name: bot_name(routine.bot_id.as_str()),
                    group_id: None,
                    group_name: None,
                    thread_id: format!("thread_{}", routine.bot_id.as_str()),
                    status: RunStatus::Queued,
                    trigger: RunTrigger::Routine,
                    browser_egress_route: None,
                    notifications_enabled: true,
                    prompt_snippet: snippet,
                    agent_message: None,
                    updated_at: now,
                },
                late_since: None,
                message_id: None,
                audience: audience.for_run(viewer, bot),
            };
            inner.runs.push(record);
            if let Some(key) = nonce_key {
                inner.test_run_nonces.insert(key, run_id.clone());
            }
            Ok(to_value(&TestRunOutput {
                run_id: id(&run_id),
                group_id: None,
            }))
        })
    }

    fn skills_list(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: BotIdInput = parse(input)?;
        let inner = self.lock();
        let skills: Vec<TaughtSkill> = inner
            .taught_skills
            .iter()
            .filter(|skill| skill.bot_id == parsed.bot_id)
            .cloned()
            .collect();
        Ok(to_value(&skills))
    }

    fn skills_get(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: SkillIdInput = parse(input)?;
        let inner = self.lock();
        let skill = inner
            .taught_skills
            .iter()
            .find(|skill| skill.id == parsed.skill_id)
            .ok_or_else(|| entity_not_found("skills.get", "skill", parsed.skill_id.as_str()))?;
        Ok(to_value(skill))
    }

    fn agent_skills_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        let catalog: Vec<AgentSkillCatalogEntry> = inner
            .agent_skills
            .iter()
            .map(|skill| AgentSkillCatalogEntry {
                id: skill.id.clone(),
                name: skill.name.clone(),
                description: skill.description.clone(),
                source: skill.source,
                read_only: skill.read_only,
                organization: skill.organization,
                install_id: skill.install_id.clone(),
                availability: skill.availability.clone(),
            })
            .collect();
        Ok(to_value(&catalog))
    }

    fn agent_skills_get(&self, input: &Value) -> Result<Value, RpcError> {
        let parsed: GetAgentSkillInput = parse(input)?;
        let name = parsed
            .name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty());
        if parsed.skill_id.is_none() && name.is_none() {
            return Err(RpcError::bad_request(
                "agentSkills.get: Provide skillId or name",
            ));
        }
        let inner = self.lock();
        let skill = inner
            .agent_skills
            .iter()
            .find(|skill| match (&parsed.skill_id, name) {
                (Some(skill_id), _) => &skill.id == skill_id,
                (None, Some(name)) => skill.name == name,
                (None, None) => false,
            })
            .ok_or_else(|| {
                let shown = parsed
                    .skill_id
                    .as_ref()
                    .map(|skill_id| skill_id.as_str().to_owned())
                    .or_else(|| name.map(str::to_owned))
                    .unwrap_or_default();
                entity_not_found("agentSkills.get", "skill", &shown)
            })?;
        Ok(to_value(skill))
    }

    fn models_list(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&inner.model_catalog))
    }

    fn models_for_role(&self, input: &Value) -> Result<Value, RpcError> {
        let _parsed: ForRoleInput = parse(input)?;
        // TODO(wave-8+): TS `modelRoleCatalog` narrows by role + credentials;
        // offline this returns the seeded catalog for any valid role.
        let inner = self.lock();
        Ok(to_value(&inner.model_catalog))
    }

    fn models_credentials(&self) -> Result<Value, RpcError> {
        let inner = self.lock();
        Ok(to_value(&inner.model_credentials))
    }
}

struct SeedRunSpec<'a> {
    run_id: &'a str,
    bot_id: &'a str,
    bot_name: &'a str,
    thread_id: &'a str,
    status: RunStatus,
    trigger: RunTrigger,
    routine_id: Option<&'a str>,
    prompt_snippet: &'a str,
    created_at: &'a str,
    completed_at: Option<&'a str>,
}

fn seed_run(spec: SeedRunSpec<'_>) -> RunRecord {
    let SeedRunSpec {
        run_id,
        bot_id,
        bot_name,
        thread_id,
        status,
        trigger,
        routine_id,
        prompt_snippet,
        created_at,
        completed_at,
    } = spec;
    RunRecord {
        run: Run {
            id: run_id.to_owned(),
            user_id: None,
            bot_id: bot_id.to_owned(),
            thread_id: thread_id.to_owned(),
            task_id: format!("task_{run_id}"),
            status,
            trigger,
            routine_id: routine_id.map(str::to_owned),
            routine_name: None,
            model_provider: None,
            model_id: None,
            error: None,
            retryable: None,
            started_at: Some(created_at.to_owned()),
            completed_at: completed_at.map(str::to_owned),
            created_at: created_at.to_owned(),
        },
        activity: RunActivityRow {
            run_id: run_id.to_owned(),
            bot_id: bot_id.to_owned(),
            bot_name: bot_name.to_owned(),
            group_id: None,
            group_name: None,
            thread_id: thread_id.to_owned(),
            status,
            trigger,
            browser_egress_route: None,
            notifications_enabled: true,
            prompt_snippet: prompt_snippet.to_owned(),
            agent_message: None,
            updated_at: completed_at.unwrap_or(created_at).to_owned(),
        },
        late_since: None,
        message_id: None,
        audience: Audience::Fixture,
    }
}

fn seed_runs() -> Vec<RunRecord> {
    vec![
        // Mirrors the rpc.rs fixtures so existing runs.list expectations hold.
        seed_run(SeedRunSpec {
            run_id: "run_fixture_active",
            bot_id: "bot_fixture_chief",
            bot_name: "Chief",
            thread_id: "thread_fixture_chief",
            status: RunStatus::Running,
            trigger: RunTrigger::User,
            routine_id: None,
            prompt_snippet: "Summarize the plan",
            created_at: "2026-12-11T00:00:00.000Z",
            completed_at: None,
        }),
        seed_run(SeedRunSpec {
            run_id: "run_fixture_done",
            bot_id: "bot_fixture_chief",
            bot_name: "Chief",
            thread_id: "thread_fixture_chief",
            status: RunStatus::Completed,
            trigger: RunTrigger::Routine,
            routine_id: Some("routine_fixture_morning"),
            prompt_snippet: "Nightly report",
            created_at: "2026-12-10T00:00:00.000Z",
            completed_at: Some("2026-12-10T00:05:00.000Z"),
        }),
        seed_run(SeedRunSpec {
            run_id: "run_fixture_hist_2",
            bot_id: "bot_fixture_chief",
            bot_name: "Chief",
            thread_id: "thread_fixture_chief",
            status: RunStatus::Completed,
            trigger: RunTrigger::Routine,
            routine_id: Some("routine_fixture_morning"),
            prompt_snippet: "Nightly report",
            created_at: "2026-12-09T00:00:00.000Z",
            completed_at: Some("2026-12-09T00:05:00.000Z"),
        }),
        seed_run(SeedRunSpec {
            run_id: "run_fixture_hist_1",
            bot_id: "bot_fixture_chief",
            bot_name: "Chief",
            thread_id: "thread_fixture_chief",
            status: RunStatus::Failed,
            trigger: RunTrigger::Routine,
            routine_id: Some("routine_fixture_morning"),
            prompt_snippet: "Nightly report",
            created_at: "2026-12-08T00:00:00.000Z",
            completed_at: Some("2026-12-08T00:05:00.000Z"),
        }),
    ]
}

fn seed_routines() -> Vec<Routine> {
    vec![
        Routine {
            id: id("routine_fixture_morning"),
            bot_id: id("bot_fixture_chief"),
            name: "Morning report".to_owned(),
            prompt: "Summarize yesterday and post the report".to_owned(),
            crons: vec!["0 9 * * *".to_owned()],
            timezone: "UTC".to_owned(),
            active: true,
            active_run_id: None,
            notify: true,
            in_chat: false,
            remember_items: None,
            webhook_enabled: false,
            github_enabled: false,
            message_provider: None,
            email_senders: None,
            event_filters: Default::default(),
            model_provider: None,
            model_id: None,
            thinking_level: None,
            watch: None,
            watch_state: None,
            last_run_at: Some("2026-12-10T09:00:00.000Z".to_owned()),
            next_run_at: Some("2026-12-12T09:00:00.000Z".to_owned()),
            ends_at: None,
            schedule_delayed: None,
            created_at: "2026-12-01T00:00:00.000Z".to_owned(),
            editable: None,
            can_use_inbound_triggers: None,
            runs_as: None,
            use_computer: None,
        },
        Routine {
            id: id("routine_fixture_paused"),
            bot_id: id("bot_fixture_chief"),
            name: "Evening digest".to_owned(),
            prompt: "Post the evening digest".to_owned(),
            crons: vec!["0 18 * * *".to_owned()],
            timezone: "UTC".to_owned(),
            active: false,
            active_run_id: None,
            notify: true,
            in_chat: false,
            remember_items: None,
            webhook_enabled: false,
            github_enabled: false,
            message_provider: None,
            email_senders: None,
            event_filters: Default::default(),
            model_provider: None,
            model_id: None,
            thinking_level: None,
            watch: None,
            watch_state: None,
            last_run_at: None,
            next_run_at: None,
            ends_at: None,
            schedule_delayed: None,
            created_at: "2026-12-02T00:00:00.000Z".to_owned(),
            editable: None,
            can_use_inbound_triggers: None,
            runs_as: None,
            use_computer: None,
        },
    ]
}

fn seed_agent_skills() -> Vec<AgentSkill> {
    vec![
        AgentSkill {
            id: id("skill_fixture_email"),
            name: "Email triage".to_owned(),
            description: "Sort the inbox by sender and urgency".to_owned(),
            content: "# Email triage\nRead every unread message.".to_owned(),
            source: AgentSkillSource::User,
            read_only: false,
            organization: None,
            install_id: None,
            availability: Some(SpaceAvailability {
                all_spaces: false,
                space_ids: vec![id("space_fixture")],
            }),
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
        AgentSkill {
            id: id("skill_fixture_browser"),
            name: "Browser".to_owned(),
            description: "Built-in browser guidance".to_owned(),
            content: "# Browser\nUse the computer tools.".to_owned(),
            source: AgentSkillSource::Builtin,
            read_only: true,
            organization: None,
            install_id: None,
            availability: None,
            created_at: SEED_TIME.to_owned(),
            updated_at: SEED_TIME.to_owned(),
        },
    ]
}

fn seed_taught_skills() -> Vec<TaughtSkill> {
    vec![TaughtSkill {
        id: id("taught_fixture_onboard"),
        bot_id: id("bot_fixture_chief"),
        name: "Onboarding flow".to_owned(),
        goal: "Teach the onboarding flow".to_owned(),
        status: TaughtSkillStatus::Draft,
        playbook: SkillPlaybook {
            when_to_use: "When a new user arrives".to_owned(),
            inputs: vec!["workspace url".to_owned()],
            steps: vec!["Open the workspace".to_owned()],
            how_to_check: "The welcome page is visible".to_owned(),
            what_to_return: "A short confirmation".to_owned(),
            approval_boundaries: "Ask before sending mail".to_owned(),
            failure_handling: "Stop and report".to_owned(),
        },
        recording: TeachRecording {
            events: Vec::new(),
            snapshots: Vec::new(),
            control_lease_id: None,
        },
        started_at: Some(SEED_TIME.to_owned()),
        expires_at: None,
        stopped_at: None,
        created_at: SEED_TIME.to_owned(),
        updated_at: SEED_TIME.to_owned(),
    }]
}

fn seed_model_catalog() -> Vec<ModelCatalogEntry> {
    [
        json!({
            "provider": "openai",
            "providerName": "OpenAI",
            "id": "gpt-5",
            "label": "GPT-5",
            "billing": "included",
            "recommended": true,
            "reasoning": true,
            "images": true,
            "contextWindow": 400000
        }),
        json!({
            "provider": "anthropic",
            "providerName": "Anthropic",
            "id": "claude-sonnet-4-5",
            "label": "Claude Sonnet 4.5",
            "billing": "metered",
            "reasoning": true,
            "contextWindow": 1000000
        }),
    ]
    .into_iter()
    .map(|value| serde_json::from_value(value).expect("seed catalog entry matches contracts"))
    .collect()
}

fn seed_model_credentials() -> Vec<ModelCredential> {
    vec![
        serde_json::from_value(json!({
            "id": "cred_fixture_openai",
            "provider": "openai",
            "label": "OpenAI",
            "hasKey": true,
            "isDefault": true,
            "modelId": "gpt-5"
        }))
        .expect("seed credential matches contracts"),
    ]
}

/// One static procedure route. Static segments win over the generic
/// `/rpc/{domain}/{procedure}` param route in rpc.rs (matchit priority).
fn procedure_route(domain: &'static str, procedure: &'static str) -> MethodRouter<Arc<RrsmStore>> {
    post(
        move |State(store): State<Arc<RrsmStore>>,
              actor: Option<Extension<ActorContext>>,
              body: Bytes| async move {
            if store.has_pg() && domain == "routines" {
                return handle_envelope_pg(&store, actor, procedure, body).await;
            }
            handle_envelope(
                &store,
                domain,
                procedure,
                body,
                actor.as_ref().map(|ctx| &ctx.0.actor),
            )
        },
    )
}

fn unauthorized() -> RpcError {
    RpcError {
        code: "UNAUTHORIZED",
        message: "Unauthorized".into(),
        status: 401,
    }
}

fn storage_error(procedure: &str, err: &rakazo_db::DbError) -> RpcError {
    let class = match err {
        rakazo_db::DbError::Sqlx(sqlx::Error::ColumnDecode { .. } | sqlx::Error::ColumnNotFound(_)) => "row_decode",
        _ => "storage",
    };
    routine_storage_error(procedure, class)
}

/// MEM-26 V1 (files half): TS `validateRoutineWatch` refuses a
/// saved path outside the bot's folder on its team computer,
/// as `BAD_REQUEST` with the check-time text. The tool half
/// waits for the API connector port; without it the first
/// check decides, as in TS without `deps.connector`.
async fn validate_watch_paths_at_save(
    repo: &RoutineRepository,
    procedure: &str,
    bot_id: &str,
    watch: &Option<RoutineWatch>,
) -> Result<(), RpcError> {
    let Some(watch) = watch else { return Ok(()) };
    if watch.kind != RoutineWatchKind::Files {
        return Ok(());
    }
    let Some(paths) = watch.paths.as_ref().filter(|paths| !paths.is_empty()) else {
        return Ok(());
    };
    let Some(computer) = repo
        .watch_bot_computer(bot_id)
        .await
        .map_err(|e| storage_error(procedure, &e))?
    else {
        return Ok(());
    };
    match watch_paths_refusal(&computer.scope, bot_id, paths) {
        Ok(Some(refusal)) => Err(RpcError::bad_request(refusal)),
        Ok(None) => Ok(()),
        Err(_) => Err(routine_storage_error(procedure, "storage")),
    }
}

fn routine_storage_error(procedure: &str, class: &str) -> RpcError {
    tracing::warn!(rpc_procedure = procedure, class, "routine storage failed");
    RpcError {
        code: "INTERNAL_SERVER_ERROR",
        message: "Routine storage failed".into(),
        status: 500,
    }
}

fn routine_not_found() -> RpcError {
    RpcError {
        code: "NOT_FOUND",
        message: "Not found".into(),
        status: 404,
    }
}

fn routine_chat_error(procedure: &str, error: PgStoreError) -> RpcError {
    match error {
        PgStoreError::NotFound => routine_not_found(),
        PgStoreError::BadRequest(message) => RpcError::bad_request(message),
        PgStoreError::Forbidden(message) => RpcError::forbidden(message),
        _ => routine_storage_error(procedure, "storage"),
    }
}

async fn begin_routine_write<'a>(
    repo: &'a RoutineRepository,
    actor: &Actor,
    procedure: &str,
) -> Result<sqlx::Transaction<'a, sqlx::Postgres>, RpcError> {
    let storage = |error: sqlx::Error| storage_error(procedure, &error.into());
    let mut tx = repo.pool().begin().await.map_err(storage)?;
    if lock_membership(&mut tx, actor)
        .await
        .map_err(storage)?
        .is_none()
    {
        return Err(routine_not_found());
    }
    Ok(tx)
}

async fn handle_envelope_pg(
    store: &Arc<RrsmStore>,
    actor: Option<Extension<ActorContext>>,
    procedure: &str,
    body: Bytes,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(_) => {
                return error_response(RpcError::bad_request(crate::rpc::VALIDATION_FAILED_MESSAGE));
            }
        }
    };
    let Some(Extension(ctx)) = actor else {
        return error_response(unauthorized());
    };
    match store.dispatch_routines_pg(&ctx, procedure, &input).await {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

fn handle_envelope(
    store: &Arc<RrsmStore>,
    domain: &str,
    procedure: &str,
    body: Bytes,
    actor: Option<&Actor>,
) -> Response {
    let input: Value = if body.is_empty() {
        Value::Null
    } else {
        match serde_json::from_slice::<Value>(&body) {
            Ok(value) => value.get("json").cloned().unwrap_or(value),
            Err(_) => {
                return error_response(RpcError::bad_request(crate::rpc::VALIDATION_FAILED_MESSAGE));
            }
        }
    };
    match store.dispatch_as(domain, procedure, &input, actor) {
        Ok(output) => Json(json!({ "json": output })).into_response(),
        Err(err) => error_response(err),
    }
}

// ── Postgres routines (H7 slice 1) ──────────────────────────────────────
// TS source: ~/projects/rakazo/apps/api/src/routes/routines.ts (create /
// update nextRunAt rules, testRun nonce transaction) and
// ~/projects/rakazo/apps/api/src/routines/routines.ts (routineNextRunAt,
// routineRowData, routineTestRunNonce). The memory handlers above remain the
// fixture behavior when no repository is attached.

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn iso_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
        .unwrap_or_default()
}

fn ms_of_iso(date: &IsoDate) -> i64 {
    date.to_chrono().timestamp_millis()
}

fn thinking_str(level: &rakazo_contracts::ids::ThinkingLevel) -> String {
    serde_json::to_value(level)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn routine_email_senders(value: RoutineEmailSenders) -> String {
    match value {
        RoutineEmailSenders::Owner => "owner",
        RoutineEmailSenders::Domain => "domain",
    }.to_owned()
}

fn malformed_routine(procedure: &str) -> RpcError {
    storage_error(procedure, &sqlx::Error::Protocol("invalid routine data".to_owned()).into())
}

fn optional_routine_json<T: serde::de::DeserializeOwned>(
    value: Option<&Value>,
    procedure: &str,
) -> Result<Option<T>, RpcError> {
    value.filter(|value| !value.is_null())
        .map(T::deserialize)
        .transpose()
        .map_err(|_| malformed_routine(procedure))
}

fn routine_from_record(rec: &RoutineRecord, procedure: &str) -> Result<Routine, RpcError> {
    let email_senders = match rec.email_senders.as_deref() {
        Some("owner" | "\"owner\"") => Some(RoutineEmailSenders::Owner),
        Some("domain" | "\"domain\"") => Some(RoutineEmailSenders::Domain),
        None => None,
        Some(_) => return Err(malformed_routine(procedure)),
    };
    Ok(Routine {
        id: Id::try_from(rec.id.as_str()).map_err(|_| malformed_routine(procedure))?,
        bot_id: Id::try_from(rec.bot_id.as_str()).map_err(|_| malformed_routine(procedure))?,
        name: rec.name.clone(),
        prompt: rec.prompt.clone(),
        crons: rec.crons.clone(),
        timezone: rec.timezone.clone(),
        active: rec.active,
        active_run_id: None,
        notify: rec.notify,
        in_chat: rec.in_chat,
        remember_items: Some(rec.remember_items),
        webhook_enabled: rec.webhook_enabled,
        github_enabled: rec.github_enabled,
        message_provider: rec.message_provider.clone(),
        email_senders,
        event_filters: serde_json::from_value(rec.event_filters.clone())
            .map_err(|_| malformed_routine(procedure))?,
        model_provider: rec.model_provider.clone(),
        model_id: rec.model_id.clone(),
        thinking_level: rec.thinking_level.as_ref().map(|text| {
            serde_json::from_value::<rakazo_contracts::ids::ThinkingLevel>(json!(text))
                .map_err(|_| malformed_routine(procedure))
        }).transpose()?,
        watch: optional_routine_json(rec.watch.as_ref(), procedure)?,
        watch_state: optional_routine_json(rec.watch_state.as_ref(), procedure)?,
        last_run_at: rec.last_run_at_ms.map(iso_ms),
        next_run_at: rec.next_run_at_ms.map(iso_ms),
        ends_at: rec.ends_at_ms.map(iso_ms),
        schedule_delayed: None,
        created_at: iso_ms(rec.created_at_ms),
        editable: None,
        can_use_inbound_triggers: None,
        runs_as: None,
        use_computer: None,
    })
}

/// A list keeps its readable routines; opening an unreadable one still fails.
pub(crate) fn readable_routines(rows: &[RoutineRecord], procedure: &str) -> Vec<Routine> {
    rows.iter()
        .filter_map(|row| {
            routine_from_record(row, procedure)
                .inspect_err(|_| rakazo_db::routines::log_unreadable_routine(&row.id))
                .ok()
        })
        .collect()
}

/// Strict next-fire computation (TS `nextRoutineDate`): every recurring cron
/// must parse, or the caller's expressions are rejected. `ends_at_ms` clamps
/// a fire at or past the routine's end (TS `runBeforeEnd` on update paths).
fn strict_next(
    crons: &[String],
    timezone: &str,
    now: i64,
    ends_at_ms: Option<i64>,
) -> Result<Option<i64>, RpcError> {
    if crons.is_empty() {
        return Ok(None);
    }
    let offset = |ms: i64| zone_offset_ms(timezone, ms);
    for cron in crons {
        if !is_one_shot_routine_cron(cron) {
            next_cron_date_with_offset(cron, now, &offset)
                .map_err(|_| RpcError::bad_request("Enter a valid cron expression."))?;
        }
    }
    let next = next_run_at_ms(crons, timezone, now, now);
    Ok(match (next, ends_at_ms) {
        (Some(fire), Some(end)) if fire >= end => None,
        other => other.0,
    })
}

impl RrsmStore {
    /// Postgres-backed `routines.*` dispatch under the signed-in actor.
    pub async fn dispatch_routines_pg(
        &self,
        ctx: &ActorContext,
        procedure: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let (repo, chats) = self
            .pg
            .as_ref()
            .expect("pg routines dispatch requires stores");
        let actor = &ctx.actor;
        let space_id = actor.space_id.as_str();
        let user_id = actor.user_id.as_str();
        match procedure {
            "list" => self.pg_routines_list(repo, chats, actor, input).await,
            "listForMentions" => {
                self.pg_routines_list_for_mentions(repo, space_id, user_id, input)
                    .await
            }
            "create" => self.pg_routines_create(repo, actor, input).await,
            "update" => {
                self.pg_routines_update(repo, actor, input)
                    .await
            }
            "remove" => {
                self.pg_routines_remove(repo, actor, input)
                    .await
            }
            "pause" => {
                self.pg_routines_set_active(repo, actor, input, false)
                    .await
            }
            "resume" => {
                self.pg_routines_set_active(repo, actor, input, true)
                    .await
            }
            "history" => {
                self.pg_routine_history(repo, space_id, user_id, input)
                    .await
            }
            "stopRun" => {
                let parsed = parse(input)?;
                routine_conversations::stop_run(chats, actor, &parsed)
                    .await
                    .map_err(|error| routine_chat_error("routines.stopRun", error))?;
                Ok(to_value(&OkOutput { ok: true }))
            }
            "testRun" => self.pg_routines_test_run(repo, chats, actor, input).await,
            other => Err(RpcError::not_found(&format!("routines.{other}"))),
        }
    }

    async fn pg_routines_list(
        &self,
        repo: &RoutineRepository,
        chats: &PgStore,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        use sqlx::Row;
        let parsed: RoutinesListInput = parse(input)?;
        let bot = chats
            .get_bot(actor, parsed.bot_id.as_str())
            .await
            .map_err(|error| routine_chat_error("routines.list", error))?;
        let rows = repo
            .list_visible(
                actor.space_id.as_str(),
                actor.user_id.as_str(),
                Some(&bot.id),
            )
            .await
            .map_err(|e| storage_error("routines.list", &e))?;
        let mut routines = readable_routines(&rows, "routines.list");
        if parsed.include_active_runs == Some(true) && !routines.is_empty() {
            let ids: Vec<_> = routines.iter().map(|r| r.id.as_str()).collect();
            let error = |error| storage_error("routines.list", &rakazo_db::DbError::from(error));
            let found = sqlx::query(concat!(
                r#"SELECT DISTINCT ON (r."routineId") r.id, r."routineId" FROM runs r
                   JOIN threads t ON t.id = r."threadId" AND t."spaceId" = r."spaceId"
                   JOIN routines rt ON rt.id = r."routineId" AND rt."spaceId" = r."spaceId" AND rt."botId" = r."botId"
                   JOIN bots b ON b.id = r."botId" AND b."spaceId" = r."spaceId" AND b."archivedAt" IS NULL
                   WHERE r."routineId" = ANY($3) AND r."botId" = $4
                     AND r.status IN ('queued','leased','running','waiting_input','waiting_takeover')
                     AND "#, thread_history_sql!("$1", "$2"), " AND ", routine_visible_sql!("$2"),
                r#" ORDER BY r."routineId", r."createdAt" DESC, r.id DESC"#,
            ))
            .bind(actor.space_id.as_str()).bind(actor.user_id.as_str()).bind(&ids).bind(&bot.id)
            .fetch_all(repo.pool()).await.map_err(error)?;
            let active = found
                .iter()
                .map(|row| {
                    Ok((
                        row.try_get::<String, _>("routineId")?,
                        row.try_get::<String, _>("id")?,
                    ))
                })
                .collect::<Result<HashMap<_, _>, sqlx::Error>>()
                .map_err(error)?;
            for routine in &mut routines {
                routine.active_run_id = active
                    .get(routine.id.as_str())
                    .map(|id| Id::try_from(id.as_str()).map_err(|_| malformed_routine("routines.list")))
                    .transpose()?;
            }
        }
        Ok(to_value(&routines))
    }

    async fn pg_routines_list_for_mentions(
        &self,
        repo: &RoutineRepository,
        space_id: &str,
        user_id: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: ListForMentionsInput = parse(input)?;
        if parsed.bot_ids.is_empty() || parsed.bot_ids.len() > ROUTINE_MENTION_BATCH_MAX {
            return Err(RpcError::bad_request(format!(
                "routines.listForMentions: botIds must hold 1..={ROUTINE_MENTION_BATCH_MAX} ids"
            )));
        }
        let ids: Vec<_> = parsed.bot_ids.iter().map(Id::as_str).collect();
        let visible: Vec<String> = sqlx::query_scalar(concat!(
            r#"SELECT id FROM bots WHERE "spaceId" = $1 AND id = ANY($3) AND "archivedAt" IS NULL AND "#,
            space_member_sql!("$1", "$2"),
        ))
        .bind(space_id).bind(user_id).bind(ids)
        .fetch_all(repo.pool()).await.map_err(|_| routine_storage_error("routines.listForMentions", "storage"))?;
        let mut out: Vec<ListForMentionsOutput> = Vec::with_capacity(visible.len());
        for bot_id in parsed
            .bot_ids
            .iter()
            .filter(|id| visible.iter().any(|visible| visible == id.as_str()))
        {
            let rows = repo
                .list_visible(space_id, user_id, Some(bot_id.as_str()))
                .await
                .map_err(|e| storage_error("routines.listForMentions", &e))?;
            out.push(ListForMentionsOutput {
                bot_id: bot_id.clone(),
                routines: readable_routines(&rows, "routines.listForMentions"),
            });
        }
        Ok(to_value(&out))
    }

    async fn pg_routines_create(
        &self,
        repo: &RoutineRepository,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let space_id = actor.space_id.as_str();
        let user_id = actor.user_id.as_str();
        let parsed: CreateRoutineInput = parse(input)?;
        if parsed.name.trim().is_empty() {
            return Err(RpcError::bad_request(
                "routines.create: name must not be empty",
            ));
        }
        if parsed.prompt.trim().is_empty() {
            return Err(RpcError::bad_request(
                "routines.create: prompt must not be empty",
            ));
        }
        if !has_any_trigger(
            &parsed.crons,
            parsed.webhook_enabled,
            parsed.github_enabled,
            parsed.message_provider.as_deref(),
            parsed.email_senders,
            &parsed.watch,
        ) {
            return Err(RpcError::bad_request(ROUTINE_TRIGGER_REQUIRED));
        }
        if parsed.model_provider.is_some() != parsed.model_id.is_some() {
            return Err(RpcError::bad_request(
                "routines.create: Model provider and model id must both be set or both cleared",
            ));
        }
        if parsed.thinking_level.is_some() && parsed.model_id.is_none() {
            return Err(RpcError::bad_request(
                "routines.create: Pick a model for this routine first",
            ));
        }
        validate_watch_paths_at_save(repo, "routines.create", parsed.bot_id.as_str(), &parsed.watch)
            .await?;
        let now = now_ms();
        // TS validates every recurring cron even when inactive.
        let computed = strict_next(&parsed.crons, &parsed.timezone, now, None)?;
        let mut next_run_at = if parsed.active { computed } else { None };
        if parsed.watch.is_some() && parsed.active {
            next_run_at = Some(now);
        }
        let mut rec = RoutineRecord {
            id: crate::store_pg::unique_id("routine"),
            space_id: space_id.to_owned(),
            bot_id: parsed.bot_id.as_str().to_owned(),
            user_id: user_id.to_owned(),
            thread_id: None,
            name: parsed.name,
            prompt: parsed.prompt,
            crons: parsed.crons,
            timezone: parsed.timezone,
            active: parsed.active,
            notify: parsed.notify,
            in_chat: parsed.in_chat && parsed.watch.is_none(),
            remember_items: parsed.remember_items.unwrap_or(false),
            computer_prompt_hash: None,
            webhook_enabled: parsed.webhook_enabled,
            github_enabled: parsed.github_enabled,
            message_provider: parsed.message_provider,
            email_senders: parsed.email_senders.map(routine_email_senders),
            event_filters: serde_json::to_value(&parsed.event_filters)
                .unwrap_or(Value::Object(Default::default())),
            model_provider: parsed.model_provider,
            model_id: parsed.model_id,
            thinking_level: parsed.thinking_level.as_ref().map(thinking_str),
            watch: parsed
                .watch
                .as_ref()
                .map(|watch| serde_json::to_value(watch).unwrap_or(Value::Null)),
            watch_state: None,
            last_run_at_ms: None,
            next_run_at_ms: next_run_at,
            ends_at_ms: parsed.ends_at.as_ref().map(ms_of_iso),
            account_failures: 0,
            failure_paused_at_ms: None,
            failure_paused: false,
            resume_on_restore: false,
            member_user_id: None,
            created_at_ms: now,
            updated_at_ms: now,
        };
        rec.member_user_id = routine_conversations::create(repo.pool(), actor, &rec)
            .await
            .map_err(|error| routine_chat_error("routines.create", error))?;
        Ok(to_value(&routine_from_record(&rec, "routines.create")?))
    }

    async fn pg_routines_update(
        &self,
        repo: &RoutineRepository,
        actor: &Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROCEDURE: &str = "routines.update";
        let parsed: UpdateRoutineInput = parse(input)?;
        let mut tx = begin_routine_write(repo, actor, PROCEDURE).await?;
        let user_id = actor.user_id.as_str();
        let (current_rec, creator) = repo
            .lock_for_update(
                &mut tx,
                actor.space_id.as_str(),
                parsed.routine_id.as_str(),
                user_id,
            )
            .await
            .map_err(|e| storage_error(PROCEDURE, &e))?
            .ok_or_else(routine_not_found)?;
        let changes_configuration = changes_routine_configuration(&parsed);
        if changes_configuration && current_rec.user_id != user_id {
            return Err(RpcError::forbidden(ROUTINE_OWNER_REQUIRED));
        }
        let current = routine_from_record(&current_rec, PROCEDURE)?;
        if current_rec.user_id != creator && adds_inbound_trigger(&parsed, &current) {
            return Err(RpcError::forbidden(INBOUND_ROUTINE_CREATOR_REQUIRED));
        }
        if !changes_configuration && parsed.active.is_none() {
            tx.commit()
                .await
                .map_err(|e| storage_error(PROCEDURE, &e.into()))?;
            return Ok(to_value(&current));
        }
        if parsed
            .name
            .as_deref()
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(RpcError::bad_request(
                "routines.update: name must not be empty",
            ));
        }
        if parsed
            .prompt
            .as_deref()
            .is_some_and(|p| p.trim().is_empty())
        {
            return Err(RpcError::bad_request(
                "routines.update: prompt must not be empty",
            ));
        }
        // Same merged-view validations as the memory handler.
        let eff_provider = merged_nullable(&current.model_provider, &parsed.model_provider);
        let eff_model = merged_nullable(&current.model_id, &parsed.model_id);
        if eff_provider.is_some() != eff_model.is_some() {
            return Err(RpcError::bad_request(
                "routines.update: Model provider and model id must both be set or both cleared",
            ));
        }
        let model_touched = parsed.model_provider.is_some()
            || parsed.model_id.is_some()
            || parsed.thinking_level.is_some();
        if parsed.thinking_level.is_some() && eff_model.is_none() {
            return Err(RpcError::bad_request(
                "routines.update: Pick a model for this routine first",
            ));
        }
        let eff_crons = parsed
            .crons
            .clone()
            .unwrap_or_else(|| current.crons.clone());
        let eff_watch = merged_nullable(&current.watch, &parsed.watch);
        if !has_any_trigger(
            &eff_crons,
            parsed.webhook_enabled.unwrap_or(current.webhook_enabled),
            parsed.github_enabled.unwrap_or(current.github_enabled),
            merged_nullable(&current.message_provider, &parsed.message_provider)
                .as_deref()
                .map(str::to_owned)
                .as_deref(),
            merged_nullable(&current.email_senders, &parsed.email_senders),
            &eff_watch,
        ) {
            return Err(RpcError::bad_request(ROUTINE_TRIGGER_REQUIRED));
        }
        if eff_watch.is_some() && !eff_crons.is_empty() {
            return Err(RpcError::bad_request(
                "routines.update: A change trigger checks on its own interval; remove the schedule",
            ));
        }
        if parsed.watch.is_some() {
            validate_watch_paths_at_save(repo, PROCEDURE, &current_rec.bot_id, &eff_watch).await?;
        }
        let now = now_ms();
        let eff_active = parsed.active.unwrap_or(current_rec.active);
        let eff_timezone = parsed
            .timezone
            .clone()
            .unwrap_or_else(|| current_rec.timezone.clone());
        let eff_ends_at: Option<i64> = match &parsed.ends_at {
            Some(Some(date)) => Some(ms_of_iso(date)),
            Some(None) => None,
            None => current_rec.ends_at_ms,
        };
        let watch_changed = parsed.watch.is_some();
        let schedule_changed = parsed.crons.is_some() || parsed.timezone.is_some();
        let resumes =
            current_rec.next_run_at_ms.is_none() && eff_active && parsed.active == Some(true);
        // Next-fire recomputation (TS update handler): pause clears, a watch
        // checks immediately when armed, one-shots arm only fresh, recurring
        // schedules recompute on schedule change or resume.
        let one_shot =
            !eff_crons.is_empty() && eff_crons.iter().all(|cron| is_one_shot_routine_cron(cron));
        let arming = eff_active
            && one_shot
            && current_rec.next_run_at_ms.is_none()
            && current_rec.last_run_at_ms.is_none();
        let next_patch: Option<Option<i64>> = if !eff_active {
            Some(None)
        } else if eff_watch.is_some() {
            if watch_changed || !current_rec.active || resumes {
                Some(Some(now))
            } else {
                None
            }
        } else if arming {
            let Some(run_at) = &parsed.run_at else {
                return Err(RpcError::bad_request("Add a run time for this one-shot."));
            };
            let at = ms_of_iso(run_at);
            if at <= now {
                return Err(RpcError::bad_request("Run time must be in the future."));
            }
            Some(Some(at))
        } else if eff_crons.is_empty() || one_shot {
            if parsed.run_at.is_some() {
                return Err(RpcError::bad_request(
                    "A run time is only for one-shots that have not run yet.",
                ));
            }
            if eff_crons.is_empty() {
                Some(None)
            } else {
                None
            }
        } else if schedule_changed || resumes {
            Some(strict_next(&eff_crons, &eff_timezone, now, eff_ends_at)?)
        } else {
            if parsed.run_at.is_some() {
                return Err(RpcError::bad_request(
                    "A run time is only for one-shots that have not run yet.",
                ));
            }
            None
        };
        let mut patch = RoutinePatch {
            name: parsed.name.clone(),
            prompt: parsed.prompt.clone(),
            crons: parsed.crons.clone(),
            timezone: parsed.timezone.clone(),
            active: parsed.active,
            notify: parsed.notify,
            in_chat: parsed.in_chat,
            remember_items: parsed.remember_items,
            webhook_enabled: parsed.webhook_enabled,
            github_enabled: parsed.github_enabled,
            message_provider: parsed.message_provider.clone(),
            email_senders: parsed.email_senders.map(|senders| senders.map(routine_email_senders)),
            event_filters: parsed
                .event_filters
                .as_ref()
                .map(|filters| serde_json::to_value(filters).unwrap_or(Value::Null)),
            model_provider: parsed.model_provider.clone(),
            model_id: parsed.model_id.clone(),
            ends_at_ms: parsed
                .ends_at
                .as_ref()
                .map(|ends| ends.as_ref().map(ms_of_iso)),
            next_run_at_ms: next_patch,
            ..Default::default()
        };
        if parsed.thinking_level.is_some() {
            patch.thinking_level = Some(
                parsed
                    .thinking_level
                    .flatten()
                    .map(|level| thinking_str(&level)),
            );
        } else if model_touched {
            patch.thinking_level = Some(None);
        }
        if watch_changed {
            patch.watch = Some(
                parsed
                    .watch
                    .clone()
                    .flatten()
                    .map(|watch| serde_json::to_value(watch).unwrap_or(Value::Null)),
            );
            patch.watch_state = Some(None);
        }
        let updated = if changes_configuration {
            repo.update_visible(&mut tx, &current_rec, user_id, &patch, now)
                .await
        } else {
            repo.set_active_visible(
                &mut tx,
                &current_rec,
                user_id,
                eff_active,
                next_patch.unwrap_or(current_rec.next_run_at_ms),
                now,
            )
            .await
        }
        .map_err(|e| storage_error(PROCEDURE, &e))?
        .ok_or_else(routine_not_found)?;
        tx.commit()
            .await
            .map_err(|e| storage_error(PROCEDURE, &e.into()))?;
        Ok(to_value(&routine_from_record(&updated, PROCEDURE)?))
    }

    async fn pg_routines_remove(
        &self,
        repo: &RoutineRepository,
        actor: &Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        const PROCEDURE: &str = "routines.remove";
        let parsed: RoutineIdInput = parse(input)?;
        let mut tx = begin_routine_write(repo, actor, PROCEDURE).await?;
        let removed = repo
            .delete_visible(
                &mut tx,
                actor.space_id.as_str(),
                parsed.routine_id.as_str(),
                actor.user_id.as_str(),
            )
            .await
            .map_err(|e| storage_error(PROCEDURE, &e))?;
        if !removed {
            return Err(routine_not_found());
        }
        tx.commit()
            .await
            .map_err(|e| storage_error(PROCEDURE, &e.into()))?;
        Ok(to_value(&OkOutput { ok: true }))
    }

    async fn pg_routines_set_active(
        &self,
        repo: &RoutineRepository,
        actor: &Actor,
        input: &Value,
        active: bool,
    ) -> Result<Value, RpcError> {
        let procedure = if active {
            "routines.resume"
        } else {
            "routines.pause"
        };
        let parsed: RoutineIdInput = parse(input)?;
        let mut tx = begin_routine_write(repo, actor, procedure).await?;
        let user_id = actor.user_id.as_str();
        let (current, _) = repo
            .lock_for_update(
                &mut tx,
                actor.space_id.as_str(),
                parsed.routine_id.as_str(),
                user_id,
            )
            .await
            .map_err(|e| storage_error(procedure, &e))?
            .ok_or_else(routine_not_found)?;
        let now = now_ms();
        let next_run_at = if !active {
            None
        } else if current.watch.is_some() {
            Some(now)
        } else {
            strict_next(&current.crons, &current.timezone, now, current.ends_at_ms)?
        };
        let updated = repo
            .set_active_visible(&mut tx, &current, user_id, active, next_run_at, now)
            .await
            .map_err(|e| storage_error(procedure, &e))?
            .ok_or_else(routine_not_found)?;
        tx.commit()
            .await
            .map_err(|e| storage_error(procedure, &e.into()))?;
        Ok(to_value(&routine_from_record(&updated, procedure)?))
    }

    async fn pg_routine_history(
        &self,
        repo: &RoutineRepository,
        space_id: &str,
        user_id: &str,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: RoutineHistoryInput = parse(input)?;
        let limit = parsed.limit.unwrap_or(ROUTINE_HISTORY_PAGE_SIZE as i64);
        if !(1..=ROUTINE_HISTORY_PAGE_SIZE as i64).contains(&limit) {
            return Err(RpcError::bad_request(format!(
                "routines.history: limit must be between 1 and {ROUTINE_HISTORY_PAGE_SIZE}"
            )));
        }
        let history =
            routine_conversations::history(repo.pool(), space_id, user_id, &parsed, limit)
                .await
                .map_err(|error| routine_chat_error("routines.history", error))?;
        Ok(to_value(&history))
    }

    async fn pg_routines_test_run(
        &self,
        repo: &RoutineRepository,
        chats: &PgStore,
        actor: &rakazo_contracts::ids::Actor,
        input: &Value,
    ) -> Result<Value, RpcError> {
        let parsed: TestRunInput = parse(input)?;
        if let Some(nonce) = &parsed.client_nonce
            && (nonce.trim().is_empty() || nonce.chars().count() > 200 || nonce.contains('\0'))
        {
            return Err(RpcError::bad_request(
                "routines.testRun: clientNonce must hold 1..=200 characters",
            ));
        }
        let routine = repo
            .get_visible(
                actor.space_id.as_str(),
                parsed.routine_id.as_str(),
                actor.user_id.as_str(),
            )
            .await
            .map_err(|e| storage_error("routines.testRun", &e))?
            .ok_or_else(routine_not_found)?;
        let nonce = parsed
            .client_nonce
            .as_deref()
            .map(|nonce| test_run_nonce(actor.user_id.as_str(), nonce));
        let receipt = routine_conversations::test_run(chats, actor, &routine, nonce.as_deref())
            .await
            .map_err(|error| routine_chat_error("routines.testRun", error))?;
        Ok(to_value(&TestRunOutput {
            run_id: id(&receipt.run_id),
            group_id: receipt.group_id.map(|group| id(&group)),
        }))
    }
}

fn error_response(err: RpcError) -> Response {
    let status = StatusCode::from_u16(err.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(json!({
            "code": err.code,
            "message": err.message,
            "status": err.status,
        })),
    )
        .into_response()
}

/// Router for the RRSM procedures with a freshly seeded store baked in.
pub fn router() -> Router {
    router_with_store(Arc::new(RrsmStore::new_seeded()))
}

/// Router with the `signedIn` guard layered over every procedure, so the
/// Postgres routines path receives its `ActorContext` extension (the same
/// posture as `rpc_bts::router_with_guard_pg`).
pub fn router_with_guard(store: Arc<RrsmStore>, guard: crate::auth_guard::SignedInGuard) -> Router {
    router_with_store(store).layer(axum::middleware::from_fn_with_state(
        guard,
        crate::auth_guard::signed_in_guard,
    ))
}

/// Router over a caller-supplied store (tests, future Postgres swap).
/// Router without `models_credentials`: in Postgres mode the
/// `rpc_models_pg` mount serves it over the real tables (MOD-4), so
/// the seeded list must not shadow it.
pub fn router_with_store_without_credentials(store: Arc<RrsmStore>) -> Router {
    build_router_with_store(store, false, true)
}

/// Router without the saved-model procedures at all (`list`,
/// `forRole`, `credentials`): in Postgres mode the `rpc_models_pg`
/// mount serves them over the real tables (MOD-4, MOD-5), so the
/// seeded fixtures must not shadow them.
pub fn router_with_store_without_saved_models(store: Arc<RrsmStore>) -> Router {
    build_router_with_store(store, false, false)
}

pub fn router_with_store(store: Arc<RrsmStore>) -> Router {
    build_router_with_store(store, true, true)
}

fn build_router_with_store(
    store: Arc<RrsmStore>,
    include_credentials: bool,
    include_models: bool,
) -> Router {
    let router = Router::new()
        .route("/rpc/runs/list", procedure_route("runs", "list"))
        .route("/rpc/runs/get", procedure_route("runs", "get"))
        .route("/rpc/runs/history", procedure_route("runs", "history"))
        .route("/rpc/runs/cancel", procedure_route("runs", "cancel"))
        .route("/rpc/routines/list", procedure_route("routines", "list"))
        .route(
            "/rpc/routines/listForMentions",
            procedure_route("routines", "listForMentions"),
        )
        .route(
            "/rpc/routines/create",
            procedure_route("routines", "create"),
        )
        .route(
            "/rpc/routines/update",
            procedure_route("routines", "update"),
        )
        .route(
            "/rpc/routines/remove",
            procedure_route("routines", "remove"),
        )
        .route("/rpc/routines/pause", procedure_route("routines", "pause"))
        .route(
            "/rpc/routines/resume",
            procedure_route("routines", "resume"),
        )
        .route(
            "/rpc/routines/history",
            procedure_route("routines", "history"),
        )
        .route(
            "/rpc/routines/stopRun",
            procedure_route("routines", "stopRun"),
        )
        .route(
            "/rpc/routines/testRun",
            procedure_route("routines", "testRun"),
        )
        .route("/rpc/skills/list", procedure_route("skills", "list"))
        .route("/rpc/skills/get", procedure_route("skills", "get"))
        .route(
            "/rpc/agentSkills/list",
            procedure_route("agentSkills", "list"),
        )
        .route(
            "/rpc/agentSkills/get",
            procedure_route("agentSkills", "get"),
        );
    let router = if include_credentials {
        router.route(
            "/rpc/models/credentials",
            procedure_route("models", "credentials"),
        )
    } else {
        router
    };
    let router = if include_models {
        router
            .route("/rpc/models/list", procedure_route("models", "list"))
            .route("/rpc/models/forRole", procedure_route("models", "forRole"))
    } else {
        router
    };
    router.with_state(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    fn store() -> RrsmStore {
        RrsmStore::new_seeded()
    }

    #[test]
    fn a_routine_list_keeps_its_readable_rows() {
        let readable = RoutineRecord {
            id: "readable".into(),
            space_id: "space".into(),
            bot_id: "bot".into(),
            user_id: "owner".into(),
            thread_id: None,
            name: "Routine".into(),
            prompt: "Run routine".into(),
            crons: vec!["@once".into()],
            timezone: "UTC".into(),
            active: true,
            notify: true,
            in_chat: false,
            remember_items: false,
            computer_prompt_hash: None,
            webhook_enabled: false,
            github_enabled: false,
            message_provider: None,
            email_senders: Some("owner".into()),
            event_filters: json!({}),
            model_provider: None,
            model_id: None,
            thinking_level: None,
            watch: None,
            watch_state: None,
            last_run_at_ms: None,
            next_run_at_ms: None,
            ends_at_ms: None,
            account_failures: 0,
            failure_paused_at_ms: None,
            failure_paused: false,
            resume_on_restore: false,
            member_user_id: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let unreadable = RoutineRecord {
            id: "unreadable".into(),
            email_senders: Some("unknown".into()),
            ..readable.clone()
        };
        assert!(routine_from_record(&unreadable, "routines.list").is_err());
        let listed = readable_routines(&[unreadable, readable], "routines.list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id.as_str(), "readable");
    }

    #[test]
    fn runs_list_sections_and_status_filter() {
        let store = store();
        let active = store
            .dispatch("runs", "list", &json!({"filter": "active"}))
            .unwrap();
        let rows = active["runs"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["runId"], "run_fixture_active");
        assert_eq!(rows[0]["botName"], "Chief");
        assert_eq!(rows[0]["promptSnippet"], "Summarize the plan");

        let recent = store
            .dispatch("runs", "list", &json!({"filter": "recent"}))
            .unwrap();
        assert_eq!(recent["runs"].as_array().unwrap().len(), 3);

        // A status outside the section reads empty (TS listSpaceRuns).
        let mismatched = store
            .dispatch(
                "runs",
                "list",
                &json!({"filter": "active", "status": "completed"}),
            )
            .unwrap();
        assert!(mismatched["runs"].as_array().unwrap().is_empty());

        let failed = store
            .dispatch(
                "runs",
                "list",
                &json!({"filter": "recent", "status": "failed"}),
            )
            .unwrap();
        let failed_rows = failed["runs"].as_array().unwrap();
        assert_eq!(failed_rows.len(), 1);
        assert_eq!(failed_rows[0]["runId"], "run_fixture_hist_1");

        let err = store.dispatch("runs", "list", &json!({})).unwrap_err();
        assert_eq!((err.code, err.status), ("BAD_REQUEST", 400));
    }

    #[test]
    fn runs_get_and_cancel_transitions() {
        let store = store();
        let run = store
            .dispatch("runs", "get", &json!({"runId": "run_fixture_active"}))
            .unwrap();
        assert_eq!(run["status"], "running");
        assert_eq!(run["threadId"], "thread_fixture_chief");
        assert_eq!(run["taskId"], "task_run_fixture_active");

        let missing = store
            .dispatch("runs", "get", &json!({"runId": "run_nope"}))
            .unwrap_err();
        assert_eq!((missing.code, missing.status), ("NOT_FOUND", 404));

        let empty = store
            .dispatch("runs", "get", &json!({"runId": ""}))
            .unwrap_err();
        assert_eq!((empty.code, empty.status), ("BAD_REQUEST", 400));

        let cancelled = store
            .dispatch("runs", "cancel", &json!({"runId": "run_fixture_active"}))
            .unwrap();
        assert_eq!(cancelled, json!({"ok": true}));
        let after = store
            .dispatch("runs", "get", &json!({"runId": "run_fixture_active"}))
            .unwrap();
        assert_eq!(after["status"], "cancelled");
        assert!(after["completedAt"].as_str().is_some_and(|v| !v.is_empty()));

        // Idempotent re-cancel; finished runs conflict.
        let again = store
            .dispatch("runs", "cancel", &json!({"runId": "run_fixture_active"}))
            .unwrap();
        assert_eq!(again, json!({"ok": true}));
        let done = store
            .dispatch("runs", "cancel", &json!({"runId": "run_fixture_done"}))
            .unwrap_err();
        assert_eq!((done.code, done.status), ("CONFLICT", 409));
        let active_now = store
            .dispatch("runs", "list", &json!({"filter": "active"}))
            .unwrap();
        assert!(active_now["runs"].as_array().unwrap().is_empty());
    }

    #[test]
    fn routines_crud_pause_resume_and_validation() {
        let store = store();
        let list = store
            .dispatch("routines", "list", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);

        // No trigger at all is the TS ROUTINE_TRIGGER_REQUIRED refusal.
        let no_trigger = store
            .dispatch(
                "routines",
                "create",
                &json!({"botId": "bot_fixture_chief", "name": "N", "prompt": "p"}),
            )
            .unwrap_err();
        assert_eq!((no_trigger.code, no_trigger.status), ("BAD_REQUEST", 400));
        assert!(no_trigger.message.contains(ROUTINE_TRIGGER_REQUIRED));

        let unpaired = store
            .dispatch(
                "routines",
                "create",
                &json!({
                    "botId": "bot_fixture_chief", "name": "N", "prompt": "p",
                    "crons": ["0 9 * * *"], "modelProvider": "openai"
                }),
            )
            .unwrap_err();
        assert_eq!(unpaired.status, 400);

        let created = store
            .dispatch(
                "routines",
                "create",
                &json!({
                    "botId": "bot_fixture_chief", "name": "Weekly sync", "prompt": "Post updates",
                    "crons": ["0 10 * * 1"], "active": true,
                    "modelProvider": "openai", "modelId": "gpt-5"
                }),
            )
            .unwrap();
        assert_eq!(created["name"], "Weekly sync");
        assert_eq!(created["active"], true);
        assert_eq!(created["timezone"], "UTC");
        assert_eq!(created["modelId"], "gpt-5");
        let routine_id = created["id"].as_str().unwrap().to_owned();

        // Pause / resume flip `active`; resume does not invent triggers.
        let paused = store
            .dispatch("routines", "pause", &json!({"routineId": routine_id}))
            .unwrap();
        assert_eq!(paused["active"], false);
        let resumed = store
            .dispatch("routines", "resume", &json!({"routineId": routine_id}))
            .unwrap();
        assert_eq!(resumed["active"], true);

        // Explicit nulls clear the model pair; a lone provider is refused.
        let bad_clear = store
            .dispatch(
                "routines",
                "update",
                &json!({"routineId": routine_id, "modelProvider": null}),
            )
            .unwrap_err();
        assert_eq!(bad_clear.status, 400);
        // A refused update leaves the stored routine untouched.
        let untouched = store
            .dispatch(
                "routines",
                "update",
                &json!({"routineId": routine_id, "name": "Weekly sync"}),
            )
            .unwrap();
        assert_eq!(untouched["modelProvider"], "openai");
        assert_eq!(untouched["modelId"], "gpt-5");
        let cleared = store
            .dispatch(
                "routines",
                "update",
                &json!({"routineId": routine_id, "modelProvider": null, "modelId": null}),
            )
            .unwrap();
        assert_eq!(cleared["modelProvider"], Value::Null);
        assert_eq!(cleared["modelId"], Value::Null);

        let missing = store
            .dispatch("routines", "pause", &json!({"routineId": "routine_nope"}))
            .unwrap_err();
        assert_eq!((missing.code, missing.status), ("NOT_FOUND", 404));

        let removed = store
            .dispatch("routines", "remove", &json!({"routineId": routine_id}))
            .unwrap();
        assert_eq!(removed, json!({"ok": true}));
        let gone = store
            .dispatch("routines", "remove", &json!({"routineId": routine_id}))
            .unwrap_err();
        assert_eq!(gone.status, 404);
    }

    #[test]
    fn routines_history_paging_and_test_run_nonce() {
        let store = store();
        let page1 = store
            .dispatch(
                "routines",
                "history",
                &json!({"routineId": "routine_fixture_morning", "limit": 2}),
            )
            .unwrap();
        let runs = page1["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0]["id"], "run_fixture_done");
        assert_eq!(runs[0]["status"], "completed");
        let cursor = page1["nextCursor"].clone();
        assert_eq!(cursor["id"], "run_fixture_hist_2");

        let page2 = store
            .dispatch(
                "routines",
                "history",
                &json!({"routineId": "routine_fixture_morning", "limit": 2, "before": cursor}),
            )
            .unwrap();
        let runs2 = page2["runs"].as_array().unwrap();
        assert_eq!(runs2.len(), 1);
        assert_eq!(runs2[0]["id"], "run_fixture_hist_1");
        assert_eq!(runs2[0]["status"], "failed");
        assert_eq!(page2["nextCursor"], Value::Null);

        let bad_limit = store
            .dispatch(
                "routines",
                "history",
                &json!({"routineId": "routine_fixture_morning", "limit": 21}),
            )
            .unwrap_err();
        assert_eq!(bad_limit.status, 400);
        let missing = store
            .dispatch("routines", "history", &json!({"routineId": "routine_nope"}))
            .unwrap_err();
        assert_eq!(missing.status, 404);

        // runs.history shares the shape.
        let via_runs = store
            .dispatch(
                "runs",
                "history",
                &json!({"routineId": "routine_fixture_morning"}),
            )
            .unwrap();
        assert_eq!(via_runs["runs"].as_array().unwrap().len(), 3);

        let first = store
            .dispatch(
                "routines",
                "testRun",
                &json!({"routineId": "routine_fixture_morning", "clientNonce": "n1"}),
            )
            .unwrap();
        let retry = store
            .dispatch(
                "routines",
                "testRun",
                &json!({"routineId": "routine_fixture_morning", "clientNonce": "n1"}),
            )
            .unwrap();
        assert_eq!(first, retry);
        assert_eq!(first["groupId"], Value::Null);
        let queued = store
            .dispatch("runs", "get", &json!({"runId": first["runId"]}))
            .unwrap();
        assert_eq!(queued["status"], "queued");
        assert_eq!(queued["trigger"], "routine");
    }

    #[test]
    fn routines_stop_run_cancels_only_matching_run() {
        let store = store();
        let stopped = store
            .dispatch(
                "routines",
                "testRun",
                &json!({"routineId": "routine_fixture_morning"}),
            )
            .unwrap();
        let run_id = stopped["runId"].as_str().unwrap();
        let ok = store
            .dispatch(
                "routines",
                "stopRun",
                &json!({
                    "botId": "bot_fixture_chief",
                    "routineId": "routine_fixture_morning",
                    "runId": run_id
                }),
            )
            .unwrap();
        assert_eq!(ok, json!({"ok": true}));
        let after = store
            .dispatch("runs", "get", &json!({"runId": run_id}))
            .unwrap();
        assert_eq!(after["status"], "cancelled");

        // Wrong bot: still ok, run untouched (TS findFirst miss).
        let second = store
            .dispatch(
                "routines",
                "testRun",
                &json!({"routineId": "routine_fixture_morning"}),
            )
            .unwrap();
        let run2 = second["runId"].as_str().unwrap().to_owned();
        let ok2 = store
            .dispatch(
                "routines",
                "stopRun",
                &json!({
                    "botId": "bot_fixture_helper",
                    "routineId": "routine_fixture_morning",
                    "runId": run2
                }),
            )
            .unwrap();
        assert_eq!(ok2, json!({"ok": true}));
        let after2 = store
            .dispatch("runs", "get", &json!({"runId": run2}))
            .unwrap();
        assert_eq!(after2["status"], "queued");

        let missing_routine = store
            .dispatch(
                "routines",
                "stopRun",
                &json!({
                    "botId": "bot_fixture_chief",
                    "routineId": "routine_nope",
                    "runId": run2
                }),
            )
            .unwrap_err();
        assert_eq!(missing_routine.status, 404);
    }

    #[test]
    fn skills_list_catalog_and_get_validation() {
        let store = store();
        let taught = store
            .dispatch("skills", "list", &json!({"botId": "bot_fixture_chief"}))
            .unwrap();
        assert_eq!(taught.as_array().unwrap().len(), 1);
        assert_eq!(taught[0]["status"], "draft");
        assert_eq!(
            taught[0]["playbook"]["whenToUse"],
            "When a new user arrives"
        );

        let none = store
            .dispatch("skills", "list", &json!({"botId": "bot_fixture_helper"}))
            .unwrap();
        assert!(none.as_array().unwrap().is_empty());

        let got = store
            .dispatch(
                "skills",
                "get",
                &json!({"skillId": "taught_fixture_onboard"}),
            )
            .unwrap();
        assert_eq!(got["name"], "Onboarding flow");
        let missing = store
            .dispatch("skills", "get", &json!({"skillId": "skill_nope"}))
            .unwrap_err();
        assert_eq!((missing.code, missing.status), ("NOT_FOUND", 404));

        // Catalog entries drop content/dates (AgentSkillCatalogEntry).
        let catalog = store.dispatch("agentSkills", "list", &Value::Null).unwrap();
        let entries = catalog.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[0].get("content").is_none());
        assert!(entries[0].get("createdAt").is_none());
        assert_eq!(entries[0]["source"], "user");
        assert_eq!(entries[0]["readOnly"], false);
        assert_eq!(entries[1]["source"], "builtin");

        let by_name = store
            .dispatch("agentSkills", "get", &json!({"name": "Email triage"}))
            .unwrap();
        assert!(
            by_name["content"]
                .as_str()
                .is_some_and(|c| c.contains("Email triage"))
        );
        let neither = store
            .dispatch("agentSkills", "get", &json!({}))
            .unwrap_err();
        assert_eq!((neither.code, neither.status), ("BAD_REQUEST", 400));
        assert!(neither.message.contains("Provide skillId or name"));
        let unknown = store
            .dispatch("agentSkills", "get", &json!({"skillId": "skill_nope"}))
            .unwrap_err();
        assert_eq!(unknown.status, 404);
    }

    #[test]
    fn models_catalog_list_for_role_and_credentials() {
        let store = store();
        let catalog = store.dispatch("models", "list", &Value::Null).unwrap();
        let entries = catalog.as_array().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["provider"], "openai");
        assert_eq!(entries[0]["id"], "gpt-5");
        assert_eq!(entries[0]["billing"], "included");
        assert_eq!(entries[0]["contextWindow"], 400000);

        let main = store
            .dispatch("models", "forRole", &json!({"role": "main"}))
            .unwrap();
        assert_eq!(main.as_array().unwrap().len(), 2);
        let bad_role = store
            .dispatch("models", "forRole", &json!({"role": "bogus"}))
            .unwrap_err();
        assert_eq!((bad_role.code, bad_role.status), ("BAD_REQUEST", 400));

        let credentials = store
            .dispatch("models", "credentials", &Value::Null)
            .unwrap();
        let creds = credentials.as_array().unwrap();
        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0]["hasKey"], true);
        assert_eq!(creds[0]["isDefault"], true);
        assert_eq!(creds[0]["modelId"], "gpt-5");
        // Secrets never serialize: no key material field on the wire type.
        assert!(creds[0].get("apiKey").is_none());
    }

    #[tokio::test]
    async fn router_envelope_and_typed_errors() {
        let app = router();
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/routines/list")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"json": {"botId": "bot_fixture_chief"}}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["json"].as_array().unwrap().len(), 2);
        assert_eq!(body["json"][0]["id"], "routine_fixture_morning");

        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/rpc/agentSkills/get")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"json": {}}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["code"], "BAD_REQUEST");
        assert_eq!(body["status"], 400);
    }
}
