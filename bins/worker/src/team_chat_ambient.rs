//! MSG-15: one ambient decision per quiet conversation
//! (TS `TeamChat.ambientJob` and
//! `ModelTeamChatEngagementJudge`): mirror the waiting
//! messages, ignore the bot senders nobody asked to act
//! on, judge the rest (an `action` sender or the small
//! model), then promote one trigger into MSG-14's run
//! or ignore the batch, and schedule the next pass.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::StreamExt;
use serde_json::{Value, json};
use sqlx::PgPool;

use rakazo_adapters::models::allowlist::ProviderAllowlist;
use rakazo_adapters::models::registry::provider_facts;
use rakazo_adapters::{
    AgentRunModel, AgentRunRequest, AgentRuntime, AgentRuntimeEvent, PartialAdapterContext,
    UsageOperationKind, UsageRecord,
};
use rakazo_auth::content_rows::ContentKeyRing;
use rakazo_contracts::threads_external::AutomatedSenderPolicyMode;
use rakazo_core::team_chat::team_chat_ambient_prompt;
use rakazo_core::team_chat_judge::{
    JudgeDecision, JudgeMessage, judge_instructions, parse_judge_decision, parse_sender_policies,
    render_judge_prompt, sender_mode,
};
use rakazo_db::billing::{UsageAttribution, UsageObservation, record_usage};
use rakazo_db::chat_blocks::new_id;
use rakazo_db::space_hold;
use rakazo_db::team_chat::{ExternalMessageRow, TeamChatRepository};
use rakazo_db::team_chat_ambient::{AmbientBot, WaitingDigests};

use crate::dispatch::{HandlerOutcome, JobHandler};
use crate::run_context::current_time_plain;

/// The ambient decision task (TS `teamChatAmbientJob`).
pub const AMBIENT_TASK: &str = "team_chat.ambient";

const JUDGE_TIMEOUT: Duration = Duration::from_secs(20);
const AMBIENT_BATCH_MESSAGES: usize = 20;

/// The bot the judge answers for (TS the `bot` input).
#[derive(Clone, Debug)]
pub struct JudgeBot {
    pub id: String,
    pub space_id: String,
    pub user_id: String,
    pub name: String,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub model_credential_id: Option<String>,
}

impl From<&AmbientBot> for JudgeBot {
    fn from(bot: &AmbientBot) -> Self {
        Self {
            id: bot.id.clone(),
            space_id: bot.space_id.clone(),
            user_id: bot.user_id.clone(),
            name: bot.name.clone(),
            model_provider: bot.model_provider.clone(),
            model_id: bot.model_id.clone(),
            model_credential_id: bot.model_credential_id.clone(),
        }
    }
}

/// One message the judge reads.
#[derive(Clone, Debug)]
pub struct JudgeCallMessage {
    pub event_id: String,
    pub sender_id: String,
    pub sender_name: String,
    pub content: String,
}

/// One decision call (TS `TeamChatEngagementInput`).
#[derive(Clone, Debug)]
pub struct JudgeCall {
    pub bot: JudgeBot,
    pub channel_id: String,
    pub channel_name: Option<String>,
    pub rules: String,
    pub messages: Vec<JudgeCallMessage>,
}

/// Decides whether the bot should answer (TS
/// `TeamChatEngagementJudge`). An error reads as a no at
/// the call site, logged there.
pub trait EngagementJudge: Send + Sync {
    fn decide<'a>(
        &'a self,
        input: JudgeCall,
    ) -> rakazo_adapters::object_storage::BoxFuture<'a, Result<JudgeDecision, String>>;
}

/// The ambient handler: a paused space holds the job
/// (MSG-11 F13); failures retry on the job's attempts.
pub fn ambient_handler(
    pool: PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    judge: Option<Arc<dyn EngagementJudge>>,
) -> JobHandler {
    Arc::new(move |_ctx, job| {
        let pool = pool.clone();
        let ring = ring.clone();
        let judge = judge.clone();
        Box::pin(async move {
            let raw = if job.payload.get("conversationId").is_some() {
                &job.payload
            } else {
                job.payload.get("json").unwrap_or(&job.payload)
            };
            let Some(conversation_id) = raw.get("conversationId").and_then(Value::as_str) else {
                return Ok(HandlerOutcome::Ack);
            };
            let conversation_id = conversation_id.to_owned();
            run_ambient(&pool, ring, judge.as_deref(), &conversation_id).await
        })
    })
}

