//! Run trust loaders (TOOL-5 T5-6 to T5-9): the
//! owner's words, trusted sites and connectors, the
//! saved approval rules and mode preference, and
//! whether outside content has entered the run. TS:
//! `runs/assembly/run-trust.ts`.
//!
//! Deviations: a messaging run's owner chat-app message
//! blocks are not carried in the Rust run scope, so
//! messaging owner words read empty; sealed routine
//! prompts that cannot be opened read as their stored
//! text.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use sqlx::{PgPool, Row};

use rakazo_auth::content_crypto::ContentLocation;
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::integrations::ActionApprovalRule;
use rakazo_core::approval_policy::SITE_SENDING_TOOLS;
use rakazo_core::approvals::connector_kind_from_tool_name;
use rakazo_core::sites::{sites_in_text, url_site};
use rakazo_db::approval_settings::{
    AutoReviewPreference, DEFAULT_AUTO_REVIEW_PREFERENCE, MemberScope, read_effective,
};
use rakazo_db::run_input::ask_block::{is_approval_ask, is_secret_ask, resolve_ask_choice};

use super::super::context::{RunScope, RunSource};

/// TS `BACKGROUND_HELPER_TRIGGER` / `HELPER_RESULT_TRIGGER`.
const HELPER_TRIGGERS: [&str; 2] = ["helper", "helper_result"];

/// TS `ROUTINE_WATCH_NOTE_START`.
const ROUTINE_WATCH_NOTE_START: &str = "\n\nThis run was started because something you watch changed (";

/// Effect statuses that count as passed (TS
/// `PASSED_EFFECT_STATUSES`).
const PASSED_EFFECT_STATUSES: [&str; 4] = ["approved", "executing", "uncertain", "completed"];

/// Approval and trust lookups a run's tool calls share,
/// each loaded at most once.
pub struct RunTrust {
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    space_id: String,
    user_id: String,
    bot_id: String,
    run_id: String,
    thread_id: String,
    task_id: Option<String>,
    trigger: String,
    routine_id: Option<String>,
    source_message_id: Option<String>,
    owner_started_run: bool,
    messaging_channel_run: bool,
    rules: Mutex<Option<Vec<ActionApprovalRule>>>,
    preference: Mutex<Option<AutoReviewPreference>>,
    owner_words: Mutex<Option<Arc<String>>>,
    trusted_sites: Mutex<Option<BTreeSet<String>>>,
    trusted_connectors: Mutex<Option<BTreeSet<String>>>,
    earlier_attempt: Mutex<Option<bool>>,
}

impl RunTrust {
    pub fn new(
        pool: PgPool,
        ring: Option<Arc<ContentKeyRing>>,
        run: &RunScope,
        source: RunSource,
    ) -> Self {
        Self {
            pool,
            ring,
            space_id: run.space_id.clone(),
            user_id: run.user_id.clone(),
            bot_id: run.bot_id.clone(),
            run_id: run.run_id.clone(),
            thread_id: run.thread_id.clone(),
            task_id: run.task_id.clone(),
            trigger: run.trigger.clone(),
            routine_id: run.routine_id.clone(),
            source_message_id: run.source_message_id.clone(),
            owner_started_run: matches!(
                source,
                RunSource::OwnerStarted | RunSource::PrivateChat | RunSource::Group
            ),
            messaging_channel_run: run.trigger == "messaging",
            rules: Mutex::new(None),
            preference: Mutex::new(None),
            owner_words: Mutex::new(None),
            trusted_sites: Mutex::new(None),
            trusted_connectors: Mutex::new(None),
            earlier_attempt: Mutex::new(None),
        }
    }

