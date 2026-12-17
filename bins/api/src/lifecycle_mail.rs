//! Lifecycle-mail scheduling (ACC-22 P1-P5): the hook a
//! plan start calls, and the scheduler that writes each
//! mail into its `email.lifecycle` job. TS sources:
//! `apps/api/src/email/lifecycle-email.ts` (`lifecycleEmailScheduler`)
//! and `apps/api/src/billing/plan-start-emails.ts`
//! (`schedulePlanStartEmails`). The billing hook that calls
//! [`plan_start_emails`] is BIL-9's; until it lands the
//! scheduler is built and tested but not wired.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::DateTime;
use rakazo_adapters::email::copy::EmailCopy;
use rakazo_adapters::email::lifecycle::{
    AGENT_IMPORT_DELAY_MS, LifecycleEmailPayload, LifecycleMessage, MODEL_CREDIT_DELAY_MS,
    lifecycle_job_spec,
};
use rakazo_adapters::email::{EmailCopyId, agent_import, email_locale, model_credit};
use rakazo_contracts::account::LifecycleEmailKind;
use rakazo_db::PgJobQueue;
use rakazo_db::{Job, lifecycle_mail};
use sqlx::PgPool;

/// The plan facts the start hook reads (P1): an own-key
/// plan, its monthly credit in cents, and the period start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStartLive {
    pub byok_plan: bool,
    pub credit_amount_cents: Option<i64>,
    pub current_period_starts_at_ms: Option<i64>,
}

/// Writes lifecycle mails into jobs (P4, P5). `kinds` are
/// the kinds this deployment supplies copy for; any other
/// kind is never queued.
pub struct LifecycleScheduler {
    kinds: Vec<LifecycleEmailKind>,
    pool: PgPool,
    queue: PgJobQueue,
    copy: Arc<EmailCopy>,
    web_origin: String,
    origin: String,
    secret: String,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

/// A jittered wait in the shared retry policy's shape:
/// 250 ms doubling from the failed try, up to 25% either way.
fn retry_wait_ms(attempt: u32) -> u64 {
    let base = 250u64 << attempt.min(10);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0);
    let jitter = (nanos % (base / 2 + 1)).saturating_sub(base / 4);
    base + jitter - base / 4
}

impl LifecycleScheduler {
    pub fn new(
        kinds: Vec<LifecycleEmailKind>,
        pool: PgPool,
        queue: PgJobQueue,
        copy: Arc<EmailCopy>,
        web_origin: String,
        origin: String,
        secret: String,
    ) -> Self {
        Self {
            kinds,
            pool,
            queue,
            copy,
            web_origin,
            origin,
            secret,
        }
    }

    /// The kinds whose deployment copy is on (P4): the
    /// scheduler's `kinds` as the copy reader reports them.
    pub fn kinds_with_copy(copy: &EmailCopy) -> Vec<LifecycleEmailKind> {
        [
            (LifecycleEmailKind::ModelCredit, EmailCopyId::ModelCredit),
            (LifecycleEmailKind::AgentImport, EmailCopyId::AgentImport),
        ]
        .into_iter()
        .filter(|(_, id)| copy.available(*id))
        .map(|(kind, _)| kind)
        .collect()
    }