fn repo(pool: &PgPool, ring: &Option<Arc<ContentKeyRing>>) -> TeamChatRepository {
    match ring {
        Some(ring) => TeamChatRepository::with_keyring(pool.clone(), Some(ring.clone())),
        None => TeamChatRepository::new(pool.clone()),
    }
}

/// One ambient pass over a conversation (J2-J9).
pub async fn run_ambient(
    pool: &PgPool,
    ring: Option<Arc<ContentKeyRing>>,
    judge: Option<&dyn EngagementJudge>,
    conversation_id: &str,
) -> Result<HandlerOutcome, String> {
    let repo = repo(pool, &ring);
    let Some(conversation) = repo
        .load_ambient_conversation(conversation_id)
        .await
        .map_err(|error| error.to_string())?
    else {
        return Ok(HandlerOutcome::Ack);
    };
    if let Some(delay) = space_hold::paused_hold_secs(pool, Some(&conversation.space_id))
        .await
        .map_err(|error| error.to_string())?
    {
        return Ok(HandlerOutcome::Hold { delay_secs: delay });
    }
    let now = Utc::now();
    let available = repo
        .available(&conversation.conversation_id)
        .await
        .map_err(|error| error.to_string())?;
    let bot = if available {
        repo.load_policy_bot(&conversation.bot_id)
            .await
            .map_err(|error| error.to_string())?
    } else {
        None
    };
    let policy_bot = bot.as_ref().filter(|bot| {
        conversation
            .team_chat_ambient_enabled
            .unwrap_or(bot.team_chat_ambient_enabled)
    });
    let policies = parse_sender_policies(Some(&conversation.automated_sender_policies));
    let digests = match &policy_bot {
        Some(_) => repo
            .waiting_digests(&conversation.id, &policies, now)
            .await
            .map_err(|error| error.to_string())?,
        None => WaitingDigests::default(),
    };
    let observed = repo
        .observed_batch(&conversation.id, &digests.senders)
        .await
        .map_err(|error| error.to_string())?;
    if !observed.is_empty() {
        if available {
            for message in &observed {
                let Some((loaded, loaded_conversation)) = repo
                    .load(&message.id)
                    .await
                    .map_err(|error| error.to_string())?
                else {
                    continue;
                };
                repo.mirror_transcript(&loaded, &loaded_conversation, None)
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
        match &policy_bot {
            Some(bot) => {
                decide(&repo, &conversation, bot, &policies, judge, &observed, now).await?;
            }
            None => {
                let ids: Vec<String> = observed.iter().map(|m| m.id.clone()).collect();
                repo.mark_ignored(&ids, now.naive_utc())
                    .await
                    .map_err(|error| error.to_string())?;
            }
        }
    }
    repo.schedule_next_ambient(&conversation.id, &digests, now)
        .await
        .map_err(|error| error.to_string())?;
    Ok(HandlerOutcome::Ack)
}

/// The decision over one batch (J4-J8).
async fn decide(
    repo: &TeamChatRepository,
    conversation: &rakazo_db::team_chat_ambient::AmbientConversation,
    bot: &AmbientBot,
    policies: &rakazo_contracts::threads_external::AutomatedSenderPolicies,
    judge: Option<&dyn EngagementJudge>,
    observed: &[ExternalMessageRow],
    now: DateTime<Utc>,
) -> Result<(), String> {
    // Blank room instructions follow the bot's.
    let rules = conversation
        .team_chat_rules
        .as_deref()
        .filter(|rules| !rules.is_empty())
        .unwrap_or(&bot.team_chat_rules)
        .to_owned();
    let mut ignored: Vec<String> = Vec::new();
    let mut evaluated: Vec<&ExternalMessageRow> = Vec::new();
    for message in observed {
        let mode = if message.sender_is_bot {
            sender_mode(policies, &message.sender_id)
        } else {
            None
        };
        if message.sender_is_bot
            && !matches!(
                mode,
                Some(
                    AutomatedSenderPolicyMode::Action
                        | AutomatedSenderPolicyMode::Rollup
                        | AutomatedSenderPolicyMode::User
                )
            )
        {
            ignored.push(message.id.clone());
        } else {
            evaluated.push(message);
        }
    }
    repo.mark_ignored(&ignored, now.naive_utc())
        .await
        .map_err(|error| error.to_string())?;
    let Some(latest) = evaluated.last() else {
        return Ok(());
    };
    // Still inside the quiet window: the next pass (J9,
    // run by the caller) decides once the room is quiet.
    let quiet_after = latest.created_at.and_utc()
        + chrono::Duration::milliseconds(rakazo_db::team_chat::AMBIENT_DEBOUNCE_MS);
    if quiet_after > now {
        return Ok(());
    }
    let judged: Vec<&ExternalMessageRow> = evaluated
        .iter()
        .rev()
        .take(AMBIENT_BATCH_MESSAGES)
        .rev()
        .copied()
        .collect();
    let actionable = judged.iter().rev().find(|message| {
        message.sender_is_bot
            && sender_mode(policies, &message.sender_id) == Some(AutomatedSenderPolicyMode::Action)
    });
    let decision = match actionable {
        Some(message) => JudgeDecision {
            act: true,
            reason: Some(format!(
                "{} is configured as actionable.",
                message.sender_name
            )),
            asked_by_event_id: Some(message.provider_event_id.clone()),
        },
        None => match judge {
            Some(judge) => {
                let call = JudgeCall {
                    bot: JudgeBot::from(bot),
                    channel_id: conversation.conversation_id.clone(),
                    channel_name: conversation.display_name.clone(),
                    rules: rules.clone(),
                    messages: judged
                        .iter()
                        .map(|message| JudgeCallMessage {
                            event_id: message.provider_event_id.clone(),
                            sender_id: message.sender_id.clone(),
                            sender_name: message.sender_name.clone(),
                            content: message.content.clone(),
                        })
                        .collect(),
                };
                match judge.decide(call).await {
                    Ok(decision) => decision,
                    Err(error) => {
                        tracing::warn!(%error, "team chat engagement judge failed");
                        JudgeDecision::default()
                    }
                }
            }
            None => JudgeDecision::default(),
        },
    };
    if !decision.act {
        let ids: Vec<String> = evaluated.iter().map(|m| m.id.clone()).collect();
        repo.mark_ignored(&ids, now.naive_utc())
            .await
            .map_err(|error| error.to_string())?;
        return Ok(());
    }
    let trigger = decision
        .asked_by_event_id
        .as_deref()
        .and_then(|event_id| {
            judged
                .iter()
                .find(|message| message.provider_event_id == event_id)
        })
        .unwrap_or(latest);
    let prompt = team_chat_ambient_prompt(
        &conversation.provider,
        conversation.display_name.as_deref(),
        &rules,
        decision.reason.as_deref(),
        &judged
            .iter()
            .map(|message| rakazo_core::team_chat::AmbientPromptMessage {
                sender_name: &message.sender_name,
                content: &message.content,
            })
            .collect::<Vec<_>>(),
    );
    let batch_context = json!({
        "messageIds": judged.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        "prompt": prompt,
    })
    .to_string();
    let others: Vec<String> = evaluated
        .iter()
        .filter(|message| message.id != trigger.id)
        .map(|message| message.id.clone())
        .collect();
    let promoted = repo
        .promote_trigger(
            &trigger.id,
            decision.reason.as_deref(),
            &batch_context,
            &others,
            now.naive_utc(),
            now,
        )
        .await
        .map_err(|error| error.to_string())?;
    if promoted {
        repo.start_agent_run(&trigger.id, &["received"])
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// The deployment model from the environment (TS
/// `resolveDeploymentModel` without the credit-offerings
/// branch): provider, model and its key.
fn deployment_from_env(get: &dyn Fn(&str) -> Option<String>) -> (String, String, Option<String>) {
    let provider = get("PI_DEFAULT_PROVIDER")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "openrouter".to_owned());
    let facts = provider_facts(&provider);
    let key = facts
        .and_then(|facts| facts.deployment.as_ref())
        .and_then(|deployment| get(deployment.key_env))
        .filter(|value| !value.is_empty());
    let model = get("PI_DEFAULT_MODEL")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .or_else(|| {
            facts
                .and_then(|facts| facts.deployment.as_ref())
                .map(|deployment| deployment.default_model.to_owned())
        })
        .or_else(|| {
            provider_facts("openrouter")
                .and_then(|facts| facts.deployment.as_ref())
                .map(|deployment| deployment.default_model.to_owned())
        })
        .unwrap_or_default();
    (provider, model, key)
}

/// One stored credential opened for a model (J13's
/// secret reading, without the OAuth refresh branch).
struct CredentialParts {
    model: AgentRunModel,
    redact: Vec<String>,
}

fn model_from_secret(
    provider: &str,
    model_id: &str,
    plaintext: &str,
    allow_private_endpoint: bool,
) -> Option<CredentialParts> {
    let trimmed = plaintext.trim();
    let mut model = AgentRunModel {
        provider: provider.to_owned(),
        id: model_id.to_owned(),
        ..Default::default()
    };
    let mut redact: Vec<String> = Vec::new();
    if !trimmed.starts_with('{') {
        if trimmed.is_empty() {
            return None;
        }
        model.api_key = Some(trimmed.to_owned());
        redact.push(trimmed.to_owned());
        return Some(CredentialParts { model, redact });
    }
    let secret: Value = serde_json::from_str(trimmed).ok()?;
    match secret.get("kind").and_then(Value::as_str) {
        // OAuth refresh and CLI connections are the models
        // area's open part (J13): not served here.
        Some("oauth") | Some("cli") => return None,
        _ => {}
    }
    if let Some(api_key) = secret.get("apiKey").and_then(Value::as_str) {
        model.api_key = Some(api_key.to_owned());
        redact.push(api_key.to_owned());
    }
    if let Some(base_url) = secret.get("baseUrl").and_then(Value::as_str) {
        model.base_url = Some(base_url.to_owned());
        if secret.get("kind").and_then(Value::as_str) == Some("openai_compatible") {
            model.allow_private_endpoint = Some(allow_private_endpoint);
        }
    }
    if let Some(headers) = secret.get("headers").and_then(Value::as_object) {
        for (name, value) in headers {
            if let Some(value) = value.as_str() {
                model.headers.insert(name.clone(), value.to_owned());
                redact.push(value.to_owned());
            }
        }
    }
    model.project_id = secret
        .get("projectId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    model.region = secret
        .get("region")
        .and_then(Value::as_str)
        .map(str::to_owned);
    model.zero_data_retention = secret
        .get("zeroDataRetention")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let saved = secret
        .get("models")
        .and_then(|models| models.get(model_id))
        .filter(|settings| settings.is_object())
        .unwrap_or(&secret);
    model.context_window = saved
        .get("contextWindow")
        .and_then(Value::as_u64)
        .filter(|window| *window > 0);
    model.max_tokens = saved
        .get("maxTokens")
        .and_then(Value::as_u64)
        .filter(|tokens| *tokens > 0)
        .and_then(|tokens| u32::try_from(tokens).ok());
    model.reasoning = saved.get("reasoning").and_then(Value::as_bool);
    Some(CredentialParts { model, redact })
}

/// The model-backed judge (TS
/// `ModelTeamChatEngagementJudge`): resolves a model
/// per J13's chain on the credential-backed paths,
/// calls it without tools, and records usage as setup.
pub struct ModelJudge {
    pool: PgPool,
    runtime: Arc<dyn AgentRuntime>,
    secrets: Arc<rakazo_db::secrets::SecretStore>,
    provider_override: Option<String>,
    model_override: Option<String>,
    deployment_provider: String,
    deployment_model: String,
    deployment_key: Option<String>,
    allowlist: ProviderAllowlist,
    allow_private_endpoint: bool,
}

impl ModelJudge {
    pub fn from_env(
        pool: PgPool,
        runtime: Arc<dyn AgentRuntime>,
        secrets: Arc<rakazo_db::secrets::SecretStore>,
        get: &dyn Fn(&str) -> Option<String>,
    ) -> Self {
        let (deployment_provider, deployment_model, deployment_key) = deployment_from_env(get);
        let override_pair = match (
            get("TEAM_CHAT_JUDGE_PROVIDER"),
            get("TEAM_CHAT_JUDGE_MODEL"),
        ) {
            (Some(provider), Some(model)) => {
                let provider = provider.trim().to_owned();
                let model = model.trim().to_owned();
                (!provider.is_empty() && !model.is_empty()).then_some((provider, model))
            }
            _ => None,
        };
        Self {
            pool,
            runtime,
            secrets,
            provider_override: override_pair.as_ref().map(|(provider, _)| provider.clone()),
            model_override: override_pair.as_ref().map(|(_, model)| model.clone()),
            deployment_provider,
            deployment_model,
            deployment_key,
            allowlist: ProviderAllowlist::from_raw(
                get("RAKAZO_MODEL_PROVIDER_ALLOWLIST").as_deref(),
            ),
            allow_private_endpoint: get("MCP_ALLOW_PRIVATE_ENDPOINT").as_deref() == Some("true"),
        }
    }

    async fn credential_model(
        &self,
        user_id: &str,
        provider: &str,
        model_id: &str,
        preferred_id: Option<&str>,
    ) -> Option<CredentialParts> {
        let row = match preferred_id {
            Some(id) => sqlx::query(
                r#"SELECT c."secretId", s.ciphertext
                   FROM user_model_credentials c
                   JOIN secrets s ON s.id = c."secretId" AND s."userId" = c."userId"
                       AND s."spaceId" IS NULL AND s."organizationId" IS NULL
                   WHERE c.id = $1 AND c."userId" = $2 AND c.provider = $3"#,
            )
            .bind(id)
            .bind(user_id)
            .bind(provider)
            .fetch_optional(&self.pool)
            .await
            .ok()?,
            None => sqlx::query(
                r#"SELECT c."secretId", s.ciphertext
                   FROM user_model_credentials c
                   LEFT JOIN user_model_preferences p
                     ON p."credentialId" = c.id AND p."userId" = c."userId"
                   JOIN secrets s ON s.id = c."secretId" AND s."userId" = c."userId"
                       AND s."spaceId" IS NULL AND s."organizationId" IS NULL
                   WHERE c."userId" = $1 AND c.provider = $2
                   ORDER BY (p."modelId" = $3) DESC NULLS LAST,
                       p."updatedAt" DESC NULLS LAST,
                       c."updatedAt" DESC, c."createdAt" DESC, c.id DESC LIMIT 1"#,
            )
            .bind(user_id)
            .bind(provider)
            .bind(model_id)
            .fetch_optional(&self.pool)
            .await
            .ok()?,
        }?;
        use sqlx::Row as _;
        let secret_id: String = row.try_get("secretId").ok()?;
        let ciphertext: String = row.try_get("ciphertext").ok()?;
        let plaintext = self.secrets.load(&ciphertext, &secret_id).await.ok()?;
        model_from_secret(
            provider,
            model_id,
            plaintext.as_str(),
            self.allow_private_endpoint,
        )
    }

    /// J13's chain on the credential-backed paths: the
    /// operator override, the bot's pin with its
    /// credential, the owner's main model, then the
    /// deployment model. Organization connections and
    /// hosted credits are the models area's open part.
    async fn resolve_model(&self, bot: &JudgeBot) -> Option<CredentialParts> {
        let refused = |provider: &str| !self.allowlist.allowed(provider);
        let explicit_override = self.provider_override.is_some() && self.model_override.is_some();
        let requested: Option<(String, String)> =
            match (self.provider_override.clone(), self.model_override.clone()) {
                (Some(provider), Some(model)) => Some((provider, model)),
                _ => match (&bot.model_provider, &bot.model_id) {
                    (Some(provider), Some(model)) => Some((provider.clone(), model.clone())),
                    _ => None,
                },
            };
        if let Some((provider, model_id)) = &requested {
            let mut credential = if explicit_override {
                None
            } else if let Some(id) = bot.model_credential_id.as_deref() {
                self.credential_model(&bot.user_id, provider, model_id, Some(id))
                    .await
            } else {
                None
            };
            if credential.is_none() {
                credential = self
                    .credential_model(&bot.user_id, provider, model_id, None)
                    .await;
            }
            let pinned = explicit_override || !refused(provider);
            if pinned {
                if let Some(parts) = credential {
                    return Some(parts);
                }
                if explicit_override {
                    let mut model = AgentRunModel {
                        provider: provider.clone(),
                        id: model_id.clone(),
                        ..Default::default()
                    };
                    let mut redact = Vec::new();
                    if *provider == self.deployment_provider {
                        model.api_key = self.deployment_key.clone();
                        if let Some(key) = &self.deployment_key {
                            redact.push(key.clone());
                        }
                    }
                    return Some(CredentialParts { model, redact });
                }
            }
        }
        // The owner's main model on its own credential.
        let main: Option<(String, String, String)> = sqlx::query_as(
            r#"SELECT c.provider, p."modelId", p."credentialId"
               FROM user_model_preferences p
               JOIN user_model_credentials c ON c.id = p."credentialId"
               WHERE p."userId" = $1 AND p."modelId" IS NOT NULL
               ORDER BY p."updatedAt" DESC LIMIT 1"#,
        )
        .bind(&bot.user_id)
        .fetch_optional(&self.pool)
        .await
        .ok()
        .flatten();
        if let Some((provider, model_id, credential_id)) = main {
            let org_connection: Option<Option<String>> = sqlx::query_scalar(
                r#"SELECT "organizationModelConnectionId" FROM space_members
                   WHERE "spaceId" = $1 AND "userId" = $2"#,
            )
            .bind(&bot.space_id)
            .bind(&bot.user_id)
            .fetch_optional(&self.pool)
            .await
            .ok()
            .flatten();
            if org_connection.flatten().is_some() {
                // Organization keys resolve in the models
                // area (J13); never spend behind them here.
                return None;
            }
            if !refused(&provider)
                && let Some(parts) = self
                    .credential_model(&bot.user_id, &provider, &model_id, Some(&credential_id))
                    .await
            {
                return Some(parts);
            }
        }
        if self.deployment_provider.is_empty() || self.deployment_model.is_empty() {
            return None;
        }
        let mut redact = Vec::new();
        if let Some(key) = &self.deployment_key {
            redact.push(key.clone());
        }
        Some(CredentialParts {
            model: AgentRunModel {
                provider: self.deployment_provider.clone(),
                id: self.deployment_model.clone(),
                api_key: self.deployment_key.clone(),
                ..Default::default()
            },
            redact,
        })
    }
}

fn usage_observation(record: &UsageRecord) -> UsageObservation {
    UsageObservation {
        provider_request_id: record.usage.provider_request_id.clone(),
        provider: record.provider.clone(),
        model: record.model.clone(),
        agent_id: record.agent_id.clone(),
        operation_kind: Some("setup".to_owned()),
        call_id: record.call_id.clone(),
        input_tokens: record.usage.input_tokens.map(|v| v as i64),
        output_tokens: record.usage.output_tokens.map(|v| v as i64),
        cache_read_tokens: record.usage.cache_read_tokens.map(|v| v as i64),
        cache_write_tokens: record.usage.cache_write_tokens.map(|v| v as i64),
        cache_write_1h_tokens: record.usage.cache_write_1h_tokens.map(|v| v as i64),
        reasoning_tokens: record.usage.reasoning_tokens.map(|v| v as i64),
        total_tokens: record.usage.total_tokens.map(|v| v as i64),
        cost_usd: record.usage.cost_usd,
        cost_source: record.usage.cost_source.clone(),
        pricing_version: record.usage.pricing_version.clone(),
        pricing_snapshot: record.usage.pricing_snapshot.clone(),
        ..Default::default()
    }
}

impl EngagementJudge for ModelJudge {
    fn decide<'a>(
        &'a self,
        input: JudgeCall,
    ) -> rakazo_adapters::object_storage::BoxFuture<'a, Result<JudgeDecision, String>> {
        Box::pin(async move {
            let Some(parts) = self.resolve_model(&input.bot).await else {
                return Ok(JudgeDecision::default());
            };
            let redact = parts.redact.clone();
            let outcome = self.decide_with_model(&input, parts.model).await;
            match outcome {
                Ok(text) => Ok(parse_judge_decision(Some(&text))),
                Err(error) => {
                    let message = rakazo_core::secret_values::redact_secrets(&error, &redact);
                    tracing::error!("team chat engagement judge failed: {message}");
                    Ok(JudgeDecision::default())
                }
            }
        })
    }
}

impl ModelJudge {
    async fn decide_with_model(
        &self,
        input: &JudgeCall,
        model: AgentRunModel,
    ) -> Result<String, String> {
        let timezone: Option<String> =
            sqlx::query_scalar(r#"SELECT timezone FROM "user" WHERE id = $1"#)
                .bind(&input.bot.user_id)
                .fetch_optional(&self.pool)
                .await
                .ok()
                .flatten();
        let prompt = render_judge_prompt(
            &input.bot.name,
            &input.channel_id,
            input.channel_name.as_deref(),
            &input.rules,
            &input
                .messages
                .iter()
                .map(|message| JudgeMessage {
                    event_id: &message.event_id,
                    sender_id: &message.sender_id,
                    sender_name: &message.sender_name,
                    content: &message.content,
                })
                .collect::<Vec<_>>(),
        );
        let instructions = judge_instructions(&current_time_plain(Utc::now(), timezone.as_deref()));
        let judge_id = format!("team-chat-judge:{}", new_id("judge"));
        let attribution = UsageAttribution {
            funding_source: None,
            space_id: input.bot.space_id.clone(),
            user_id: input.bot.user_id.clone(),
            bot_id: Some(input.bot.id.clone()),
            run_id: None,
            parent_run_id: None,
            operation_id: Some(judge_id.clone()),
            operation_kind: Some("setup".to_owned()),
        };
        let pool = self.pool.clone();
        let record_attribution = attribution.clone();
        let on_usage: rakazo_adapters::UsageCallback = Arc::new(move |record| {
            let pool = pool.clone();
            let attribution = record_attribution.clone();
            Box::pin(async move {
                let observation = usage_observation(&record);
                let _ = record_usage(&pool, &observation, &attribution, false, Utc::now()).await;
            })
        });
        let mut request = AgentRunRequest {
            bot_id: input.bot.id.clone(),
            thread_id: judge_id.clone(),
            run_id: judge_id.clone(),
            prompt,
            instructions,
            history: Vec::new(),
            tools: Vec::new(),
            on_usage: Some(on_usage),
            usage_operation_kind: Some(UsageOperationKind::Setup),
            ..Default::default()
        };
        request.model = model;
        let signal = rakazo_adapters::AbortSignal::new();
        let timer_signal = signal.clone();
        tokio::spawn(async move {
            tokio::time::sleep(JUDGE_TIMEOUT).await;
            timer_signal.abort();
        });
        let mut stream = self.runtime.run(
            request,
            Some(PartialAdapterContext {
                signal: Some(signal),
            }),
        );
        let collect = async {
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event {
                    Ok(AgentRuntimeEvent::Done { text: done }) => {
                        if let Some(done) = done {
                            text = done;
                        }
                    }
                    Ok(AgentRuntimeEvent::Usage {
                        accounted,
                        provider,
                        model,
                        call_id,
                        operation_kind,
                        agent_id,
                        billing,
                        usage,
                    }) => {
                        if accounted != Some(true) {
                            let record = UsageRecord {
                                accounted,
                                provider,
                                model,
                                call_id,
                                operation_kind,
                                agent_id,
                                billing,
                                usage,
                            };
                            let observation = usage_observation(&record);
                            record_usage(&self.pool, &observation, &attribution, false, Utc::now())
                                .await
                                .map_err(|error| error.to_string())?;
                        }
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error.to_string()),
                }
            }
            Ok(text)
        };
        match tokio::time::timeout(JUDGE_TIMEOUT, collect).await {
            Ok(outcome) => outcome,
            Err(_) => Err("team chat engagement judge timed out".to_owned()),
        }
    }
}