    fn scope(&self) -> MemberScope<'_> {
        MemberScope {
            user_id: &self.user_id,
            space_id: &self.space_id,
        }
    }

    /// The effective rules and mode preference, loaded
    /// once per snapshot (ACC-5 `read_effective`).
    async fn load_effective(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        if self.rules.lock().map(|slot| slot.is_some()).unwrap_or(false)
            && self.preference.lock().map(|slot| slot.is_some()).unwrap_or(false)
        {
            return Ok(());
        }
        let mut tx = self.pool.begin().await?;
        let (_scope, rules, preference) = read_effective(&mut tx, &self.scope()).await?;
        let _ = tx.commit().await;
        if let Ok(mut slot) = self.rules.lock() {
            *slot = Some(rules);
        }
        if let Ok(mut slot) = self.preference.lock() {
            *slot = Some(preference.unwrap_or(DEFAULT_AUTO_REVIEW_PREFERENCE));
        }
        Ok(())
    }

    pub async fn load_approval_rules(&self) -> Result<Vec<ActionApprovalRule>, Box<dyn std::error::Error + Send + Sync>> {
        self.load_effective().await?;
        Ok(self
            .rules
            .lock()
            .ok()
            .and_then(|slot| slot.clone())
            .unwrap_or_default())
    }

    /// After the run itself changes a rule, later calls
    /// in this attempt read the rules again.
    pub fn forget_rules(&self) {
        if let Ok(mut slot) = self.rules.lock() {
            *slot = None;
        }
        if let Ok(mut slot) = self.preference.lock() {
            *slot = None;
        }
    }

    pub async fn load_auto_review_preference(
        &self,
    ) -> Result<AutoReviewPreference, Box<dyn std::error::Error + Send + Sync>> {
        self.load_effective().await?;
        Ok(self
            .preference
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .unwrap_or(DEFAULT_AUTO_REVIEW_PREFERENCE))
    }

    /// The run has more than one attempt (T5-8).
    pub async fn earlier_attempt(&self) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(slot) = self.earlier_attempt.lock()
            && let Some(value) = *slot
        {
            return Ok(value);
        }
        let count: i64 = sqlx::query_scalar(r#"SELECT count(*) FROM attempts WHERE "runId" = $1"#)
            .bind(&self.run_id)
            .fetch_one(&self.pool)
            .await?;
        let value = count > 1;
        if let Ok(mut slot) = self.earlier_attempt.lock() {
            *slot = Some(value);
        }
        Ok(value)
    }

    /// Channel and webhook text this run took in
    /// mid-turn is not the owner's.
    pub async fn received_outside_message(&self) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let found: bool = sqlx::query_scalar(
            r#"SELECT EXISTS(
                 SELECT 1 FROM steering_messages
                 WHERE "runId" = $1 AND "claimedAt" IS NOT NULL
                   AND ("originTrigger" IS NOT NULL
                        OR EXISTS (SELECT 1 FROM messages m
                                   WHERE m.id = steering_messages."messageId"
                                     AND m.blocks::text LIKE '%channel_message%')))"#,
        )
        .bind(&self.run_id)
        .fetch_one(&self.pool)
        .await?;
        Ok(found)
    }

    /// Open a message's stored blocks (sealed rows open
    /// under the space key when a ring is configured).
    fn open_blocks(&self, message_id: &str, stored: &Value) -> Vec<Value> {
        let opened = match &self.ring {
            Some(ring) => match rakazo_auth::content_rows::open_json_located(
                ring,
                &ContentLocation {
                    table: "messages".to_owned(),
                    column: "blocks".to_owned(),
                    row_id: message_id.to_owned(),
                    owner: self.thread_id.clone(),
                },
                &self.space_id,
                stored,
            ) {
                Ok(opened) => opened,
                Err(_) => return Vec::new(),
            },
            None => stored.clone(),
        };
        opened.as_array().cloned().unwrap_or_default()
    }

    /// A message's role, author, thread, and text-block
    /// contents joined by newline.
    async fn message_text(
        &self,
        message_id: &str,
    ) -> Result<Option<(String, String, String, String)>, Box<dyn std::error::Error + Send + Sync>> {
        let row = sqlx::query(
            r#"SELECT role, "authorUserId", "threadId", blocks FROM messages WHERE id = $1"#,
        )
        .bind(message_id)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let role: String = row.try_get("role")?;
        let author: Option<String> = row.try_get("authorUserId")?;
        let thread: String = row.try_get("threadId")?;
        let stored: Value = row.try_get("blocks")?;
        let entries = self.open_blocks(message_id, &stored);
        let text = entries
            .iter()
            .filter_map(|block| {
                (block.get("kind").and_then(Value::as_str) == Some("text"))
                    .then(|| block.get("text").and_then(Value::as_str).unwrap_or_default())
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n");
        Ok(Some((role, author.unwrap_or_default(), thread, text)))
    }

    /// The run's task prompt, opened when sealed.
    async fn task_prompt(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        let Some(task_id) = &self.task_id else {
            return Ok(String::new());
        };
        let prompt: Option<String> =
            sqlx::query_scalar(r#"SELECT prompt FROM tasks WHERE id = $1"#)
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await?;
        let Some(prompt) = prompt else {
            return Ok(String::new());
        };
        Ok(self.open_sealed_text("tasks", "prompt", task_id, &prompt))
    }

    fn open_sealed_text(&self, table: &str, column: &str, row_id: &str, stored: &str) -> String {
        let Some(ring) = &self.ring else {
            return stored.to_owned();
        };
        let Some(key) = ring.current_for_space(&self.space_id) else {
            return stored.to_owned();
        };
        rakazo_auth::content_crypto::open_text(
            &key,
            &ContentLocation {
                table: table.to_owned(),
                column: column.to_owned(),
                row_id: row_id.to_owned(),
                owner: self.thread_id.clone(),
            },
            stored,
        )
        .unwrap_or_else(|_| stored.to_owned())
    }

    /// The origin run's starting message for a delegated
    /// (helper) run, following the delegation chain.
    async fn helper_origin_words(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if self.messaging_channel_run {
            return Ok(String::new());
        }
        let mut current: Option<String> = sqlx::query_scalar(
            r#"SELECT "delegatedFromRunId" FROM runs WHERE id = $1"#,
        )
        .bind(&self.run_id)
        .fetch_optional(&self.pool)
        .await?;
        for _ in 0..2 {
            let Some(id) = current.clone() else {
                return Ok(String::new());
            };
            let row = sqlx::query(
                r#"SELECT trigger, "delegatedFromRunId", "sourceMessageId", "threadId"
                   FROM runs
                   WHERE id = $1 AND "botId" = $2 AND "spaceId" = $3 AND "userId" = $4"#,
            )
            .bind(&id)
            .bind(&self.bot_id)
            .bind(&self.space_id)
            .bind(&self.user_id)
            .fetch_optional(&self.pool)
            .await?;
            let Some(row) = row else {
                return Ok(String::new());
            };
            let trigger: String = row.try_get("trigger")?;
            if !HELPER_TRIGGERS.contains(&trigger.as_str()) {
                let source_id: Option<String> = row.try_get("sourceMessageId")?;
                let origin_thread: String = row.try_get("threadId")?;
                let Some(source_id) = source_id else {
                    return Ok(String::new());
                };
                return match self.message_text(&source_id).await? {
                    Some((role, author, thread, text))
                        if role == "user" && author == self.user_id && thread == origin_thread =>
                    {
                        Ok(text)
                    }
                    _ => Ok(String::new()),
                };
            }
            current = row.try_get("delegatedFromRunId")?;
        }
        Ok(String::new())
    }

    /// TS `startingOwnerWords` (messaging chat-app
    /// blocks are not carried in the Rust run scope).
    async fn starting_owner_words(&self) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
        if self.owner_started_run
            && !self.messaging_channel_run
            && let Some(source_id) = &self.source_message_id
            && let Some((role, _author, _thread, text)) = self.message_text(source_id).await?
            && role == "user"
        {
            return Ok(text);
        }
        if self.trigger == "routine" {
            let prompt = self.task_prompt().await?;
            return Ok(routine_task_instructions(&prompt));
        }
        if self.trigger == "webhook" {
            let prompt = self.task_prompt().await?;
            let rows = sqlx::query(
                r#"SELECT id, name, prompt FROM routines
                   WHERE "botId" = $1 AND "spaceId" = $2 AND "userId" = $3"#,
            )
            .bind(&self.bot_id)
            .bind(&self.space_id)
            .bind(&self.user_id)
            .fetch_all(&self.pool)
            .await?;
            let routines: Vec<(String, String)> = rows
                .iter()
                .map(|row| {
                    let name: String = row.get("name");
                    let prompt: String = row.get("prompt");
                    let id: String = row.get("id");
                    (name, self.open_sealed_text("routines", "prompt", &id, &prompt))
                })
                .collect();
            return Ok(inbound_routine_prompts(&prompt, &routines).join("\n\n"));
        }
        Ok(String::new())
    }

    /// What the owner typed into this run's own
    /// question cards (picked options are the bot's
    /// wording and do not count).
    async fn owner_typed_answers(&self) -> Result<Vec<String>, Box<dyn std::error::Error + Send + Sync>> {
        let rows = sqlx::query(
            r#"SELECT id, blocks FROM messages
               WHERE "threadId" = $1 AND "runId" = $2 AND role = 'bot'
               ORDER BY seq ASC"#,
        )
        .bind(&self.thread_id)
        .bind(&self.run_id)
        .fetch_all(&self.pool)
        .await?;
        let mut answers = Vec::new();
        for row in rows {
            let message_id: String = row.try_get("id")?;
            let stored: Value = row.try_get("blocks")?;
            for block in self.open_blocks(&message_id, &stored) {
                let Some(answer) = block.get("answer").and_then(Value::as_str) else {
                    continue;
                };
                if block.get("kind").and_then(Value::as_str) != Some("ask")
                    || block.get("status").and_then(Value::as_str) != Some("answered")
                    || truthy(block.get("dismissed"))
                    || truthy(block.get("expired"))
                    || !is_question_ask_block(&block)
                    || answer.trim().is_empty()
                {
                    continue;
                }
                let actions = block
                    .get("actions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if resolve_ask_choice(answer, &actions).is_none() {
                    answers.push(answer.to_owned());
                }
            }
        }
        Ok(answers)
    }

    /// The owner's own words for this run (T5-7).
    pub async fn load_owner_words(&self) -> Result<Arc<String>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(slot) = self.owner_words.lock()
            && let Some(words) = slot.clone()
        {
            return Ok(words);
        }
        let words = if HELPER_TRIGGERS.contains(&self.trigger.as_str()) {
            self.helper_origin_words().await?
        } else {
            let started = self.starting_owner_words().await?;
            if !self.owner_started_run || self.messaging_channel_run {
                started
            } else {
                let mut parts = vec![started];
                parts.extend(self.owner_typed_answers().await?);
                parts
                    .into_iter()
                    .filter(|text| !text.trim().is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n")
            }
        };
        let words = Arc::new(words);
        if let Ok(mut slot) = self.owner_words.lock() {
            *slot = Some(Arc::clone(&words));
        }
        Ok(words)
    }

    /// Sites the run was given, plus sites of passed
    /// site-sending effects (review-passed excluded).
    pub async fn load_trusted_sites(&self) -> Result<Arc<BTreeSet<String>>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(slot) = self.trusted_sites.lock()
            && let Some(sites) = slot.clone()
        {
            return Ok(Arc::new(sites));
        }
        let mut sites = sites_in_text(&self.load_owner_words().await?);
        let rows = sqlx::query(
            r#"SELECT request, "reviewDecision" FROM external_effects
               WHERE "runId" = $1 AND kind = ANY($2) AND status = ANY($3)"#,
        )
        .bind(&self.run_id)
        .bind(SITE_SENDING_TOOLS)
        .bind(PASSED_EFFECT_STATUSES)
        .fetch_all(&self.pool)
        .await?;
        for row in rows {
            let review: Option<String> = row.try_get("reviewDecision")?;
            if review.as_deref() == Some("pass") {
                continue;
            }
            let request: Value = row.try_get("request")?;
            if let Some(site) = request
                .get("url")
                .and_then(Value::as_str)
                .and_then(url_site)
            {
                sites.insert(site);
            }
        }
        if let Ok(mut slot) = self.trusted_sites.lock() {
            *slot = Some(sites.clone());
        }
        Ok(Arc::new(sites))
    }

    /// Mark a site given for this run (T5-29).
    pub fn mark_site_trusted(&self, site: &str) {
        if let Ok(mut slot) = self.trusted_sites.lock()
            && let Some(sites) = slot.as_mut()
        {
            sites.insert(site.to_owned());
        }
    }

    /// Whether a routine prompt names a site this run
    /// was not given and no always-allow site rule covers.
    pub async fn routine_names_new_site(&self, prompt: &str) -> Result<bool, Box<dyn std::error::Error + Send + Sync>> {
        let trusted = self.load_trusted_sites().await?;
        let rules = self.load_approval_rules().await?;
        Ok(sites_in_text(prompt)
            .into_iter()
            .any(|site| !trusted.contains(&site) && !rakazo_core::approval_policy::site_always_allowed(&rules, &site, None)))
    }

    /// Connector trust keys from this run's passed
    /// effects (T5-6/T5-9). Deviation: every passed kind
    /// contributes keys; built-in kinds key harmlessly
    /// because the gate only consults connector keys.
    pub async fn load_trusted_connectors(&self) -> Result<Arc<BTreeSet<String>>, Box<dyn std::error::Error + Send + Sync>> {
        if let Ok(slot) = self.trusted_connectors.lock()
            && let Some(keys) = slot.clone()
        {
            return Ok(Arc::new(keys));
        }
        let rows = sqlx::query(
            r#"SELECT kind, request, "batchActions" FROM external_effects
               WHERE "runId" = $1 AND status = ANY($2)"#,
        )
        .bind(&self.run_id)
        .bind(PASSED_EFFECT_STATUSES)
        .fetch_all(&self.pool)
        .await?;
        let mut keys = BTreeSet::new();
        for row in rows {
            let kind: String = row.try_get("kind")?;
            let request: Value = row.try_get("request")?;
            let batch: Option<Value> = row.try_get("batchActions")?;
            let actions = stored_batch_action_names(batch.as_ref());
            let route = request_route(&request);
            let connector_kind = connector_kind_from_tool_name(&kind, &[]);
            keys.extend(connector_trust_keys(
                actions.as_deref(),
                route.as_ref(),
                &connector_kind,
                &[],
            ));
        }
        if let Ok(mut slot) = self.trusted_connectors.lock() {
            *slot = Some(keys.clone());
        }
        Ok(Arc::new(keys))
    }

    /// Mark connections trusted for this run (T5-29).
    pub fn mark_connectors_trusted(&self, new_keys: &[String]) {
        if let Ok(mut slot) = self.trusted_connectors.lock()
            && let Some(keys) = slot.as_mut()
        {
            keys.extend(new_keys.iter().cloned());
        }
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(true)) => true,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|n| n != 0.0),
        Some(_) => true,
        None => false,
    }
}