    /// Queue one lifecycle mail (P5): the message is written
    /// now, in the person's saved language, with the
    /// unsubscribe link; the job carries it and re-checks
    /// the facts when it fires. A missing account queues
    /// nothing.
    pub async fn schedule(
        &self,
        kind: LifecycleEmailKind,
        organization_id: &str,
        user_id: &str,
        due_at_ms: i64,
    ) -> Result<(), String> {
        if !self.kinds.contains(&kind) {
            return Ok(());
        }
        let Some(user) = lifecycle_mail::lifecycle_user(&self.pool, user_id)
            .await
            .map_err(|error| error.to_string())?
        else {
            return Ok(());
        };
        let locale = email_locale(user.locale.as_deref(), None);
        let unsubscribe = crate::product_mail::unsubscribe_url(&self.origin, &self.secret, user_id);
        let message = match kind {
            LifecycleEmailKind::ModelCredit => model_credit(
                &self.copy,
                &user.name,
                &user.email,
                &self.web_origin,
                &unsubscribe,
                &locale,
            )?,
            LifecycleEmailKind::AgentImport => agent_import(
                &self.copy,
                &user.name,
                &user.email,
                &self.web_origin,
                &unsubscribe,
                &locale,
            )?,
        };
        let payload = LifecycleEmailPayload {
            kind,
            organization_id: organization_id.to_string(),
            user_id: user_id.to_string(),
            message: LifecycleMessage {
                subject: message.subject,
                text: message.text,
                html: message.html,
                headers: message.headers,
            },
        };
        let due_at = DateTime::from_timestamp_millis(due_at_ms)
            .ok_or_else(|| format!("due time {due_at_ms} out of range"))?;
        let spec = lifecycle_job_spec(payload, due_at);
        let job = Job {
            name: rakazo_adapters::email::lifecycle::LIFECYCLE_JOB_NAME.to_string(),
            payload: serde_json::to_value(&spec.payload).map_err(|e| e.to_string())?,
            queue_name: Some(spec.queue_name),
            available_at: Some(spec.available_at),
            max_attempts: Some(spec.max_attempts),
            replace_key: Some(spec.replace_key),
        };
        self.queue
            .enqueue(&job)
            .await
            .map_err(|error| error.to_string())
    }

    /// One guarded queueing (P3): the owner is looked up
    /// inside the attempt, three tries with doubling waits,
    /// then one log line; a failure never stops the caller.
    async fn queue_guarded(
        &self,
        kind: LifecycleEmailKind,
        delay_ms: i64,
        organization_id: &str,
        live: &PlanStartLive,
    ) {
        let attempt = async {
            for try_index in 0..3u32 {
                let outcome: Result<(), String> = async {
                    let owner = lifecycle_mail::organization_owner(&self.pool, organization_id)
                        .await
                        .map_err(|error| error.to_string())?;
                    if let Some(user_id) = owner {
                        let due = rakazo_adapters::email::lifecycle::due_after_start_ms(
                            live.current_period_starts_at_ms,
                            delay_ms,
                            now_ms(),
                        );
                        self.schedule(kind, organization_id, &user_id, due).await?;
                    }
                    Ok(())
                }
                .await;
                match outcome {
                    Ok(()) => return,
                    Err(error) => {
                        if try_index == 2 {
                            tracing::error!(
                                error = %error,
                                "schedule the {} email",
                                rakazo_adapters::email::lifecycle::kind_str(kind)
                            );
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(retry_wait_ms(
                            try_index,
                        )))
                        .await;
                    }
                }
            }
        };
        attempt.await;
    }
}

/// The mails a plan's start queues for its owner (P1): on
/// an own-key plan with absent or zero monthly credit, the
/// model-credit mail when this server uses model credits;
/// always the agent-import mail. Runs after the billing
/// sync's transaction; a failure never stops the sync.
pub async fn plan_start_emails(
    scheduler: Option<&LifecycleScheduler>,
    model_credits: bool,
    organization_id: &str,
    live: &PlanStartLive,
) {
    let Some(scheduler) = scheduler else {
        return;
    };
    let monthly_credit_absent = live.credit_amount_cents.is_none_or(|cents| cents == 0);
    if model_credits && live.byok_plan && monthly_credit_absent {
        scheduler
            .queue_guarded(
                LifecycleEmailKind::ModelCredit,
                MODEL_CREDIT_DELAY_MS,
                organization_id,
                live,
            )
            .await;
    }
    scheduler
        .queue_guarded(
            LifecycleEmailKind::AgentImport,
            AGENT_IMPORT_DELAY_MS,
            organization_id,
            live,
        )
        .await;
}