/// TS `isQuestionAskBlock`.
fn is_question_ask_block(block: &Value) -> bool {
    block.get("kind").and_then(Value::as_str) == Some("ask")
        && !is_secret_ask(block)
        && !truthy(block.get("approvalEffectId"))
        && !block.get("instructionUpdate").is_some_and(|v| !v.is_null())
        && !is_approval_ask(block)
}

/// TS `routineTaskInstructions`: the routine's own
/// instructions, before the change-trigger note.
pub fn routine_task_instructions(task_prompt: &str) -> String {
    match task_prompt.find(ROUTINE_WATCH_NOTE_START) {
        Some(index) => task_prompt[..index].to_owned(),
        None => task_prompt.to_owned(),
    }
}

/// TS `inboundRoutinePrompts` over `(name, prompt)` pairs.
pub fn inbound_routine_prompts(task_prompt: &str, routines: &[(String, String)]) -> Vec<String> {
    let mut blocks: Vec<(String, String)> = routines
        .iter()
        .map(|(name, prompt)| {
            (
                format!("Run routine \"{name}\":\n{}\n", prompt.trim()),
                prompt.trim().to_owned(),
            )
        })
        .collect();
    blocks.sort_by_key(|(block, _)| std::cmp::Reverse(block.len()));
    let mut prompts = Vec::new();
    let mut rest = task_prompt;
    loop {
        let Some((block, prompt)) = blocks.iter().find(|(block, _)| rest.starts_with(block.as_str()))
        else {
            return prompts;
        };
        prompts.push(prompt.clone());
        rest = &rest[block.len()..];
    }
}

/// The connection a connector call reaches (T5-9).
pub fn connector_trust_key(route: Option<&(String, String)>, connector_kind: &str) -> String {
    match route {
        Some((connector, resource)) => format!("resource:{connector}:{resource}"),
        None => format!("kind:{connector_kind}"),
    }
}

/// TS `connectorTrustKeys`: one key per app a batch
/// reaches; an action outside every connected app keys
/// by its own name.
pub fn connector_trust_keys(
    batch_actions: Option<&[String]>,
    route: Option<&(String, String)>,
    connector_kind: &str,
    providers: &[String],
) -> Vec<String> {
    let connection = connector_trust_key(route, connector_kind);
    let Some(actions) = batch_actions else {
        return vec![connection];
    };
    let apps: Vec<String> = providers.iter().map(|provider| provider.to_lowercase()).collect();
    actions
        .iter()
        .map(|name| {
            let action = name.to_lowercase();
            let app = apps
                .iter()
                .filter(|kind| action == kind.as_str() || action.starts_with(&format!("{kind}_")))
                .max_by_key(|kind| kind.len());
            format!("{connection}:{}", app.map_or(action.as_str(), String::as_str))
        })
        .collect()
}

/// Batch action names from a stored `batchActions`
/// column (`string` or `{path}` entries); `None` when
/// the column is absent.
fn stored_batch_action_names(batch: Option<&Value>) -> Option<Vec<String>> {
    let Some(Value::Array(items)) = batch else {
        return None;
    };
    Some(
        items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                _ => item.get("path").and_then(Value::as_str).map(str::to_owned),
            })
            .collect(),
    )
}

/// The route a stored connector request names, when
/// the bound request form carries one.
fn request_route(request: &Value) -> Option<(String, String)> {
    let candidates = [
        request.get("route"),
        request.get("args").and_then(|args| args.get("route")),
    ];
    for candidate in candidates.into_iter().flatten() {
        let connector = candidate.get("connectorId").and_then(Value::as_str);
        let resource = candidate.get("resourceId").and_then(Value::as_str);
        if let (Some(connector), Some(resource)) = (connector, resource) {
            return Some((connector.to_owned(), resource.to_owned()));
        }
    }
    None
}
